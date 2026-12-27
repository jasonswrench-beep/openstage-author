// SPDX-License-Identifier: Apache-2.0
//! Where a companion program is installed, and the small resource in one of its signed files that says what it is.
//! Avatar signs a launch catalog (AuthorBridge.dll). Explainer is one program, so the program itself is signed and stamped.
//!
//! The signature has to be valid, timestamped and made with the OpenStage signing identity: the signer's name, the authority that issued
//! the certificate, and the identity number that authority gave the signer. Another person's certificate in the same name has another number.
//! These are the same facts OpenStage Hub checks before it installs a program (its brand.json). They are in this program, never in the companion's folder.
#![cfg_attr(not(windows), allow(dead_code))]
use std::path::{Path, PathBuf};

const SIGNER: &str = "Jason Wrench";
const ISSUER: &str = "Microsoft ID Verified CS ";
const IDENTITY: &str = "1.3.6.1.4.1.311.97.35130899.532497216.217018305.202898235";

#[derive(Debug, Clone, PartialEq)]
struct Signature {
    signer: String,
    issuer: String,
    usages: Vec<String>,
    timestamped: bool,
}

fn ours(found: &Signature) -> bool {
    found.timestamped
        && found.signer == SIGNER
        && found.issuer.starts_with(ISSUER)
        && found.usages.iter().any(|u| u == IDENTITY)
}

/// The folder a companion's installer recorded for this Windows account.
pub(crate) fn install_folder(key: &str) -> Option<PathBuf> {
    recorded_folder(key, "InstallFolder")
}

#[cfg(not(windows))]
pub(crate) fn recorded_folder(_key: &str, _value: &str) -> Option<PathBuf> {
    None
}

#[cfg(not(windows))]
pub(crate) fn signed_program(_path: &Path) -> Result<std::fs::File, String> {
    Err("This program is for Windows.".into())
}

#[cfg(not(windows))]
pub(crate) fn signed_resource(_path: &Path, _max: usize) -> Result<Vec<u8>, String> {
    Err("This program is for Windows.".into())
}

#[cfg(not(windows))]
pub(crate) fn hold(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

#[cfg(windows)]
pub(crate) use windows::{hold, recorded_folder, signed_program, signed_resource};

#[cfg(windows)]
mod windows {
    use super::*;
    use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::{
        Security::{Cryptography::*, WinTrust::*},
        System::{LibraryLoader::*, Registry::*},
    };

    fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
        text.encode_wide().chain(Some(0)).collect()
    }

    /// The folder in one value of a key for this Windows account. An empty name is the key's default value.
    pub(crate) fn recorded_folder(key: &str, value: &str) -> Option<PathBuf> {
        let key = wide(key.as_ref());
        let name = wide(value.as_ref());
        let mut text = vec![0u16; 1024];
        let mut bytes = (text.len() * 2) as u32;
        let status = unsafe {
            RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), text.as_mut_ptr().cast(), &mut bytes)
        };
        if status != 0 {
            return None;
        }
        let len = text.iter().position(|c| *c == 0)?;
        let folder = PathBuf::from(String::from_utf16(&text[..len]).ok()?);
        // A drive on this computer only, not a network share or a device path.
        use std::path::{Component, Prefix};
        matches!(folder.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
            .then_some(folder)
            .filter(|f| f.is_absolute())
    }

    unsafe fn name_of(cert: *const CERT_CONTEXT, flags: u32) -> String {
        let mut name = vec![0u16; 512];
        let n = CertGetNameStringW(cert, CERT_NAME_SIMPLE_DISPLAY_TYPE, flags, std::ptr::null(), name.as_mut_ptr(), name.len() as u32);
        String::from_utf16_lossy(&name[..n.saturating_sub(1) as usize])
    }

    /// The usages written in the certificate itself, as numbers; none when they cannot be read.
    unsafe fn usages_of(cert: *const CERT_CONTEXT) -> Vec<String> {
        let mut size = 0u32;
        if CertGetEnhancedKeyUsage(cert, CERT_FIND_EXT_ONLY_ENHKEY_USAGE_FLAG, std::ptr::null_mut(), &mut size) == 0 || size == 0 {
            return vec![];
        }
        // Eight-byte steps, so that the structure at its start is aligned.
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let usage = buffer.as_mut_ptr().cast::<CTL_USAGE>();
        if CertGetEnhancedKeyUsage(cert, CERT_FIND_EXT_ONLY_ENHKEY_USAGE_FLAG, usage, &mut size) == 0 {
            return vec![];
        }
        (0..(*usage).cUsageIdentifier as usize)
            .filter_map(|i| std::ffi::CStr::from_ptr((*(*usage).rgpszUsageIdentifier.add(i)).cast()).to_str().ok().map(str::to_owned))
            .collect()
    }

    /// Who signed an open file, when Windows accepts the signature. Nothing is looked up online: a companion has to open with no network.
    pub(super) fn signature(path: &[u16], file: &std::fs::File) -> Result<Signature, String> {
        unsafe {
            let mut info: WINTRUST_FILE_INFO = std::mem::zeroed();
            info.cbStruct = std::mem::size_of::<WINTRUST_FILE_INFO>() as u32;
            info.pcwszFilePath = path.as_ptr();
            info.hFile = file.as_raw_handle() as _;
            let mut data: WINTRUST_DATA = std::mem::zeroed();
            data.cbStruct = std::mem::size_of::<WINTRUST_DATA>() as u32;
            data.dwUIChoice = WTD_UI_NONE;
            data.fdwRevocationChecks = WTD_REVOKE_NONE;
            data.dwUnionChoice = WTD_CHOICE_FILE;
            data.Anonymous.pFile = &mut info;
            data.dwStateAction = WTD_STATEACTION_VERIFY;
            data.dwProvFlags = WTD_REVOCATION_CHECK_NONE | WTD_CACHE_ONLY_URL_RETRIEVAL;
            let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
            let no_window = -1isize as _;
            let status = WinVerifyTrust(no_window, &mut action, (&mut data as *mut WINTRUST_DATA).cast());
            let mut found = Err(format!("Windows did not accept the signature (0x{status:08X})."));
            if status == 0 {
                let provider = WTHelperProvDataFromStateData(data.hWVTStateData);
                let signer = if provider.is_null() { std::ptr::null_mut() } else { WTHelperGetProvSignerFromChain(provider, 0, 0, 0) };
                let cert = if signer.is_null() { std::ptr::null_mut() } else { WTHelperGetProvCertFromChain(signer, 0) };
                found = if cert.is_null() || (*cert).pCert.is_null() {
                    Err("Windows could not read who signed the file.".into())
                } else {
                    let cert = (*cert).pCert;
                    Ok(Signature {
                        signer: name_of(cert, 0),
                        issuer: name_of(cert, CERT_NAME_ISSUER_FLAG),
                        usages: usages_of(cert),
                        timestamped: (*signer).csCounterSigners > 0,
                    })
                };
            }
            data.dwStateAction = WTD_STATEACTION_CLOSE;
            WinVerifyTrust(no_window, &mut action, (&mut data as *mut WINTRUST_DATA).cast());
            found
        }
    }

    /// Resource 1 of type RCDATA (10). The file is mapped as data: nothing in it runs.
    pub(super) fn resource(path: &[u16], max: usize) -> Result<Vec<u8>, String> {
        unsafe {
            let module = LoadLibraryExW(path.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE);
            if module.is_null() {
                return Err("The signed file could not be opened.".into());
            }
            let found = FindResourceW(module, 1 as _, 10 as _);
            let size = if found.is_null() { 0 } else { SizeofResource(module, found) as usize };
            let loaded = if size == 0 || size > max { std::ptr::null_mut() } else { LoadResource(module, found) };
            let bytes = if loaded.is_null() { std::ptr::null() } else { LockResource(loaded).cast::<u8>() };
            let result = if bytes.is_null() {
                Err("The signed file does not say what it is.".into())
            } else {
                Ok(std::slice::from_raw_parts(bytes, size).to_vec())
            };
            windows_sys::Win32::Foundation::FreeLibrary(module);
            result
        }
    }

    /// Open a file so that nothing can change, replace or remove it until the handle is dropped. It can still be read and started.
    pub(crate) fn hold(path: &Path) -> std::io::Result<std::fs::File> {
        const FILE_SHARE_READ: u32 = 1;
        std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(path)
    }

    /// The file, held open so that it cannot change, when it is signed with the OpenStage identity.
    pub(crate) fn signed_program(path: &Path) -> Result<std::fs::File, String> {
        let file = hold(path).map_err(|e| e.to_string())?;
        if !ours(&signature(&wide(path.as_os_str()), &file)?) {
            return Err("The file is signed by someone else.".into());
        }
        Ok(file)
    }

    pub(crate) fn signed_resource(path: &Path, max: usize) -> Result<Vec<u8>, String> {
        // Held open throughout, so the file cannot change between the signature check and reading the resource.
        let file = signed_program(path)?;
        let bytes = resource(&wide(path.as_os_str()), max)?;
        drop(file);
        Ok(bytes)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn read(path: &Path) -> Result<Signature, String> {
            signature(&wide(path.as_os_str()), &std::fs::File::open(path).unwrap())
        }

        #[test]
        fn an_unsigned_file_has_no_catalog() {
            let exe = std::env::current_exe().unwrap();
            assert!(read(&exe).is_err());
            assert!(signed_resource(&exe, 65536).is_err());
        }

        /// OPENSTAGE_SIGNED_FILE names an OpenStage program or setup; OPENSTAGE_OTHER_FILE one signed by somebody else;
        /// OPENSTAGE_BRIDGE_FILE an AuthorBridge.dll, signed or not, and OPENSTAGE_BRIDGE_JSON the catalog it should carry.
        #[test]
        #[ignore = "needs signed files"]
        fn real_signatures_and_a_real_catalog() {
            let file = |name: &str| PathBuf::from(std::env::var_os(name).unwrap());
            let own = read(&file("OPENSTAGE_SIGNED_FILE")).unwrap();
            assert!(ours(&own), "{own:?}");
            let other = read(&file("OPENSTAGE_OTHER_FILE")).unwrap();
            assert!(other.timestamped && !ours(&other), "{other:?}");
            assert!(signed_resource(&file("OPENSTAGE_OTHER_FILE"), 65536).unwrap_err().contains("someone else"));
            let bridge = wide(file("OPENSTAGE_BRIDGE_FILE").as_os_str());
            let json = std::fs::read(file("OPENSTAGE_BRIDGE_JSON")).unwrap();
            assert_eq!(resource(&bridge, 65536).unwrap(), json);
            assert!(resource(&bridge, json.len() - 1).is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_openstage_identity_is_trusted() {
        let good = Signature {
            signer: SIGNER.into(),
            issuer: format!("{ISSUER}AOC CA 04"),
            usages: vec!["1.3.6.1.5.5.7.3.3".into(), IDENTITY.into()],
            timestamped: true,
        };
        assert!(ours(&good));
        for change in [
            (|s| s.timestamped = false) as fn(&mut Signature),
            |s| s.signer = "Someone Else".into(),
            |s| s.issuer = format!("Fake {ISSUER}"),
            |s| s.usages.truncate(1),
            |s| s.usages[1].push('1'),
        ] {
            let mut bad = good.clone();
            change(&mut bad);
            assert!(!ours(&bad), "{bad:?}");
        }
    }
}

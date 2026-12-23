// SPDX-License-Identifier: Apache-2.0
//! Finds the separately installed OpenStage Avatar and decides whether it may be started.
//!
//! Avatar has its own installer and its own releases. Its installer writes its folder to the registry, which only says where to look.
//! Trust comes from AuthorBridge.dll in that folder: a file with no code that carries Avatar's launch catalog as a resource and is signed
//! like every OpenStage program (companion/trust.rs). Each launch file then has to match the hash the signed catalog gives.
//!
//! A trial build made with OPENSTAGE_AVATAR_BRIDGE_SHA256 looks only for the trial copy of Avatar, which is not signed, and accepts only the
//! catalog with that exact hash. No project, page or runtime environment variable selects the companion.
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use crate::companion::{trust, AVATAR};

const UNAVAILABLE: &str = "OpenStage Avatar is not installed, or its files have changed. Install OpenStage Avatar again and restart Author.";
const ENTRY: &str = "OpenStage_Avatar.pyw";
const PYTHON: &str = "Runtime/Python/pythonw.exe";
const SIGNED_CATALOG: &str = "AuthorBridge.dll";
const MAX_CATALOG: usize = 65536;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    protocol: u32,
    files: BTreeMap<String, String>,
}

fn plain(info: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    }
    #[cfg(not(windows))]
    {
        !info.is_symlink()
    }
}

fn local_file(root: &Path, name: &str) -> Option<PathBuf> {
    let mut path = root.to_owned();
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        if part.is_empty() || part == "." || part == ".." || part.contains(['\\', ':']) {
            return None;
        }
        path.push(part);
        let info = fs::symlink_metadata(&path).ok()?;
        if !plain(&info)
            || (if parts.peek().is_some() {
                !info.is_dir()
            } else {
                !info.is_file()
            })
        {
            return None;
        }
    }
    Some(path)
}

/// The Avatar folder, when it is a real local folder.
fn local_root(root: &Path) -> Option<()> {
    let info = fs::symlink_metadata(root).ok()?;
    (root.is_absolute() && info.is_dir() && plain(&info)).then_some(())
}

/// A trial: the catalog file itself, with the hash this build was made for.
fn pinned(root: &Path, pin: &str) -> Option<(PathBuf, PathBuf)> {
    local_root(root)?;
    let catalog = local_file(root, "AuthorBridge.json")?;
    if pin.len() != 64 || fs::metadata(&catalog).ok()?.len() > MAX_CATALOG as u64 {
        return None;
    }
    let bytes = fs::read(catalog).ok()?;
    if format!("{:x}", Sha256::digest(&bytes)) != pin {
        return None;
    }
    launchable(root, &bytes)
}

/// A release: the catalog inside the signed file.
fn signed(root: &Path) -> Option<(PathBuf, PathBuf)> {
    local_root(root)?;
    let bytes = trust::signed_resource(&local_file(root, SIGNED_CATALOG)?, MAX_CATALOG).ok()?;
    launchable(root, &bytes)
}

/// The folder and its Python, when every file the trusted catalog names is there and unchanged.
fn launchable(root: &Path, catalog: &[u8]) -> Option<(PathBuf, PathBuf)> {
    let data: Catalog = serde_json::from_slice(catalog).ok()?;
    if data.protocol != 1
        || ![
            ENTRY,
            PYTHON,
            "Runtime/manifest.json",
            "bridge32.py",
            "scripts48.py",
        ]
        .iter()
        .all(|k| data.files.contains_key(*k))
    {
        return None;
    }
    for (name, hash) in data.files {
        let mut f = fs::File::open(local_file(root, &name)?).ok()?;
        if f.metadata().ok()?.len() > 32 * 1024 * 1024 {
            return None;
        }
        let mut digest = Sha256::new();
        io::copy(&mut f, &mut digest).ok()?;
        if format!("{:x}", digest.finalize()) != hash {
            return None;
        }
    }
    Some((root.to_owned(), root.join(PYTHON)))
}

pub(super) fn installation() -> Result<(PathBuf, PathBuf), String> {
    #[cfg(all(windows, debug_assertions))]
    if let (Some(root), Some(python)) = (
        option_env!("OPENSTAGE_AVATAR_DEV"),
        option_env!("OPENSTAGE_AVATAR_PYTHON"),
    ) {
        let root = Path::new(root);
        let python = Path::new(python);
        if root.is_absolute()
            && python.is_absolute()
            && python.is_file()
            && root.join(ENTRY).is_file()
        {
            return Ok((root.to_owned(), python.to_owned()));
        }
        return Err(UNAVAILABLE.into());
    }
    let found = match option_env!("OPENSTAGE_AVATAR_BRIDGE_SHA256") {
        Some(pin) => trust::install_folder(AVATAR.trial_key).and_then(|root| pinned(&root, pin)),
        None => trust::install_folder(AVATAR.key).and_then(|root| signed(&root)),
    };
    found.ok_or_else(|| UNAVAILABLE.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    #[test]
    fn missing_changed_and_mismatched_installs_stay_disabled() {
        let dir = std::env::temp_dir().join(format!(
            "avatar-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let root = dir.join("Avatar");
        let mut files = BTreeMap::new();
        assert!(pinned(&root, &"0".repeat(64)).is_none());
        for name in [
            ENTRY,
            PYTHON,
            "Runtime/manifest.json",
            "bridge32.py",
            "scripts48.py",
        ] {
            let file = root.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, name).unwrap();
            files.insert(name, format!("{:x}", Sha256::digest(name.as_bytes())));
        }
        let put = |protocol| {
            let bytes = serde_json::to_vec(&serde_json::json!({"protocol":protocol,"files":files}))
                .unwrap();
            fs::write(root.join("AuthorBridge.json"), &bytes).unwrap();
            format!("{:x}", Sha256::digest(&bytes))
        };
        assert!(pinned(&root, &put(2)).is_none());
        let pin = put(1);
        assert_eq!(
            pinned(&root, &pin),
            Some((root.clone(), root.join(PYTHON)))
        );
        assert!(pinned(&root, &"0".repeat(64)).is_none());
        assert!(local_file(&root, "../Avatar/scripts48.py").is_none());
        fs::write(root.join(ENTRY), "changed").unwrap();
        assert!(pinned(&root, &pin).is_none());
        fs::write(root.join(ENTRY), ENTRY).unwrap();
        assert!(pinned(&root, &pin).is_some());
        // The exact-hash route is a trial's. A release needs the signed file, and an unsigned one in its place is refused.
        assert!(signed(&root).is_none());
        fs::copy(root.join("AuthorBridge.json"), root.join(SIGNED_CATALOG)).unwrap();
        assert!(signed(&root).is_none());
        fs::remove_file(root.join(PYTHON)).unwrap();
        assert!(pinned(&root, &pin).is_none());
        fs::remove_dir_all(dir).unwrap();
    }
}

// SPDX-License-Identifier: Apache-2.0
//! The Windows build pins one local Avatar launch catalog at compile time.
//! No settings, project paths or runtime environment variables select the companion.
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

const UNAVAILABLE: &str =
    "OpenStage Avatar is unavailable. Restore the matching Avatar components and restart Author.";
const ENTRY: &str = "OpenStage_Avatar.pyw";
const PYTHON: &str = "Runtime/Python/pythonw.exe";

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

fn installed(folder: &Path, pin: &str) -> Option<(PathBuf, PathBuf)> {
    if !folder.is_absolute() || pin.len() != 64 {
        return None;
    }
    let root = folder.join("Avatar");
    let info = fs::symlink_metadata(&root).ok()?;
    if !info.is_dir() || !plain(&info) {
        return None;
    }
    let catalog = local_file(&root, "AuthorBridge.json")?;
    if fs::metadata(&catalog).ok()?.len() > 65536 {
        return None;
    }
    let bytes = fs::read(catalog).ok()?;
    if format!("{:x}", Sha256::digest(&bytes)) != pin {
        return None;
    }
    let data: Catalog = serde_json::from_slice(&bytes).ok()?;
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
        let mut f = fs::File::open(local_file(&root, &name)?).ok()?;
        if f.metadata().ok()?.len() > 32 * 1024 * 1024 {
            return None;
        }
        let mut digest = Sha256::new();
        io::copy(&mut f, &mut digest).ok()?;
        if format!("{:x}", digest.finalize()) != hash {
            return None;
        }
    }
    let python = root.join(PYTHON);
    Some((root, python))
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
    if cfg!(windows) {
        if let (Some(folder), Some(pin)) = (
            crate::program_folder(),
            option_env!("OPENSTAGE_AVATAR_BRIDGE_SHA256"),
        ) {
            return installed(&folder, pin).ok_or_else(|| UNAVAILABLE.to_owned());
        }
    }
    Err(UNAVAILABLE.into())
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
        assert!(installed(&dir, &"0".repeat(64)).is_none());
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
        assert!(installed(&dir, &put(2)).is_none());
        let pin = put(1);
        assert_eq!(
            installed(&dir, &pin),
            Some((root.clone(), root.join(PYTHON)))
        );
        assert!(installed(&dir, &"0".repeat(64)).is_none());
        assert!(local_file(&root, "../Avatar/scripts48.py").is_none());
        fs::write(root.join(ENTRY), "changed").unwrap();
        assert!(installed(&dir, &pin).is_none());
        fs::write(root.join(ENTRY), ENTRY).unwrap();
        fs::remove_file(root.join(PYTHON)).unwrap();
        assert!(installed(&dir, &pin).is_none());
        fs::remove_dir_all(dir).unwrap();
    }
}

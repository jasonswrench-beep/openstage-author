// SPDX-License-Identifier: Apache-2.0
//! Both sides hold independent file locks. Age and PID reuse never establish ownership.
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
const OWNER: &str = ".openstage-owner-v1";
const EDITOR: &str = ".openstage-editor-v1";

use super::{numbered, Program, AVATAR, EXPLAINER};

fn plain(path: &Path, dir: bool) -> io::Result<()> {
    let m = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if m.file_attributes() & 0x400 != 0 {
            return Err(io::Error::other("Redirected session"));
        }
    }
    if m.is_symlink() || (if dir { !m.is_dir() } else { !m.is_file() }) {
        return Err(io::Error::other("Unexpected session entry"));
    }
    Ok(())
}
fn safe_tree(path: &Path, depth: u8) -> io::Result<()> {
    if depth > 12 {
        return Err(io::Error::other("Unexpected session depth"));
    }
    plain(path, true)?;
    for item in fs::read_dir(path)? {
        let item = item?;
        if item.file_type()?.is_dir() {
            safe_tree(&item.path(), depth + 1)?;
        } else {
            plain(&item.path(), false)?;
        }
    }
    Ok(())
}
pub(crate) fn create(temp: &Path, program: &Program, name: &str) -> io::Result<(PathBuf, File)> {
    if !numbered(name, program.prefix) {
        return Err(io::Error::other("Unexpected session name"));
    }
    let base = temp.join(program.area);
    fs::create_dir_all(&base)?;
    plain(&base, true)?;
    let path = base.join(name);
    fs::create_dir(&path)?;
    let mut owner = File::create_new(path.join(OWNER))?;
    owner.lock()?;
    File::create_new(path.join(EDITOR))?;
    owner.write_all(name.as_bytes())?;
    Ok((path, owner))
}
fn claim(path: &Path) -> io::Result<Option<File>> {
    plain(path, false)?;
    let f = OpenOptions::new().read(true).write(true).open(path)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}
fn clean(path: &Path, program: &Program) -> io::Result<()> {
    let Some(name) = path
        .file_name()
        .and_then(|p| p.to_str())
        .filter(|n| numbered(n, program.prefix))
    else {
        return Ok(());
    };
    plain(path, true)?;
    let owner_path = path.join(OWNER);
    if !owner_path.try_exists()? {
        return Ok(());
    }
    let Some(mut owner) = claim(&owner_path)? else {
        return Ok(());
    };
    let mut tag = String::new();
    (&mut owner).take(96).read_to_string(&mut tag)?;
    if tag != name {
        return Ok(());
    }
    let editor_path = path.join(EDITOR);
    let Some(editor) = claim(&editor_path)? else {
        return Ok(());
    };
    safe_tree(path, 0)?;
    // Keep both locks and the ownership tag until all private files are gone.
    for item in fs::read_dir(path)? {
        let item = item?;
        if item.path() == owner_path || item.path() == editor_path {
            continue;
        }
        if item.file_type()?.is_dir() {
            fs::remove_dir_all(item.path())?;
        } else {
            fs::remove_file(item.path())?;
        }
    }
    drop(editor);
    fs::remove_file(editor_path)?;
    drop(owner);
    fs::remove_file(owner_path)?;
    fs::remove_dir(path)
}
/// Remove what a crash left behind, for every program. A session that is still in use on either side is kept.
pub(crate) fn sweep(temp: &Path) -> io::Result<()> {
    sweep_area(temp, &AVATAR).and(sweep_area(temp, &EXPLAINER))
}
fn sweep_area(temp: &Path, program: &Program) -> io::Result<()> {
    let base = temp.join(program.area);
    if !base.try_exists()? {
        return Ok(());
    }
    plain(&base, true)?;
    let mut error = None;
    for item in fs::read_dir(base)? {
        if let Err(e) = item.and_then(|item| clean(&item.path(), program)) {
            if e.kind() != io::ErrorKind::NotFound {
                error = Some(e);
            }
        }
    }
    if let Some(e) = error {
        return Err(e);
    }
    Ok(())
}
pub(crate) fn finish(session: &Path, program: &Program, owner: File) {
    drop(owner);
    if let Err(error) = clean(session, program) {
        if error.kind() != io::ErrorKind::NotFound {
            eprintln!("{} session cleanup failed. Author will retry on startup. {error}", program.name);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn both_sides_and_unrelated_directories() {
        let root = std::env::temp_dir().join(format!(
            "osa-lease-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        for program in [&AVATAR, &EXPLAINER] {
            let session = |numbers: &str| format!("{}{numbers}", program.prefix);
            assert!(create(&root, program, &session("1-2-3")).is_err());
            let (path, owner) = create(&root, program, &session("123-456")).unwrap();
            let other = root.join(program.area).join(session("999-888"));
        fs::create_dir(&other).unwrap();
        let source = path.join("scripts.json");
        fs::write(&source, b"fixture").unwrap();
        sweep(&root).unwrap();
        assert!(source.exists());
        let editor = claim(&path.join(EDITOR)).unwrap().unwrap();
        drop(owner);
        sweep(&root).unwrap();
        assert!(source.exists());
        drop(editor);
        sweep(&root).unwrap();
        assert!(!path.exists() && other.exists());
        }
        assert!(!numbered("avatar-123-456-7", AVATAR.prefix));
        assert!(!numbered("avatar--456", AVATAR.prefix));
        assert!(!numbered("avatar-1-2", EXPLAINER.prefix));
        fs::remove_dir_all(root).unwrap();
    }
}

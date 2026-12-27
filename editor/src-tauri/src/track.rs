// SPDX-License-Identifier: Apache-2.0
//! File > Test in Track: makes one package of the saved course and opens it in the separately installed OpenStage Track.
//!
//! Unlike Avatar and Explainer (avatar.rs, explainer.rs), Track gives nothing back, so there is no session folder and nothing to wait for:
//! Author starts `openstage-track.exe <package>` and goes on. docs/track-integration.md has the whole of it.
use crate::companion::{program_in, trust};
use std::{
    fs::File,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

/// Track's installer writes its folder to the default value of this key. The key can outlive the program, so it only says where to look.
const KEY: &str = r"Software\Jason Wrench\OpenStage Track";
const PROGRAM: &str = "openstage-track.exe";
/// The kinds of package publish.ts makes, which are also the kinds Track plays.
const PACKAGES: [&str; 4] = ["scorm12", "scorm2004", "xapi", "cmi5"];
/// The folder in the working folder that holds the test packages. lib.rs clears old ones when the editor starts.
pub(crate) const AREA: &str = "openstage-author-track";
/// Track reads the package again when a lesson is started again, so one is kept for a day while Author stays open.
const KEEP: Duration = Duration::from_secs(24 * 60 * 60);
const UNAVAILABLE: &str = "OpenStage Track is not installed on this computer, or its program has changed. Install OpenStage Track, then try again.";

fn located() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(folder) = option_env!("OPENSTAGE_TRACK_DEV") {
        return program_in(Path::new(folder), PROGRAM);
    }
    program_in(&trust::recorded_folder(KEY, "")?, PROGRAM)
}

/// The program to start, held so that it cannot be swapped between the check and the start.
fn installation() -> Result<(PathBuf, File), String> {
    let find = || {
        let exe = located()?;
        let held = trust::signed_program(&exe).ok()?;
        Some((exe, held))
    };
    find().ok_or_else(|| UNAVAILABLE.to_owned())
}

/// Whether Track is installed. Asked each time the dialog opens, so Author need not be restarted after Track is installed.
#[tauri::command]
pub(crate) fn track_available() -> bool {
    located().is_some()
}

/// The package in the publishing tool's answer, when it made one.
fn package_in(answer: &str, package: &str) -> Option<PathBuf> {
    let answer: serde_json::Value = serde_json::from_str(answer).ok()?;
    if answer["ok"] != true {
        return None;
    }
    Some(PathBuf::from(answer["zips"][package].as_str()?)).filter(|zip| zip.is_file())
}

fn test_blocking(project: &Path, package: &str) -> Result<String, String> {
    if !PACKAGES.contains(&package) {
        return Err(format!("{package} is not a kind of package OpenStage Track can test."));
    }
    // Asked first, so that nobody waits for a package that cannot be opened.
    drop(installation()?);
    let root = crate::work_dir().join(AREA);
    crate::clear_old_previews(&root, KEEP);
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let home = root.join(format!("{}-{stamp}", std::process::id()));
    let answer = crate::publish_blocking(project, &home, false, None, &[format!("--targets={package}")]);
    let zip = answer.as_ref().ok().and_then(|a| package_in(a, package));
    let started = match (&answer, zip) {
        (Ok(_), Some(zip)) => open(&zip),
        // The page tells the author why nothing was made.
        _ => {
            let _ = std::fs::remove_dir_all(&home);
            return answer;
        }
    };
    if started.is_err() {
        let _ = std::fs::remove_dir_all(&home);
    }
    started.and(answer)
}

fn open(zip: &Path) -> Result<(), String> {
    let (exe, held) = installation()?;
    let mut track = Command::new(&exe);
    track.arg(zip);
    if let Some(folder) = exe.parent() {
        track.current_dir(folder);
    }
    let started = track.spawn().map_err(|e| format!("OpenStage Track could not be started: {e}"));
    drop(held);
    started.map(drop)
}

/// Make one package of the project as it is on disk (the page saves first) and open it in Track. Returns the publishing tool's answer, as Publish does.
#[tauri::command]
pub(crate) async fn test_in_track(dir: String, package: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || test_blocking(Path::new(&dir), &package)).await.map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_package_that_was_made_is_opened() {
        let folder = std::env::temp_dir().join(format!("openstage-track-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let zip = folder.join("course-scorm12.zip");
        std::fs::write(&zip, b"zip").unwrap();
        let answer = |ok: bool| serde_json::json!({ "ok": ok, "zips": { "scorm12": zip, "xapi": folder.join("gone.zip") } }).to_string();
        assert_eq!(package_in(&answer(true), "scorm12"), Some(zip.clone()));
        assert_eq!(package_in(&answer(false), "scorm12"), None);
        assert_eq!(package_in(&answer(true), "xapi"), None, "the file is not there");
        assert_eq!(package_in(&answer(true), "cmi5"), None);
        assert_eq!(package_in("not json", "scorm12"), None);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn an_unknown_package_is_refused() {
        assert!(test_blocking(Path::new("C:\\nowhere"), "scorm12,mp4").unwrap_err().contains("not a kind of package"));
    }

    /// The key can be there after Track has gone, so the program itself has to be in the folder.
    #[test]
    fn a_folder_without_the_program_is_not_an_installation() {
        let folder = std::env::temp_dir().join(format!("openstage-track-gone-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        assert_eq!(program_in(&folder, PROGRAM), None);
        std::fs::write(folder.join(PROGRAM), b"program").unwrap();
        let exe = program_in(&folder, PROGRAM).unwrap();
        // It is found, but nothing unsigned is started.
        assert!(trust::signed_program(&exe).is_err());
        std::fs::remove_dir_all(&folder).unwrap();
    }

    /// OPENSTAGE_TRACK_FOLDER names a folder with a released Track in it.
    #[test]
    #[ignore = "needs a signed OpenStage Track"]
    fn a_released_track_is_trusted() {
        let folder = PathBuf::from(std::env::var_os("OPENSTAGE_TRACK_FOLDER").unwrap());
        trust::signed_program(&program_in(&folder, PROGRAM).unwrap()).unwrap();
    }
}

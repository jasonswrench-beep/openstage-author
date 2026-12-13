//! Local development adapter for the separate OpenStage Avatar editor.
use serde::Serialize;
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Serialize, Debug)]
pub(crate) struct Clip {
    src: String,
    captions: String,
    transcript: String,
    description: Option<String>,
}

fn source_path(project: &Path, src: &str) -> Result<PathBuf, String> {
    let id = src
        .strip_prefix("assets/video/avatar-")
        .and_then(|v| v.strip_suffix(".mp4").or_else(|| v.strip_suffix(".webm")))
        .filter(|id| {
            id.len() <= 48
                && id.split('-').count() == 2
                && id
                    .split('-')
                    .all(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
        })
        .ok_or("Select a talking avatar video to edit.")?;
    Ok(project
        .join("avatar-sources")
        .join(format!("avatar-{id}.osavatar")))
}

fn copy_new(from: &Path, to: &Path, max: u64) -> Result<(), String> {
    let mut file =
        fs::File::open(from).map_err(|e| format!("Cannot open {}. {e}", from.display()))?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > max {
        return Err("Invalid Avatar file size.".into());
    }
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)
        .map_err(|e| e.to_string())?;
    let copy = io::copy(&mut file, &mut out).and_then(|len| out.sync_all().map(|_| len));
    drop(out);
    if copy.ok() != Some(meta.len()) {
        let _ = fs::remove_file(to);
        return Err("Could not copy the Avatar files.".into());
    }
    Ok(())
}

fn receive(project: &Path, session: &Path, stem: &str) -> Result<Option<Clip>, String> {
    let result = session.join("result");
    if !result.exists() {
        return Ok(None);
    }
    let webm = result.join("clip.webm").is_file();
    if webm && result.join("clip.mp4").exists() {
        return Err("Avatar returned two videos for one slide.".into());
    }
    let (movie, ext) = if webm {
        ("clip.webm", "webm")
    } else {
        ("clip.mp4", "mp4")
    };
    let src = format!("assets/video/{stem}.{ext}");
    let captions = format!("assets/captions/{stem}.vtt");
    let text = result.join("transcript.txt");
    if fs::metadata(&text).map_err(|e| e.to_string())?.len() > 2_000_000 {
        return Err("Transcript too large.".into());
    }
    let transcript = fs::read_to_string(text).map_err(|e| e.to_string())?;
    if transcript.trim().is_empty() {
        return Err("Empty transcript.".into());
    }
    let alt = result.join("description.txt");
    let description = if alt.exists() {
        if fs::metadata(&alt).map_err(|e| e.to_string())?.len() > 32_000 {
            return Err("Video description is too long.".into());
        }
        Some(fs::read_to_string(alt).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let files = [
        ("source.osavatar", source_path(project, &src)?, 24_000_000),
        (
            "clip.vtt",
            project.join(&captions),
            super::asset_kind("captions")?.max,
        ),
        (
            movie,
            project.join(&src),
            super::asset_kind("video")?.max,
        ),
    ];
    let root = project.canonicalize().map_err(|e| e.to_string())?;
    for (_, path, _) in &files {
        let parent = path.parent().ok_or("Invalid asset path.")?;
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        if !parent
            .canonicalize()
            .map_err(|e| e.to_string())?
            .starts_with(&root)
        {
            return Err("Assets must stay inside the project.".into());
        }
    }
    for (i, (name, path, max)) in files.iter().enumerate() {
        if let Err(e) = copy_new(&result.join(name), path, *max) {
            for (_, created, _) in &files[..i] {
                let _ = fs::remove_file(created);
            }
            return Err(e);
        }
    }
    Ok(Some(Clip {
        src,
        captions,
        transcript,
        description,
    }))
}

fn current(project: &Path) -> Result<(), String> {
    if super::open_project_dir().as_deref() != Some(project)
        || !project.join("project.json").is_file()
    {
        return Err("The active project changed. Reopen the intended slide.".into());
    }
    Ok(())
}

// Only a local Windows development build can opt into this companion.
// Neither project data nor the webview can supply a command or interpreter.
fn installation() -> Result<(&'static Path, &'static Path), String> {
    let unavailable = "This build has no local Avatar editor configured.";
    if !cfg!(all(debug_assertions, target_os = "windows")) {
        return Err(unavailable.into());
    }
    let root = Path::new(option_env!("OPENSTAGE_AVATAR_DEV").ok_or(unavailable)?);
    let python = Path::new(option_env!("OPENSTAGE_AVATAR_PYTHON").ok_or(unavailable)?);
    if !root.is_absolute()
        || !python.is_absolute()
        || !python.is_file()
        || !root.join("OpenStage_Avatar.pyw").is_file()
    {
        return Err(unavailable.into());
    }
    Ok((root, python))
}

#[tauri::command]
pub(crate) fn avatar_available() -> bool {
    installation().is_ok()
}

fn run(
    project: &Path,
    previous: Option<String>,
    seed: Option<String>,
    description: Option<String>,
) -> Result<Option<Clip>, String> {
    current(project)?;
    let (root, python) = installation()?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let stem = format!("avatar-{}-{stamp}", std::process::id());
    let session = std::env::temp_dir().join(&stem);
    fs::create_dir(&session).map_err(|e| e.to_string())?;
    let result = (|| {
        if let Some(src) = previous {
            let path = source_path(project, &src)?;
            if !path.is_file() {
                return Err("The editable source is missing. Restore the project's avatar-sources folder to edit this clip.".into());
            }
            if !path
                .canonicalize()
                .map_err(|e| e.to_string())?
                .starts_with(project.canonicalize().map_err(|e| e.to_string())?)
            {
                return Err("Avatar source must be inside the project.".into());
            }
            copy_new(&path, &session.join("input.osavatar"), 24_000_000)?;
        }
        for (name, value, limit) in [
            ("seed.txt", seed, 2_000_000),
            ("description.txt", description, 32_000),
        ] {
            if let Some(text) = value {
                if text.len() > limit || text.contains('\0') {
                    return Err("Check the length and characters in the slide text.".into());
                }
                fs::write(session.join(name), text).map_err(|e| e.to_string())?;
            }
        }
        // Older companions ignore this flag and still return an MP4.
        fs::write(session.join("supports-webm"), b"1").map_err(|e| e.to_string())?;
        let status = Command::new(python)
            .arg("-B")
            .current_dir(root)
            .arg(root.join("OpenStage_Avatar.pyw"))
            .arg("--author")
            .arg(&session)
            .status()
            .map_err(|e| format!("Cannot start Avatar. {e}"))?;
        if !status.success() {
            return Err("Avatar closed unexpectedly. Your slide is unchanged.".into());
        }
        current(project)?;
        receive(project, &session, &stem)
    })();
    let _ = fs::remove_dir_all(&session);
    result
}

#[tauri::command]
pub(crate) async fn edit_avatar(
    dir: String,
    previous: Option<String>,
    seed: Option<String>,
    description: Option<String>,
) -> Result<Option<Clip>, String> {
    tauri::async_runtime::spawn_blocking(move || run(Path::new(&dir), previous, seed, description))
        .await
        .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "Requires scripted local Avatar test harness and a new disposable project"]
    fn native_round_trip() {
        assert!(avatar_available());
        let p = PathBuf::from(std::env::var("OSAVATAR_TEST_DIR").unwrap());
        assert!(p.is_absolute() && !p.exists());
        fs::create_dir(&p).unwrap();
        fs::write(p.join("project.json"), "{}").unwrap();
        *crate::OPEN_PROJECT.lock().unwrap() = Some(p.clone());
        let first = run(&p, None, Some("Selected slide text".into()), None)
            .unwrap()
            .unwrap();
        let second = run(
            &p,
            Some(first.src.clone()),
            None,
            Some("Aisyah presents the lesson.".into()),
        )
        .unwrap()
        .unwrap();
        assert_ne!(first.src, second.src);
        assert_ne!(first.transcript, second.transcript);
        for clip in [&first, &second] {
            assert!(source_path(&p, &clip.src).unwrap().is_file());
            assert!(fs::metadata(p.join(&clip.src)).unwrap().len() > 5000);
            assert!(fs::read_to_string(p.join(&clip.captions))
                .unwrap()
                .contains(&clip.transcript));
        }
        fs::write(
            p.with_extension("json"),
            serde_json::to_vec(&[first, second]).unwrap(),
        )
        .unwrap();
    }
    #[test]
    fn paths_and_rollback() {
        let p = std::env::temp_dir().join(format!(
            "osavatar-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&p).unwrap();
        for bad in [
            "assets/video/avatar-../secret.mp4",
            "assets/video/avatar-1-2.webm/..",
            "assets/video/avatar-1-2.webm.mp4",
            "x.mp4",
            "assets/video/avatar-1-2.mp4/..",
            "assets/video/avatar--2.mp4",
        ] {
            assert!(source_path(&p, bad).is_err());
        }
        let id = "avatar-12-34";
        assert!(receive(&p, &p, id).unwrap().is_none());
        let r = p.join("result");
        fs::create_dir(&r).unwrap();
        for name in ["clip.vtt", "transcript.txt", "source.osavatar"] {
            fs::write(r.join(name), "example").unwrap();
        }
        assert!(receive(&p, &p, id).is_err());
        assert!(!p.join("avatar-sources/avatar-12-34.osavatar").exists());
        assert!(!p.join("assets/captions/avatar-12-34.vtt").exists());
        fs::write(r.join("clip.webm"), "transparent").unwrap();
        fs::write(r.join("clip.mp4"), "movie").unwrap();
        assert!(receive(&p, &p, id).is_err());
        fs::remove_file(r.join("clip.webm")).unwrap();
        let clip = receive(&p, &p, id).unwrap().unwrap();
        assert_eq!(
            fs::read_to_string(source_path(&p, &clip.src).unwrap()).unwrap(),
            "example"
        );
        assert!(receive(&p, &p, id).is_err());
        assert_eq!(fs::read_to_string(p.join(clip.src)).unwrap(), "movie");
        fs::rename(r.join("clip.mp4"), r.join("clip.webm")).unwrap();
        let alpha = receive(&p, &p, "avatar-12-35").unwrap().unwrap();
        assert_eq!(alpha.src, "assets/video/avatar-12-35.webm");
        assert!(source_path(&p, &alpha.src).unwrap().is_file());
        fs::remove_dir_all(&p).unwrap();
    }
}

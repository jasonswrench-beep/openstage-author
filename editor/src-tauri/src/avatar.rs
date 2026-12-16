//! Local Windows adapter for the separate OpenStage Avatar editor.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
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

#[derive(Deserialize, Serialize)]
pub(crate) struct SlideTarget {
    number: usize,
    title: String,
    occupied: bool,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct ScriptTarget {
    number: usize,
    title: String,
    src: String,
    description: String,
    selected: bool,
    #[serde(default)]
    identity: String,
    #[serde(default)]
    saved: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum SessionSlides {
    Insert(Vec<SlideTarget>),
    Revise { scripts: Vec<ScriptTarget> },
}

#[derive(Deserialize)]
struct Revisions {
    changed: Vec<usize>,
}

#[derive(Serialize, Deserialize, Debug)]
pub(crate) enum Size {
    Corner,
    #[serde(rename = "Half height")]
    HalfHeight,
    Medium,
    #[serde(rename = "Full height")]
    FullHeight,
}

#[derive(Serialize, Deserialize, Debug)]
pub(crate) enum Side {
    Left,
    Center,
    Right,
}

#[derive(Deserialize)]
struct Placement {
    count: usize,
    size: Size,
    side: Side,
}

#[derive(Serialize, Debug)]
#[serde(untagged)]
pub(crate) enum Reply {
    Single(Clip),
    Revised {
        changed: Vec<usize>,
        updates: Vec<Clip>,
    },
    Batch {
        clips: Vec<Clip>,
        size: Size,
        side: Side,
    },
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
        (movie, project.join(&src), super::asset_kind("video")?.max),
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

// A batch supplies only the number of clips and their placement. Paths and
// filenames always come from Author, just as they do for a single return.
fn receive_batch(
    project: &Path,
    session: &Path,
    stem: &str,
    targets: &[SlideTarget],
) -> Result<Reply, String> {
    let batch = session.join("batch");
    let file = batch.join("batch.json");
    if session.join("result").exists()
        || fs::metadata(&file).map_err(|e| e.to_string())?.len() > 1024
    {
        return Err("Invalid Avatar return.".into());
    }
    let plan: Placement = serde_json::from_slice(&fs::read(file).map_err(|e| e.to_string())?)
        .map_err(|_| "Invalid Avatar placement.")?;
    if plan.count == 0
        || plan.count > targets.len()
        || targets[..plan.count].iter().any(|t| t.occupied)
    {
        return Err("Check the starting slide and the number of available slides.".into());
    }

    let clips = receive_group(project, &batch, stem, plan.count)?;
    Ok(Reply::Batch {
        clips,
        size: plan.size,
        side: plan.side,
    })
}

fn receive_revisions(
    project: &Path,
    session: &Path,
    stem: &str,
    scripts: &[ScriptTarget],
) -> Result<Reply, String> {
    let batch = session.join("batch");
    let file = batch.join("batch.json");
    if session.join("result").exists()
        || fs::metadata(&file).map_err(|e| e.to_string())?.len() > 2_000_000
    {
        return Err("Invalid script return.".into());
    }
    let Revisions { changed } = serde_json::from_slice(&fs::read(file).map_err(|e| e.to_string())?)
        .map_err(|_| "Invalid script revisions.")?;
    if changed.is_empty()
        || changed.windows(2).any(|pair| pair[0] >= pair[1])
        || changed
            .iter()
            .any(|i| *i >= scripts.len() || !session.join(format!("input-{i}.osavatar")).is_file())
    {
        return Err("The edited videos could not be matched to their slides.".into());
    }
    let updates = receive_group(project, &batch, stem, changed.len())?;
    Ok(Reply::Revised { changed, updates })
}

fn receive_group(
    project: &Path,
    batch: &Path,
    stem: &str,
    count: usize,
) -> Result<Vec<Clip>, String> {
    let mut clips = Vec::new();
    let result = (|| {
        for i in 1..=count {
            // Keep the two numeric fields used by editable avatar source paths.
            let id = format!("{stem}{i:07}");
            let clip = receive(project, &batch.join(i.to_string()), &id)?
                .ok_or_else(|| format!("Avatar clip {i} is missing."))?;
            clips.push(clip);
        }
        current(project)
    })();
    if let Err(e) = result {
        // receive() already rolls back an incomplete clip. Only remove files
        // successfully created by this invocation for the preceding clips.
        for clip in clips {
            let _ = fs::remove_file(project.join(&clip.src));
            let _ = fs::remove_file(project.join(&clip.captions));
            if let Ok(path) = source_path(project, &clip.src) {
                let _ = fs::remove_file(path);
            }
        }
        return Err(e);
    }
    Ok(clips)
}

fn current(project: &Path) -> Result<(), String> {
    if super::open_project_dir().as_deref() != Some(project)
        || !project.join("project.json").is_file()
    {
        return Err("The active project changed. Reopen the intended slide.".into());
    }
    Ok(())
}

#[path = "avatar_install.rs"]
mod installed;
#[path = "session66.rs"]
pub(crate) mod sessions;
use installed::installation;

#[tauri::command]
pub(crate) fn avatar_available() -> bool {
    installation().is_ok()
}

fn run(
    project: &Path,
    previous: Option<String>,
    seed: Option<String>,
    description: Option<String>,
    slides: Option<SessionSlides>,
) -> Result<Option<Reply>, String> {
    current(project)?;
    let (root, python) = installation()?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let stem = format!("avatar-{}-{stamp}", std::process::id());
    let (session, owner) = sessions::create(&std::env::temp_dir(), &stem)
        .map_err(|e| format!("Cannot prepare the private Avatar session. {e}"))?;
    let result = (|| {
        let (targets, scripts) = match slides {
            Some(SessionSlides::Insert(list)) if previous.is_none() => (list, vec![]),
            Some(SessionSlides::Revise { scripts }) => {
                if previous.is_some() || scripts.is_empty() || !root.join("scripts48.py").is_file()
                {
                    return Err("Open a compatible Avatar preview to edit scripts.".into());
                }
                let data = serde_json::to_vec(&scripts).map_err(|e| e.to_string())?;
                if data.len() > 16_000_000 {
                    return Err("The script list is too large.".into());
                }
                let base = project.canonicalize().map_err(|e| e.to_string())?;
                for (i, item) in scripts.iter().enumerate() {
                    let path = source_path(project, &item.src)?;
                    // Missing working copies remain visible as unavailable rows.
                    if !path.is_file() {
                        continue;
                    }
                    if !path
                        .canonicalize()
                        .map_err(|e| e.to_string())?
                        .starts_with(&base)
                    {
                        return Err("Avatar source must be inside the project.".into());
                    }
                    copy_new(
                        &path,
                        &session.join(format!("input-{i}.osavatar")),
                        24_000_000,
                    )?;
                }
                // Scope local script recovery to this project without exposing its path.
                if scripts.iter().all(|s| !s.identity.is_empty()) {
                    let key = Sha256::digest(base.as_os_str().as_encoded_bytes());
                    fs::write(session.join("project.key"), format!("{key:x}"))
                        .map_err(|e| e.to_string())?;
                }
                fs::write(session.join("scripts.json"), data).map_err(|e| e.to_string())?;
                (vec![], scripts)
            }
            _ => (vec![], vec![]),
        };
        if !targets.is_empty() {
            let data = serde_json::to_vec(&targets).map_err(|e| e.to_string())?;
            if data.len() <= 2_000_000 {
                fs::write(session.join("slides.json"), data).map_err(|e| e.to_string())?;
                fs::write(session.join("supports-half-height"), b"1").map_err(|e| e.to_string())?;
            }
        }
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
        let mut command = Command::new(python);
        #[cfg(not(debug_assertions))]
        {
            command.arg("-I");
            for key in [
                "PYTHONHOME",
                "PYTHONPATH",
                "TCL_LIBRARY",
                "TK_LIBRARY",
                "OPENSTAGE_AVATAR_DATA",
            ] {
                command.env_remove(key);
            }
        }
        let status = command
            .arg("-B")
            .current_dir(&root)
            .arg(root.join("OpenStage_Avatar.pyw"))
            .arg("--author")
            .arg(&session)
            .status()
            .map_err(|e| format!("Cannot start Avatar. {e}"))?;
        if !status.success() {
            return Err("Avatar closed unexpectedly. Your slide is unchanged.".into());
        }
        current(project)?;
        if !scripts.is_empty() {
            if session.join("batch").exists() {
                return receive_revisions(project, &session, &stem, &scripts).map(Some);
            }
            if session.join("result").exists() {
                return Err("Unexpected single video during script review.".into());
            }
            return Ok(None);
        }
        if session.join("batch").exists() {
            return receive_batch(project, &session, &stem, &targets).map(Some);
        }
        Ok(receive(project, &session, &stem)?.map(Reply::Single))
    })();
    sessions::finish(&session, owner);
    result
}

#[tauri::command]
pub(crate) async fn edit_avatar(
    dir: String,
    previous: Option<String>,
    seed: Option<String>,
    description: Option<String>,
    slides: Option<SessionSlides>,
) -> Result<Option<Reply>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        run(Path::new(&dir), previous, seed, description, slides)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(all(windows, not(debug_assertions)))]
    #[test]
    #[ignore = "Run beside a staged matching Windows Avatar. Close the new editor without saving."]
    fn installed_cancel() {
        let start = std::time::Instant::now();
        assert!(avatar_available());
        println!("Launch check took {:?}", start.elapsed());
        let p = PathBuf::from(std::env::var("OSAVATAR_TEST_DIR").unwrap());
        assert!(p.is_absolute() && !p.exists());
        fs::create_dir(&p).unwrap();
        fs::write(p.join("project.json"), "{}").unwrap();
        *crate::OPEN_PROJECT.lock().unwrap() = Some(p.clone());
        let result = run(&p, None, Some("Workshop schedule".into()), None, None).unwrap();
        assert!(result.is_none());
        assert_eq!(fs::read_dir(&p).unwrap().count(), 1);
        assert_eq!(fs::read(p.join("project.json")).unwrap(), b"{}");
    }

    #[test]
    #[ignore = "Requires scripted local Avatar test harness and a new disposable project"]
    fn native_round_trip() {
        assert!(avatar_available());
        let p = PathBuf::from(std::env::var("OSAVATAR_TEST_DIR").unwrap());
        assert!(p.is_absolute() && !p.exists());
        fs::create_dir(&p).unwrap();
        fs::write(p.join("project.json"), "{}").unwrap();
        *crate::OPEN_PROJECT.lock().unwrap() = Some(p.clone());
        let Reply::Single(first) = run(&p, None, Some("Selected slide text".into()), None, None)
            .unwrap()
            .unwrap()
        else {
            panic!()
        };
        let Reply::Single(second) = run(
            &p,
            Some(first.src.clone()),
            None,
            Some("Aisyah presents the lesson.".into()),
            None,
        )
        .unwrap()
        .unwrap() else {
            panic!()
        };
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
    fn half_height_placement_roundtrips() {
        let size: Size = serde_json::from_str(r#""Half height""#).unwrap();
        assert!(matches!(size, Size::HalfHeight));
        assert_eq!(serde_json::to_string(&size).unwrap(), r#""Half height""#);
    }

    fn targets() -> Vec<SlideTarget> {
        (2..=3)
            .map(|number| SlideTarget {
                number,
                title: format!("Lesson {number}"),
                occupied: false,
            })
            .collect()
    }

    #[test]
    #[ignore = "Requires scripted local Avatar test harness and a new disposable project"]
    fn native_batch() {
        let p = PathBuf::from(std::env::var("OSAVATAR_TEST_DIR").unwrap());
        assert!(p.is_absolute() && !p.exists());
        fs::create_dir(&p).unwrap();
        fs::write(p.join("project.json"), "{}").unwrap();
        *crate::OPEN_PROJECT.lock().unwrap() = Some(p.clone());
        let reply = run(&p, None, None, None, Some(SessionSlides::Insert(targets())))
            .unwrap()
            .unwrap();
        let Reply::Batch {
            ref clips,
            size: Size::FullHeight,
            side: Side::Left,
        } = reply
        else {
            panic!()
        };
        assert_eq!(clips.len(), 2);
        assert_ne!(clips[0].src, clips[1].src);
        for clip in clips {
            assert!(clip.src.ends_with(".webm"));
            assert!(source_path(&p, &clip.src).unwrap().is_file());
            assert!(fs::metadata(p.join(&clip.src)).unwrap().len() > 5000);
            let cues = fs::read_to_string(p.join(&clip.captions)).unwrap();
            assert!(clip.transcript.lines().all(|line| cues.contains(line)));
        }
        fs::write(
            p.with_extension("json"),
            serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();
    }

    #[test]
    #[ignore = "Requires scripted local Avatar test harness and a new disposable project"]
    fn native_revisions() {
        native_batch();
        let p = PathBuf::from(std::env::var("OSAVATAR_TEST_DIR").unwrap());
        let data: serde_json::Value =
            serde_json::from_slice(&fs::read(p.with_extension("json")).unwrap()).unwrap();
        let scripts = (0..3)
            .map(|i| ScriptTarget {
                number: i + 1,
                title: format!("Example {}", i + 1),
                src: data["clips"][i % 2]["src"].as_str().unwrap().to_owned(),
                description: format!("Presenter {}", i + 1),
                selected: i == 1,
                identity: format!("video-{i}"),
                saved: true,
            })
            .collect();
        let reply = run(
            &p,
            None,
            None,
            None,
            Some(SessionSlides::Revise { scripts }),
        )
        .unwrap()
        .unwrap();
        let Reply::Revised {
            ref changed,
            ref updates,
        } = reply
        else {
            panic!()
        };
        assert_eq!(changed, &[0, 2]);
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].description.as_deref(), Some("Presenter 1"));
        assert_eq!(updates[1].description.as_deref(), Some("Presenter 3"));
        assert_ne!(updates[0].src, updates[1].src);
        for clip in updates {
            assert!(clip.src.ends_with(".webm"));
            assert!(fs::read_to_string(p.join(&clip.captions))
                .unwrap()
                .contains(&clip.transcript));
            assert!(source_path(&p, &clip.src).unwrap().is_file());
        }
        fs::write(
            p.with_extension("revised.json"),
            serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn batch_rolls_back_on_missing_second_video() {
        let p = std::env::temp_dir().join(format!(
            "osavatar-batch-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let batch = p.join("batch");
        for i in ["1", "2"] {
            let r = batch.join(i).join("result");
            fs::create_dir_all(&r).unwrap();
            for name in ["clip.vtt", "source.osavatar", "transcript.txt"] {
                fs::write(r.join(name), "example").unwrap();
            }
        }
        fs::write(batch.join("1/result/clip.mp4"), "example").unwrap();
        fs::write(
            batch.join("batch.json"),
            r#"{"count":2,"size":"Corner","side":"Center"}"#,
        )
        .unwrap();
        let mut slides = targets();
        let script = ScriptTarget {
            number: 1,
            title: String::new(),
            src: String::new(),
            description: String::new(),
            selected: false,
            identity: String::new(),
            saved: false,
        };
        fs::write(p.join("input-0.osavatar"), "example").unwrap();
        for rows in ["[0,0]", "[]", "[1]", "[-1]"] {
            fs::write(batch.join("batch.json"), format!("{{\"changed\":{rows}}}")).unwrap();
            assert!(
                receive_revisions(&p, &p, "avatar-1-2", std::slice::from_ref(&script)).is_err()
            );
        }
        fs::write(
            batch.join("batch.json"),
            r#"{"count":2,"size":"Corner","side":"Center"}"#,
        )
        .unwrap();
        slides[1].occupied = true;
        assert!(receive_batch(&p, &p, "avatar-1-2", &slides).is_err());
        assert!(!p.join("avatar-sources").exists());
        assert!(receive_batch(&p, &p, "avatar-1-2", &targets()).is_err());
        for dir in ["assets/video", "assets/captions", "avatar-sources"] {
            assert_eq!(fs::read_dir(p.join(dir)).unwrap().count(), 0);
        }
        fs::remove_dir_all(p).unwrap();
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

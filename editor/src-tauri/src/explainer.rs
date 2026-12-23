// SPDX-License-Identifier: Apache-2.0
//! Opens the separately installed OpenStage Explainer for one video on a slide, and brings back the finished lesson.
//!
//! Author writes job.json (and, for an edit, the lesson it kept) into a private session folder, starts Explainer with `--author <folder>`
//! and waits. Explainer puts a finished lesson in `result/` with one rename. No `result/` means the author closed it without saving.
//! Everything that comes back is checked against its manifest before it is copied, under names Author chooses. The slide itself is
//! changed by the page (Model.applyExplainer), as one undo step. docs/explainer-integration.md has the whole exchange.
use crate::companion::{current, numbered, sessions, trust, EXPLAINER};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

/// Raise it with Explainer's author.rs and author-bridge.json when one can no longer read what the other writes.
const PROTOCOL: u32 = 1;
/// A trial is made for one exact Explainer, by the hash of its program.
const PIN: Option<&str> = option_env!("OPENSTAGE_EXPLAINER_SHA256");
const PROGRAM: &str = "openstage-explainer.exe";
const SOURCES: &str = "explainer-sources";
const MAX_SOURCE: u64 = 512 * 1024 * 1024;
const MAX_MANIFEST: u64 = 24 * 1024 * 1024;
const MAX_DURATION: u64 = 3_600_000;
const MAX_SCENES: usize = 10_000;
const UNAVAILABLE: &str = "OpenStage Explainer is not installed, or its program has changed. Install OpenStage Explainer again and restart Author.";
const CHANGED: &str = "Explainer returned an incomplete lesson. Your slide is unchanged. Open the video again and choose Save to Author.";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct Scene {
    id: String,
    start: u64,
    title: String,
}

/// When each scene starts. Kept beside the editable lesson, so that a later edit can say what moved.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Timing {
    duration_ms: u64,
    scenes: Vec<Scene>,
}

#[derive(Serialize, Debug)]
pub(crate) struct Lesson {
    src: String,
    captions: String,
    transcript: String,
    description: String,
    title: String,
    width: u32,
    height: u32,
    timing: Timing,
    before: Option<Timing>,
}

#[derive(Serialize, Deserialize, Clone, Copy)]
pub(crate) struct Stage {
    width: u32,
    height: u32,
}

#[derive(Deserialize)]
struct Entry {
    bytes: u64,
    sha256: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    format: String,
    protocol: u32,
    status: String,
    job: String,
    base: Option<String>,
    title: String,
    description: String,
    width: u32,
    height: u32,
    #[serde(flatten)]
    timing: Timing,
    files: BTreeMap<String, Entry>,
}

// ---- which program may be started

#[derive(Deserialize, PartialEq, Debug)]
struct Stamp {
    app: String,
    protocol: u32,
}

fn stamped(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Stamp>(bytes).is_ok_and(|s| s == Stamp { app: "openstage-explainer".into(), protocol: PROTOCOL })
}

/// The program in a folder, when it is a real file in a real folder and not a link to another place.
fn program_in(root: &Path) -> Option<PathBuf> {
    let plain = |path: &Path| {
        let info = fs::symlink_metadata(path).ok()?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if info.file_attributes() & 0x400 != 0 {
                return None;
            }
        }
        (!info.is_symlink()).then_some(info)
    };
    let exe = root.join(PROGRAM);
    (root.is_absolute() && plain(root)?.is_dir() && plain(&exe)?.is_file()).then_some(exe)
}

/// A trial: the one program this build was made for.
fn pinned(exe: &Path, pin: &str) -> bool {
    let hash = || -> io::Result<String> {
        let mut digest = Sha256::new();
        io::copy(&mut File::open(exe)?, &mut digest)?;
        Ok(format!("{:x}", digest.finalize()))
    };
    pin.len() == 64 && hash().is_ok_and(|h| h == pin)
}

fn located() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(exe) = option_env!("OPENSTAGE_EXPLAINER_DEV") {
        return Some(PathBuf::from(exe));
    }
    program_in(&trust::install_folder(if PIN.is_some() { EXPLAINER.trial_key } else { EXPLAINER.key })?)
}

/// The program to start, held so that it cannot be swapped between the check and the start.
fn installation() -> Result<(PathBuf, File), String> {
    #[cfg(test)]
    if let Some(exe) = std::env::var_os("OPENSTAGE_EXPLAINER_TEST_EXE") {
        let exe = PathBuf::from(exe);
        let held = trust::hold(&exe).map_err(|e| e.to_string())?;
        return Ok((exe, held));
    }
    #[cfg(debug_assertions)]
    if let Some(exe) = option_env!("OPENSTAGE_EXPLAINER_DEV") {
        let held = trust::hold(Path::new(exe)).map_err(|_| UNAVAILABLE)?;
        return Ok((exe.into(), held));
    }
    let find = || {
        let exe = located()?;
        let held = trust::hold(&exe).ok()?;
        let good = match PIN {
            Some(pin) => pinned(&exe, pin),
            None => trust::signed_resource(&exe, 1024).is_ok_and(|bytes| stamped(&bytes)),
        };
        good.then_some((exe, held))
    };
    find().ok_or_else(|| UNAVAILABLE.to_owned())
}

/// Whether Explainer is installed, which is asked at startup. Checking the program means reading all of it, so that waits until it is started.
#[tauri::command]
pub(crate) fn explainer_available() -> bool {
    located().is_some()
}

// ---- the files in the project

fn stem_of(src: &str) -> Result<&str, String> {
    src.strip_prefix("assets/video/")
        .and_then(|v| v.strip_suffix(".mp4"))
        .filter(|stem| numbered(stem, EXPLAINER.prefix))
        .ok_or_else(|| "Select an explainer video to edit.".into())
}

fn source_path(project: &Path, src: &str) -> Result<PathBuf, String> {
    Ok(project.join(SOURCES).join(format!("{}.osexplain", stem_of(src)?)))
}

fn timing_path(project: &Path, src: &str) -> Result<PathBuf, String> {
    Ok(project.join(SOURCES).join(format!("{}.json", stem_of(src)?)))
}

fn sound(timing: &Timing) -> bool {
    let starts: Vec<_> = timing.scenes.iter().map(|s| s.start).collect();
    (1..=MAX_DURATION).contains(&timing.duration_ms)
        && (1..=MAX_SCENES).contains(&starts.len())
        && starts[0] == 0
        && starts.windows(2).all(|w| w[0] <= w[1])
        && *starts.last().unwrap() <= timing.duration_ms
        && timing.scenes.iter().all(|s| (1..=64).contains(&s.id.len()) && s.title.len() <= 1000)
}

/// The scene times of the take on the slide, or none when they were not kept or cannot be read.
fn timing_of(project: &Path, src: &str) -> Option<Timing> {
    let path = timing_path(project, src).ok()?;
    if fs::metadata(&path).ok()?.len() > MAX_MANIFEST {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok().filter(sound)
}

/// A folder inside the project, made if need be. A link that leads out of the project is refused.
fn folder_in(project: &Path, rel: &str) -> Result<PathBuf, String> {
    let root = project.canonicalize().map_err(|e| e.to_string())?;
    let folder = project.join(rel);
    fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    if !folder.canonicalize().map_err(|e| e.to_string())?.starts_with(root) {
        return Err("The lesson's files must stay inside the project.".into());
    }
    Ok(folder)
}

/// Copy to a file that does not exist yet, and say what was copied. A copy that stops part way is removed.
fn copy_new(from: &Path, to: &Path, max: u64) -> Result<Entry, String> {
    let file = File::open(from).map_err(|e| e.to_string())?;
    let mut out = File::create_new(to).map_err(|e| e.to_string())?;
    let copy = || -> io::Result<Entry> {
        let (mut from, mut digest, mut buffer, mut bytes) = (file.take(max + 1), Sha256::new(), vec![0; 1024 * 1024], 0);
        loop {
            let n = from.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            digest.update(&buffer[..n]);
            out.write_all(&buffer[..n])?;
            bytes += n as u64;
        }
        if bytes == 0 || bytes > max {
            return Err(io::Error::other("Unexpected file size."));
        }
        out.sync_all()?;
        Ok(Entry { bytes, sha256: format!("{:x}", digest.finalize()) })
    };
    let result = copy();
    drop(out);
    result.map_err(|e| {
        let _ = fs::remove_file(to);
        format!("Could not copy the lesson's files. {e}")
    })
}

// ---- checking what came back

/// How long an MP4 says it is, from the header every player reads.
fn movie_ms(path: &Path) -> Option<u64> {
    let mut file = File::open(path).ok()?;
    let end = file.metadata().ok()?.len();
    let (mut at, mut stop) = (0u64, end);
    let mut first = true;
    while at + 8 <= stop {
        file.seek(SeekFrom::Start(at)).ok()?;
        let mut head = [0u8; 8];
        file.read_exact(&mut head).ok()?;
        let mut size = u32::from_be_bytes(head[..4].try_into().ok()?) as u64;
        let mut skip = 8;
        if size == 1 {
            let mut long = [0u8; 8];
            file.read_exact(&mut long).ok()?;
            size = u64::from_be_bytes(long);
            skip = 16;
        } else if size == 0 {
            size = stop - at;
        }
        if size < skip || at.checked_add(size)? > stop || (first && &head[4..] != b"ftyp") {
            return None;
        }
        first = false;
        match &head[4..] {
            b"moov" => (at, stop) = (at + skip, at + size),
            b"mvhd" => {
                let mut body = [0u8; 32];
                file.read_exact(&mut body).ok()?;
                let word = |i: usize| u32::from_be_bytes(body[i..i + 4].try_into().unwrap()) as u64;
                let (scale, length) = if body[0] == 1 { (word(20), (word(24) << 32) | word(28)) } else { (word(12), word(16)) };
                return length.checked_mul(1000)?.checked_div(scale);
            }
            _ => at += size,
        }
    }
    None
}

/// When the last caption ends, or none when a cue's times are not times or run backwards.
fn captions_end(vtt: &str) -> Option<u64> {
    let time = |text: &str| -> Option<u64> {
        let (clock, ms) = text.trim().split_once('.')?;
        let parts = clock.split(':').map(|p| p.parse::<u64>().ok()).collect::<Option<Vec<_>>>()?;
        if !(2..=3).contains(&parts.len()) || ms.len() != 3 {
            return None;
        }
        Some(parts.iter().fold(0u64, |t, p| t.saturating_mul(60).saturating_add(*p)).saturating_mul(1000).saturating_add(ms.parse().ok()?))
    };
    let mut last = None;
    if !vtt.trim_start_matches('\u{feff}').starts_with("WEBVTT") {
        return None;
    }
    for line in vtt.lines().filter(|l| l.contains("-->")) {
        let (start, rest) = line.split_once("-->")?;
        let (start, end) = (time(start)?, time(rest.split_whitespace().next()?)?);
        if start > end {
            return None;
        }
        last = last.max(Some(end));
    }
    last
}

fn small_text(path: &Path, max: u64) -> Result<String, String> {
    if fs::metadata(path).map_err(|_| CHANGED)?.len() > max {
        return Err(CHANGED.into());
    }
    fs::read_to_string(path).map_err(|_| CHANGED.into())
}

/// Check the return and copy it into the project. Either everything is there afterwards or nothing is.
fn receive(project: &Path, session: &Path, stem: &str, base: Option<&str>, previous: Option<&str>) -> Result<Option<Lesson>, String> {
    let result = session.join("result");
    if !result.exists() {
        return Ok(None);
    }
    let manifest: Manifest = serde_json::from_str(&small_text(&result.join("result.json"), MAX_MANIFEST)?).map_err(|_| CHANGED)?;
    if manifest.format != "openstage.explainer-return" || manifest.protocol != PROTOCOL || manifest.status != "complete" || !sound(&manifest.timing) {
        return Err(CHANGED.into());
    }
    if manifest.job != stem || manifest.base.as_deref() != base {
        return Err("Explainer returned a different lesson from the one on this slide. Your slide is unchanged.".into());
    }
    let transcript = small_text(&result.join("transcript.txt"), 2_000_000)?;
    let vtt = small_text(&result.join("clip.vtt"), super::asset_kind("captions")?.max)?;
    // A second of slack: a picture lasts to the end of its frame, and captions are rounded.
    let within = |ms: Option<u64>| ms.is_some_and(|ms| ms <= manifest.timing.duration_ms + 1000);
    let movie = movie_ms(&result.join("clip.mp4"));
    if transcript.trim().is_empty()
        || manifest.description.len() > 32_000
        || !within(captions_end(&vtt))
        || !within(movie)
        || movie.unwrap_or(0) + 1000 < manifest.timing.duration_ms
        || !(1..=8192).contains(&manifest.width)
        || !(1..=8192).contains(&manifest.height)
    {
        return Err(CHANGED.into());
    }
    let src = format!("assets/video/{stem}.mp4");
    let captions = format!("assets/captions/{stem}.vtt");
    folder_in(project, "assets/video")?;
    folder_in(project, "assets/captions")?;
    folder_in(project, SOURCES)?;
    let files = [
        ("source.osexplain", source_path(project, &src)?, MAX_SOURCE),
        ("clip.vtt", project.join(&captions), super::asset_kind("captions")?.max),
        ("transcript.txt", PathBuf::new(), 0),
        ("clip.mp4", project.join(&src), super::asset_kind("video")?.max),
    ];
    let mut made: Vec<PathBuf> = vec![];
    let mut copy = || -> Result<(), String> {
        for (name, to, max) in &files {
            let expected = manifest.files.get(*name).ok_or(CHANGED)?;
            let found = if *max == 0 {
                Entry { bytes: transcript.len() as u64, sha256: format!("{:x}", Sha256::digest(&transcript)) }
            } else {
                let found = copy_new(&result.join(name), to, *max)?;
                made.push(to.clone());
                found
            };
            if found.bytes != expected.bytes || found.sha256 != expected.sha256 {
                return Err(CHANGED.into());
            }
        }
        let timing = timing_path(project, &src)?;
        let mut out = File::create_new(&timing).map_err(|e| e.to_string())?;
        made.push(timing);
        out.write_all(&serde_json::to_vec(&manifest.timing).map_err(|e| e.to_string())?).and_then(|_| out.sync_all()).map_err(|e| e.to_string())?;
        current(project)
    };
    if let Err(e) = copy() {
        for path in made {
            let _ = fs::remove_file(path);
        }
        return Err(e);
    }
    Ok(Some(Lesson {
        before: previous.and_then(|p| timing_of(project, p)),
        src,
        captions,
        transcript,
        description: manifest.description,
        title: manifest.title,
        width: manifest.width,
        height: manifest.height,
        timing: manifest.timing,
    }))
}

// ---- one edit

pub(crate) struct Edit {
    /// The video on the slide, or none for a new one.
    previous: Option<String>,
    /// Make a new lesson in place of the video, because its editable source is gone.
    afresh: bool,
    seed: Option<String>,
    description: Option<String>,
    stage: Stage,
}

fn run(project: &Path, edit: Edit) -> Result<Option<Lesson>, String> {
    current(project)?;
    let (exe, held) = installation()?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_nanos();
    let stem = format!("{}{}-{stamp}", EXPLAINER.prefix, std::process::id());
    let (session, owner) =
        sessions::create(&std::env::temp_dir(), &EXPLAINER, &stem).map_err(|e| format!("Cannot prepare the private Explainer session. {e}"))?;
    let result = (|| {
        let previous = edit.previous.as_deref();
        let mut base = None;
        if let Some(src) = previous {
            let path = source_path(project, src)?;
            if !edit.afresh {
                folder_in(project, SOURCES)?;
                if !path.is_file() {
                    return Err("The editable lesson is missing. Choose Edit explainer video again to find it.".into());
                }
                if !path.canonicalize().map_err(|e| e.to_string())?.starts_with(project.canonicalize().map_err(|e| e.to_string())?) {
                    return Err("The lesson's files must stay inside the project.".into());
                }
                base = Some(copy_new(&path, &session.join("input.osexplain"), MAX_SOURCE)?.sha256);
            }
        }
        for (text, limit) in [(&edit.seed, 512_000), (&edit.description, 32_000)] {
            if text.as_ref().is_some_and(|t| t.len() > limit || t.contains('\0')) {
                return Err("Check the length and characters in the slide text.".into());
            }
        }
        let job = serde_json::json!({
            "protocol": PROTOCOL,
            "job": stem,
            "mode": if base.is_some() { "edit" } else { "new" },
            "base": base,
            "stage": edit.stage,
            "seed": edit.seed,
            "description": edit.description,
            "limits": {
                "video": super::asset_kind("video")?.max,
                "captions": super::asset_kind("captions")?.max.min(2_000_000),
                "source": MAX_SOURCE,
            },
        });
        fs::write(session.join("job.json"), job.to_string()).map_err(|e| e.to_string())?;
        let mut command = Command::new(&exe);
        command.current_dir(exe.parent().ok_or(UNAVAILABLE)?).arg("--author").arg(&session);
        #[cfg(test)]
        command.args(std::env::var("OPENSTAGE_EXPLAINER_TEST_ARGS").unwrap_or_default().split_whitespace());
        let mut child = command.spawn().map_err(|e| format!("Cannot start Explainer. {e}"))?;
        // It is running, so Windows keeps the file itself from here.
        drop(held);
        let status = child.wait().map_err(|e| e.to_string())?;
        if !status.success() {
            return Err("Explainer closed unexpectedly. Your slide is unchanged. The lesson may be under Recent projects in Explainer.".into());
        }
        current(project)?;
        // A lesson started afresh shares no scenes with the old one.
        receive(project, &session, &stem, base.as_deref(), previous.filter(|_| !edit.afresh))
    })();
    sessions::finish(&session, &EXPLAINER, owner);
    result
}

#[tauri::command]
pub(crate) async fn edit_explainer(
    dir: String,
    previous: Option<String>,
    afresh: bool,
    seed: Option<String>,
    description: Option<String>,
    stage: Stage,
) -> Result<Option<Lesson>, String> {
    tauri::async_runtime::spawn_blocking(move || run(Path::new(&dir), Edit { previous, afresh, seed, description, stage }))
        .await
        .map_err(|e| e.to_string())?
}

/// Whether the editable lesson behind a video is in the project.
#[tauri::command]
pub(crate) fn explainer_source(dir: String, src: String) -> Result<bool, String> {
    let project = Path::new(&dir);
    current(project)?;
    Ok(source_path(project, &src)?.is_file())
}

/// Put a copy of a lesson the author found back where the video's editable source belongs.
fn locate(project: &Path, src: &str, file: &Path) -> Result<(), String> {
    current(project)?;
    let to = source_path(project, src)?;
    let mut head = [0u8; 4];
    let named = file.extension().is_some_and(|e| e.eq_ignore_ascii_case("osexplain"));
    if !named || File::open(file).and_then(|mut f| f.read_exact(&mut head)).is_err() || &head != b"PK\x03\x04" {
        return Err("Choose a lesson saved by OpenStage Explainer. Its name ends in .osexplain.".into());
    }
    folder_in(project, SOURCES)?;
    copy_new(file, &to, MAX_SOURCE).map(|_| ())
}

#[tauri::command]
pub(crate) async fn locate_explainer_source(dir: String, src: String, file: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || locate(Path::new(&dir), &src, Path::new(&file)))
        .await
        .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    /// The open project is one value for the whole program, so the tests that set it take turns.
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(name: &str) -> (Scratch, PathBuf, PathBuf) {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("explainer-{name}-{}-{stamp}", std::process::id()));
        let (project, session) = (root.join("project"), root.join("session"));
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&session).unwrap();
        fs::write(project.join("project.json"), "{}").unwrap();
        (Scratch(root), project, session)
    }

    fn movie(ms: u32) -> Vec<u8> {
        let mut out = b"\0\0\0\x10ftypisom\0\0\0\0".to_vec();
        let mut header = vec![0u8; 12];
        header.extend(1000u32.to_be_bytes());
        header.extend(ms.to_be_bytes());
        header.resize(100, 0);
        out.extend((116u32).to_be_bytes());
        out.extend(b"moov");
        out.extend((108u32).to_be_bytes());
        out.extend(b"mvhd");
        out.extend(header);
        out
    }

    const VTT: &str = "WEBVTT\n\n00:00.000 --> 00:00:01.500\nHello\n";

    fn put(session: &Path, change: impl FnOnce(&mut Value, &Path)) {
        let result = session.join("result");
        let _ = fs::remove_dir_all(&result);
        fs::create_dir(&result).unwrap();
        let mut files = serde_json::Map::new();
        for (name, bytes) in [("clip.mp4", movie(2000)), ("clip.vtt", VTT.into()), ("transcript.txt", b"Hello".to_vec()), ("source.osexplain", b"PK\x03\x04lesson".to_vec())] {
            fs::write(result.join(name), &bytes).unwrap();
            files.insert(name.into(), json!({"bytes": bytes.len(), "sha256": format!("{:x}", Sha256::digest(&bytes))}));
        }
        let mut manifest = json!({"format": "openstage.explainer-return", "protocol": 1, "status": "complete", "job": "explainer-1-2", "base": "abc",
            "project": {"id": "x", "revision": 3}, "title": "Deadlines", "description": "Two people talk", "durationMs": 2000, "width": 1920, "height": 1080,
            "scenes": [{"id": "a", "start": 0, "title": "One"}, {"id": "b", "start": 900, "title": "Two"}], "files": files});
        change(&mut manifest, &result);
        fs::write(result.join("result.json"), manifest.to_string()).unwrap();
    }

    fn files_in(project: &Path) -> usize {
        ["assets/video", "assets/captions", SOURCES].iter().map(|f| fs::read_dir(project.join(f)).map_or(0, |d| d.count())).sum()
    }

    #[test]
    fn a_whole_return_is_copied_and_anything_else_leaves_nothing() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let (_root, project, session) = scratch("receive");
        *crate::OPEN_PROJECT.lock().unwrap() = Some(project.clone());
        let get = |stem: &str, previous: Option<&str>| receive(&project, &session, stem, Some("abc"), previous);
        assert!(get("explainer-1-2", None).unwrap().is_none(), "closed without saving");
        let wrong: Vec<(&str, Box<dyn FnOnce(&mut Value, &Path)>)> = vec![
            ("another job", Box::new(|m, _| m["job"] = json!("explainer-1-3"))),
            ("an older revision", Box::new(|m, _| m["base"] = json!("abd"))),
            ("no revision", Box::new(|m, _| m["base"] = Value::Null)),
            ("a later protocol", Box::new(|m, _| m["protocol"] = json!(2))),
            ("unfinished", Box::new(|m, _| m["status"] = json!("rendering"))),
            ("a changed video", Box::new(|_, r| fs::write(r.join("clip.mp4"), [movie(2000), vec![0; 8]].concat()).unwrap())),
            ("a changed transcript", Box::new(|_, r| fs::write(r.join("transcript.txt"), "Other").unwrap())),
            ("a missing source", Box::new(|_, r| fs::remove_file(r.join("source.osexplain")).unwrap())),
            ("a source with no hash", Box::new(|m, _| { m["files"].as_object_mut().unwrap().remove("source.osexplain"); })),
            ("a video shorter than it says", Box::new(|m, _| m["durationMs"] = json!(9000))),
            ("captions past the end", Box::new(|m, _| m["durationMs"] = json!(400))),
            ("scenes out of order", Box::new(|m, _| m["scenes"][0]["start"] = json!(1000))),
            ("not a video", Box::new(|_, r| fs::write(r.join("clip.mp4"), b"MZ not a video at all").unwrap())),
        ];
        for (what, change) in wrong {
            put(&session, change);
            assert!(get("explainer-1-2", None).is_err(), "{what}");
            assert_eq!(files_in(&project), 0, "{what}");
        }
        put(&session, |_, _| {});
        let first = get("explainer-1-2", None).unwrap().unwrap();
        assert_eq!((first.title.as_str(), first.timing.scenes.len(), first.before.is_none()), ("Deadlines", 2, true));
        assert_eq!(files_in(&project), 4);
        // Nothing already there is ever written over, and what was there stays.
        assert!(get("explainer-1-2", None).is_err());
        assert_eq!(files_in(&project), 4);
        put(&session, |m, _| m["job"] = json!("explainer-1-3"));
        assert_eq!(get("explainer-1-3", Some(&first.src)).unwrap().unwrap().before, Some(first.timing));
        // The author opened another project meanwhile.
        *crate::OPEN_PROJECT.lock().unwrap() = None;
        put(&session, |m, _| m["job"] = json!("explainer-1-4"));
        assert!(get("explainer-1-4", None).is_err());
        assert_eq!(files_in(&project), 8);
    }

    #[test]
    fn a_missing_source_can_be_found_again() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let (_root, project, session) = scratch("locate");
        *crate::OPEN_PROJECT.lock().unwrap() = Some(project.clone());
        let src = "assets/video/explainer-1-2.mp4";
        let dir = project.to_string_lossy().into_owned();
        assert!(!explainer_source(dir.clone(), src.into()).unwrap());
        let (good, renamed, other) = (session.join("a.osexplain"), session.join("b.zip"), session.join("c.osexplain"));
        fs::write(&good, b"PK\x03\x04lesson").unwrap();
        fs::write(&renamed, b"PK\x03\x04lesson").unwrap();
        fs::write(&other, b"plain words").unwrap();
        assert!(locate(&project, src, &renamed).is_err() && locate(&project, src, &other).is_err());
        locate(&project, src, &good).unwrap();
        assert!(explainer_source(dir, src.into()).unwrap());
        assert!(locate(&project, src, &good).is_err(), "never replaces a source");
        *crate::OPEN_PROJECT.lock().unwrap() = None;
    }

    #[test]
    fn only_explainer_videos_have_a_source() {
        let p = Path::new("p");
        assert!(source_path(p, "assets/video/explainer-12-34.mp4").unwrap().ends_with("explainer-sources/explainer-12-34.osexplain"));
        for src in ["assets/video/avatar-1-2.mp4", "assets/video/explainer-1.mp4", "assets/video/explainer-1-2-3.mp4", "assets/video/explainer-1-2.webm", "assets/video/../explainer-1-2.mp4", "explainer-1-2.mp4"] {
            assert!(source_path(p, src).is_err(), "{src}");
        }
    }

    #[test]
    fn a_program_is_trusted_by_its_stamp_or_its_exact_hash() {
        assert!(stamped(br#"{"app":"openstage-explainer","protocol":1}"#));
        for other in [&br#"{"app":"openstage-explainer","protocol":2}"#[..], br#"{"app":"openstage-avatar","protocol":1}"#, b"", b"{}"] {
            assert!(!stamped(other));
        }
        let (_root, folder, _) = scratch("trust");
        assert!(program_in(&folder).is_none());
        fs::write(folder.join(PROGRAM), b"program").unwrap();
        let exe = program_in(&folder).unwrap();
        assert!(pinned(&exe, &format!("{:x}", Sha256::digest(b"program"))));
        assert!(!pinned(&exe, &"0".repeat(64)) && !pinned(&exe, ""));
        // An unsigned program in the release's place is refused.
        assert!(trust::signed_resource(&exe, 1024).is_err());
        #[cfg(windows)]
        {
            let held = trust::hold(&exe).unwrap();
            assert!(fs::write(&exe, b"swapped").is_err() && fs::remove_file(&exe).is_err());
            drop(held);
        }
    }

    #[test]
    fn caption_and_movie_times_are_read() {
        assert_eq!(captions_end(VTT), Some(1500));
        assert_eq!(captions_end("WEBVTT\n\n01:00:00.250 --> 01:00:02.000 align:start\nx"), Some(3_602_000));
        for bad in ["", "WEBVTT\n", "WEBVTT\n\n00:02.000 --> 00:01.000\nx", "WEBVTT\n\nsoon --> later\nx", "00:00.000 --> 00:01.000\nx"] {
            assert_eq!(captions_end(bad), None, "{bad}");
        }
    }

    /// Drives a real Explainer built with its hidden-window tests (OpenStage-Explainer, native/verify.js, the steps that start with "author").
    /// OPENSTAGE_EXPLAINER_TEST_EXE is that program in a folder of its own; OSEXPLAIN_TEST_DIR is a folder that does not exist yet.
    #[test]
    #[ignore = "needs Explainer's test build"]
    fn native_round_trip() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let project = PathBuf::from(std::env::var("OSEXPLAIN_TEST_DIR").unwrap());
        assert!(project.is_absolute() && !project.exists());
        fs::create_dir(&project).unwrap();
        fs::write(project.join("project.json"), "{}").unwrap();
        *crate::OPEN_PROJECT.lock().unwrap() = Some(project.clone());
        let go = |step: &str, previous: Option<&Lesson>| {
            std::env::set_var("OPENSTAGE_EXPLAINER_TEST_ARGS", format!("--portable --check={step}"));
            run(&project, Edit {
                previous: previous.map(|l| l.src.clone()),
                afresh: false,
                seed: previous.is_none().then(|| "A deadline changes. Ask what happened. Check your understanding.".into()),
                description: previous.map(|l| l.description.clone()),
                stage: Stage { width: 1280, height: 720 },
            })
            .unwrap()
        };
        let first = go("authornew", None).expect("a new lesson");
        assert_eq!(first.description, "Two slides about deadlines");
        assert!(go("authorcancel", Some(&first)).is_none());
        assert_eq!(files_in(&project), 4);
        let second = go("authoredit", Some(&first)).expect("an edited lesson");
        assert_eq!(second.before.as_ref(), Some(&first.timing));
        assert_eq!(files_in(&project), 8);
        let ids = |l: &Lesson| l.timing.scenes.iter().map(|s| s.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&first), ids(&second), "scenes keep their identity");
        assert!(second.timing.scenes[1].start > first.timing.scenes[1].start, "the longer sentence moves the next scene");
        assert_ne!(first.transcript, second.transcript);
        let third = go("authoredit", Some(&second)).expect("the same lesson again");
        assert_eq!(ids(&second), ids(&third));
        let sessions = std::env::temp_dir().join(EXPLAINER.area);
        assert_eq!(fs::read_dir(sessions).unwrap().count(), 0, "private folders are removed");
        fs::write(project.with_extension("json"), serde_json::to_vec_pretty(&[first, second, third]).unwrap()).unwrap();
        *crate::OPEN_PROJECT.lock().unwrap() = None;
    }
}

// The editor's native side. It does only what a web page cannot: touch the file system,
// run the validator and the publishing tool, and show a folder picker. Everything the author sees is in the web
// layer, which shares its renderer with the published player.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tauri::{Emitter, Manager};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};
use tauri_plugin_opener::OpenerExt;

mod engine;
mod secrets;
mod svgclean;
mod updates;
mod speech;
mod stream;
mod voice_models;
mod presenter;

/// Tests that use the one job slot, or the recorder slot, take turns, because both are shared by the whole program.
#[cfg(test)]
pub(crate) static JOB_TESTS: Mutex<()> = Mutex::new(());

#[derive(Serialize)]
struct SlideText {
    id: String,
    text: String,
}

#[derive(Serialize)]
struct OpenedProject {
    dir: String,
    /// project.json exactly as it is on disk. Parsed in the web layer, so key order and
    /// every value survive untouched.
    project: String,
    /// theme.json as it is on disk, or None if the project has none.
    theme: Option<String>,
    /// assets.json (where the assets came from) as it is on disk, or None if the project has none.
    assets: Option<String>,
    slides: Vec<SlideText>,
}

#[derive(Deserialize)]
struct FileText {
    path: String,
    text: String,
}

/// Only project.json, theme.json, assets.json and slides/<name>.json may be written. This is what stops a bad
/// slide id or a crafted path from reaching anywhere else on disk.
fn safe_relative(path: &str) -> Result<PathBuf, String> {
    if path == "project.json" || path == "theme.json" || path == "assets.json" {
        return Ok(PathBuf::from(path));
    }
    if let Some(name) = path.strip_prefix("slides/") {
        let ok = name.ends_with(".json")
            && name.len() > ".json".len()
            && !name.starts_with('.')
            && !name.contains('/')
            && !name.contains('\\')
            && !name.contains("..")
            && !name.contains(':');
        if ok {
            return Ok(PathBuf::from("slides").join(name));
        }
    }
    Err(format!("Not a project file path: {path}"))
}

fn read_text(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|e| format!("Could not read {}: {e}", path.display()))
}

fn open_project_at(dir: &Path) -> Result<OpenedProject, String> {
    let project_text = read_text(&dir.join("project.json"))?;
    let project: serde_json::Value =
        serde_json::from_str(&project_text).map_err(|e| format!("project.json is not valid JSON: {e}"))?;

    let mut ids: Vec<String> = Vec::new();
    if let Some(scenes) = project.get("scenes").and_then(|s| s.as_array()) {
        for scene in scenes {
            if let Some(slides) = scene.get("slides").and_then(|s| s.as_array()) {
                for id in slides.iter().filter_map(|v| v.as_str()) {
                    if !ids.iter().any(|seen| seen == id) {
                        ids.push(id.to_string());
                    }
                }
            }
        }
    }

    let mut slides = Vec::new();
    for id in ids {
        // A slide that is listed but missing, or has an unsafe id, is left out here. The
        // validator reports it, and the editor shows that in the problem list.
        let Ok(rel) = safe_relative(&format!("slides/{id}.json")) else { continue };
        let file = dir.join(rel);
        if file.is_file() {
            slides.push(SlideText { id, text: read_text(&file)? });
        }
    }
    let theme = match project.get("theme").and_then(|t| t.get("ref")).and_then(|r| r.as_str()) {
        Some("theme.json") if dir.join("theme.json").is_file() => Some(read_text(&dir.join("theme.json"))?),
        _ => None,
    };
    let assets = if dir.join("assets.json").is_file() { Some(read_text(&dir.join("assets.json"))?) } else { None };
    Ok(OpenedProject { dir: dir.to_string_lossy().into_owned(), project: project_text, theme, assets, slides })
}

fn write_files(dir: &Path, files: &[FileText], remove: &[String]) -> Result<(), String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    // Check everything before changing anything.
    let removals: Vec<PathBuf> = remove
        .iter()
        .map(|r| {
            if !r.starts_with("slides/") {
                return Err(format!("Only slide files can be removed: {r}"));
            }
            safe_relative(r)
        })
        .collect::<Result<_, _>>()?;
    for f in files {
        safe_relative(&f.path)?;
    }
    for f in files {
        let rel = safe_relative(&f.path)?;
        let target = dir.join(&rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        // Write beside the file, then swap it in, so a crash cannot leave half a slide.
        let tmp = target.with_extension("json.tmp");
        fs::write(&tmp, f.text.as_bytes()).map_err(|e| format!("Could not write {}: {e}", f.path))?;
        fs::rename(&tmp, &target).map_err(|e| format!("Could not save {}: {e}", f.path))?;
    }
    for rel in removals {
        let target = dir.join(rel);
        if target.is_file() {
            fs::remove_file(&target).map_err(|e| format!("Could not remove {}: {e}", target.display()))?;
        }
    }
    Ok(())
}

/// The kinds of file a project keeps under assets/: the folder each lives in, the extensions
/// allowed, and the largest size.
struct AssetKind {
    noun: &'static str,
    folder: &'static str,
    exts: &'static [&'static str],
    max: u64,
}

/// The kinds of file a course can offer for download. This must match tools/download-types.json, which the validator,
/// the editor and the player read; a test checks that it does. Programs and pages that can run are not here.
const DOWNLOAD_EXTS: &[&str] = &["pdf", "docx", "doc", "odt", "rtf", "txt", "xlsx", "xls", "ods", "csv", "pptx", "ppt", "odp", "zip"];

fn asset_kind(kind: &str) -> Result<AssetKind, String> {
    match kind {
        "image" => Ok(AssetKind { noun: "Images", folder: "images", exts: &["png", "jpg", "jpeg", "gif", "webp", "svg"], max: 50 * 1024 * 1024 }),
        "video" => Ok(AssetKind { noun: "Videos", folder: "video", exts: &["mp4", "webm", "m4v", "ogv"], max: 500 * 1024 * 1024 }),
        "audio" => Ok(AssetKind { noun: "Audio files", folder: "audio", exts: &["mp3", "wav", "ogg", "m4a", "aac"], max: 100 * 1024 * 1024 }),
        "captions" => Ok(AssetKind { noun: "Caption files", folder: "captions", exts: &["vtt"], max: 5 * 1024 * 1024 }),
        "document" => Ok(AssetKind { noun: "Files to download", folder: "documents", exts: DOWNLOAD_EXTS, max: 100 * 1024 * 1024 }),
        other => Err(format!("Unknown kind of asset: {other}")),
    }
}

/// A file name that is safe on any system: letters, digits, hyphens and underscores only.
fn safe_stem(raw: &str, fallback: &str) -> String {
    let stem: String = raw.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    let stem = stem.trim_matches('-').to_string();
    if stem.is_empty() { fallback.to_string() } else { stem.chars().take(60).collect() }
}

/// A name in the folder that is not taken: `name.ext`, then `name-2.ext`, and so on. Never overwrites.
fn unique_name(folder: &Path, stem: &str, ext: &str) -> String {
    let mut name = format!("{stem}.{ext}");
    let mut n = 2;
    while folder.join(&name).exists() {
        name = format!("{stem}-{n}.{ext}");
        n += 1;
    }
    name
}

/// Copy a file into the right folder under the project's assets and return its project-relative path.
/// The name is made safe, the type and size are checked, and an existing file is never overwritten. An SVG picture is not copied as it is:
/// it is rebuilt from its drawing only (svgclean.rs), so a script or an outside link in it never reaches the project or a course.
fn import_asset_at(dir: &Path, source: &Path, kind: &str) -> Result<String, String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    let k = asset_kind(kind)?;
    let ext = source.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default();
    if !k.exts.contains(&ext.as_str()) {
        return Err(format!("{} must be one of: {}.", k.noun, k.exts.join(", ")));
    }
    let meta = fs::metadata(source).map_err(|e| format!("Could not read the file: {e}"))?;
    if !meta.is_file() {
        return Err("That is not a file.".into());
    }
    if meta.len() > k.max {
        return Err(format!("That file is larger than {} MB.", k.max / (1024 * 1024)));
    }
    let stem = safe_stem(source.file_stem().and_then(|s| s.to_str()).unwrap_or(kind), kind);
    let folder = dir.join("assets").join(k.folder);
    fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let name = unique_name(&folder, &stem, &ext);
    if ext == "svg" {
        let bytes = fs::read(source).map_err(|e| format!("Could not read the file: {e}"))?;
        let clean = svgclean::clean_svg(&bytes).map_err(|why| format!("That SVG picture could not be used: {why}"))?;
        fs::write(folder.join(&name), clean).map_err(|e| format!("Could not copy the file: {e}"))?;
    } else {
        fs::copy(source, folder.join(&name)).map_err(|e| format!("Could not copy the file: {e}"))?;
    }
    Ok(format!("assets/{}/{name}", k.folder))
}

fn import_image_at(dir: &Path, source: &Path) -> Result<String, String> {
    import_asset_at(dir, source, "image")
}

/// The biggest picture taken out of a PowerPoint deck that is saved.
const DECK_PICTURE_MAX: usize = 50 * 1024 * 1024;

/// Whether the bytes begin the way a file of this kind does, so a name that says "png" cannot hold something else.
fn picture_matches(ext: &str, bytes: &[u8]) -> bool {
    match ext {
        "png" => bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
        "jpg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "webp" => bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        "bmp" => bytes.starts_with(b"BM"),
        _ => false,
    }
}

/// Save a picture that came out of a PowerPoint deck in the project's images. The name is made from what is in the picture
/// (`pptx-` and 14 letters and numbers), so the same picture is the same file however often it is brought in: a name that is
/// already there is left as it is. Anything else is refused, and the bytes have to be what the name says they are.
fn save_deck_picture_at(dir: &Path, name: &str, bytes: &[u8]) -> Result<String, String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    let (stem, ext) = name.rsplit_once('.').ok_or("That is not a name for a picture from a deck.")?;
    let hash = stem.strip_prefix("pptx-").unwrap_or("");
    if hash.len() != 14 || !hash.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)) {
        return Err("That is not a name for a picture from a deck.".into());
    }
    if bytes.len() > DECK_PICTURE_MAX {
        return Err("That picture is bigger than it should be.".into());
    }
    if !picture_matches(ext, bytes) {
        return Err("That is not a picture of the kind its name says.".into());
    }
    let folder = dir.join("assets").join("images");
    fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let target = folder.join(name);
    if !target.exists() {
        fs::write(&target, bytes).map_err(|e| format!("Could not save the picture: {e}"))?;
    }
    Ok(format!("assets/images/{name}"))
}

/// Save a picture taken from a recording (the picture of a step) as a PNG in the project's images, and return its project-relative path. The bytes have to be a
/// real PNG, and not enormous. The name is made safe from `name_hint`, and a file that is already there is never overwritten (a new name is made).
fn save_step_picture_at(dir: &Path, name_hint: &str, bytes: &[u8]) -> Result<String, String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    if bytes.len() > DECK_PICTURE_MAX {
        return Err("That picture is bigger than it should be.".into());
    }
    if !picture_matches("png", bytes) {
        return Err("That is not a PNG picture.".into());
    }
    let folder = dir.join("assets").join("images");
    fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let name = unique_name(&folder, &safe_stem(name_hint, "step"), "png");
    let temp = folder.join(format!("{name}.tmp"));
    fs::write(&temp, bytes).map_err(|e| format!("Could not save the picture: {e}"))?;
    fs::rename(&temp, folder.join(&name)).map_err(|e| {
        let _ = fs::remove_file(&temp);
        format!("Could not save the picture: {e}")
    })?;
    Ok(format!("assets/images/{name}"))
}

#[derive(Serialize, Debug, PartialEq)]
struct AssetFile {
    path: String,
    kind: String,
    size: u64,
}

/// Every file in the project's asset folders, for the library.
fn list_assets_at(dir: &Path) -> Result<Vec<AssetFile>, String> {
    let mut out = Vec::new();
    for kind in ["image", "video", "audio", "captions", "document"] {
        let k = asset_kind(kind)?;
        let folder = dir.join("assets").join(k.folder);
        let Ok(entries) = fs::read_dir(&folder) else { continue };
        let mut names: Vec<(String, u64)> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_file())
            .filter_map(|e| Some((e.file_name().to_str()?.to_string(), e.metadata().ok()?.len())))
            .filter(|(n, _)| !n.starts_with('.'))
            .collect();
        names.sort();
        for (name, size) in names {
            out.push(AssetFile { path: format!("assets/{}/{name}", k.folder), kind: kind.to_string(), size });
        }
    }
    Ok(out)
}

/// Remove one file from the project's assets. Only a file under assets/ can go.
fn delete_asset_at(dir: &Path, rel: &str) -> Result<(), String> {
    let rel_path = Path::new(rel);
    let clean = rel.starts_with("assets/") && rel_path.components().all(|c| matches!(c, Component::Normal(_)));
    if !clean {
        return Err(format!("Not an asset path: {rel}"));
    }
    let target = dir.join(rel_path);
    if !target.is_file() {
        return Err(format!("{rel} is not in the project."));
    }
    fs::remove_file(&target).map_err(|e| format!("Could not remove {rel}: {e}"))
}

// ---- the web, for stock assets
//
// Searching a stock library and downloading from it happen here, not in the web page, so the page
// needs no permission to reach the internet and can only reach the hosts listed below.

/// The only sites the editor will talk to: the stock libraries, and the servers they send files from.
/// A host matches if it is one of these or a subdomain of one (so images.pexels.com counts as pexels.com).
const SITES: [&str; 4] = ["unsplash.com", "pixabay.com", "pexels.com", "freesound.org"];

fn allowed_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        #[cfg(test)]
        if url.starts_with("http://127.0.0.1:") {
            return true;
        }
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("").to_ascii_lowercase();
    if host.is_empty() || host.contains('@') || host.contains(':') {
        return false;
    }
    SITES.iter().any(|site| host == *site || host.ends_with(&format!(".{site}")))
}

/// Some of these sites refuse requests that do not say who is asking.
const USER_AGENT: &str = "OpenStageAuthor/0.1 (free open-source eLearning authoring tool)";

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new().timeout(Duration::from_secs(60)).user_agent(USER_AGENT).build()
}

/// Fetch an address. A service that says "too many requests, try again in a second" is waited for and tried
/// again, up to three times and about ten seconds in all. A longer wait is reported, with how long.
fn fetch(url: &str, headers: &[(String, String)]) -> Result<ureq::Response, String> {
    if !allowed_url(url) {
        return Err("That address is not one OpenStage may contact.".into());
    }
    let mut attempt = 0;
    loop {
        let mut req = agent().get(url).set("Accept", "*/*");
        for (k, v) in headers {
            // Only the headers a stock library needs.
            if matches!(k.to_ascii_lowercase().as_str(), "authorization" | "accept-version" | "accept") {
                req = req.set(k, v);
            }
        }
        match req.call() {
            Ok(resp) => return Ok(resp),
            Err(ureq::Error::Status(429, resp)) if attempt < 3 => {
                if std::env::var("OPENSTAGE_DEBUG_HTTP").is_ok() { eprintln!("429 attempt {attempt} for {}: retry-after {:?}", secrets::without_query(url), resp.header("Retry-After")); }
                let wait = resp.header("Retry-After").and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(2);
                if wait > 10 {
                    return Err(format!("The service says there have been too many requests, and asks you to wait about {}.{}", human_wait(wait), detail_of(resp)));
                }
                std::thread::sleep(Duration::from_millis(wait.max(1) * 1000 + 300 * attempt));
                attempt += 1;
            }
            Err(ureq::Error::Status(code, resp)) => {
                let more = detail_of(resp);
                return Err(match code {
                    401 | 403 => format!("The service refused the request. If it needs a key, check the key in Settings.{more}"),
                    429 => format!("The service says there have been too many requests. Wait a little and try again.{more}"),
                    400 => format!("The service did not accept the search.{more}"),
                    _ => format!("The service answered with an error ({code}).{more}"),
                });
            }
            // The error names the address; what follows ? in it can hold a key, so that is left out.
            Err(other) => return Err(format!("Could not reach the service. Check the internet connection. ({})", other.to_string().replace(url, secrets::without_query(url)))),
        }
    }
}

/// "45 seconds" or "10 minutes", for telling someone how long to wait.
fn human_wait(secs: u64) -> String {
    if secs < 90 { format!("{secs} seconds") } else { format!("{} minutes", (secs + 30) / 60) }
}

/// " It said: ..." from an error reply, or nothing if it said nothing useful.
fn detail_of(resp: ureq::Response) -> String {
    let detail = service_detail(&resp.into_string().unwrap_or_default());
    if detail.is_empty() { String::new() } else { format!(" It said: {detail}") }
}

/// What a service says is wrong, from the usual places in its error reply, kept short.
fn service_detail(body: &str) -> String {
    let from_json = serde_json::from_str::<serde_json::Value>(body).ok().and_then(|v| {
        ["detail", "message", "error"].iter().find_map(|k| v.get(*k).and_then(|x| x.as_str()).map(|s| s.to_string()))
    });
    // A web page instead of data (some services answer a limit with one) says nothing useful, so it is left out.
    let text = from_json.unwrap_or_else(|| if body.trim_start().starts_with('<') { String::new() } else { body.trim().to_string() });
    text.chars().filter(|c| !c.is_control()).take(160).collect()
}

fn http_get_text(url: &str, headers: &[(String, String)]) -> Result<String, String> {
    let resp = fetch(url, headers)?;
    let limit = 5 * 1024 * 1024u64;
    let mut bytes = Vec::new();
    resp.into_reader().take(limit + 1).read_to_end(&mut bytes).map_err(|e| format!("The download was interrupted: {e}"))?;
    if bytes.len() as u64 > limit {
        return Err("That answer is too large.".into());
    }
    String::from_utf8(bytes).map_err(|_| "The service sent something that is not text.".to_string())
}

/// The extension a download should have, from what the server says it is, or failing that from the address.
fn ext_for(kind: &str, content_type: &str, url: &str) -> Option<&'static str> {
    let ct = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let by_type: &[(&str, &'static str)] = match kind {
        "image" => &[("image/jpeg", "jpg"), ("image/png", "png"), ("image/gif", "gif"), ("image/webp", "webp"), ("image/svg+xml", "svg")],
        "video" => &[("video/mp4", "mp4"), ("video/webm", "webm"), ("video/ogg", "ogv"), ("video/x-m4v", "m4v")],
        "audio" => &[
            ("audio/mpeg", "mp3"), ("audio/mp3", "mp3"), ("audio/ogg", "ogg"), ("application/ogg", "ogg"), ("audio/wav", "wav"), ("audio/x-wav", "wav"),
            ("audio/wave", "wav"), ("audio/mp4", "m4a"), ("audio/x-m4a", "m4a"), ("audio/aac", "aac"),
        ],
        _ => return None,
    };
    if let Some((_, ext)) = by_type.iter().find(|(t, _)| *t == ct) {
        return Some(ext);
    }
    let tail = url.split(['?', '#']).next().unwrap_or("").rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let tail = if tail == "jpeg" { "jpg".to_string() } else { tail };
    asset_kind(kind).ok()?.exts.iter().find(|e| **e == tail).copied()
}

/// Download a file from a stock library into the project's assets and return its path. The file is
/// written as it arrives, so a large video never has to fit in memory, and a failed or oversize
/// download leaves nothing behind.
fn download_asset_at(dir: &Path, url: &str, name_hint: &str, kind: &str) -> Result<String, String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    let k = asset_kind(kind)?;
    let resp = fetch(url, &[])?;
    let content_type = resp.content_type().to_string();
    let noun = match kind { "image" => "picture", "video" => "video", _ => "sound" };
    let ext = ext_for(kind, &content_type, url).ok_or(format!("The download was not a {noun} OpenStage can use."))?;
    let folder = dir.join("assets").join(k.folder);
    fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let part = folder.join(format!(".download-{}.part", std::process::id()));
    let written = (|| {
        let mut file = fs::File::create(&part).map_err(|e| format!("Could not save the {noun}: {e}"))?;
        let n = std::io::copy(&mut resp.into_reader().take(k.max + 1), &mut file).map_err(|e| format!("The download was interrupted: {e}"))?;
        if n > k.max {
            return Err(format!("That {noun} is larger than {} MB.", k.max / (1024 * 1024)));
        }
        Ok(())
    })();
    // A downloaded SVG picture is rebuilt from its drawing only, as an imported one is (svgclean.rs).
    let written = written.and_then(|()| {
        if ext != "svg" {
            return Ok(());
        }
        let bytes = fs::read(&part).map_err(|e| format!("Could not read the {noun}: {e}"))?;
        let clean = svgclean::clean_svg(&bytes).map_err(|why| format!("That SVG picture could not be used: {why}"))?;
        fs::write(&part, clean).map_err(|e| format!("Could not save the {noun}: {e}"))
    });
    if let Err(e) = written {
        let _ = fs::remove_file(&part);
        return Err(e);
    }
    let name = unique_name(&folder, &safe_stem(name_hint, kind), ext);
    fs::rename(&part, folder.join(&name)).map_err(|e| format!("Could not save the {noun}: {e}"))?;
    Ok(format!("assets/{}/{name}", k.folder))
}

/// Make a new project in an empty folder (which may not exist yet). It refuses a folder that
/// already has anything in it, so creating a project can never overwrite someone's files.
fn create_project_at(dir: &Path, files: &[FileText]) -> Result<(), String> {
    if dir.exists() {
        if !dir.is_dir() {
            return Err("That path is a file, not a folder.".into());
        }
        let occupied = fs::read_dir(dir).map_err(|e| e.to_string())?.next().is_some();
        if occupied {
            return Err("That folder is not empty. Choose an empty folder, or make a new one.".into());
        }
    }
    // Check every path before writing anything.
    let rels: Vec<PathBuf> = files.iter().map(|f| safe_relative(&f.path)).collect::<Result<_, _>>()?;
    if !files.iter().any(|f| f.path == "project.json") {
        return Err("A project needs a project.json.".into());
    }
    for sub in ["slides", "assets/images", "assets/video", "assets/audio"] {
        fs::create_dir_all(dir.join(sub)).map_err(|e| e.to_string())?;
    }
    // Keep the empty media folders when the project is put under version control.
    for sub in ["assets/images", "assets/video", "assets/audio"] {
        fs::write(dir.join(sub).join(".gitkeep"), b"").map_err(|e| e.to_string())?;
    }
    for (f, rel) in files.iter().zip(rels) {
        fs::write(dir.join(rel), f.text.as_bytes()).map_err(|e| format!("Could not write {}: {e}", f.path))?;
    }
    Ok(())
}

fn find_validator() -> Option<PathBuf> {
    find_tool("validate.py")
}

/// Find one of the program's Python tools (tools/NAME), the way find_repo_file finds any of its files.
fn find_tool(name: &str) -> Option<PathBuf> {
    find_repo_file(&format!("tools/{name}"))
}

/// Whether the program also looks for its files upward, in the folders above its own and above the folder it was started from, and where
/// OPENSTAGE_REPO points. Only a build for working on OpenStage itself does: a debug build, or one made with the `dev-repo` feature (OPEN EDITOR.bat
/// runs the editor from the repository that way). The installer's build has neither, so an installed copy looks only in its own folder, where the
/// installer put everything it runs (TOOLS in tools/build_installer.py). Looking further would run whatever a folder above it holds: a standard
/// account can make C:\tools, and a tools\slideset.py put there would run as whoever adds a slide set.
const LOOK_UPWARD: bool = cfg!(any(debug_assertions, feature = "dev-repo"));

/// The Python the course tools run with when nothing else is named: `python` on Windows, `python3` on a Mac (which has no `python`).
const DEFAULT_PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };

/// The folder the program itself is in.
fn exe_folder() -> Option<PathBuf> {
    std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf))
}

/// The folder the files that come with the program are in (the tools, the player, the Pythons, Node, the speech recogniser). On Windows that is
/// the program's own folder. A Mac app keeps its program in `Contents/MacOS` and everything else in `Contents/Resources`, so on a Mac it is that
/// folder when the program is inside an app (docs/MAC.md); run from a build folder, it is the program's own folder there too.
fn program_folder() -> Option<PathBuf> {
    program_folder_for(&exe_folder()?)
}

fn program_folder_for(exe_dir: &Path) -> Option<PathBuf> {
    if cfg!(target_os = "macos") && exe_dir.file_name().is_some_and(|n| n == "MacOS") {
        let resources = exe_dir.parent()?.join("Resources");
        if resources.is_dir() {
            return Some(resources);
        }
    }
    Some(exe_dir.to_path_buf())
}

/// Where the program looks for its own files: its own folder, and, in a build that looks upward, OPENSTAGE_REPO first and the folder it was started from last.
/// In a Mac app that is the app's `Contents/Resources` first, then `Contents/MacOS`, where the recorder sits beside the program.
fn search_starts() -> Vec<PathBuf> {
    let mut starts: Vec<PathBuf> = Vec::new();
    if LOOK_UPWARD {
        if let Ok(repo) = std::env::var("OPENSTAGE_REPO") {
            starts.push(PathBuf::from(repo));
        }
    }
    if let Some(folder) = program_folder() {
        starts.push(folder);
    }
    if let Some(folder) = exe_folder().filter(|f| !starts.contains(f)) {
        starts.push(folder);
    }
    if LOOK_UPWARD {
        if let Ok(cwd) = std::env::current_dir() {
            starts.push(cwd);
        }
    }
    starts
}

/// Find a file the program comes with (such as tools/validate.py or player/publish.ts): in the program's own folder, and, in a build that looks
/// upward (LOOK_UPWARD), anywhere in the repository it was built in.
fn find_repo_file(rel: &str) -> Option<PathBuf> {
    find_in(&search_starts(), rel)
}

/// The first `rel` found from each of the starting places in turn, looking upward from each only in a build that does (LOOK_UPWARD).
fn find_in(starts: &[PathBuf], rel: &str) -> Option<PathBuf> {
    find_from(starts, rel, LOOK_UPWARD)
}

/// The first `rel` found from each of the starting places in turn: in that place itself, and, with `upward`, in every folder above it.
fn find_from(starts: &[PathBuf], rel: &str, upward: bool) -> Option<PathBuf> {
    starts
        .iter()
        .flat_map(|start| start.ancestors().take(if upward { usize::MAX } else { 1 }))
        .map(|folder| folder.join(rel))
        .find(|candidate| candidate.is_file())
}

fn validate_blocking(dir: &Path, files: &[FileText]) -> Result<String, String> {
    let validator = find_validator().ok_or("Could not find tools/validate.py.")?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temp = work_dir().join(format!("openstage-validate-{}-{stamp}", std::process::id()));
    fs::create_dir_all(temp.join("slides")).map_err(|e| e.to_string())?;

    let result = (|| {
        for f in files {
            let rel = safe_relative(&f.path)?;
            fs::write(temp.join(rel), f.text.as_bytes()).map_err(|e| e.to_string())?;
        }
        let python = std::env::var("OPENSTAGE_PYTHON").unwrap_or_else(|_| DEFAULT_PYTHON.into());
        let mut cmd = Command::new(python);
        // No -I here. Isolated mode would ignore packages installed for just the current user,
        // which is where "pip install --user" puts jsonschema.
        cmd.arg(&validator)
            .arg(&temp)
            .arg("--json")
            .arg("--asset-root")
            .arg(dir);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // no console window flashing up
        }
        let out = cmd.output().map_err(|e| format!("Could not run Python to validate: {e}"))?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if stdout.trim().is_empty() {
            return Err(format!(
                "The validator produced no result. {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(stdout)
    })();
    let _ = fs::remove_dir_all(&temp);
    result
}

/// Update an older project to the current format, using the same migrate.py the command line uses.
/// It keeps a backup of the old files inside the project. Returns the tool's JSON report.
fn migrate_blocking(dir: &Path) -> Result<String, String> {
    let tool = find_tool("migrate.py").ok_or("Could not find tools/migrate.py.")?;
    let python = std::env::var("OPENSTAGE_PYTHON").unwrap_or_else(|_| DEFAULT_PYTHON.into());
    let mut cmd = Command::new(python);
    cmd.arg(&tool).arg(dir).arg("--json");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().map_err(|e| format!("Could not run Python to update the project: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Run one command of tools/xliff.py with --json and return the one line of JSON it prints. A translation the tool refuses comes back as
/// an {"ok":false,"message":...} answer for the author; only a tool that cannot run at all is an Err.
fn translation_tool(args: &[std::ffi::OsString]) -> Result<String, String> {
    let tool = find_tool("xliff.py").ok_or("Could not find tools/xliff.py.")?;
    let python = std::env::var("OPENSTAGE_PYTHON").unwrap_or_else(|_| DEFAULT_PYTHON.into());
    let mut cmd = Command::new(python);
    cmd.arg(&tool).args(args).arg("--json");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // no console window flashing up
    }
    let out = cmd.output().map_err(|e| format!("Could not run Python for the translation: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    match stdout.lines().rev().find(|l| l.trim_start().starts_with('{')) {
        Some(line) => Ok(line.to_string()),
        None => Err(format!("The translation tool gave no result. {}", String::from_utf8_lossy(&out.stderr).trim()).trim().to_string()),
    }
}

/// Write the project's words to an XLIFF file for translating into `language`.
fn translation_export_blocking(dir: &Path, language: &str, dest: &Path, pseudo: bool) -> Result<String, String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    let ending = dest.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase());
    if ending.as_deref() != Some("xlf") && ending.as_deref() != Some("xliff") {
        return Err("The translation file must be saved with the ending .xlf.".into());
    }
    let mut args: Vec<std::ffi::OsString> = vec!["export".into(), dir.into(), dest.into(), "--to".into(), language.into()];
    if pseudo {
        args.push("--pseudo".into());
    }
    translation_tool(&args)
}

/// Make a translated copy of the project from a translated XLIFF file, in a new folder inside `into`.
fn translation_import_blocking(dir: &Path, source: &Path, into: &Path) -> Result<String, String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    if !source.is_file() {
        return Err("The translated file was not found.".into());
    }
    translation_tool(&["import".into(), dir.into(), source.into(), "--into".into(), into.into()])
}

// ---- preview and publish
//
// Both run the player's publish.ts under Node, so there is exactly one way a course is published: the same
// one the command line uses. Only one runs at a time, and it can be cancelled.

/// True while a preview or publish is running.
static JOB_BUSY: AtomicBool = AtomicBool::new(false);
/// The process of the running job, so it can be stopped.
static JOB_PID: Mutex<Option<u32>> = Mutex::new(None);
static JOB_CANCELLED: AtomicBool = AtomicBool::new(false);

fn job_pid() -> std::sync::MutexGuard<'static, Option<u32>> {
    JOB_PID.lock().unwrap_or_else(|e| e.into_inner())
}

/// Held while a job runs. Taking it fails if another is running, and dropping it makes room for the next.
struct JobSlot;

impl JobSlot {
    fn take() -> Result<JobSlot, String> {
        // A recording has the computer's attention. Heavy work waits until it is paused or stopped.
        if stream::blocks_jobs() {
            return Err(stream::BUSY_MESSAGE.into());
        }
        if JOB_BUSY.swap(true, Ordering::SeqCst) {
            return Err("A preview or publish is already running. Wait for it to finish, or cancel it.".into());
        }
        JOB_CANCELLED.store(false, Ordering::SeqCst);
        Ok(JobSlot)
    }
}

impl Drop for JobSlot {
    fn drop(&mut self) {
        *job_pid() = None;
        JOB_BUSY.store(false, Ordering::SeqCst);
    }
}

enum JobError {
    /// The program to run was not found.
    Missing,
    Cancelled,
    Failed(String),
}

/// Stop a process and everything it started (Node starts Python).
fn kill_tree(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).creation_flags(0x0800_0000).output();
    }
    // Elsewhere each helper is started in a process group of its own (own_group), so the whole group is stopped: Node and the Python it started.
    // KILL, not TERM: on a Mac the recorder takes TERM as "stop and save", and this is only used when asking nicely has not worked.
    #[cfg(unix)]
    unsafe {
        libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

/// Start a helper in a process group of its own (on a Mac), so that kill_tree can stop it and everything it starts.
fn own_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    let _ = cmd;
}

/// Run a command to the end and return what it printed. Cancelling the job stops it.
fn run_job(cmd: Command) -> Result<std::process::Output, JobError> {
    run_job_input(cmd, None)
}

/// The same, with some bytes written to the program's standard input (a request for it to read). It is written from a
/// thread of its own, so a request larger than the pipe never stops the program from being waited for.
fn run_job_input(mut cmd: Command, input: Option<Vec<u8>>) -> Result<std::process::Output, JobError> {
    cmd.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // no console window flashing up
    }
    own_group(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound { JobError::Missing } else { JobError::Failed(e.to_string()) }
    })?;
    let pid = child.id();
    *job_pid() = Some(pid);
    if JOB_CANCELLED.load(Ordering::SeqCst) {
        kill_tree(pid); // cancelled in the instant before it started
    }
    let writer = input.and_then(|bytes| {
        child.stdin.take().map(|mut stdin| {
            std::thread::spawn(move || {
                use std::io::Write;
                let _ = stdin.write_all(&bytes);
            })
        })
    });
    let out = child.wait_with_output().map_err(|e| JobError::Failed(e.to_string()))?;
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    *job_pid() = None;
    if JOB_CANCELLED.swap(false, Ordering::SeqCst) {
        return Err(JobError::Cancelled);
    }
    Ok(out)
}

/// Stop the running preview or publish, if there is one. Returns whether there was one to stop.
fn cancel_job_now() -> bool {
    if !JOB_BUSY.load(Ordering::SeqCst) {
        return false;
    }
    JOB_CANCELLED.store(true, Ordering::SeqCst);
    let pid = *job_pid();
    if let Some(pid) = pid {
        kill_tree(pid);
    }
    true
}

/// Run a command to the end, handing every line it prints to `on_line`, as it prints it. Both streams are read, and a carriage return ends a line as well as a new line,
/// because progress bars rewrite one line with them. Cancelling the job stops it.
fn run_streaming(mut cmd: Command, mut on_line: impl FnMut(&str)) -> Result<std::process::ExitStatus, JobError> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // no console window flashing up
    }
    own_group(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound { JobError::Missing } else { JobError::Failed(e.to_string()) }
    })?;
    let pid = child.id();
    *job_pid() = Some(pid);
    if JOB_CANCELLED.load(Ordering::SeqCst) {
        kill_tree(pid); // cancelled in the instant before it started
    }
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    fn reader<R: Read + Send + 'static>(mut stream: R, tx: std::sync::mpsc::Sender<String>) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let mut pending: Vec<u8> = Vec::new();
            let mut buf = [0u8; 4096];
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                for &b in &buf[..n] {
                    if b == b'\n' || b == b'\r' {
                        let line = String::from_utf8_lossy(&pending).trim().to_string();
                        pending.clear();
                        if !line.is_empty() && tx.send(line).is_err() {
                            return;
                        }
                    } else {
                        pending.push(b);
                    }
                }
            }
            let line = String::from_utf8_lossy(&pending).trim().to_string();
            if !line.is_empty() {
                let _ = tx.send(line);
            }
        })
    }
    let readers: Vec<_> = [child.stdout.take().map(|s| reader(s, tx.clone())), child.stderr.take().map(|s| reader(s, tx.clone()))].into_iter().flatten().collect();
    drop(tx);
    for line in rx {
        on_line(&line);
    }
    for r in readers {
        let _ = r.join();
    }
    let status = child.wait().map_err(|e| JobError::Failed(e.to_string()))?;
    *job_pid() = None;
    if JOB_CANCELLED.swap(false, Ordering::SeqCst) {
        return Err(JobError::Cancelled);
    }
    Ok(status)
}

/// Without the \\?\ that Windows puts on a fully resolved path, which not every program understands.
fn plain_path(p: PathBuf) -> PathBuf {
    match p.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(rest) => PathBuf::from(rest),
        None => p,
    }
}

/// What goes after the project and the folder on publish.ts's command line. A preview is quick and makes only the page. A publish makes the
/// packages and the Word copy as it always has; with `video` it also names the MP4, which is made only when it is named.
fn publish_flags(preview: bool, video: bool) -> Vec<&'static str> {
    let mut flags = vec!["--json"];
    if preview {
        flags.push("--preview");
    } else if video {
        flags.push("--targets=scorm12,scorm2004,xapi,cmi5,review,mp4");
    }
    flags
}

/// The Word review document's headings and fonts the author's publishing style can choose (editor/src/publishstyle.ts; tools/review_doc.py
/// keeps the same lists and refuses anything else).
const REVIEW_HEADINGS: [&str; 4] = ["slide", "number", "outline", "name"];
const REVIEW_FONTS: [&str; 7] = ["Calibri", "Aptos", "Arial", "Verdana", "Segoe UI", "Georgia", "Times New Roman"];

/// The flags that pass the publishing style's Word headings and font to publish.ts. The usual ones (slide, Calibri) pass nothing, so a
/// publish without a style is exactly what it always was. Anything the editor does not offer is refused.
fn review_flags(headings: Option<&str>, font: Option<&str>) -> Result<Vec<String>, String> {
    let mut flags = Vec::new();
    if let Some(h) = headings {
        if !REVIEW_HEADINGS.contains(&h) {
            return Err(format!("{h} is not a way the Word review document can head its slides."));
        }
        if h != "slide" {
            flags.push(format!("--review-headings={h}"));
        }
    }
    if let Some(f) = font {
        if !REVIEW_FONTS.contains(&f) {
            return Err(format!("{f} is not one of the fonts the Word review document can use."));
        }
        if f != "Calibri" {
            flags.push(format!("--review-font={f}"));
        }
    }
    Ok(flags)
}

/// The most hosts a publishing style may list (player/src/lrshosts.ts has the same).
const MAX_LRS_HOSTS: usize = 50;

/// The learning-record-store hosts of the author's publishing style as the publish tool's `--lrs-hosts` flag, or none when there are none (the course then
/// reports wherever it is launched, as before). Each has to look like a host here (letters, digits, dots, hyphens, and a `*.` at the start); the publish tool
/// checks each one fully again and says in words what is wrong.
fn lrs_hosts_flag(hosts: Option<&[String]>) -> Result<Option<String>, String> {
    let hosts: Vec<String> = hosts.unwrap_or_default().iter().map(|h| h.trim().to_ascii_lowercase()).filter(|h| !h.is_empty()).collect();
    if hosts.is_empty() {
        return Ok(None);
    }
    if hosts.len() > MAX_LRS_HOSTS {
        return Err(format!("The publishing style lists {} learning record store hosts; a course may list at most {MAX_LRS_HOSTS}.", hosts.len()));
    }
    for h in &hosts {
        let rest = h.strip_prefix("*.").unwrap_or(h);
        if h.len() > 253 || rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-') {
            return Err(format!("{h} is not a host name. Write a host such as lrs.example.org, or *.example.org for any host under it."));
        }
    }
    Ok(Some(format!("--lrs-hosts={}", hosts.join(","))))
}

/// A name for the published files from the author's publishing style, made safe for any computer and any LMS: letters, digits, dots,
/// hyphens and underscores stay, anything else becomes a hyphen, runs of those marks become one, and none is left at either end. None if
/// nothing is left, or the name is one Windows keeps for itself.
fn safe_publish_name(raw: &str) -> Option<String> {
    let mut out = String::new();
    for c in raw.chars() {
        let c = if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '-' };
        let mark = c == '.' || c == '-' || c == '_';
        if mark && out.ends_with(['.', '-', '_']) {
            continue;
        }
        out.push(c);
    }
    let out: String = out.trim_matches(['.', '-', '_']).chars().take(80).collect();
    let out = out.trim_end_matches(['.', '-', '_']).to_string();
    let stem = out.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str())
        || ((stem.starts_with("COM") || stem.starts_with("LPT")) && stem.len() == 4 && stem.as_bytes()[3].is_ascii_digit());
    if out.is_empty() || reserved { None } else { Some(out) }
}

/// Run publish.ts on a project folder, writing to `out`, and return the one line of JSON it prints.
/// The JSON says whether it worked (ok), and if not why (message, findings). A tool that cannot run at all is
/// an Err with a message for the author. `extra` is the publishing style's flags (`review_flags`).
fn run_publish_tool(project: &Path, out: &Path, preview: bool, video: bool, extra: &[String]) -> Result<String, String> {
    let _slot = JobSlot::take()?;
    let script = find_repo_file("player/publish.ts").ok_or("Could not find player/publish.ts.")?;
    let player = script.parent().ok_or("Could not find the player folder.")?;
    if !player.join("node_modules").join("esbuild").is_dir() {
        return Err("The player's build tools are not installed yet. Close OpenStage Author and open it again with OPEN EDITOR.bat, which installs them.".into());
    }
    let node = std::env::var("OPENSTAGE_NODE").unwrap_or_else(|_| "node".into());
    let mut cmd = Command::new(node);
    cmd.current_dir(player).arg(&script).arg(project).arg(out).args(publish_flags(preview, video)).args(extra);
    // A video is made with the recorder's exporter, so the tool is told where it is (if it cannot be found the tool says so and the rest is still published).
    if video && !preview {
        if let Ok(recorder) = capture_program() {
            cmd.env("OPENSTAGE_CAPTURE", recorder);
        }
    }
    // Publishing makes missing narration audio with the speech engine, so it is told which one (the editor's own, if the author has not named another).
    if let Some((python, _)) = managed_engine() {
        cmd.env("OPENSTAGE_KOKORO_PYTHON", python);
        apply_engine_env(&mut cmd);
    }
    let output = match run_job(cmd) {
        Ok(o) => o,
        Err(JobError::Missing) => {
            return Err("Preview and Publish need Node.js, which was not found on this computer. Install the LTS version from https://nodejs.org, then close OpenStage Author and open it again.".into())
        }
        Err(JobError::Cancelled) => return Ok(r#"{"ok":false,"cancelled":true,"message":"Publishing was cancelled.","findings":[]}"#.to_string()),
        Err(JobError::Failed(e)) => return Err(format!("Could not run the publishing tool: {e}")),
    };
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    match stdout.lines().rev().find(|l| l.trim_start().starts_with('{')) {
        Some(line) => Ok(line.to_string()),
        None => {
            let said = String::from_utf8_lossy(&output.stderr);
            let tail: Vec<&str> = said.lines().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
            Err(format!("The publishing tool stopped without a result. {}", tail.join(" ").trim()).trim().to_string())
        }
    }
}

/// The name of the folder a course is published into, taken from the project's folder.
fn course_folder_name(project: &Path) -> String {
    let raw = project.file_name().and_then(|n| n.to_str()).unwrap_or("course");
    let stem = if raw.to_ascii_lowercase().ends_with(".osproj") { &raw[..raw.len() - ".osproj".len()] } else { raw };
    safe_stem(stem, "course")
}

/// A path made absolute and free of links, even when its last parts do not exist yet: the part that exists is
/// resolved and the rest is added on.
fn resolve_planned(path: &Path) -> Result<PathBuf, String> {
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut at = path.to_path_buf();
    loop {
        if at.exists() {
            let mut base = plain_path(at.canonicalize().map_err(|e| e.to_string())?);
            for part in rest.iter().rev() {
                base.push(part);
            }
            return Ok(base);
        }
        match (at.file_name().map(|n| n.to_os_string()), at.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                at = parent.to_path_buf();
            }
            _ => return Err(format!("{} cannot be used as a folder.", path.display())),
        }
    }
}

/// Where a publish into `folder` will write, after checking that it is safe to empty: never the project or
/// anything holding it or inside it, and never a folder of the author's own files that happens to share the name.
fn publish_target(project: &Path, folder: &Path) -> Result<PathBuf, String> {
    publish_target_named(project, folder, None)
}

/// The same, with the name the author's publishing style gives the published files instead of the project folder's.
fn publish_target_named(project: &Path, folder: &Path, name: Option<&str>) -> Result<PathBuf, String> {
    if !project.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    if !folder.is_absolute() {
        return Err("Choose a folder to publish into.".into());
    }
    let project = plain_path(project.canonicalize().map_err(|e| e.to_string())?);
    // The folder may not exist yet. Nothing is made until every check has passed, so a refused place is left alone.
    let folder = resolve_planned(folder)?;
    let stem = match name {
        Some(n) => safe_publish_name(n).ok_or("The publishing style makes a name that cannot be used for files. Change it in File > Publishing style.")?,
        None => course_folder_name(&project),
    };
    let out = folder.join(stem);
    if out.starts_with(&project) || project.starts_with(&out) {
        return Err("Choose a folder outside the project. Publishing writes a copy of the course, and it cannot go inside the project.".into());
    }
    if out.exists() {
        if !out.is_dir() {
            return Err(format!("There is a file called {} in that folder. Choose another place.", out.file_name().and_then(|n| n.to_str()).unwrap_or("")));
        }
        let empty = fs::read_dir(&out).map_err(|e| e.to_string())?.next().is_none();
        let earlier_publish = out.join("index.html").is_file() && out.join("player.js").is_file();
        if !empty && !earlier_publish {
            return Err(format!(
                "There is already a folder called {} in that folder, with other things in it. Choose another place, or move that folder away first.",
                out.file_name().and_then(|n| n.to_str()).unwrap_or("")
            ));
        }
    }
    Ok(out)
}

/// Publish the project as it is on disk. The page saves first.
fn publish_blocking(project: &Path, folder: &Path, video: bool, name: Option<&str>, extra: &[String]) -> Result<String, String> {
    let out = publish_target_named(project, folder, name)?;
    run_publish_tool(&plain_path(project.canonicalize().map_err(|e| e.to_string())?), &out, false, video, extra)
}

/// Copy a whole project into an empty folder, for a new version of the course (File > Save as new version). Everything comes along, the
/// narration audio too, except the backup an update keeps. Never into the project itself or a folder that holds it, and never over anything.
fn copy_project_blocking(from: &Path, to: &Path) -> Result<(), String> {
    if !from.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    if !to.is_absolute() {
        return Err("Choose a folder for the new version.".into());
    }
    let from = plain_path(from.canonicalize().map_err(|e| e.to_string())?);
    let to = resolve_planned(to)?;
    if to.starts_with(&from) || from.starts_with(&to) {
        return Err("Choose a folder outside this project. The new version is a copy beside it, not inside it.".into());
    }
    if to.exists() {
        if !to.is_dir() {
            return Err("That path is a file, not a folder.".into());
        }
        if fs::read_dir(&to).map_err(|e| e.to_string())?.next().is_some() {
            return Err("That folder is not empty. Choose an empty folder, or make a new one.".into());
        }
    }
    copy_example_tree(&from, &to)
}

#[tauri::command]
async fn copy_project(from: String, to: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || copy_project_blocking(Path::new(&from), Path::new(&to)))
        .await
        .map_err(|e| e.to_string())?
}

/// Put a file in `dst`: a hard link when the two are on the same drive (instant, and no copy of a big video),
/// otherwise a copy. Folders are made as needed.
fn link_tree(src: &Path, dst: &Path) -> Result<(), String> {
    if src.is_dir() {
        fs::create_dir_all(dst).map_err(|e| e.to_string())?;
        for entry in fs::read_dir(src).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            link_tree(&entry.path(), &dst.join(entry.file_name()))?;
        }
        Ok(())
    } else if src.is_file() {
        if fs::hard_link(src, dst).is_err() {
            fs::copy(src, dst).map_err(|e| format!("Could not copy {}: {e}", src.display()))?;
        }
        Ok(())
    } else {
        Ok(())
    }
}

/// Delete previews left in `root` that are older than `max_age`. A preview is kept for a while because a browser
/// tab may still be showing it.
fn clear_old_previews(root: &Path, max_age: Duration) {
    let Ok(entries) = fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > max_age);
        if old {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Write the editor's project files (only the paths a project may have) into a folder, making it if needed.
fn write_project_files(project: &Path, files: &[FileText]) -> Result<(), String> {
    fs::create_dir_all(project.join("slides")).map_err(|e| e.to_string())?;
    for f in files {
        let rel = safe_relative(&f.path)?;
        fs::write(project.join(rel), f.text.as_bytes()).map_err(|e| format!("Could not write {}: {e}", f.path))?;
    }
    Ok(())
}

/// Lay out a copy of the project as it is in the editor now (saved or not): its files from `files`, and its
/// assets and cached narration audio linked from the real folder. Returns the copy's project folder and the folder
/// the course goes into.
fn prepare_preview(dir: &Path, files: &[FileText], root: &Path) -> Result<(PathBuf, PathBuf), String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    clear_old_previews(root, Duration::from_secs(24 * 60 * 60));
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let home = root.join(format!("{}-{stamp}", course_folder_name(dir)));
    let project = home.join(dir.file_name().and_then(|n| n.to_str()).map(|n| safe_stem(n, "project")).unwrap_or_else(|| "project".into()));
    write_project_files(&project, files)?;
    for shared in ["assets", ".cache"] {
        link_tree(&dir.join(shared), &project.join(shared))?;
    }
    Ok((project, home.join("course")))
}

fn preview_blocking(dir: &Path, files: &[FileText]) -> Result<String, String> {
    let root = work_dir().join("openstage-author-preview");
    fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let (project, out) = prepare_preview(dir, files, &root)?;
    let result = run_publish_tool(&project, &out, true, false, &[]);
    // A preview that did not come out leaves nothing behind. (One that did is kept, because a browser is showing it.)
    if !matches!(&result, Ok(json) if json.starts_with(r#"{"ok":true"#)) {
        if let Some(home) = project.parent() {
            let _ = fs::remove_dir_all(home);
        }
    }
    result
}

// ---- narration audio
//
// The editor never makes audio itself. tools/narrate.py makes it, in the speech engine's own Python (the one named by
// OPENSTAGE_KOKORO_PYTHON), and keeps it in the project's .cache/narration, each file named by a hash of what was said.

const NO_ENGINE: &str = "No speech engine is set up on this computer, so audio cannot be made here. Transcripts and captions still work. Install the narration voice with the button in the Narration dialog, then try again. (If you set up Kokoro yourself, name its Python in a file called local-settings.bat next to OPEN EDITOR.bat: docs/narration-setup.md says how.)";

/// The editor's own data folder on this computer (where the speech models and the narration engine are kept), as soon as the program has started.
static DATA_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// The narration engine this editor installs, if there is a data folder to put it in.
fn engine_layout() -> Option<engine::Layout> {
    DATA_DIR.get().map(|dir| engine::Layout::in_data_dir(dir))
}

/// The Python that travels with an installed editor, if this is one.
fn bundled_python() -> Option<PathBuf> {
    bundled_helper_in(&program_folder()?, "python", PYTHON_PROGRAM)
}

/// Where a bundled Python's program is inside its folder: `python.exe` in python.org's Windows copy, `bin/python3` in the Mac one
/// (python-build-standalone, docs/MAC.md).
const PYTHON_PROGRAM: &str = if cfg!(windows) { "python.exe" } else { "bin/python3" };
/// Node's program inside its folder: the build puts only the program and its licence there.
const NODE_PROGRAM: &str = if cfg!(windows) { "node.exe" } else { "node" };

/// A bundled Python's own packages folder (where its pip is): `Lib\site-packages` on Windows, `lib/python3.x/site-packages` on a Mac.
fn bundled_site_packages(python: &Path) -> Option<PathBuf> {
    if cfg!(windows) {
        return python.parent().map(|p| p.join("Lib").join("site-packages"));
    }
    let lib = python.parent()?.parent()?.join("lib");
    fs::read_dir(&lib).ok()?.flatten().map(|e| e.path().join("site-packages")).find(|p| p.is_dir() && p.parent().and_then(Path::file_name).is_some_and(|n| n.to_string_lossy().starts_with("python3")))
}

/// The locked list of the narration voice's packages: the Windows one, or the one locked on a Mac (the packages are built differently for each).
const NARRATION_REQUIREMENTS: &str = if cfg!(target_os = "macos") { "narration-requirements-mac.txt" } else { "narration-requirements.txt" };

/// The narration voice's own Python (3.12), which travels with an installed editor beside the other one: Kokoro does not run on the newer Python
/// the course tools use.
fn bundled_narration_python() -> Option<PathBuf> {
    bundled_helper_in(&program_folder()?, engine::PYTHON_FOLDER, PYTHON_PROGRAM)
}

/// The Python the author named for Kokoro (OPENSTAGE_KOKORO_PYTHON), if it is there. It wins over everything else.
fn engine_setting() -> Option<PathBuf> {
    std::env::var("OPENSTAGE_KOKORO_PYTHON").ok().map(PathBuf::from).filter(|p| p.is_file())
}

/// The folder, inside the editor's data folder, for what it makes while it works: a copy of unsaved work to check or to narrate, a picture
/// being made, sound to be recognised, a set being taken in, a preview. Kept out of the computer's temporary folder, where other programs look,
/// because these hold a course's words, a voice or a picture of the screen.
const WORK_FOLDER: &str = "work";
/// What a stopped editor left in the working folder (or an earlier version in the temporary folder) is cleared when the editor starts, once it is
/// this old: anything younger may belong to another copy of the editor that is still open.
const LEFTOVER_AGE: Duration = Duration::from_secs(60 * 60);
/// What earlier versions put in the computer's temporary folder: a name, or the start of one (ending with -).
const OLD_TEMP_NAMES: &[&str] = &["openstage-author-preview", "openstage-speech", "openstage-set-import", "openstage-validate-", "openstage-author-narrate-", "openstage-author-make-", "openstage-capture-warmup-"];
/// Folders of the working folder that hold things of more than one task: what is in them is cleared item by item.
const SHARED_WORK: &[&str] = &["openstage-author-preview", "openstage-speech", "openstage-set-import"];

/// The working folder (see WORK_FOLDER), made if need be. Before the data folder is known (and in tests), the computer's temporary folder.
fn work_dir() -> PathBuf {
    match DATA_DIR.get() {
        Some(dir) => {
            let work = dir.join(WORK_FOLDER);
            let _ = fs::create_dir_all(&work);
            work
        }
        None => std::env::temp_dir(),
    }
}

fn remove_path(p: &Path) {
    if p.is_dir() {
        let _ = fs::remove_dir_all(p);
    } else {
        let _ = fs::remove_file(p);
    }
}

/// Clear leftovers that are at least LEFTOVER_AGE old at `now`: in the working folder everything (in its shared folders, item by item), and in the
/// temporary folder only what bears one of OLD_TEMP_NAMES.
fn sweep_leftovers(work: &Path, temp: &Path, now: std::time::SystemTime) {
    let old = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| now.duration_since(t).ok()).is_some_and(|age| age >= LEFTOVER_AGE);
    let sweep = |dir: &Path, shared: &dyn Fn(&str) -> bool| {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let (p, name) = (entry.path(), entry.file_name().to_string_lossy().into_owned());
            if shared(&name) && p.is_dir() {
                for item in fs::read_dir(&p).into_iter().flatten().flatten() {
                    if old(&item.path()) {
                        remove_path(&item.path());
                    }
                }
            } else if old(&p) {
                remove_path(&p);
            }
        }
    };
    sweep(work, &|name| SHARED_WORK.contains(&name));
    if work != temp {
        for entry in fs::read_dir(temp).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let ours = OLD_TEMP_NAMES.iter().any(|n| if n.ends_with('-') { name.starts_with(n) } else { name == *n });
            if ours && old(&entry.path()) {
                remove_path(&entry.path());
            }
        }
    }
}

/// What this copy of the editor made in the working folder for one task (its names carry the process number), removed when it closes.
fn remove_own_work(work: &Path, pid: u32) {
    let (inside, last) = (format!("-{pid}-"), format!("-{pid}."));
    for entry in fs::read_dir(work).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("openstage-") && (name.contains(&inside) || name.contains(&last)) {
            remove_path(&entry.path());
        }
    }
}

/// The engine the editor installed itself: the voice's Python that came with it, and where the packages and the model are. None if the author has named their own, or none is installed.
fn managed_engine() -> Option<(PathBuf, engine::Layout)> {
    if engine_setting().is_some() {
        return None;
    }
    let layout = engine_layout()?;
    if !engine::installed(&layout) {
        return None;
    }
    Some((bundled_narration_python()?, layout))
}

/// The speech engine's Python, if one is set up: the author's own (OPENSTAGE_KOKORO_PYTHON), or the one the editor installed.
fn engine_path() -> Option<PathBuf> {
    engine_setting().or_else(|| managed_engine().map(|(python, _)| python))
}

/// Give a command what the engine the editor installed needs to run (where its packages and its model are). Does nothing for an engine the author set up.
fn apply_engine_env(cmd: &mut Command) {
    if let Some((_, layout)) = managed_engine() {
        for (name, value) in engine::environment(&layout, std::env::var("PYTHONPATH").ok().as_deref()) {
            cmd.env(name, value);
        }
    }
}

/// A narration cache key: the 64 hex digits of a SHA-256. Anything else is refused before it can name a file.
fn is_cache_key(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Serialize)]
struct CachedNarration {
    hash: String,
    duration: f64,
    /// The size of the audio file in bytes, so the editor can say how much clearing unused audio frees.
    size: u64,
    #[serde(rename = "exactTimings")]
    exact_timings: bool,
}

/// The audio that has been made for a project: every key with both its sound and its caption timings.
fn narration_cache_at(dir: &Path) -> Result<Vec<CachedNarration>, String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    let folder = dir.join(".cache").join("narration");
    let Ok(entries) = fs::read_dir(&folder) else { return Ok(Vec::new()) };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(key) = name.strip_suffix(".json") else { continue };
        if !is_cache_key(key) || !folder.join(format!("{key}.wav")).is_file() {
            continue;
        }
        let Ok(text) = fs::read_to_string(entry.path()) else { continue };
        let Ok(meta) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
        out.push(CachedNarration {
            hash: key.to_string(),
            duration: meta["duration"].as_f64().unwrap_or(0.0),
            size: fs::metadata(folder.join(format!("{key}.wav"))).map(|m| m.len()).unwrap_or(0),
            exact_timings: meta["exactTimings"].as_bool().unwrap_or(false),
        });
    }
    out.sort_by(|a, b| a.hash.cmp(&b.hash));
    Ok(out)
}

/// Delete narration audio that nothing uses any more, by key. Only a real key (64 hex digits) names a file, nothing is deleted unless every key is
/// real, and only the .wav and .json of each key inside the project's own .cache/narration are removed. Returns how many keys had a file removed.
fn delete_narration_audio_at(dir: &Path, keys: &[String]) -> Result<usize, String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    if !keys.iter().all(|k| is_cache_key(k)) {
        return Err("That is not narration audio.".into());
    }
    let folder = dir.join(".cache").join("narration");
    let mut removed = 0;
    for key in keys {
        let mut any = false;
        for ext in ["wav", "json"] {
            let file = folder.join(format!("{key}.{ext}"));
            if file.is_file() && fs::remove_file(&file).is_ok() {
                any = true;
            }
        }
        if any {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Keep audio that was made for one key under another, because the two keys name the same sound (the language of a script said by a voice that does not change with it). The sound
/// and its timings are copied, not moved, so the old key still has its audio, and the timings' own `hash` is made to say the new key. Returns whether anything was copied: false when
/// the old audio is not there or the new key already has its own. Only real keys name files, and only inside the project's own .cache/narration.
fn reuse_narration_audio_at(dir: &Path, from: &str, to: &str) -> Result<bool, String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    if !is_cache_key(from) || !is_cache_key(to) {
        return Err("That is not narration audio.".into());
    }
    let folder = dir.join(".cache").join("narration");
    let (from_wav, from_json) = (folder.join(format!("{from}.wav")), folder.join(format!("{from}.json")));
    let (to_wav, to_json) = (folder.join(format!("{to}.wav")), folder.join(format!("{to}.json")));
    if from == to || (to_wav.is_file() && to_json.is_file()) || !from_wav.is_file() || !from_json.is_file() {
        return Ok(false);
    }
    let text = fs::read_to_string(&from_json).map_err(|e| format!("Could not read the audio's timings: {e}"))?;
    let mut meta: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("The audio's timings could not be read: {e}"))?;
    let Some(object) = meta.as_object_mut() else { return Err("The audio's timings could not be read.".into()) };
    object.insert("hash".into(), serde_json::Value::String(format!("sha256:{to}")));
    // The sound first, under a temporary name; the timings last, because the audio only counts as made when both are there.
    let part = folder.join(format!("{to}.wav.part"));
    fs::copy(&from_wav, &part).map_err(|e| format!("Could not keep the audio: {e}"))?;
    fs::rename(&part, &to_wav).map_err(|e| {
        let _ = fs::remove_file(&part);
        format!("Could not keep the audio: {e}")
    })?;
    let out = serde_json::to_string_pretty(&meta).map_err(|e| e.to_string())?;
    fs::write(&to_json, out).map_err(|e| format!("Could not keep the audio's timings: {e}"))?;
    Ok(true)
}

fn read_narration_audio_at(dir: &Path, key: &str) -> Result<Vec<u8>, String> {
    if !is_cache_key(key) {
        return Err("That is not a narration audio file.".into());
    }
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    fs::read(dir.join(".cache").join("narration").join(format!("{key}.wav"))).map_err(|e| format!("Could not read the audio: {e}"))
}

/// What the author is told when the speech engine runs but fails.
fn engine_failure(stderr: &str) -> String {
    let lines: Vec<&str> = stderr.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    // narrate.py says why each engine failed in a "NOT MADE:" line, in words meant for the author already.
    let mut said: Vec<String> = Vec::new();
    for reason in lines.iter().filter_map(|l| l.strip_prefix("NOT MADE: ")) {
        let text = if reason.contains("Kokoro is not available") {
            "The speech engine is set up, but Kokoro is not installed in it. Set OPENSTAGE_KOKORO_PYTHON to a Python that has Kokoro installed, then open OpenStage Author again.".to_string()
        } else {
            reason.to_string()
        };
        if !said.contains(&text) {
            said.push(text);
        }
    }
    if !said.is_empty() {
        return said.join(" ");
    }
    if stderr.contains("Kokoro is not available") {
        return "The speech engine is set up, but Kokoro is not installed in it. Set OPENSTAGE_KOKORO_PYTHON to a Python that has Kokoro installed, then open OpenStage Author again.".to_string();
    }
    let tail: Vec<&str> = lines.iter().rev().take(3).rev().copied().collect();
    format!("The speech engine stopped before it finished. {}", tail.join(" ")).trim().to_string()
}

/// Whether `key` can name something narrated: an object's id, or an interaction item's "<object id>/<item id>".
/// Each part is letters, digits, hyphens and underscores, so a key can never reach outside the project or split a list.
fn narration_key_ok(key: &str) -> bool {
    let part_ok = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    let mut parts = key.split('/');
    let first = parts.next().unwrap_or("");
    let second = parts.next();
    part_ok(first) && second.map_or(true, part_ok) && parts.next().is_none()
}

/// Make audio for the project as it is in the editor now, saved or not: the editor's files are laid out in a
/// temporary folder, the speech tool runs on them, and the audio goes into the real project's .cache.
/// `ids` are the narrations to make audio for (see `narration_key_ok`), or none to make everything that is missing.
#[cfg(test)]
fn make_narration_blocking(engine: &Path, dir: &Path, files: &[FileText], ids: &[String]) -> Result<String, String> {
    make_narration_with(engine, true, dir, files, ids, &AiSettings::default(), None)
}

/// Every voice the course names, checked before any audio is made: one of Kokoro's names exactly (`kokoro_list` is
/// tools/kokoro-voices.json), or another engine's voice written `engine:name` (docs/format-spec.md, "Voices"). Kokoro reads a voice it
/// does not know as a voice file to load (a path, a network share, several joined with commas), and a course can come from anyone.
/// tools/narrate.py makes the same check; this one says so in the editor before anything starts.
fn narration_voices_ok(files: &[FileText], kokoro_list: &str) -> Result<(), String> {
    let listed: std::collections::HashSet<String> = serde_json::from_str::<serde_json::Value>(kokoro_list)
        .ok()
        .and_then(|v| v.get("voices").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()))
        .ok_or("tools/kokoro-voices.json could not be read.")?;
    fn other_engine(voice: &str) -> bool {
        let Some((engine, name)) = voice.split_once(':') else { return false };
        let mut first = engine.chars();
        (2..=31).contains(&engine.len())
            && first.next().is_some_and(|c| c.is_ascii_lowercase())
            && first.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            && (1..=60).contains(&name.len())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
            && !name.contains("..")
    }
    fn walk(value: &serde_json::Value, listed: &std::collections::HashSet<String>) -> Result<(), String> {
        match value {
            serde_json::Value::Object(map) => {
                for (key, item) in map {
                    if key == "voice" {
                        if let Some(voice) = item.as_str() {
                            if !listed.contains(voice) && !other_engine(voice) {
                                let shown: String = voice.chars().take(60).collect();
                                return Err(format!("The voice \"{shown}\" in this course is not one of the narration voices, so no audio was made. Choose a voice from the list in Properties, then make the audio again."));
                            }
                        }
                    }
                    walk(item, listed)?;
                }
                Ok(())
            }
            serde_json::Value::Array(items) => items.iter().try_for_each(|item| walk(item, listed)),
            _ => Ok(()),
        }
    }
    for file in files {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&file.text) {
            walk(&value, &listed)?;
        }
    }
    Ok(())
}

/// The same, with the services and plugins the author has allowed. `kokoro_ready` says whether `engine` is a Python set up for Kokoro
/// (OPENSTAGE_KOKORO_PYTHON) or only an ordinary Python, which can still make audio with a service or a plugin.
fn make_narration_with(engine: &Path, kokoro_ready: bool, dir: &Path, files: &[FileText], ids: &[String], ai: &AiSettings, plugins: Option<&Path>) -> Result<String, String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    if !ids.iter().all(|id| narration_key_ok(id)) {
        return Err("Not an object that can be narrated.".into());
    }
    let kokoro = find_tool("kokoro-voices.json").and_then(|p| std::fs::read_to_string(p).ok()).ok_or("Could not find tools/kokoro-voices.json.")?;
    narration_voices_ok(files, &kokoro)?;
    let _slot = JobSlot::take()?;
    let tool = find_tool("narrate.py").ok_or("Could not find tools/narrate.py.")?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let temp = work_dir().join(format!("openstage-author-narrate-{}-{stamp}", std::process::id()));
    let result = (|| {
        write_project_files(&temp, files)?;
        let mut cmd = Command::new(engine);
        cmd.arg(&tool).arg(&temp).arg("--json").arg("--cache-root").arg(dir);
        if !ids.is_empty() {
            cmd.arg("--only").arg(ids.join(","));
        }
        if kokoro_ready {
            apply_engine_env(&mut cmd);
        }
        apply_ai(&mut cmd, ai, plugins);
        match run_job(cmd) {
            Ok(out) if out.status.success() => Ok(serde_json::json!({ "ok": true }).to_string()),
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let message = if !kokoro_ready && stderr.contains("Kokoro is not available") { NO_ENGINE.to_string() } else { engine_failure(&stderr) };
                Ok(serde_json::json!({ "ok": false, "message": message }).to_string())
            }
            Err(JobError::Cancelled) => Ok(serde_json::json!({ "ok": false, "cancelled": true, "message": "Making audio was cancelled." }).to_string()),
            Err(JobError::Missing) if !kokoro_ready => Err(NO_PYTHON.into()),
            Err(JobError::Missing) => Err("The speech engine could not be started. Check OPENSTAGE_KOKORO_PYTHON.".into()),
            Err(JobError::Failed(e)) => Err(format!("Could not run the speech engine: {e}")),
        }
    })();
    let _ = fs::remove_dir_all(&temp);
    result
}

// ---- AI services and voice plugins
//
// Pictures and voices can come from a service the author has a key for (OpenAI), and voices from plugins the
// author has installed and switched on. All of it goes through the Python tools (tools/narrate.py, tools/generate.py), which are
// the only place that talks to those services, so there is one place that checks the author's permission and one place that
// handles a key. This file's part is small and strict:
//   - the key and the permission live in the settings file, never in a project; a service is handed its key only if the author
//     has said yes to it, and the key goes in an environment variable, never on a command line where other programs can see it;
//   - what comes back is checked (is it really a picture, is it a sensible size) before it is saved in the project.

/// The services OpenStage can send text or a description to with the author's own key. The same names are in tools/engines.
const AI_SERVICES: [&str; 1] = ["openai"];

#[derive(Default, Debug)]
struct AiSettings {
    keys: std::collections::BTreeMap<String, String>,
    /// The services the author has said may receive their text and descriptions.
    allowed: std::collections::BTreeSet<String>,
    /// The model the author chose for a service and a kind of work ("speech", "picture"). Not a secret.
    models: std::collections::BTreeMap<(String, String), String>,
    /// The plugins the author has switched on.
    plugins: Vec<String>,
}

fn plugin_id_ok(id: &str) -> bool {
    let b = id.as_bytes();
    (2..=31).contains(&b.len()) && b[0].is_ascii_lowercase() && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn model_name_ok(name: &str) -> bool {
    let b = name.as_bytes();
    (1..=64).contains(&b.len()) && b[0].is_ascii_alphanumeric() && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(*c, b'.' | b'_' | b':' | b'-'))
}

impl AiSettings {
    /// What the settings file says under "ai". A missing or damaged file says nothing, which means nothing is allowed.
    fn parse(text: &str) -> AiSettings {
        let mut out = AiSettings::default();
        let Ok(root) = serde_json::from_str::<serde_json::Value>(text) else { return out };
        let ai = &root["ai"];
        for service in AI_SERVICES {
            if let Some(key) = ai["keys"][service].as_str() {
                let key = key.trim();
                if !key.is_empty() {
                    out.keys.insert(service.to_string(), key.to_string());
                }
            }
            let said_yes = match &ai["allowed"][service] {
                serde_json::Value::String(when) => !when.trim().is_empty(),
                serde_json::Value::Bool(b) => *b,
                _ => false,
            };
            if said_yes {
                out.allowed.insert(service.to_string());
            }
            for kind in ["speech", "picture"] {
                if let Some(name) = ai["models"][service][kind].as_str().map(str::trim) {
                    if model_name_ok(name) {
                        out.models.insert((service.to_string(), kind.to_string()), name.to_string());
                    }
                }
            }
        }
        if let Some(plugins) = ai["plugins"].as_object() {
            out.plugins = plugins.iter().filter(|(id, on)| on.as_bool() == Some(true) && plugin_id_ok(id)).map(|(id, _)| id.clone()).collect();
        }
        out
    }

    /// Whether a service may be used now: it has a key and the author has said yes to it.
    fn may_use(&self, service: &str) -> bool {
        self.allowed.contains(service) && self.keys.contains_key(service)
    }
}

/// Hand a tool what it is allowed to use: the keys of the services the author has allowed (as environment variables),
/// the models they chose, which services may be reached, and the plugins folder with the plugins switched on.
fn apply_ai(cmd: &mut Command, ai: &AiSettings, plugins_dir: Option<&Path>) {
    cmd.env("PYTHONIOENCODING", "utf-8");
    let usable: Vec<&str> = AI_SERVICES.iter().copied().filter(|s| ai.may_use(s)).collect();
    for service in &usable {
        cmd.env(format!("OPENSTAGE_KEY_{}", service.to_uppercase()), &ai.keys[*service]);
    }
    for ((service, kind), name) in &ai.models {
        cmd.env(format!("OPENSTAGE_MODEL_{}_{}", service.to_uppercase(), kind.to_uppercase()), name);
    }
    if !usable.is_empty() {
        cmd.arg("--allow-network").arg(usable.join(","));
    }
    if let Some(dir) = plugins_dir {
        cmd.arg("--plugins-dir").arg(dir);
        if !ai.plugins.is_empty() {
            cmd.arg("--plugins-enabled").arg(ai.plugins.join(","));
        }
    }
}

/// Where the author puts voice plugins: a folder beside the editor's settings.
fn plugins_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    Ok(app.path().app_config_dir().map_err(|e| e.to_string())?.join("plugins"))
}

/// The AI settings, with each service's key from Windows Credential Manager (secrets.rs): the settings file holds none.
fn ai_settings(app: &tauri::AppHandle) -> AiSettings {
    use secrets::Vault;
    let mut ai = settings_file(app).ok().and_then(|f| fs::read_to_string(f).ok()).map(|t| AiSettings::parse(&t)).unwrap_or_default();
    ai.keys.retain(|_, k| !k.starts_with(secrets::MARK_PREFIX));
    for service in AI_SERVICES {
        if let Some(key) = secrets::CredentialManager.get(service) {
            ai.keys.insert(service.to_string(), key);
        }
    }
    ai
}

/// The Python that runs the tools that need only the standard library.
fn tools_python() -> PathBuf {
    PathBuf::from(std::env::var("OPENSTAGE_PYTHON").unwrap_or_else(|_| DEFAULT_PYTHON.into()))
}

const NO_PYTHON: &str = "Python could not be started, and it is needed to reach these services and to run voice plugins. Install Python from python.org (tick Add python.exe to PATH), or set OPENSTAGE_PYTHON to its python.exe, then open OpenStage Author again.";

/// Run tools/generate.py for one job and return its answer. The answer is a JSON object with ok, and if not ok a message.
fn run_generate(python: &Path, op: &str, request: &serde_json::Value, ai: &AiSettings, plugins_dir: Option<&Path>) -> Result<serde_json::Value, String> {
    let _slot = JobSlot::take()?;
    let tool = find_tool("generate.py").ok_or("Could not find tools/generate.py.")?;
    let mut cmd = Command::new(python);
    cmd.arg(&tool).arg(op);
    apply_ai(&mut cmd, ai, plugins_dir);
    match run_job_input(cmd, Some(request.to_string().into_bytes())) {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            let line = text.lines().rev().find(|l| l.trim_start().starts_with('{')).unwrap_or("");
            serde_json::from_str(line).map_err(|_| "The tool did not give an answer OpenStage understands.".to_string())
        }
        Ok(out) => {
            let tail: Vec<String> = String::from_utf8_lossy(&out.stderr).lines().map(str::trim).filter(|l| !l.is_empty()).rev().take(3).map(str::to_string).collect();
            Err(format!("The tool stopped before it finished. {}", tail.into_iter().rev().collect::<Vec<_>>().join(" ")).trim().to_string())
        }
        Err(JobError::Cancelled) => Ok(serde_json::json!({ "ok": false, "cancelled": true, "message": "Cancelled." })),
        Err(JobError::Missing) => Err(NO_PYTHON.into()),
        Err(JobError::Failed(e)) => Err(format!("Could not run the tool: {e}")),
    }
}

/// Save a picture a service made in the project's images, and return its project-relative path. The bytes have to be a real WebP,
/// and a file that is already there is never overwritten.
fn save_generated_picture_at(dir: &Path, name_hint: &str, bytes: &[u8]) -> Result<String, String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    if !picture_matches("webp", bytes) {
        return Err("What came back was not a picture OpenStage can use.".into());
    }
    let k = asset_kind("image")?;
    if bytes.len() as u64 > k.max {
        return Err(format!("That picture is larger than {} MB.", k.max / (1024 * 1024)));
    }
    let folder = dir.join("assets").join(k.folder);
    fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let stem: String = format!("ai-{}", safe_stem(name_hint, "made")).chars().take(48).collect();
    let name = unique_name(&folder, stem.trim_end_matches('-'), "webp");
    fs::write(folder.join(&name), bytes).map_err(|e| format!("Could not save the picture: {e}"))?;
    Ok(format!("assets/{}/{name}", k.folder))
}

/// The words a service is asked to draw, cut to a short name for the file.
fn name_from_prompt(prompt: &str) -> String {
    prompt.split_whitespace().take(5).collect::<Vec<_>>().join("-")
}

/// Make a picture and save it in the project. `request` has the service, the prompt and the choices (see tools/generate.py).
/// The answer is JSON: ok, and then the path, the service and the model; or ok false and why.
fn ai_make_blocking(python: &Path, dir: &Path, kind: &str, request: &serde_json::Value, ai: &AiSettings) -> Result<String, String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    let (op, suffix) = match kind {
        "picture" => ("picture", "webp"),
        _ => return Err("Only a picture can be made.".into()),
    };
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let temp = work_dir().join(format!("openstage-author-make-{}-{stamp}", std::process::id()));
    fs::create_dir_all(&temp).map_err(|e| e.to_string())?;
    let result = (|| {
        let out = temp.join(format!("made.{suffix}"));
        let mut sent = serde_json::Map::new();
        for field in ["service", "prompt", "size", "quality"] {
            if let Some(v) = request.get(field) {
                sent.insert(field.to_string(), v.clone());
            }
        }
        sent.insert("out".into(), out.to_string_lossy().into_owned().into());
        let answer = run_generate(python, op, &serde_json::Value::Object(sent), ai, None)?;
        if answer["ok"].as_bool() != Some(true) {
            return Ok(answer.to_string());
        }
        let bytes = fs::read(&out).map_err(|_| "The service answered, but nothing was saved.".to_string())?;
        let hint = name_from_prompt(request["prompt"].as_str().unwrap_or(""));
        let path = save_generated_picture_at(dir, &hint, &bytes)?;
        Ok(serde_json::json!({ "ok": true, "path": path, "service": answer["service"], "model": answer["model"], "bytes": bytes.len() }).to_string())
    })();
    let _ = fs::remove_dir_all(&temp);
    result
}

/// The voice plugins in the plugins folder, and whether each is switched on. Nothing is run and nothing is sent.
#[tauri::command]
async fn ai_plugins(app: tauri::AppHandle) -> Result<String, String> {
    let dir = plugins_dir(&app)?;
    let ai = ai_settings(&app);
    tauri::async_runtime::spawn_blocking(move || run_generate(&tools_python(), "plugins", &serde_json::json!({}), &ai, Some(&dir)).map(|v| v.to_string()))
        .await
        .map_err(|e| e.to_string())?
}

/// The plugins folder, made if it is not there yet.
#[tauri::command]
fn ai_plugins_folder(app: tauri::AppHandle) -> Result<String, String> {
    let dir = plugins_dir(&app)?;
    fs::create_dir_all(&dir).map_err(|e| format!("Could not make the plugins folder: {e}"))?;
    Ok(dir.to_string_lossy().into_owned())
}

/// Ask a service something that costs nothing: whether the key works (op "check").
#[tauri::command]
async fn ai_service(app: tauri::AppHandle, op: String, service: String) -> Result<String, String> {
    if op != "check" {
        return Err("Not something a service can be asked.".into());
    }
    let ai = ai_settings(&app);
    tauri::async_runtime::spawn_blocking(move || run_generate(&tools_python(), &op, &serde_json::json!({ "service": service }), &ai, None).map(|v| v.to_string()))
        .await
        .map_err(|e| e.to_string())?
}

/// Make a picture with a service and save it in the project's images. This is the one thing here that costs money.
#[tauri::command]
async fn ai_make(app: tauri::AppHandle, dir: String, kind: String, request: String) -> Result<String, String> {
    let request: serde_json::Value = serde_json::from_str(&request).map_err(|_| "The request was not understood.".to_string())?;
    let ai = ai_settings(&app);
    tauri::async_runtime::spawn_blocking(move || ai_make_blocking(&tools_python(), Path::new(&dir), &kind, &request, &ai))
        .await
        .map_err(|e| e.to_string())?
}

// ---- Hearing a voice before choosing it
//
// A sample is one short fixed sentence in a voice, made by tools/voice_sample.py the first time and kept in the editor's own cache folder (not in
// a project), so hearing the same voice again costs nothing. None of the author's words are used. The tool decides what a sample is called; this
// side only passes the request on, and reads back a file it has checked is named like a sample and is a sensible size.

/// The most a sample can weigh: a few seconds of speech is well under a megabyte, so anything near this is not a sample.
const MAX_SAMPLE_BYTES: u64 = 8 * 1024 * 1024;

/// A voice's name as it may be passed to the tool: some characters, not too many, nothing that is not printable. (The tool checks the voice
/// itself; this stops anything odd from being sent at all.)
fn voice_name_ok(voice: &str) -> bool {
    (1..=100).contains(&voice.chars().count()) && voice.chars().all(|c| !c.is_control())
}

/// A language code such as en-US or fr-FR.
fn language_ok(lang: &str) -> bool {
    (1..=16).contains(&lang.len()) && lang.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The sample file the tool named, read from the cache. It has to be named like one (64 hex digits and .wav), so the answer of a damaged or
/// replaced tool can never point at some other file.
fn read_sample_at(cache: &Path, file: &str) -> Result<Vec<u8>, String> {
    let named = file.strip_suffix(".wav").is_some_and(is_cache_key);
    if !named {
        return Err("The sample was not named the way a sample is.".into());
    }
    let path = cache.join(file);
    let size = fs::metadata(&path).map(|m| m.len()).map_err(|_| "The sample was made, but it could not be found.".to_string())?;
    if size > MAX_SAMPLE_BYTES {
        return Err("The sample is larger than a sample should be.".into());
    }
    fs::read(&path).map_err(|e| format!("Could not read the sample: {e}"))
}

/// Make a sample of a voice, or find the one kept, and answer with JSON: ok, then the audio (a WAV as base64), whether it was kept already, and
/// who makes the voice; or ok false and why. `engine` is the Python to run the tool in (Kokoro's own for a Kokoro voice).
fn voice_sample_blocking(engine: &Path, voice: &str, lang: &str, cache: &Path, ai: &AiSettings, plugins: Option<&Path>) -> Result<String, String> {
    use base64::Engine;
    if !voice_name_ok(voice) || !language_ok(lang) {
        return Err("That is not a voice.".into());
    }
    let _slot = JobSlot::take()?;
    let tool = find_tool("voice_sample.py").ok_or("Could not find tools/voice_sample.py.")?;
    let mut cmd = Command::new(engine);
    cmd.arg(&tool).arg("--cache-dir").arg(cache);
    apply_ai(&mut cmd, ai, plugins);
    let kokoro = !voice.contains(':');
    if kokoro {
        apply_engine_env(&mut cmd);
    }
    let request = serde_json::json!({ "voice": voice, "lang": lang }).to_string().into_bytes();
    match run_job_input(cmd, Some(request)) {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            let line = text.lines().rev().find(|l| l.trim_start().starts_with('{')).unwrap_or("");
            let answer: serde_json::Value = serde_json::from_str(line).map_err(|_| "The tool did not give an answer OpenStage understands.".to_string())?;
            if answer["ok"].as_bool() != Some(true) {
                return Ok(serde_json::json!({ "ok": false, "message": answer["message"].as_str().unwrap_or("The sample could not be made.") }).to_string());
            }
            let bytes = read_sample_at(cache, answer["file"].as_str().unwrap_or(""))?;
            Ok(serde_json::json!({
                "ok": true,
                "audio": base64::engine::general_purpose::STANDARD.encode(bytes),
                "cached": answer["cached"].as_bool().unwrap_or(false),
                "engine": answer["engine"], "name": answer["name"], "where": answer["where"], "duration": answer["duration"],
            })
            .to_string())
        }
        Ok(out) => {
            let tail: Vec<String> = String::from_utf8_lossy(&out.stderr).lines().map(str::trim).filter(|l| !l.is_empty()).rev().take(3).map(str::to_string).collect();
            Err(format!("The tool stopped before it finished. {}", tail.into_iter().rev().collect::<Vec<_>>().join(" ")).trim().to_string())
        }
        Err(JobError::Cancelled) => Ok(serde_json::json!({ "ok": false, "cancelled": true, "message": "Cancelled." }).to_string()),
        Err(JobError::Missing) if kokoro => Err("The speech engine could not be started. Check OPENSTAGE_KOKORO_PYTHON.".into()),
        Err(JobError::Missing) => Err(NO_PYTHON.into()),
        Err(JobError::Failed(e)) => Err(format!("Could not run the tool: {e}")),
    }
}

/// Where samples are kept: the editor's own cache folder, which is safe to empty at any time.
fn voice_samples_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    Ok(app.path().app_cache_dir().map_err(|e| e.to_string())?.join("voice-samples"))
}

/// A short sample of a voice, to hear before choosing it. A Kokoro voice is made on this computer, for nothing; a voice of a service goes to the
/// service the first time (a very small charge) and is then kept.
#[tauri::command]
async fn voice_sample(app: tauri::AppHandle, voice: String, lang: String) -> Result<String, String> {
    let cache = voice_samples_dir(&app)?;
    let ai = ai_settings(&app);
    let plugins = plugins_dir(&app).ok();
    // Kokoro needs the Python it is installed in. Everything else needs only an ordinary Python.
    let engine = if voice.contains(':') {
        tools_python()
    } else {
        match engine_path() {
            Some(path) => path,
            None => return Ok(serde_json::json!({ "ok": false, "message": NO_ENGINE }).to_string()),
        }
    };
    tauri::async_runtime::spawn_blocking(move || voice_sample_blocking(&engine, &voice, &lang, &cache, &ai, plugins.as_deref()))
        .await
        .map_err(|e| e.to_string())?
}

// ---- Character packs
//
// A character pack is a folder of pictures of people with a pack.json that describes them (docs/character-packs.md). The packs that came with the
// program are in the `character-packs` folder beside it; the ones the author adds are kept in the editor's data folder. tools/charpack.py decides
// what a good pack is and installs one from a zip file; this side finds the two folders, passes the request on, and reads a picture only from
// inside a pack, by a name that cannot climb out of it.

/// The most a picture inside a pack may weigh. tools/charpack.py refuses a bigger one, and so does this.
const PACK_PICTURE_MAX: u64 = 3 * 1024 * 1024;

/// The folder of the packs that came with the program, if this copy has one (it has a README.txt that marks it).
fn packs_bundled_dir() -> Option<PathBuf> {
    find_repo_file("character-packs/README.txt").and_then(|f| f.parent().map(Path::to_path_buf))
}

/// The folder of the packs the author has added: in the editor's data folder, so removing the program with its data removes them too.
fn packs_yours_dir() -> Option<PathBuf> {
    DATA_DIR.get().map(|d| d.join("character-packs"))
}

/// The name of a pack's folder as the page gives it back: one plain name, which cannot lead anywhere else.
fn pack_folder_ok(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 100
        && !name.starts_with('.')
        && !name.contains("..")
        && name.chars().all(|c| !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
}

/// The folder of a pack that is on this computer: `source` says which of the two places it is in.
fn pack_dir_in(bundled: Option<&Path>, yours: Option<&Path>, source: &str, folder: &str) -> Result<PathBuf, String> {
    let root = match source {
        "bundled" => bundled,
        "yours" => yours,
        _ => None,
    }
    .ok_or("That pack is not on this computer.")?;
    if !pack_folder_ok(folder) {
        return Err("That is not the name of a pack.".into());
    }
    let dir = root.join(folder);
    if !dir.join("pack.json").is_file() {
        return Err("That pack is not on this computer.".into());
    }
    Ok(dir)
}

fn pack_dir(source: &str, folder: &str) -> Result<PathBuf, String> {
    pack_dir_in(packs_bundled_dir().as_deref(), packs_yours_dir().as_deref(), source, folder)
}

/// A picture of a pack, by its place inside the pack (up to three plain names joined by `/`, ending `.png` or `.webp`), read whole. Anything else is refused.
fn read_pack_picture_at(pack: &Path, rel: &str) -> Result<(Vec<u8>, &'static str), String> {
    let parts: Vec<&str> = rel.split('/').collect();
    let ext = rel.rsplit('.').next().map(str::to_ascii_lowercase).unwrap_or_default();
    let kind = match ext.as_str() {
        "png" => "png",
        "webp" => "webp",
        _ => return Err("A pack holds only PNG and WebP pictures.".into()),
    };
    let plain = !rel.is_empty()
        && parts.len() <= 3
        && parts.iter().all(|p| !p.is_empty() && !p.starts_with('.') && !p.contains("..") && p.chars().all(|c| !c.is_control() && !matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')))
        && Path::new(rel).components().all(|c| matches!(c, Component::Normal(_)));
    if !plain {
        return Err("That is not a place inside a pack.".into());
    }
    let file = pack.join(rel);
    let meta = fs::metadata(&file).map_err(|_| "That picture is not in the pack.".to_string())?;
    if !meta.is_file() {
        return Err("That picture is not in the pack.".into());
    }
    if meta.len() > PACK_PICTURE_MAX {
        return Err("That picture is larger than a picture in a pack may be.".into());
    }
    let bytes = fs::read(&file).map_err(|e| format!("Could not read the picture: {e}"))?;
    if !picture_matches(kind, &bytes) {
        return Err("That is not a picture of the kind its name says.".into());
    }
    Ok((bytes, if kind == "png" { "image/png" } else { "image/webp" }))
}

/// A picture of a pack as a data URL, for the page to show.
fn pack_picture_data_url(pack: &Path, rel: &str) -> Result<String, String> {
    use base64::Engine;
    let (bytes, mime) = read_pack_picture_at(pack, rel)?;
    Ok(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

/// Copy a picture of a pack into the project's images, and return its project-relative path. A file already there is never overwritten (a new name is made).
fn copy_pack_picture_at(project: &Path, pack: &Path, rel: &str, name_hint: &str) -> Result<String, String> {
    if !project.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    let (bytes, mime) = read_pack_picture_at(pack, rel)?;
    let ext = if mime == "image/png" { "png" } else { "webp" };
    let folder = project.join("assets").join("images");
    fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let name = unique_name(&folder, &safe_stem(name_hint, "person"), ext);
    fs::write(folder.join(&name), bytes).map_err(|e| format!("Could not save the picture: {e}"))?;
    Ok(format!("assets/images/{name}"))
}

/// Run tools/charpack.py and return its one line of JSON.
fn run_charpack(args: &[&str]) -> Result<String, String> {
    run_json_tool("charpack.py", args)
}

/// Run one of the course tools (a Python file in tools/) and return the last line of what it printed that is JSON.
fn run_json_tool(name: &str, args: &[&str]) -> Result<String, String> {
    let tool = find_tool(name).ok_or_else(|| format!("Could not find tools/{name}."))?;
    let mut cmd = Command::new(tools_python());
    cmd.arg(&tool).args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // no console window flashing up
    }
    let out = cmd.output().map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { NO_PYTHON.to_string() } else { format!("Could not run the tool: {e}") })?;
    let text = String::from_utf8_lossy(&out.stdout);
    match text.lines().rev().find(|l| l.trim_start().starts_with('{')) {
        Some(line) => Ok(line.to_string()),
        None => {
            let tail: Vec<String> = String::from_utf8_lossy(&out.stderr).lines().map(str::trim).filter(|l| !l.is_empty()).rev().take(3).map(str::to_string).collect();
            Err(format!("The tool stopped before it finished. {}", tail.into_iter().rev().collect::<Vec<_>>().join(" ")).trim().to_string())
        }
    }
}

fn packs_args(yours: &Path) -> (String, String) {
    (packs_bundled_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(), yours.to_string_lossy().into_owned())
}

/// Every character pack on this computer: the good ones, and the folders that look like packs but cannot be used, with why.
#[tauri::command]
async fn packs_list() -> Result<String, String> {
    let yours = packs_yours_dir().ok_or("The editor's data folder is not ready yet.")?;
    tauri::async_runtime::spawn_blocking(move || {
        let (bundled, yours) = packs_args(&yours);
        run_charpack(&["list", "--bundled", &bundled, "--yours", &yours])
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The folder the author's own packs are kept in, made if it is not there yet.
#[tauri::command]
fn packs_folder() -> Result<String, String> {
    let dir = packs_yours_dir().ok_or("The editor's data folder is not ready yet.")?;
    fs::create_dir_all(&dir).map_err(|e| format!("Could not make the packs folder: {e}"))?;
    Ok(dir.to_string_lossy().into_owned())
}

/// Install a character pack from a zip file. Everything is checked first (docs/character-packs.md says how); a pack that is not good is not kept.
#[tauri::command]
async fn pack_install(source: String) -> Result<String, String> {
    let zip = PathBuf::from(&source);
    if !zip.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("zip")) || !zip.is_file() {
        return Ok(serde_json::json!({ "ok": false, "message": "That is not a zip file." }).to_string());
    }
    let yours = packs_yours_dir().ok_or("The editor's data folder is not ready yet.")?;
    tauri::async_runtime::spawn_blocking(move || {
        let (bundled, yours) = packs_args(&yours);
        run_charpack(&["install", &source, "--bundled", &bundled, "--yours", &yours])
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Take away a pack the author added. One that came with the program is not touched.
#[tauri::command]
async fn pack_remove(id: String) -> Result<String, String> {
    let yours = packs_yours_dir().ok_or("The editor's data folder is not ready yet.")?;
    tauri::async_runtime::spawn_blocking(move || run_charpack(&["remove", &id, "--yours", &yours.to_string_lossy()]))
        .await
        .map_err(|e| e.to_string())?
}

/// A picture of a pack, as a data URL the page can show. `source` is "bundled" or "yours", and `folder` the pack's folder, as the list gave them.
#[tauri::command]
fn pack_picture_url(source: String, folder: String, path: String) -> Result<String, String> {
    pack_picture_data_url(&pack_dir(&source, &folder)?, &path)
}

/// Copy a picture of a pack into the project, and return where it is now.
#[tauri::command]
fn pack_use_picture(dir: String, source: String, folder: String, path: String, name_hint: String) -> Result<String, String> {
    copy_pack_picture_at(Path::new(&dir), &pack_dir(&source, &folder)?, &path, &name_hint)
}

// ---- slide sets: slides handed to someone else as one file (docs/slide-sets.md; tools/slideset.py decides what a good set is)

/// Where a set that is being taken in is unpacked while the author looks at it. Each one gets a folder of its own, and it is emptied when the author has chosen.
fn sets_stage_root() -> PathBuf {
    work_dir().join("openstage-set-import")
}

/// A folder of an unpacked set: it must be a folder made by `set_read`, directly inside `sets_stage_root()`, and nothing else.
fn set_stage_dir(stage: &str) -> Result<PathBuf, String> {
    let dir = fs::canonicalize(stage).map_err(|_| "That set is no longer unpacked.".to_string())?;
    let root = fs::canonicalize(sets_stage_root()).map_err(|_| "That set is no longer unpacked.".to_string())?;
    if dir.parent() != Some(root.as_path()) || !dir.is_dir() {
        return Err("That is not a set that was unpacked by this program.".into());
    }
    Ok(dir)
}

/// Copy a picture, sound, video or captions file of an unpacked set into the project, under a name that is not already used there, and return its project-relative path.
fn copy_set_asset_at(stage: &Path, project: &Path, rel: &str) -> Result<String, String> {
    if !project.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    let parts: Vec<&str> = rel.split('/').collect();
    let plain = parts.len() >= 3
        && parts[0] == "assets"
        && matches!(parts[1], "images" | "audio" | "video" | "captions")
        && parts.iter().all(|p| !p.is_empty() && !p.starts_with('.') && !p.contains("..") && p.chars().all(|c| !c.is_control() && !matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')));
    if !plain {
        return Err("That is not a place inside a set.".into());
    }
    let ext = Path::new(rel).extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).unwrap_or_default();
    if !["png", "webp", "jpg", "jpeg", "gif", "mp3", "wav", "ogg", "m4a", "mp4", "webm", "vtt"].contains(&ext.as_str()) {
        return Err("A set holds only pictures, sounds, video and captions.".into());
    }
    let source = fs::canonicalize(stage.join(rel)).map_err(|_| "That file is not in the set.".to_string())?;
    if !source.starts_with(stage) || !source.is_file() {
        return Err("That file is not in the set.".into());
    }
    let folder = project.join("assets").join(parts[1]);
    fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let stem = safe_stem(Path::new(parts[parts.len() - 1]).file_stem().and_then(|x| x.to_str()).unwrap_or("file"), "file");
    let name = unique_name(&folder, &stem, &ext);
    fs::copy(&source, folder.join(&name)).map_err(|e| format!("Could not save the file: {e}"))?;
    Ok(format!("assets/{}/{}", parts[1], name))
}

/// Read a set of slides (a file ending .osset): check all of it, unpack it into a folder of its own, and say what is in it. A set that is not good is refused in words.
#[tauri::command]
async fn set_read(source: String) -> Result<String, String> {
    let zip = PathBuf::from(&source);
    if !zip.is_file() {
        return Ok(serde_json::json!({ "ok": false, "message": "That file is not there." }).to_string());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let stage = sets_stage_root().join(format!("{}-{nanos}", std::process::id()));
        fs::create_dir_all(&stage).map_err(|e| format!("Could not make a folder to unpack the set in: {e}"))?;
        let answer = run_json_tool("slideset.py", &["read", &source, "--stage", &stage.to_string_lossy()]);
        // A set that was refused leaves nothing behind (the tool takes its folder away); one that could not even be asked about does too.
        if answer.is_err() {
            let _ = fs::remove_dir_all(&stage);
        }
        answer
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Copy one file of an unpacked set into the project, and return where it is now.
#[tauri::command]
fn set_use_asset(stage: String, dir: String, path: String) -> Result<String, String> {
    copy_set_asset_at(&set_stage_dir(&stage)?, Path::new(&dir), &path)
}

/// The author has chosen: take away the folder the set was unpacked into.
#[tauri::command]
fn set_discard(stage: String) -> Result<(), String> {
    let dir = set_stage_dir(&stage)?;
    fs::remove_dir_all(dir).map_err(|e| format!("Could not take away the unpacked set: {e}"))
}

/// Make a set from slides of the project (which must be saved) and write it to `out`, a file ending .osset.
#[tauri::command]
async fn set_make(dir: String, slides: Vec<String>, title: String, author: String, licence: String, description: String, out: String) -> Result<String, String> {
    let target = PathBuf::from(&out);
    if !target.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("osset")) {
        return Ok(serde_json::json!({ "ok": false, "message": "A set of slides is saved as a file that ends .osset." }).to_string());
    }
    if !Path::new(&dir).join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    let ids = slides.join(",");
    tauri::async_runtime::spawn_blocking(move || {
        run_json_tool("slideset.py", &["make", &dir, "--slides", &ids, "--out", &out, "--title", &title, "--author", &author, "--licence", &licence, "--description", &description])
    })
    .await
    .map_err(|e| e.to_string())?
}

fn read_asset_at(dir: &Path, rel: &str) -> Result<Vec<u8>, String> {
    let rel_path = Path::new(rel);
    let clean = rel.starts_with("assets/")
        && rel_path.components().all(|c| matches!(c, Component::Normal(_)));
    if !clean {
        return Err(format!("Not an asset path: {rel}"));
    }
    fs::read(dir.join(rel_path)).map_err(|e| format!("Could not read {rel}: {e}"))
}

fn image_mime(rel: &str) -> &'static str {
    match rel.rsplit('.').next().map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        _ => "application/octet-stream",
    }
}

/// An asset as a data URL (data:<type>;base64,...), which the page can use as an image source
/// directly. This avoids sending raw binary through the command channel.
fn asset_data_url(dir: &Path, rel: &str) -> Result<String, String> {
    use base64::Engine;
    let bytes = read_asset_at(dir, rel)?;
    Ok(format!(
        "data:{};base64,{}",
        image_mime(rel),
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

#[tauri::command]
fn read_asset_url(dir: String, path: String) -> Result<String, String> {
    asset_data_url(Path::new(&dir), &path)
}

/// The folder of the project the editor has open: the last one `open_project` opened. A command that reaches into a project through a folder the page names can be
/// held to this one (`presenter::in_open_project`), so a page that is led astray cannot make it read or write in some other project on the computer.
static OPEN_PROJECT: Mutex<Option<PathBuf>> = Mutex::new(None);

pub(crate) fn open_project_dir() -> Option<PathBuf> {
    OPEN_PROJECT.lock().ok().and_then(|g| g.clone())
}

#[tauri::command]
fn open_project(dir: String) -> Result<OpenedProject, String> {
    let opened = open_project_at(Path::new(&dir))?;
    if let Ok(mut open) = OPEN_PROJECT.lock() {
        *open = Some(PathBuf::from(&dir));
    }
    Ok(opened)
}

#[tauri::command]
fn save_files(dir: String, files: Vec<FileText>, remove: Vec<String>) -> Result<(), String> {
    write_files(Path::new(&dir), &files, &remove)
}

/// A picture from a PowerPoint deck. It arrives as base64 text, because raw bytes do not travel well through the page.
/// The picture of a step, taken from a recording in the page. It arrives as base64 text, because raw bytes do not travel well through the page.
#[tauri::command]
fn save_step_picture(dir: String, name_hint: String, data: String) -> Result<String, String> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(data.as_bytes()).map_err(|_| "That picture could not be read.".to_string())?;
    save_step_picture_at(Path::new(&dir), &name_hint, &bytes)
}

#[tauri::command]
fn save_deck_picture(dir: String, name: String, data: String) -> Result<String, String> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(data.as_bytes()).map_err(|_| "That picture could not be read.".to_string())?;
    save_deck_picture_at(Path::new(&dir), &name, &bytes)
}

#[tauri::command]
fn import_image(dir: String, source: String) -> Result<String, String> {
    import_image_at(Path::new(&dir), Path::new(&source))
}

#[tauri::command]
fn import_asset(dir: String, source: String, kind: String) -> Result<String, String> {
    import_asset_at(Path::new(&dir), Path::new(&source), &kind)
}

#[tauri::command]
fn list_assets(dir: String) -> Result<Vec<AssetFile>, String> {
    list_assets_at(Path::new(&dir))
}

#[tauri::command]
fn delete_asset(dir: String, path: String) -> Result<(), String> {
    delete_asset_at(Path::new(&dir), &path)
}

#[tauri::command]
async fn http_get(url: String, headers: Vec<(String, String)>) -> Result<String, String> {
    // The page writes a saved key's stand-in where the key goes; it becomes the key here, and only on the way to that key's own service.
    let (url, headers) = secrets::fill_marks(&url, &headers, &secrets::CredentialManager)?;
    tauri::async_runtime::spawn_blocking(move || http_get_text(&url, &headers)).await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn download_asset(dir: String, url: String, name_hint: String, kind: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || download_asset_at(Path::new(&dir), &url, &name_hint, &kind))
        .await
        .map_err(|e| e.to_string())?
}

/// The editor's own settings live with the program, never in a project. The keys for the stock libraries and the AI services are not in this
/// file: they are in Windows Credential Manager (secrets.rs).
fn settings_file(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    Ok(dir.join("settings.json"))
}

/// The settings as the page sees them: a saved key shows as its stand-in, never as the key. A key an earlier version left in the file is moved
/// into Windows Credential Manager first, and the file written again without it.
#[tauri::command]
fn read_settings(app: tauri::AppHandle) -> Result<String, String> {
    let file = settings_file(&app)?;
    let text = fs::read_to_string(&file).unwrap_or_default();
    let (page, rewrite) = secrets::for_page(if text.trim().is_empty() { "{}" } else { &text }, &secrets::CredentialManager);
    if let Some(clean) = rewrite {
        let _ = fs::write(&file, clean);
    }
    Ok(page)
}

/// Save what the page sends. Its keys go to Windows Credential Manager (a stand-in keeps the saved key, an empty one removes it); the file gets none.
#[tauri::command]
fn write_settings(app: tauri::AppHandle, text: String) -> Result<(), String> {
    let file = settings_file(&app)?;
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let clean = secrets::from_page(&text, &secrets::CredentialManager)?;
    fs::write(file, clean).map_err(|e| format!("Could not save the settings: {e}"))
}

#[tauri::command]
fn create_project(dir: String, files: Vec<FileText>) -> Result<(), String> {
    create_project_at(Path::new(&dir), &files)
}

#[tauri::command]
async fn translation_export(dir: String, language: String, dest: String, pseudo: bool) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || translation_export_blocking(Path::new(&dir), &language, Path::new(&dest), pseudo))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn translation_import(dir: String, source: String, into: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || translation_import_blocking(Path::new(&dir), Path::new(&source), Path::new(&into)))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn migrate_project(dir: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || migrate_blocking(Path::new(&dir)))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn validate(dir: String, files: Vec<FileText>) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || validate_blocking(Path::new(&dir), &files))
        .await
        .map_err(|e| e.to_string())?
}

/// Make the course as it is in the editor right now, saved or not, in a temporary folder, and say where.
#[tauri::command]
async fn preview_project(dir: String, files: Vec<FileText>) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || preview_blocking(Path::new(&dir), &files))
        .await
        .map_err(|e| e.to_string())?
}

/// Publish the saved project: a folder of web files and a SCORM 1.2 zip, written beside each other in `folder`. With `source`, each zip
/// also carries an editable copy of the course (only the project's own files; player/src/sourcecopy.ts); without it, none.
#[tauri::command]
async fn publish_project(dir: String, folder: String, video: Option<bool>, name: Option<String>, headings: Option<String>, font: Option<String>, source: Option<bool>, hosts: Option<Vec<String>>) -> Result<String, String> {
    let mut extra = review_flags(headings.as_deref(), font.as_deref())?;
    extra.extend(lrs_hosts_flag(hosts.as_deref())?);
    if source.unwrap_or(false) {
        extra.push("--include-source".into());
    }
    tauri::async_runtime::spawn_blocking(move || publish_blocking(Path::new(&dir), Path::new(&folder), video.unwrap_or(false), name.as_deref(), &extra))
        .await
        .map_err(|e| e.to_string())?
}

/// Whether a speech engine is set up on this computer.
#[tauri::command]
fn narration_engine() -> bool {
    engine_path().is_some()
}

/// The narration audio that has been made for a project.
#[tauri::command]
fn narration_cache(dir: String) -> Result<Vec<CachedNarration>, String> {
    narration_cache_at(Path::new(&dir))
}

/// One piece of narration audio, by its key, to play in the editor. It goes as base64 text, because raw bytes
/// do not come through the command channel as binary in this app (images travel the same way).
#[tauri::command]
fn read_narration_audio(dir: String, hash: String) -> Result<String, String> {
    use base64::Engine;
    read_narration_audio_at(Path::new(&dir), &hash).map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// Keep the audio of one key under another, when they name the same sound. See `reuse_narration_audio_at`.
#[tauri::command]
fn reuse_narration_audio(dir: String, from: String, to: String) -> Result<bool, String> {
    reuse_narration_audio_at(Path::new(&dir), &from, &to)
}

/// Delete the narration audio the editor says nothing uses any more.
#[tauri::command]
fn delete_narration_audio(dir: String, keys: Vec<String>) -> Result<usize, String> {
    delete_narration_audio_at(Path::new(&dir), &keys)
}

/// Make narration audio. The answer is JSON: ok, and if not, why.
#[tauri::command]
async fn make_narration(app: tauri::AppHandle, dir: String, files: Vec<FileText>, ids: Vec<String>) -> Result<String, String> {
    // Kokoro's own Python if there is one. Without it an ordinary Python still makes audio for a service or a plugin voice.
    let (engine, kokoro_ready) = match engine_path() {
        Some(path) => (path, true),
        None => (tools_python(), false),
    };
    let ai = ai_settings(&app);
    let plugins = plugins_dir(&app).ok();
    tauri::async_runtime::spawn_blocking(move || make_narration_with(&engine, kokoro_ready, Path::new(&dir), &files, &ids, &ai, plugins.as_deref()))
        .await
        .map_err(|e| e.to_string())?
}

// ---- the narration engine, installed from a button
//
// The pure parts (where it lives, the environment, the commands) are in engine.rs. This runs them with progress and Stop, as one job.

const NO_BUNDLED_PYTHON: &str = "This copy of OpenStage Author has no Python of its own to install the narration voice with (it is being run from the source folder). Set OPENSTAGE_KOKORO_PYTHON to a Python that has Kokoro installed, as docs/narration-setup.md says.";

/// The time as ISO 8601 in UTC, from seconds since 1970, without a library for it.
fn iso_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rest = secs % 86_400;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rest / 3600, rest % 3600 / 60, rest % 60)
}

/// What the page needs to know to offer the engine: whether there is one, whose it is, whether the editor can install one, and how much room it takes.
#[derive(Serialize)]
struct EngineStatus {
    /// "setting" (the author named a Python), "installed" (the editor's own), or "none".
    state: &'static str,
    #[serde(rename = "canInstall")]
    can_install: bool,
    /// Why it cannot be installed here, when it cannot.
    problem: String,
    /// Microsoft's Visual C++ runtime, which the voice needs, is not on this computer (the page offers to open Microsoft's download).
    #[serde(rename = "runtimeMissing")]
    runtime_missing: bool,
    /// An engine an earlier version of the editor installed is there, made for another Python: it is not used, and installing again replaces it.
    outdated: bool,
    folder: String,
    /// The bytes the installed engine takes (0 if none).
    size: u64,
}

/// Windows' own System32 folder.
fn system_dir() -> PathBuf {
    PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())).join("System32")
}

fn engine_install_problem() -> String {
    let Some(python) = bundled_narration_python() else { return NO_BUNDLED_PYTHON.to_string() };
    // Only Windows needs Microsoft's runtime; a Mac has what PyTorch needs.
    if cfg!(windows) && !engine::runtime_missing(&system_dir()).is_empty() {
        return format!("The narration voice needs Microsoft's Visual C++ runtime, which is not on this computer. Install it from Microsoft ({}), then try again.", engine::RUNTIME_URL);
    }
    let pip = bundled_site_packages(&python).map(|p| p.join("pip")).filter(|p| p.is_dir());
    if pip.is_none() {
        return "The narration voice's Python that came with this copy has no pip, so the voice cannot be installed from here.".to_string();
    }
    if engine_layout().is_none() {
        return "The editor has no data folder to install the narration voice into.".to_string();
    }
    if find_tool(NARRATION_REQUIREMENTS).is_none() {
        return format!("The list of what the narration voice needs (tools/{NARRATION_REQUIREMENTS}) is missing from this copy.");
    }
    if find_tool("kokoro_model.py").is_none() || find_tool("kokoro-model.json").is_none() {
        return "What fetches and checks the voice model (tools/kokoro_model.py and tools/kokoro-model.json) is missing from this copy.".to_string();
    }
    String::new()
}

/// What the About window shows: the version and where things are. Words and paths only: no key, nothing from a course.
#[derive(Serialize)]
struct AboutInfo {
    version: String,
    installed: bool,
    program: String,
    #[serde(rename = "guidesFile")]
    guides_file: String,
    python: String,
    node: String,
    recorder: String,
    recogniser: String,
    data: String,
    settings: String,
    engine: String,
    webview: String,
    windows: String,
    arch: String,
}

/// The system's version: on Windows as `ver` says it ("Microsoft Windows [Version 10.0.26200.1]"), on a Mac as "macOS " and what `sw_vers` says
/// ("macOS 15.1"), or "unknown".
fn windows_version() -> String {
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "ver"]).creation_flags(0x0800_0000);
        cmd
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut cmd = Command::new("/usr/bin/sw_vers");
        cmd.arg("-productVersion");
        cmd
    };
    let said = cmd.output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|s| !s.is_empty());
    match said {
        Some(v) if cfg!(target_os = "macos") => format!("macOS {v}"),
        Some(v) => v,
        None => "unknown".into(),
    }
}

/// A helper's place for the About window: the one that is set or found, or what would be used.
fn about_where(found: Option<PathBuf>, otherwise: &str) -> String {
    found.map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| otherwise.to_string())
}

/// The example project to show first (a folder), so the welcome page can show where the examples that came with the program are. Empty if there are none.
#[tauri::command]
fn examples_folder() -> String {
    find_repo_file("examples/minimal.osproj/project.json")
        .and_then(|file| file.parent().map(Path::to_path_buf))
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The folder the examples that came with the program are in, if there is one.
fn examples_dir() -> Option<PathBuf> {
    find_repo_file("examples/minimal.osproj/project.json").and_then(|file| file.parent().and_then(Path::parent).map(Path::to_path_buf))
}

/// A folder name that can only be one of the examples: lower-case letters, digits and hyphens, then .osproj. Nothing else is copied.
fn is_example_name(name: &str) -> bool {
    name.strip_suffix(".osproj").is_some_and(|stem| !stem.is_empty() && stem.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
}

#[derive(Serialize, Debug, PartialEq)]
struct ExampleInfo {
    name: String,
    title: String,
    slides: usize,
}

/// The examples in a folder: each one's folder name, its course title and how many slides it has (each slide counted once).
fn list_examples_in(dir: &Path) -> Vec<ExampleInfo> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else { return out };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_example_name(&name) {
            continue;
        }
        let Ok(text) = fs::read_to_string(entry.path().join("project.json")) else { continue };
        let Ok(project) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
        let title = project["meta"]["title"].as_str().unwrap_or("").to_string();
        let mut ids: Vec<&str> = Vec::new();
        for scene in project["scenes"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
            for id in scene["slides"].as_array().map(Vec::as_slice).unwrap_or(&[]).iter().filter_map(|s| s.as_str()) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        let slides = ids.len();
        out.push(ExampleInfo { name, title, slides });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The example projects that came with the program, for the welcome page.
#[tauri::command]
fn examples_list() -> String {
    let list = examples_dir().map(|dir| list_examples_in(&dir)).unwrap_or_default();
    serde_json::to_string(&list).unwrap_or_else(|_| "[]".into())
}

/// Copy an example into an empty folder (which may not exist yet), so the author opens a copy of their own and the example stays as
/// it came. Like New project, it refuses a folder that already has anything in it.
fn copy_example_from(examples: &Path, name: &str, dir: &Path) -> Result<(), String> {
    if !is_example_name(name) {
        return Err("That is not one of the examples.".into());
    }
    let source = examples.join(name);
    if !source.join("project.json").is_file() {
        return Err("That example did not come with this copy of the program.".into());
    }
    if dir.exists() {
        if !dir.is_dir() {
            return Err("That path is a file, not a folder.".into());
        }
        if fs::read_dir(dir).map_err(|e| e.to_string())?.next().is_some() {
            return Err("That folder is not empty. Choose an empty folder, or make a new one.".into());
        }
    }
    copy_example_tree(&source, dir)
}

/// Copy a folder and everything in it, leaving out the backup an update keeps. The copies can be changed even if the originals could not.
#[allow(clippy::permissions_set_readonly_false)]
fn copy_example_tree(from: &Path, to: &Path) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|e| format!("Could not make the folder {}: {e}", to.display()))?;
    for entry in fs::read_dir(from).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        if name == ".openstage-backup" {
            continue;
        }
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        let target = to.join(&name);
        if kind.is_dir() {
            copy_example_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &target).map_err(|e| format!("Could not copy {}: {e}", name.to_string_lossy()))?;
            if let Ok(meta) = fs::metadata(&target) {
                let mut perms = meta.permissions();
                if perms.readonly() {
                    perms.set_readonly(false);
                    let _ = fs::set_permissions(&target, perms);
                }
            }
        }
    }
    Ok(())
}

#[tauri::command]
fn copy_example(name: String, dir: String) -> Result<(), String> {
    let examples = examples_dir().ok_or("The examples did not come with this copy of the program.")?;
    copy_example_from(&examples, &name, Path::new(&dir))
}

/// The folder in Documents where the author's own copies of the examples are kept, one folder for each example.
const EXAMPLE_COPIES: &str = "OpenStage Examples";

/// The author's own copy of an example, in `<documents>/OpenStage Examples/<example>`: made from the example the first time, and the same copy, with the
/// author's changes, every time after. Returns the folder and whether the copy was there already. A folder of that name that is not a copy of a project
/// (something else was put there) is left alone, and the copy goes in the next free name instead.
fn example_copy_in(examples: &Path, documents: &Path, name: &str) -> Result<(PathBuf, bool), String> {
    if !is_example_name(name) {
        return Err("That is not one of the examples.".into());
    }
    let home = documents.join(EXAMPLE_COPIES);
    let stem = name.trim_end_matches(".osproj");
    for n in 1..=50 {
        let dir = if n == 1 { home.join(name) } else { home.join(format!("{stem}-{n}.osproj")) };
        if dir.join("project.json").is_file() {
            return Ok((dir, true));
        }
        let empty = !dir.exists() || (dir.is_dir() && fs::read_dir(&dir).map_err(|e| e.to_string())?.next().is_none());
        if empty {
            copy_example_from(examples, name, &dir)?;
            return Ok((dir, false));
        }
    }
    Err(format!("There is no free folder for a copy of this example in {}.", home.display()))
}

#[derive(Serialize)]
struct ExampleCopy {
    dir: String,
    existed: bool,
}

/// Open an example: the author's own copy of it, made in Documents the first time (`example_copy_in`).
#[tauri::command]
fn example_copy(app: tauri::AppHandle, name: String) -> Result<ExampleCopy, String> {
    let examples = examples_dir().ok_or("The examples did not come with this copy of the program.")?;
    let documents = app
        .path()
        .document_dir()
        .ok()
        .or_else(|| std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("Documents")))
        .ok_or("Your Documents folder could not be found.")?;
    let (dir, existed) = example_copy_in(&examples, &documents, &name)?;
    Ok(ExampleCopy { dir: dir.to_string_lossy().into_owned(), existed })
}

#[tauri::command]
fn about_info(app: tauri::AppHandle) -> Result<String, String> {
    let program = std::env::current_exe().ok();
    let python = std::env::var("OPENSTAGE_PYTHON").ok().map(PathBuf::from);
    let node = std::env::var("OPENSTAGE_NODE").ok().map(PathBuf::from);
    let guides = find_repo_file("docs/narration-setup.md");
    let engine = if engine_setting().is_some() {
        "The one you set up yourself (OPENSTAGE_KOKORO_PYTHON)".to_string()
    } else if managed_engine().is_some() {
        "Installed by OpenStage Author".to_string()
    } else {
        "Not installed".to_string()
    };
    let info = AboutInfo {
        // The exact release when the installer built this copy (such as 0.1.0-alpha.5), or the program's version number.
        version: if updates::release().is_empty() { app.package_info().version.to_string() } else { updates::release().to_string() },
        installed: bundled_python().is_some(),
        program: about_where(program, "unknown"),
        guides_file: guides.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        python: about_where(python, "python, found on the PATH"),
        node: about_where(node, "node, found on the PATH"),
        recorder: capture_program().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "not found".into()),
        recogniser: speech_program().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "not found".into()),
        data: app.path().app_local_data_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "unknown".into()),
        settings: settings_file(&app).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "unknown".into()),
        engine,
        webview: tauri::webview_version().unwrap_or_else(|_| "unknown".into()),
        windows: windows_version(),
        arch: std::env::consts::ARCH.to_string(),
    };
    serde_json::to_string(&info).map_err(|e| e.to_string())
}

/// Check for updates, when the author asks (updates.rs): whether a newer version is published, in words, with its page. Nothing is installed.
#[tauri::command]
async fn check_for_updates() -> Result<String, String> {
    let program_dir = program_folder();
    tauri::async_runtime::spawn_blocking(move || updates::check(program_dir.as_deref()).to_string()).await.map_err(|e| e.to_string())
}

/// What an AI assistant needs to start the MCP server (mcp/), for the MCP access dialog to show as lines to copy.
#[derive(Serialize)]
struct McpInfo {
    /// The Node that runs it: the one that travels with an installed editor, or the author's own, or whatever `node` is on the PATH.
    node: String,
    /// The server's script: the single file built for the installer, or the source when run from the repository. Empty when there is none.
    script: String,
    /// The settings file the server reads each time an assistant connects.
    settings: String,
    /// What the narration voice needs to run, so the assistant can make audio. Empty when no voice is set up.
    env: std::collections::BTreeMap<String, String>,
    found: bool,
    note: String,
}

/// Put the facts together. The Err-free pure part of `mcp_info`, so that it can be tested without a window.
fn mcp_connection(node: Option<String>, script: Option<PathBuf>, settings: String, engine: Option<PathBuf>, engine_env: Vec<(String, String)>) -> McpInfo {
    let mut env = std::collections::BTreeMap::new();
    if let Some(python) = engine {
        env.insert("OPENSTAGE_KOKORO_PYTHON".to_string(), python.to_string_lossy().into_owned());
        for (name, value) in engine_env {
            env.insert(name, value);
        }
    }
    let found = script.is_some();
    McpInfo {
        node: node.unwrap_or_else(|| "node".into()),
        script: script.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        settings,
        env,
        found,
        note: if found { String::new() } else { "The program that lets an assistant use OpenStage Author (mcp/openstage-mcp.mjs) was not found beside the editor.".into() },
    }
}

/// The server's script: the one built for the installer, or the source when this is run from the repository.
fn mcp_script() -> Option<PathBuf> {
    ["mcp/openstage-mcp.mjs", "mcp/dist/openstage-mcp.mjs", "mcp/server.ts"].iter().find_map(|rel| find_repo_file(rel))
}

#[tauri::command]
fn mcp_info(app: tauri::AppHandle) -> Result<String, String> {
    let engine_env = managed_engine().map(|(_, layout)| engine::environment(&layout, None)).unwrap_or_default();
    let info = mcp_connection(
        std::env::var("OPENSTAGE_NODE").ok(),
        mcp_script(),
        settings_file(&app).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        engine_path(),
        engine_env,
    );
    serde_json::to_string(&info).map_err(|e| e.to_string())
}

#[tauri::command]
fn engine_status() -> Result<String, String> {
    let layout = engine_layout();
    let problem = engine_install_problem();
    let state = if engine_setting().is_some() { "setting" } else if managed_engine().is_some() { "installed" } else { "none" };
    let size = layout.as_ref().map(|l| engine::folder_size(&l.root)).unwrap_or(0);
    serde_json::to_string(&EngineStatus {
        state,
        can_install: problem.is_empty(),
        runtime_missing: cfg!(windows) && bundled_narration_python().is_some() && !engine::runtime_missing(&system_dir()).is_empty(),
        outdated: engine_setting().is_none() && layout.as_ref().is_some_and(engine::outdated),
        problem,
        folder: layout.map(|l| l.root.to_string_lossy().into_owned()).unwrap_or_default(),
        size,
    })
    .map_err(|e| e.to_string())
}

/// Run the install steps one after another. `progress(step, steps, label, line)` hears what each prints (not more than a few times a second). Returns the lines of the last step on failure.
fn engine_install_blocking(python: &Path, layout: &engine::Layout, requirements: &Path, model_tool: &Path, mut progress: impl FnMut(usize, usize, &str, &str)) -> Result<(), String> {
    let _ = fs::remove_file(layout.marker()); // until it has all gone well, it is not installed
    // The packages are installed afresh every time, so nothing is left of an earlier install (an older engine's were made for another Python). The model is
    // kept: what is there already is checked file by file, and only what is missing or wrong is fetched again.
    if layout.site.exists() {
        engine::remove_tree(&layout.site).map_err(|e| format!("Could not clear the narration voice's earlier packages. {e} If something is using them, close it and try again."))?;
    }
    let _ = fs::remove_dir_all(layout.root.join("pycache"));
    fs::create_dir_all(&layout.site).map_err(|e| format!("Could not make a folder for the narration voice: {e}"))?;
    fs::create_dir_all(&layout.home).map_err(|e| format!("Could not make a folder for the narration voice: {e}"))?;
    let _ = fs::remove_dir_all(&layout.tmp);
    fs::create_dir_all(&layout.tmp).map_err(|e| format!("Could not make a folder for the narration voice: {e}"))?;
    let result = engine_install_steps(python, layout, requirements, model_tool, &mut progress);
    let _ = fs::remove_dir_all(&layout.tmp); // pip's workings, whether it finished, failed or was stopped
    result
}

fn engine_install_steps(python: &Path, layout: &engine::Layout, requirements: &Path, model_tool: &Path, progress: &mut impl FnMut(usize, usize, &str, &str)) -> Result<(), String> {
    let steps = engine::steps(layout, requirements, model_tool);
    // Everything the commands print goes to a file as well, since the screen has room for the last lines only. Failing to keep it never stops the install.
    let mut log = fs::File::create(layout.log()).ok();
    for (i, step) in steps.iter().enumerate() {
        progress(i + 1, steps.len(), &step.label, "");
        let mut cmd = Command::new(python);
        cmd.args(&step.args).current_dir(&layout.root);
        for (name, value) in engine::install_environment(layout, std::env::var("PYTHONPATH").ok().as_deref()) {
            cmd.env(name, value);
        }
        if let Some(file) = log.as_mut() {
            use std::io::Write;
            let _ = writeln!(file, "== {} ==", step.label);
        }
        let mut tail: Vec<String> = Vec::new();
        let mut last = std::time::Instant::now() - Duration::from_secs(1);
        let outcome = run_streaming(cmd, |line| {
            if let Some(file) = log.as_mut() {
                use std::io::Write;
                let _ = writeln!(file, "{line}");
            }
            tail.push(line.to_string());
            if tail.len() > 6 {
                tail.remove(0);
            }
            if last.elapsed() >= Duration::from_millis(250) {
                last = std::time::Instant::now();
                progress(i + 1, steps.len(), &step.label, line);
            }
        });
        match outcome {
            Ok(status) if status.success() => {}
            Ok(_) => {
                return Err(format!(
                    "{} did not finish. It said: {} Everything it printed is in {}",
                    step.label,
                    tail.iter().rev().take(2).rev().cloned().collect::<Vec<_>>().join(" "),
                    layout.log().display()
                ))
            }
            Err(JobError::Cancelled) => return Err("Installing the narration voice was stopped. Pressing the button again installs it from the start.".into()),
            Err(JobError::Missing) => return Err("The Python that came with this copy could not be started.".into()),
            Err(JobError::Failed(e)) => return Err(format!("Could not run {}: {e}", step.label)),
        }
    }
    let when = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let list = fs::read_to_string(requirements).unwrap_or_default();
    fs::write(layout.marker(), engine::marker_json(&iso_utc(when), &list)).map_err(|e| format!("Could not write down that the narration voice is installed: {e}"))?;
    Ok(())
}

/// Install the narration engine into the editor's own folder: the packages from PyPI and the voice model from Hugging Face, with the voice's Python that came with the editor. Progress
/// reaches the page as `engine-progress` events ({ step, steps, label, line }). It takes the one job slot (it does not run beside a preview, a publish or a recording), and Cancel stops it.
#[tauri::command]
async fn engine_install(app: tauri::AppHandle) -> Result<(), String> {
    if engine_setting().is_some() {
        return Err("You have named your own narration engine (OPENSTAGE_KOKORO_PYTHON), so the editor leaves it alone and installs nothing.".into());
    }
    let problem = engine_install_problem();
    if !problem.is_empty() {
        return Err(problem);
    }
    let (python, layout, requirements) = (bundled_narration_python().ok_or(NO_BUNDLED_PYTHON)?, engine_layout().ok_or("No data folder.")?, find_tool(NARRATION_REQUIREMENTS).ok_or("No list of packages.")?);
    let model_tool = find_tool("kokoro_model.py").ok_or("No tool to fetch the voice model.")?;
    tauri::async_runtime::spawn_blocking(move || {
        let _slot = JobSlot::take()?;
        engine_install_blocking(&python, &layout, &requirements, &model_tool, |step, steps, label, line| {
            let _ = app.emit("engine-progress", serde_json::json!({ "step": step, "steps": steps, "label": label, "line": line }));
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Take the editor's own narration engine away (and its model). Only that folder; never the author's own engine. Returns how many bytes it freed.
#[tauri::command]
async fn engine_remove() -> Result<u64, String> {
    let layout = engine_layout().ok_or("No data folder.")?;
    if !engine::is_engine_folder(&layout.root) {
        return Err("That is not the narration engine's folder.".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let _slot = JobSlot::take()?;
        let size = engine::folder_size(&layout.root);
        if layout.root.exists() {
            engine::remove_tree(&layout.root).map_err(|e| format!("Could not remove all of the narration voice. {e} If something is using it, close that and try again."))?;
        }
        Ok(size)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Stop a running preview or publish. Returns whether there was one.
#[tauri::command]
fn cancel_job() -> bool {
    cancel_job_now()
}

/// Open a published or previewed page in the author's own browser. Only an .html file that exists.
/// OPENSTAGE_NO_BROWSER makes this do nothing, so automated tests do not open windows.
#[tauri::command]
fn open_in_browser(app: tauri::AppHandle, path: String) -> Result<(), String> {
    let file = Path::new(&path);
    if !file.is_file() || !path.to_ascii_lowercase().ends_with(".html") {
        return Err("That is not a web page OpenStage Author made.".into());
    }
    if std::env::var("OPENSTAGE_NO_BROWSER").is_ok() {
        return Ok(());
    }
    // Opening the file itself would use whatever program the computer has for .html files, which is not always a web browser (on one
    // computer it is Notepad, and Preview showed the page's text). So the default web browser is asked for, by name, to open the page.
    #[cfg(windows)]
    if open_in_default_browser(&path).is_ok() {
        return Ok(());
    }
    app.opener().open_path(path, None::<&str>).map_err(|e| e.to_string())
}

/// A file's path as a file:// address a web browser understands. Anything but letters, digits and a few safe marks is written as %XX, so a
/// space, an &, a # or a % in the path can never change what is asked for, nor mean anything to the command line it is passed on.
fn file_url(path: &str) -> String {
    let mut out = String::from("file:///");
    for b in path.replace('\\', "/").bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/' | b':') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The value in `reg query` output: what follows the type (REG_SZ or REG_EXPAND_SZ) on the line that has one.
fn reg_value(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let at = line.find("REG_SZ").map(|i| i + "REG_SZ".len()).or_else(|| line.find("REG_EXPAND_SZ").map(|i| i + "REG_EXPAND_SZ".len()))?;
        let value = line[at..].trim();
        (!value.is_empty()).then(|| value.to_string())
    })
}

/// The command a browser's "open" entry runs, with the page's address in place of its %1 (or %L), or after it if it has neither.
fn browser_command_line(command: &str, url: &str) -> String {
    if command.contains("%1") || command.contains("%L") {
        command.replace("%1", url).replace("%L", url)
    } else {
        format!("{command} {url}")
    }
}

/// A program id from the registry is used in a registry path, so it is only taken if it is plain.
fn plain_prog_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 80 && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

#[cfg(windows)]
fn reg_query(key: &str, args: &[&str]) -> Option<String> {
    use std::os::windows::process::CommandExt;
    let out = Command::new("reg").arg("query").arg(key).args(args).creation_flags(0x0800_0000).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Open a page in the web browser the person has chosen as their default, whatever program .html files open with.
#[cfg(windows)]
fn open_in_default_browser(path: &str) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let prog = ["https", "http"]
        .iter()
        .find_map(|scheme| {
            reg_query(&format!(r"HKCU\Software\Microsoft\Windows\Shell\Associations\UrlAssociations\{scheme}\UserChoice"), &["/v", "ProgId"]).and_then(|o| reg_value(&o))
        })
        .filter(|id| plain_prog_id(id))
        .ok_or("No default web browser is set.")?;
    let command = reg_query(&format!(r"HKCR\{prog}\shell\open\command"), &["/ve"]).and_then(|o| reg_value(&o)).ok_or("The default browser has no way to open a page.")?;
    let line = browser_command_line(&command, &file_url(path));
    Command::new("cmd")
        .raw_arg("/C")
        .raw_arg(format!("\"{line}\""))
        .creation_flags(0x0800_0000)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn read_asset(dir: String, path: String) -> Result<tauri::ipc::Response, String> {
    read_asset_at(Path::new(&dir), &path).map(tauri::ipc::Response::new)
}

// ---- keys that work while another program has the focus
//
// Recording means working in some other program, so starting, pausing and stopping have to work from there. The page names the
// combinations; this registers them with the system and tells the page when one is pressed (a `hotkey` event carrying the id).

#[derive(Deserialize)]
struct HotkeyBinding {
    id: String,
    keys: String,
}

#[derive(Serialize, Debug, PartialEq)]
struct HotkeyResult {
    id: String,
    ok: bool,
    message: String,
}

/// Ids are short plain words, so the page can tell them apart and nothing odd travels in an event.
fn hotkey_id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A combination such as Ctrl+Shift+F9, or the reason it cannot be used.
fn parse_hotkey(keys: &str) -> Result<Shortcut, String> {
    let keys = keys.trim();
    if keys.is_empty() || keys.len() > 64 {
        return Err("Choose a key combination.".into());
    }
    // Something that is not a key combination at all is said so first.
    let shortcut = keys.parse::<Shortcut>().map_err(|_| "That is not a key combination the system understands. Write it like Ctrl+Shift+F9.".to_string())?;
    // A combination with only a plain letter or number would be pressed all the time while typing anywhere.
    let parts: Vec<&str> = keys.split('+').map(str::trim).collect();
    let modifiers = ["ctrl", "control", "commandorcontrol", "cmdorctrl", "alt", "option", "shift", "super", "meta", "cmd", "command", "win", "windows"];
    let has_modifier = parts[..parts.len() - 1].iter().any(|p| modifiers.contains(&p.to_ascii_lowercase().as_str()));
    let last = parts[parts.len() - 1].to_ascii_lowercase();
    let is_function_key = last.len() >= 2 && last.starts_with('f') && last[1..].parse::<u8>().map(|n| (1..=24).contains(&n)).unwrap_or(false);
    if !has_modifier && !is_function_key {
        return Err("Use Ctrl, Alt or Shift with the key, or a function key on its own, so it is not pressed by accident while typing.".into());
    }
    Ok(shortcut)
}

/// Replace every registered key with these. Each binding comes back with whether it worked and, if not, why (another program may already
/// use the combination). Nothing stays registered from before, and a failure of one does not stop the rest.
#[tauri::command]
fn hotkeys_set(app: tauri::AppHandle, bindings: Vec<HotkeyBinding>) -> Result<Vec<HotkeyResult>, String> {
    let keys = app.global_shortcut();
    keys.unregister_all().map_err(|e| e.to_string())?;
    let mut taken: Vec<Shortcut> = Vec::new();
    let mut out = Vec::new();
    for b in bindings.into_iter().take(16) {
        let result = (|| -> Result<(), String> {
            if !hotkey_id_ok(&b.id) {
                return Err("That key has no usable name.".into());
            }
            let shortcut = parse_hotkey(&b.keys)?;
            if taken.contains(&shortcut) {
                return Err("Two of these use the same keys. Give each its own.".into());
            }
            let id = b.id.clone();
            keys.on_shortcut(shortcut, move |app, _shortcut, event| {
                if event.state == ShortcutState::Pressed {
                    let _ = app.emit("hotkey", id.clone());
                }
            })
            .map_err(|_| "Another program already uses those keys. Choose different ones.".to_string())?;
            taken.push(shortcut);
            Ok(())
        })();
        out.push(match result {
            Ok(()) => HotkeyResult { id: b.id, ok: true, message: String::new() },
            Err(message) => HotkeyResult { id: b.id, ok: false, message },
        });
    }
    Ok(out)
}

/// Let go of every key, for example when recording is not in use.
#[tauri::command]
fn hotkeys_clear(app: tauri::AppHandle) -> Result<(), String> {
    app.global_shortcut().unregister_all().map_err(|e| e.to_string())
}

// ---- playing a large video from the project

/// Let the page play files from this project's assets folder directly from disk, with seeking, instead of reading them into memory.
/// The folder must be a project (it has project.json), and only its assets folder is opened up. The page builds the address with
/// `convertFileSrc`. Opening a project adds its folder for the rest of the session; nothing outside a project folder is ever added.
#[tauri::command]
fn allow_project_media(app: tauri::AppHandle, dir: String) -> Result<(), String> {
    let dir = Path::new(&dir);
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    let assets = dir.join("assets");
    if !assets.is_dir() {
        return Ok(()); // nothing to play yet
    }
    let assets = plain_path(assets.canonicalize().map_err(|e| e.to_string())?);
    app.asset_protocol_scope().allow_directory(&assets, true).map_err(|e| e.to_string())
}

// ---- the recordings of a course (OpenScreen)
//
// A recording is a folder `<course>/captures/<name>.capture` that the recorder made. The editing screens read its small JSON files, write
// `edit.json` back into it, and play its videos. Every command here takes the course's folder and the recording's folder NAME, never a path, so
// nothing outside the course's `captures` folder can be reached: a name is one plain folder name ending in `.capture`, a path inside a recording
// is plain names joined by `/`, only `.json` files are read as text, and the only files ever written are `edit.json`, `steps.json` and, once, the kept copy
// of an older edit (`edit-before-take-<n>.json`, which is never written over).

/// The most text read from, or written to, a recording's JSON file. An edit of a long recording is far smaller than this.
const MAX_RECORDING_TEXT: u64 = 8 * 1024 * 1024;

/// The most a take's interaction log may weigh when it is read. The cursor is noted about thirty times a second, so an hour is a few megabytes.
const MAX_INTERACTION_LOG: u64 = 32 * 1024 * 1024;

/// Whether a place inside a recording is a take's interaction log: `takes/take-001/events.jsonl`, and nothing else.
fn is_interaction_log(rel: &Path) -> bool {
    let parts: Vec<&str> = rel.iter().filter_map(|p| p.to_str()).collect();
    parts.len() == 3
        && parts[0] == "takes"
        && parts[1].len() > 5
        && parts[1].starts_with("take-")
        && parts[1][5..].chars().all(|c| c.is_ascii_digit())
        && parts[2] == "events.jsonl"
}

/// A recording's folder name: something, then `.capture`, with no way to name another folder or a drive.
fn recording_name_ok(name: &str) -> bool {
    let named = name.strip_suffix(".capture").is_some_and(|stem| !stem.trim().is_empty());
    named
        && name.chars().count() <= 100
        && !name.contains("..")
        && name.chars().all(|c| !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
}

/// A path inside a recording, as the page writes it: plain names joined by `/` (empty means the recording's own folder).
fn recording_rel(rel: &str) -> Result<PathBuf, String> {
    let mut out = PathBuf::new();
    if rel.is_empty() {
        return Ok(out);
    }
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() > 6 {
        return Err("That is not a place inside a recording.".into());
    }
    for part in parts {
        let plain = !part.is_empty() && part != "." && part != ".." && part.chars().count() <= 100 && part.chars().all(|c| !c.is_control() && !matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'));
        if !plain {
            return Err("That is not a place inside a recording.".into());
        }
        out.push(part);
    }
    Ok(out)
}

/// The folder of one recording of a course, if the course is a project and the recording is really inside its `captures` folder.
fn recording_at(dir: &Path, name: &str) -> Result<PathBuf, String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    if !recording_name_ok(name) {
        return Err("That is not the name of a recording.".into());
    }
    let captures = dir.join("captures");
    let folder = captures.join(name);
    if !folder.join("capture.json").is_file() {
        return Err("That recording was not found in this course's captures folder.".into());
    }
    // A folder that is really a link to somewhere else is not followed out of captures.
    let base = captures.canonicalize().map_err(|e| e.to_string())?;
    let real = folder.canonicalize().map_err(|e| e.to_string())?;
    if !real.starts_with(&base) {
        return Err("That recording is not inside this course's captures folder.".into());
    }
    Ok(plain_path(real))
}

/// The recordings in a course's `captures` folder, by folder name.
fn list_recordings_at(dir: &Path) -> Result<Vec<String>, String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    let Ok(entries) = fs::read_dir(dir.join("captures")) else { return Ok(Vec::new()) };
    let mut out: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().join("capture.json").is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| recording_name_ok(n))
        .collect();
    out.sort();
    out.truncate(500);
    Ok(out)
}

/// The text of a `.json` file inside a recording, or None if there is no such file.
fn read_recording_text_at(dir: &Path, name: &str, rel: &str) -> Result<Option<String>, String> {
    let base = recording_at(dir, name)?;
    let rel = recording_rel(rel)?;
    let log = is_interaction_log(&rel);
    if rel.extension().and_then(|e| e.to_str()) != Some("json") && !log {
        return Err("Only the recording's .json files and its interaction logs can be read as text.".into());
    }
    let file = base.join(rel);
    let Ok(meta) = fs::metadata(&file) else { return Ok(None) };
    if !meta.is_file() {
        return Ok(None);
    }
    if meta.len() > if log { MAX_INTERACTION_LOG } else { MAX_RECORDING_TEXT } {
        return Err("That file is larger than a recording's notes should be.".into());
    }
    fs::read_to_string(&file).map(Some).map_err(|e| format!("Could not read the file: {e}"))
}

/// The names of the folders directly inside a place in a recording.
fn recording_folders_at(dir: &Path, name: &str, rel: &str) -> Result<Vec<String>, String> {
    let base = recording_at(dir, name)?;
    let place = base.join(recording_rel(rel)?);
    let Ok(entries) = fs::read_dir(&place) else { return Ok(Vec::new()) };
    let mut out: Vec<String> = entries.flatten().filter(|e| e.path().is_dir()).filter_map(|e| e.file_name().into_string().ok()).collect();
    out.sort();
    out.truncate(2000);
    Ok(out)
}

/// Whether `text` is something a recording's JSON file may hold: a JSON object, of a sensible size.
fn recording_json_ok(what: &str, text: &str) -> Result<(), String> {
    if text.len() as u64 > MAX_RECORDING_TEXT {
        return Err(format!("That {what} is larger than a {what} should be."));
    }
    if !serde_json::from_str::<serde_json::Value>(text).map(|v| v.is_object()).unwrap_or(false) {
        return Err(format!("The {what} is not in a form that can be saved."));
    }
    Ok(())
}

/// Write one of the two files the editor keeps in a recording, `edit.json` (the edit) or `steps.json` (the steps made from what the author did), and nothing
/// else ever (but for the kept copy of an older edit, below). It has to be a JSON object, and it is put in place whole or not at all.
fn write_recording_json_at(dir: &Path, name: &str, file: &str, what: &str, text: &str) -> Result<(), String> {
    let base = recording_at(dir, name)?;
    if file != "edit.json" && file != "steps.json" {
        return Err("Only the edit and the steps can be saved in a recording.".into());
    }
    recording_json_ok(what, text)?;
    let temp = base.join(format!("{file}.tmp"));
    fs::write(&temp, text).map_err(|e| format!("Could not save the {what}: {e}"))?;
    fs::rename(&temp, base.join(file)).map_err(|e| {
        let _ = fs::remove_file(&temp);
        format!("Could not save the {what}: {e}")
    })
}

/// Write `edit.json` into a recording.
fn write_recording_edit_at(dir: &Path, name: &str, text: &str) -> Result<(), String> {
    write_recording_json_at(dir, name, "edit.json", "edit", text)
}

/// Write `steps.json` into a recording.
fn write_recording_steps_at(dir: &Path, name: &str, text: &str) -> Result<(), String> {
    write_recording_json_at(dir, name, "steps.json", "list of steps", text)
}

/// The name of a kept copy of an older edit: `edit-before-take-` and the number of the take (one to four digits), then `.json`, and nothing else.
fn kept_edit_name_ok(file: &str) -> bool {
    file.strip_prefix("edit-before-take-")
        .and_then(|rest| rest.strip_suffix(".json"))
        .is_some_and(|number| (1..=4).contains(&number.len()) && number.chars().all(|c| c.is_ascii_digit()))
}

/// Keep the edit that a new edit of the newest take is about to replace, as `edit-before-take-<n>.json`, whole or not at all. A copy that is already there is
/// never written over, since that would lose the older edit it holds. The same text again is fine: it is what a save that stopped half way asks for when tried again.
fn keep_recording_edit_at(dir: &Path, name: &str, file: &str, text: &str) -> Result<(), String> {
    let base = recording_at(dir, name)?;
    if !kept_edit_name_ok(file) {
        return Err("Only the edit that a new edit replaces can be kept in a recording.".into());
    }
    recording_json_ok("edit", text)?;
    let target = base.join(file);
    if target.exists() {
        return if fs::read_to_string(&target).is_ok_and(|old| old == text) { Ok(()) } else { Err(format!("{file} is already in this recording, and it is not written over.")) };
    }
    let temp = base.join(format!("{file}.tmp"));
    fs::write(&temp, text).map_err(|e| format!("Could not keep the edit: {e}"))?;
    fs::rename(&temp, &target).map_err(|e| {
        let _ = fs::remove_file(&temp);
        format!("Could not keep the edit: {e}")
    })
}

/// The recordings in this course, by folder name.
#[tauri::command]
fn list_recordings(dir: String) -> Result<Vec<String>, String> {
    list_recordings_at(Path::new(&dir))
}

/// The text of a `.json` file inside a recording (`capture.json`, `edit.json`, a take's `take.json`), or null if there is none.
#[tauri::command]
fn recording_read(dir: String, name: String, rel: String) -> Result<Option<String>, String> {
    read_recording_text_at(Path::new(&dir), &name, &rel)
}

/// The folders directly inside a place in a recording.
#[tauri::command]
fn recording_folders(dir: String, name: String, rel: String) -> Result<Vec<String>, String> {
    recording_folders_at(Path::new(&dir), &name, &rel)
}

/// Save the edit of a recording as its `edit.json`.
#[tauri::command]
fn recording_write_edit(dir: String, name: String, text: String) -> Result<(), String> {
    write_recording_edit_at(Path::new(&dir), &name, &text)
}

/// Save the steps made from a recording as its `steps.json`.
#[tauri::command]
fn recording_write_steps(dir: String, name: String, text: String) -> Result<(), String> {
    write_recording_steps_at(Path::new(&dir), &name, &text)
}

/// Keep the saved edit of a recording as `edit-before-take-<n>.json` before a new edit of the newest take replaces it. Never writes over a different copy.
#[tauri::command]
fn recording_keep_edit(dir: String, name: String, file: String, text: String) -> Result<(), String> {
    keep_recording_edit_at(Path::new(&dir), &name, &file, &text)
}

/// Let the page play the videos and sounds of one recording straight from disk, with seeking. Only that recording's `takes` folder is opened up, for
/// the rest of the session, and only after the recording has been found inside the course's `captures` folder.
#[tauri::command]
fn allow_recording_media(app: tauri::AppHandle, dir: String, name: String) -> Result<(), String> {
    let takes = recording_at(Path::new(&dir), &name)?.join("takes");
    if !takes.is_dir() {
        return Ok(());
    }
    app.asset_protocol_scope().allow_directory(&takes, true).map_err(|e| e.to_string())
}

// ---- captions
//
// A course keeps its captions as WebVTT files in assets/captions. The page decides what the words are; these commands only read and write the files
// safely: one plain name under assets/captions, text only, never larger than a caption file should be, and put in place whole or not at all.

const MAX_CAPTION_FILE: u64 = 5 * 1024 * 1024;

/// A caption file's name: one plain name ending in `.vtt`, nothing that climbs out of the folder.
fn caption_name_ok(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".vtt") else { return false };
    !stem.is_empty()
        && !stem.starts_with('.')
        && name.chars().count() <= 100
        && !name.contains("..")
        && name.chars().all(|c| !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
}

/// Where a caption file is, from the path the page keeps (`assets/captions/<name>.vtt`), if the course is a project and the path is really that.
fn captions_path_at(dir: &Path, rel: &str) -> Result<PathBuf, String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    let name = rel.strip_prefix("assets/captions/").unwrap_or("");
    if !caption_name_ok(name) {
        return Err("That is not the path of a caption file in this course.".into());
    }
    Ok(dir.join("assets").join("captions").join(name))
}

fn read_caption_text(file: &Path) -> Result<String, String> {
    let meta = fs::metadata(file).map_err(|e| format!("Could not read the caption file: {e}"))?;
    if !meta.is_file() {
        return Err("That is not a file.".into());
    }
    if meta.len() > MAX_CAPTION_FILE {
        return Err(format!("That caption file is larger than {} MB.", MAX_CAPTION_FILE / (1024 * 1024)));
    }
    let bytes = fs::read(file).map_err(|e| format!("Could not read the caption file: {e}"))?;
    String::from_utf8(bytes).map_err(|_| "That caption file is not saved as UTF-8 text. Open it in Notepad, choose Save As, and set Encoding to UTF-8.".to_string())
}

/// The text of a caption file already in the course, or None if there is no such file.
fn read_captions_at(dir: &Path, rel: &str) -> Result<Option<String>, String> {
    let file = captions_path_at(dir, rel)?;
    if !file.is_file() {
        return Ok(None);
    }
    read_caption_text(&file).map(Some)
}

/// The text of a caption file the author picked from anywhere (`.vtt` or `.srt`), to be read and turned into captions. Nothing is copied or kept.
fn read_caption_source_at(source: &Path) -> Result<String, String> {
    let ext = source.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default();
    if ext != "vtt" && ext != "srt" {
        return Err("Caption files must be .vtt or .srt files.".into());
    }
    read_caption_text(source)
}

/// Save captions as a WebVTT file in the course. With `existing` (the path of a caption file already in the course) that file is replaced; otherwise a
/// new file is made from `name_hint`, and nothing already there is overwritten. Returns the course-relative path.
fn write_captions_at(dir: &Path, name_hint: &str, existing: Option<&str>, text: &str) -> Result<String, String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    if text.len() as u64 > MAX_CAPTION_FILE {
        return Err(format!("Those captions are larger than {} MB.", MAX_CAPTION_FILE / (1024 * 1024)));
    }
    if !text.starts_with("WEBVTT") {
        return Err("The captions are not in the WebVTT form (the first line has to be WEBVTT).".into());
    }
    let folder = dir.join("assets").join("captions");
    let target = match existing {
        Some(rel) if captions_path_at(dir, rel)?.is_file() => captions_path_at(dir, rel)?,
        _ => {
            fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
            folder.join(unique_name(&folder, &safe_stem(name_hint, "captions"), "vtt"))
        }
    };
    let temp = target.with_extension("vtt.tmp");
    fs::write(&temp, text).map_err(|e| format!("Could not save the captions: {e}"))?;
    fs::rename(&temp, &target).map_err(|e| {
        let _ = fs::remove_file(&temp);
        format!("Could not save the captions: {e}")
    })?;
    let name = target.file_name().and_then(|n| n.to_str()).unwrap_or("captions.vtt");
    Ok(format!("assets/captions/{name}"))
}

/// The text of a caption file in this course (`assets/captions/<name>.vtt`), or null if there is none.
#[tauri::command]
fn captions_read(dir: String, rel: String) -> Result<Option<String>, String> {
    read_captions_at(Path::new(&dir), &rel)
}

/// The text of a `.vtt` or `.srt` file the author chose, to read it into the captions dialog.
#[tauri::command]
fn caption_source_read(source: String) -> Result<String, String> {
    read_caption_source_at(Path::new(&source))
}

/// Save WebVTT captions in the course and return their path.
#[tauri::command]
fn captions_write(dir: String, name_hint: String, existing: Option<String>, text: String) -> Result<String, String> {
    write_captions_at(Path::new(&dir), &name_hint, existing.as_deref(), &text)
}

// ---- questions from a spreadsheet
//
// An author saves their table of questions as a CSV (or text) file and chooses it. The editor reads it in the web layer (questionimport.ts); all
// the Rust side does is hand over the words, whatever way Excel saved them, and write the blank template the author can start from.

const MAX_QUESTION_FILE: u64 = 2 * 1024 * 1024;

/// What a spreadsheet program may have saved a table as: UTF-8 (with or without a byte order mark), UTF-16 (Excel's "Unicode Text"), or the
/// Windows Western code page that Excel's plain "CSV (Comma delimited)" uses. UTF-8 is tried first, so a file that is valid UTF-8 is never misread.
fn decode_table_text(bytes: &[u8]) -> String {
    const CP1252: [char; 32] = [
        '\u{20AC}', '\u{81}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}', '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{8D}', '\u{017D}', '\u{8F}',
        '\u{90}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{9D}', '\u{017E}', '\u{0178}',
    ];
    let units = |b: &[u8], little: bool| -> Vec<u16> { b.chunks_exact(2).map(|p| if little { u16::from_le_bytes([p[0], p[1]]) } else { u16::from_be_bytes([p[0], p[1]]) }).collect() };
    let text = if bytes.starts_with(&[0xFF, 0xFE]) {
        String::from_utf16_lossy(&units(&bytes[2..], true))
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        String::from_utf16_lossy(&units(&bytes[2..], false))
    } else {
        match std::str::from_utf8(bytes) {
            Ok(s) => s.to_string(),
            Err(_) => bytes.iter().map(|&b| if (0x80..=0x9F).contains(&b) { CP1252[(b - 0x80) as usize] } else { b as char }).collect(),
        }
    };
    text.trim_start_matches('\u{FEFF}').to_string()
}

/// The words of a table of questions the author chose from anywhere (`.csv`, `.tsv` or `.txt`). Nothing is copied or kept.
fn read_question_file_at(source: &Path) -> Result<String, String> {
    let ext = source.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default();
    if ext != "csv" && ext != "tsv" && ext != "txt" {
        return Err("A table of questions has to be saved as a .csv file. In Excel, choose Save As, then CSV UTF-8 (Comma delimited).".into());
    }
    let meta = fs::metadata(source).map_err(|e| format!("Could not read that file: {e}"))?;
    if !meta.is_file() {
        return Err("That is not a file.".into());
    }
    if meta.len() > MAX_QUESTION_FILE {
        return Err(format!("That file is larger than {} MB, which is far more than a table of questions needs.", MAX_QUESTION_FILE / (1024 * 1024)));
    }
    let bytes = fs::read(source).map_err(|e| format!("Could not read that file: {e}"))?;
    Ok(decode_table_text(&bytes))
}

/// Write the blank table of questions (made by the editor) to a place the author chose. UTF-8 with a byte order mark, so Excel shows accented
/// letters properly. Only a `.csv` file of a sensible size is written.
fn write_question_template_at(dest: &Path, text: &str) -> Result<(), String> {
    let ext = dest.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default();
    if ext != "csv" {
        return Err("The template is saved as a .csv file.".into());
    }
    // The table of questions, or the table for a quiz board (which names the category and the value first).
    if text.len() > 100 * 1024 || !(text.starts_with("Type,Question") || text.starts_with("Category,Value,Type,Question")) {
        return Err("That is not the template.".into());
    }
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(text.as_bytes());
    fs::write(dest, bytes).map_err(|e| format!("Could not save the template: {e}"))
}

const MAX_QTI_FILE: u64 = 60 * 1024 * 1024;

/// The bytes of a QTI file the author chose from anywhere (`.xml`, `.zip` or `.qti`). Nothing is copied or kept; the editor reads the questions from the bytes.
fn read_qti_file_at(source: &Path) -> Result<Vec<u8>, String> {
    let ext = source.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default();
    if ext != "xml" && ext != "zip" && ext != "qti" {
        return Err("A QTI file ends in .xml, .zip or .qti. A learning system's export of questions is usually a .zip file.".into());
    }
    let meta = fs::metadata(source).map_err(|e| format!("Could not read that file: {e}"))?;
    if !meta.is_file() {
        return Err("That is not a file.".into());
    }
    if meta.len() > MAX_QTI_FILE {
        return Err(format!("That file is larger than {} MB, which is far more than a set of questions needs.", MAX_QTI_FILE / (1024 * 1024)));
    }
    fs::read(source).map_err(|e| format!("Could not read that file: {e}"))
}

/// The file the author chose with the question-file chooser, the last time they did. The two commands below that read a question file read only this one, so the
/// page cannot make them read some other file on the computer: the path has to be one the chooser, which the author has to click through, handed over.
static PICKED_QUESTION_FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

fn remember_picked_question_file(path: &Path) {
    if let Ok(mut picked) = PICKED_QUESTION_FILE.lock() {
        *picked = Some(path.to_path_buf());
    }
}

/// `source` as a file the chooser returned (the same place, however it is spelled), or a refusal in words.
fn picked_question_file(source: &str) -> Result<PathBuf, String> {
    let picked = PICKED_QUESTION_FILE.lock().ok().and_then(|p| p.clone());
    match picked {
        Some(p) if matches!((Path::new(source).canonicalize(), p.canonicalize()), (Ok(a), Ok(b)) if a == b) => Ok(p),
        _ => Err("Choose the file with the file chooser first. The editor reads only the file that was chosen.".into()),
    }
}

/// Ask the author for a table of questions or a QTI file with the system's file chooser, and remember the answer so it can be read.
#[tauri::command]
async fn pick_question_file(app: tauri::AppHandle) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    let picked = app
        .dialog()
        .file()
        .set_title("Choose a table of questions")
        .add_filter("Questions: a table (CSV) or a QTI file", &["csv", "tsv", "txt", "xml", "zip", "qti"])
        .add_filter("Tables of questions (CSV)", &["csv", "tsv", "txt"])
        .add_filter("QTI files", &["xml", "zip", "qti"])
        .blocking_pick_file();
    let Some(picked) = picked else { return Ok(None) };
    let path = picked.into_path().map_err(|e| e.to_string())?;
    remember_picked_question_file(&path);
    Ok(Some(path.to_string_lossy().into_owned()))
}

/// For automated tests of the real app only (`window.__openstageTestPick`, docs/editor.md): stands in for the chooser. A build made for other people refuses it.
#[tauri::command]
fn test_pick_question_file(path: String) -> Result<(), String> {
    if !presenter::dev_route_built() {
        return Err("This editor does not take a file from a test.".into());
    }
    remember_picked_question_file(Path::new(&path));
    Ok(())
}

#[tauri::command]
fn qti_file_read(source: String) -> Result<tauri::ipc::Response, String> {
    read_qti_file_at(&picked_question_file(&source)?).map(tauri::ipc::Response::new)
}

#[tauri::command]
fn question_file_read(source: String) -> Result<String, String> {
    read_question_file_at(&picked_question_file(&source)?)
}

#[tauri::command]
fn question_template_write(dest: String, text: String) -> Result<(), String> {
    write_question_template_at(Path::new(&dest), &text)
}

// ---- the Capture recorder
//
// OpenStage Capture is a separate program that the editor starts and talks to (see stream.rs). Nothing here records anything.

const NO_CAPTURE: &str = "The recorder is not installed on this computer. OpenStage Capture is a separate program: put openstage-capture.exe in the same folder as the editor, or set OPENSTAGE_CAPTURE to its full path, then open OpenStage Author again.";

/// Where the recorder is: OPENSTAGE_CAPTURE if it is set, otherwise beside the editor, or, in a build that looks upward (LOOK_UPWARD), in the
/// repository's usual build folders, found the way the other helpers are. The Err is a message for the author.
fn capture_program_in(setting: Option<&str>, starts: &[PathBuf]) -> Result<PathBuf, String> {
    if let Some(p) = setting.map(str::trim).filter(|p| !p.is_empty()) {
        let path = PathBuf::from(p);
        return if path.is_file() {
            Ok(path)
        } else {
            Err(format!("OPENSTAGE_CAPTURE is set to {}, but there is no program there. Set it to the full path of openstage-capture.exe, or remove it so the editor looks beside itself.", path.display()))
        };
    }
    let name = if cfg!(windows) { "openstage-capture.exe" } else { "openstage-capture" };
    for rel in [name.to_string(), format!("capture/target/release/{name}"), format!("target/release/{name}")] {
        if let Some(found) = find_in(starts, &rel) {
            return Ok(plain_path(found));
        }
    }
    Err(NO_CAPTURE.into())
}

fn capture_program() -> Result<PathBuf, String> {
    let starts = search_starts();
    capture_program_in(std::env::var("OPENSTAGE_CAPTURE").ok().as_deref(), &starts)
}

/// Whether the recorder can be found: its path if so, or a message that says what to do.
#[tauri::command]
fn capture_check() -> Result<String, String> {
    capture_program().map(|p| p.to_string_lossy().into_owned())
}

/// Start the recorder. Each line it prints reaches the page as a `stream-line` event, and its end as a `stream-exit` event.
#[tauri::command]
fn stream_start(app: tauri::AppHandle, args: Vec<String>) -> Result<(), String> {
    if args.len() > 32 || args.iter().any(|a| a.len() > 2000 || a.contains('\0')) {
        return Err("Those are not options the recorder can be started with.".into());
    }
    let program = capture_program()?;
    let for_lines = app.clone();
    stream::start(
        &program,
        &args,
        move |line| {
            let _ = for_lines.emit("stream-line", line);
        },
        move |exit| {
            let _ = app.emit("stream-exit", exit);
        },
    )
}

/// Send the recorder one command: one short line of JSON.
#[tauri::command]
fn stream_send(line: String) -> Result<(), String> {
    stream::send(&line)
}

/// The page says the recorder paused or resumed, so a publish or preview knows whether it may run.
#[tauri::command]
fn stream_set_paused(paused: bool) {
    stream::set_paused(paused)
}

#[tauri::command]
fn stream_state() -> stream::State {
    stream::state()
}

/// Stop the recorder: ask it to finish and print its result, give it ten seconds, and only then end it. Returns whether a recording was running.
#[tauri::command]
async fn stream_stop(stop_line: Option<String>) -> Result<bool, String> {
    let line = stop_line.unwrap_or_else(|| stream::DEFAULT_STOP_LINE.to_string());
    tauri::async_runtime::spawn_blocking(move || stream::stop(&line, stream::STOP_GRACE))
        .await
        .map_err(|e| e.to_string())?
}

// ---- speech recognition (story D3: captions from a recorded voice)
//
// The recogniser is a separate program, whisper.cpp's whisper-cli, that this starts and reads the answer of (see speech.rs). The page reads the sound of a video into a plain
// WAV file and hands it over; the models are downloaded only when the author presses the button, from one address written in speech.rs, and checked.

/// Where the recogniser is: OPENSTAGE_WHISPER if it is set, otherwise the `speech` folder beside the editor, or, in a build that looks upward (LOOK_UPWARD), in
/// the repository, found the way the other helpers are.
/// The Err is a message for the author.
fn speech_program_in(setting: Option<&str>, starts: &[PathBuf]) -> Result<PathBuf, String> {
    if let Some(p) = setting.map(str::trim).filter(|p| !p.is_empty()) {
        let path = PathBuf::from(p);
        return if path.is_file() {
            Ok(path)
        } else {
            Err(format!("OPENSTAGE_WHISPER is set to {}, but there is no program there. Set it to the full path of whisper-cli.exe, or remove it so the editor looks in the speech folder.", path.display()))
        };
    }
    let name = if cfg!(windows) { "whisper-cli.exe" } else { "whisper-cli" };
    for rel in [format!("speech/{name}"), name.to_string()] {
        if let Some(found) = find_in(starts, &rel) {
            return Ok(plain_path(found));
        }
    }
    Err(speech::NO_RECOGNISER.into())
}

fn speech_program() -> Result<PathBuf, String> {
    let starts = search_starts();
    speech_program_in(std::env::var("OPENSTAGE_WHISPER").ok().as_deref(), &starts)
}

/// Where the speech models are kept, never in a course: `%ProgramData%\Voice Models\speech`, the folder the suite's apps share, when it can be used
/// (with `make`, it is made when it is not there yet), and the editor's own folder, where they were kept before (voice_models.rs).
fn speech_models_dirs(app: &tauri::AppHandle, make: bool) -> Result<speech::Folders, String> {
    let own = app.path().app_local_data_dir().map_err(|e| e.to_string())?.join("speech-models");
    Ok(speech::Folders { shared: voice_models::folder(voice_models::SPEECH, make), own })
}

/// The folder the sound being listened to is kept in for as long as it takes.
fn speech_temp_dir() -> PathBuf {
    work_dir().join("openstage-speech")
}

static SPEECH_DOWNLOADING: AtomicBool = AtomicBool::new(false);
static SPEECH_DOWNLOAD_CANCELLED: AtomicBool = AtomicBool::new(false);

/// Whether the recogniser is there and which models are downloaded, as JSON for the page.
#[tauri::command]
fn speech_status(app: tauri::AppHandle) -> Result<String, String> {
    let folders = speech_models_dirs(&app, false)?;
    serde_json::to_string(&speech::status(speech_program(), &folders)).map_err(|e| e.to_string())
}

/// Download a model the author asked for. Progress reaches the page as `speech-download` events ({ id, done, total }). Only a model in the table in speech.rs can be asked for, and
/// it is fetched from the address written there, not from anything the page says.
#[tauri::command]
async fn speech_download(app: tauri::AppHandle, id: String) -> Result<(), String> {
    let spec = speech::model(&id).ok_or("That is not a speech model OpenStage knows.")?;
    let folder = speech_models_dirs(&app, true)?.download_to().to_path_buf();
    if SPEECH_DOWNLOADING.swap(true, Ordering::SeqCst) {
        return Err("A model is already being downloaded.".into());
    }
    SPEECH_DOWNLOAD_CANCELLED.store(false, Ordering::SeqCst);
    let result = tauri::async_runtime::spawn_blocking(move || {
        let model_id = spec.id;
        speech::download(&folder, spec, spec.url, &SPEECH_DOWNLOAD_CANCELLED, &mut |done, total| {
            let _ = app.emit("speech-download", serde_json::json!({ "id": model_id, "done": done, "total": total }));
        })
    })
    .await
    .map_err(|e| e.to_string());
    SPEECH_DOWNLOADING.store(false, Ordering::SeqCst);
    result?
}

/// Keep the sound the page made (a 16 kHz mono 16-bit WAV, sent as the raw body of the request, so a long clip is not turned into text on the way). Returns the name to listen to it by.
#[tauri::command]
fn speech_audio_put(request: tauri::ipc::Request<'_>) -> Result<String, String> {
    let tauri::ipc::InvokeBody::Raw(bytes) = request.body() else {
        return Err("The sound could not be passed to the recogniser: the window did not send it as bytes.".into());
    };
    speech::check_wav(bytes)?;
    let dir = speech_temp_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("Could not make a place to keep the sound: {e}"))?;
    // Sounds left by a run that was cut short are cleared away after a day.
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).map(|age| age > Duration::from_secs(24 * 3600)).unwrap_or(false);
            if old {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let name = format!("speech-{}-{stamp}.wav", std::process::id());
    fs::write(dir.join(&name), bytes).map_err(|e| format!("Could not keep the sound: {e}"))?;
    Ok(name)
}

/// Let go of a sound that was kept.
#[tauri::command]
fn speech_drop(audio: String) {
    if speech::audio_name_ok(&audio) {
        let dir = speech_temp_dir();
        let _ = fs::remove_file(dir.join(&audio));
        let _ = fs::remove_file(dir.join(audio.trim_end_matches(".wav")).with_extension("json"));
    }
}

/// Listen to a sound that was kept and return the recogniser's answer (its full JSON). Progress reaches the page as `speech-progress` events (a percent). It takes the one job
/// slot, so it does not run beside a preview, a publish, or an unpaused recording, and Cancel stops it.
#[tauri::command]
async fn speech_listen(app: tauri::AppHandle, audio: String, model: String, hint: String) -> Result<String, String> {
    if !speech::audio_name_ok(&audio) {
        return Err("That is not a sound that was kept for listening.".into());
    }
    let spec = speech::model(&model).ok_or("That is not a speech model OpenStage knows.")?;
    let program = speech_program()?;
    let Some(model_file) = speech_models_dirs(&app, false)?.find(spec) else {
        return Err(format!("The speech model {} is not downloaded yet.", spec.id));
    };
    let wav = speech_temp_dir().join(&audio);
    if !wav.is_file() {
        return Err("The sound to listen to is not there any more. Try again.".into());
    }
    tauri::async_runtime::spawn_blocking(move || -> Result<String, String> {
        let _slot = JobSlot::take()?;
        let out_base = speech_temp_dir().join(audio.trim_end_matches(".wav"));
        let args = speech::listen_args(&model_file, &wav, &out_base, spec.id, &hint, speech::threads());
        let mut cmd = Command::new(&program);
        cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        if let Some(dir) = program.parent() {
            cmd.current_dir(dir);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // no console window flashing up
        }
        own_group(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("The speech recogniser could not be started: {e}"))?;
        *job_pid() = Some(child.id());
        if JOB_CANCELLED.load(Ordering::SeqCst) {
            kill_tree(child.id()); // cancelled in the instant before it started
        }
        let stderr = child.stderr.take();
        let events = app.clone();
        let reader = std::thread::spawn(move || {
            let mut tail: Vec<String> = Vec::new();
            if let Some(mut s) = stderr {
                let mut pending: Vec<u8> = Vec::new();
                let mut buf = [0u8; 4096];
                while let Ok(n) = s.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    for &b in &buf[..n] {
                        if b == b'\n' || b == b'\r' {
                            let line = String::from_utf8_lossy(&pending).trim().to_string();
                            pending.clear();
                            if line.is_empty() {
                                continue;
                            }
                            if let Some(p) = speech::progress_of(&line) {
                                let _ = events.emit("speech-progress", p);
                            } else {
                                tail.push(line);
                                if tail.len() > 12 {
                                    tail.remove(0);
                                }
                            }
                        } else {
                            pending.push(b);
                        }
                    }
                }
            }
            tail
        });
        let status = child.wait().map_err(|e| e.to_string());
        let tail = reader.join().unwrap_or_default();
        *job_pid() = None;
        let json_path = out_base.with_extension("json");
        let finish = |outcome: Result<String, String>| {
            let _ = fs::remove_file(&json_path);
            outcome
        };
        if JOB_CANCELLED.swap(false, Ordering::SeqCst) {
            return finish(Err("Listening was stopped.".into()));
        }
        let status = status?;
        if !status.success() {
            let said = tail.iter().rev().take(3).rev().cloned().collect::<Vec<_>>().join(" ");
            return finish(Err(format!("The speech recogniser stopped with an error.{}", if said.is_empty() { String::new() } else { format!(" It said: {said}") })));
        }
        let text = match fs::metadata(&json_path) {
            Ok(m) if m.len() <= 128 * 1024 * 1024 => fs::read_to_string(&json_path).map_err(|e| format!("Could not read what the recogniser heard: {e}")),
            Ok(_) => Err("What the recogniser heard is too large to use.".to_string()),
            Err(_) => Err("The speech recogniser finished but wrote nothing.".to_string()),
        };
        finish(text)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Stop a download or a listening that is going on. Returns whether there was one.
#[tauri::command]
fn speech_cancel() -> bool {
    let downloading = SPEECH_DOWNLOADING.load(Ordering::SeqCst);
    if downloading {
        SPEECH_DOWNLOAD_CANCELLED.store(true, Ordering::SeqCst);
    }
    cancel_job_now() || downloading
}

/// The bytes of a video or audio file in the course's assets, so the page can decode its sound. One plain file name directly in assets/video or assets/audio, of a kind a course
/// holds, and no larger than the course would take. Sent back raw, not as text.
fn read_media_at(dir: &Path, rel: &str) -> Result<Vec<u8>, String> {
    if !dir.join("project.json").is_file() {
        return Err("That folder is not an OpenStage project.".into());
    }
    let parts: Vec<&str> = rel.split('/').collect();
    let (kind, name) = match parts.as_slice() {
        ["assets", "video", name] => ("video", *name),
        ["assets", "audio", name] => ("audio", *name),
        _ => return Err("That file is not a video or sound in the course's assets.".into()),
    };
    let k = asset_kind(kind)?;
    let ext = name.rsplit('.').next().map(|e| e.to_ascii_lowercase()).unwrap_or_default();
    if name.starts_with('.') || name.contains(['\\', ':']) || name.contains("..") || !k.exts.contains(&ext.as_str()) {
        return Err("That file is not a video or sound in the course's assets.".into());
    }
    let path = dir.join("assets").join(k.folder).join(name);
    let size = fs::metadata(&path).map_err(|_| format!("{rel} is not in the course."))?.len();
    if size > k.max + 100 * 1024 * 1024 {
        return Err("That file is too large to listen to.".into());
    }
    fs::read(&path).map_err(|e| format!("Could not read {rel}: {e}"))
}

#[tauri::command]
fn read_media_bytes(dir: String, path: String) -> Result<tauri::ipc::Response, String> {
    read_media_at(Path::new(&dir), &path).map(tauri::ipc::Response::new)
}

/// The file `file` in the folder `folder` beside the program, if it is there: where an installed OpenStage Author keeps the Python and Node that travel with it.
fn bundled_helper_in(exe_dir: &Path, folder: &str, file: &str) -> Option<PathBuf> {
    let path = exe_dir.join(folder).join(file);
    path.is_file().then_some(path)
}

/// An installed OpenStage Author carries its own Python and Node (the `python` and `node` folders beside the program), so nothing has to be installed first. They are used
/// unless the author has named others with OPENSTAGE_PYTHON or OPENSTAGE_NODE. Run from the repository there are no such folders, and the ones on the PATH are used as before.
fn use_bundled_helpers() {
    let Some(dir) = program_folder() else { return };
    for (setting, folder, file) in [("OPENSTAGE_PYTHON", "python", PYTHON_PROGRAM), ("OPENSTAGE_NODE", "node", NODE_PROGRAM)] {
        if std::env::var_os(setting).is_none() {
            if let Some(path) = bundled_helper_in(&dir, folder, file) {
                std::env::set_var(setting, path);
            }
        }
    }
}

pub fn run() {
    use_bundled_helpers();
    tauri::Builder::default()
        .setup(|app| {
            if let Ok(dir) = app.path().app_local_data_dir() {
                // The Python that travels with the editor keeps its compiled copies of modules in the editor's data folder, not in its own, so nothing is written into the install folder that the uninstaller does not know of.
                if bundled_python().is_some() && std::env::var_os("PYTHONPYCACHEPREFIX").is_none() {
                    std::env::set_var("PYTHONPYCACHEPREFIX", dir.join("pycache"));
                }
                let _ = DATA_DIR.set(dir);
                // The recorder makes its throwaway warm-up file here too.
                std::env::set_var("OPENSTAGE_WORK_DIR", work_dir());
                std::thread::spawn(|| sweep_leftovers(&work_dir(), &std::env::temp_dir(), std::time::SystemTime::now()));
            }
            Ok(())
        })
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .invoke_handler(tauri::generate_handler![presenter::presenter_addon, presenter::presenter_ask, presenter::presenter_mouth_track, presenter::save_presenter_clip, presenter::narration_cues, open_project, save_files, import_image, save_deck_picture, import_asset, list_assets, delete_asset, http_get, download_asset, read_settings, write_settings, create_project, migrate_project, translation_export, translation_import, validate, preview_project, publish_project, cancel_job, open_in_browser, narration_engine, narration_cache, read_narration_audio, reuse_narration_audio, about_info, check_for_updates, mcp_info, examples_folder, examples_list, copy_example, example_copy, copy_project, packs_list, packs_folder, pack_install, pack_remove, pack_picture_url, pack_use_picture, set_read, set_use_asset, set_discard, set_make, engine_status, engine_install, engine_remove, delete_narration_audio, make_narration, ai_plugins, ai_plugins_folder, ai_service, ai_make, voice_sample, read_asset, read_asset_url, capture_check, stream_start, stream_send, stream_set_paused, stream_state, stream_stop, hotkeys_set, hotkeys_clear, allow_project_media, list_recordings, recording_read, recording_folders, recording_write_edit, recording_write_steps, recording_keep_edit, save_step_picture, allow_recording_media, captions_read, captions_write, caption_source_read, question_file_read, qti_file_read, pick_question_file, test_pick_question_file, question_template_write, speech_status, speech_download, speech_audio_put, speech_drop, speech_listen, speech_cancel, read_media_bytes])
        .on_window_event(|window, event| {
            // If the window is gone, a recording must not carry on with nothing to command it, and the keys are let go.
            if let tauri::WindowEvent::Destroyed = event {
                let _ = window.app_handle().global_shortcut().unregister_all();
                stream::shutdown();
            }
        })
        .build(tauri::generate_context!())
        .expect("error while running the OpenStage Author editor")
        .run(|_app, event| {
            if let tauri::RunEvent::Exit = event {
                remove_own_work(&work_dir(), std::process::id());
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_example_folders_can_be_named() {
        for good in ["minimal.osproj", "question-types.osproj", "a1.osproj"] {
            assert!(is_example_name(good), "{good}");
        }
        for bad in [".osproj", "minimal", "Minimal.osproj", "../minimal.osproj", "a/b.osproj", "a\\b.osproj", "a b.osproj", "minimal.osproj.zip"] {
            assert!(!is_example_name(bad), "{bad}");
        }
    }

    #[test]
    fn examples_are_listed_with_their_titles_and_slides_and_copied_into_an_empty_folder_only() {
        let root = std::env::temp_dir().join(format!("openstage-test-examples-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let examples = root.join("examples");
        let one = examples.join("one.osproj");
        fs::create_dir_all(one.join("slides")).unwrap();
        fs::create_dir_all(one.join("assets/images")).unwrap();
        fs::create_dir_all(one.join(".openstage-backup")).unwrap();
        fs::write(one.join("project.json"), r#"{ "meta": { "title": "One" }, "scenes": [ { "slides": ["s1", "s2", "s1"] }, { "slides": ["s3"] } ] }"#).unwrap();
        fs::write(one.join("slides/s1.json"), "{}").unwrap();
        fs::write(one.join("assets/images/a.png"), [1u8, 2, 3]).unwrap();
        fs::write(one.join(".openstage-backup/old.json"), "{}").unwrap();
        fs::create_dir_all(examples.join("not-a-project.osproj")).unwrap();
        fs::create_dir_all(examples.join("plugins")).unwrap();

        assert_eq!(list_examples_in(&examples), vec![ExampleInfo { name: "one.osproj".into(), title: "One".into(), slides: 3 }]);

        let copy = root.join("mine");
        copy_example_from(&examples, "one.osproj", &copy).unwrap();
        assert!(copy.join("project.json").is_file());
        assert!(copy.join("slides/s1.json").is_file());
        assert_eq!(fs::read(copy.join("assets/images/a.png")).unwrap(), vec![1u8, 2, 3]);
        assert!(!copy.join(".openstage-backup").exists(), "an update's backup is not copied");

        let again = copy_example_from(&examples, "one.osproj", &copy).unwrap_err();
        assert!(again.contains("not empty"), "{again}");
        assert!(copy_example_from(&examples, "../one.osproj", &root.join("x")).is_err());
        assert!(copy_example_from(&examples, "missing.osproj", &root.join("y")).unwrap_err().contains("did not come"));
        assert!(!root.join("y").exists(), "nothing is made for an example that is not there");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn opening_an_example_makes_one_copy_in_documents_and_opens_the_same_copy_after() {
        let root = std::env::temp_dir().join(format!("openstage-test-example-copy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let examples = root.join("examples");
        fs::create_dir_all(examples.join("one.osproj").join("slides")).unwrap();
        fs::write(examples.join("one.osproj").join("project.json"), r#"{ "meta": { "title": "One" } }"#).unwrap();
        let documents = root.join("Documents");

        let (dir, existed) = example_copy_in(&examples, &documents, "one.osproj").unwrap();
        assert_eq!(dir, documents.join("OpenStage Examples").join("one.osproj"));
        assert!(!existed && dir.join("project.json").is_file(), "the first time, a copy is made");
        fs::write(dir.join("project.json"), r#"{ "meta": { "title": "Mine now" } }"#).unwrap();
        let (again, existed) = example_copy_in(&examples, &documents, "one.osproj").unwrap();
        assert_eq!(again, dir);
        assert!(existed, "after that, the same copy");
        assert!(fs::read_to_string(again.join("project.json")).unwrap().contains("Mine now"), "with the author's changes kept");
        assert!(fs::read_to_string(examples.join("one.osproj").join("project.json")).unwrap().contains("\"One\""), "and the example itself untouched");

        // A folder of that name that holds something else is left alone; the copy goes in the next free name.
        let other = root.join("Documents2");
        fs::create_dir_all(other.join("OpenStage Examples").join("one.osproj")).unwrap();
        fs::write(other.join("OpenStage Examples").join("one.osproj").join("notes.txt"), "mine").unwrap();
        let (dir2, existed2) = example_copy_in(&examples, &other, "one.osproj").unwrap();
        assert_eq!(dir2, other.join("OpenStage Examples").join("one-2.osproj"));
        assert!(!existed2);
        assert_eq!(fs::read_to_string(other.join("OpenStage Examples").join("one.osproj").join("notes.txt")).unwrap(), "mine");

        assert!(example_copy_in(&examples, &documents, "../one.osproj").is_err(), "only an example's own name");
        assert!(example_copy_in(&examples, &documents, "missing.osproj").unwrap_err().contains("did not come"));
        let _ = fs::remove_dir_all(&root);
    }

    fn temp_project(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("openstage-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("slides")).unwrap();
        fs::write(
            dir.join("project.json"),
            "{\n  \"scenes\": [ { \"slides\": [\"slide-001\", \"slide-missing\", \"slide-001\"] } ]\n}\n",
        )
        .unwrap();
        fs::write(dir.join("slides/slide-001.json"), "{ \"id\": \"slide-001\" }").unwrap();
        dir
    }

    #[test]
    fn only_project_files_are_writable_paths() {
        assert!(safe_relative("project.json").is_ok());
        assert!(safe_relative("slides/slide-001.json").is_ok());
        for bad in [
            "../project.json", "slides/../project.json", "slides/a/b.json", "slides\\a.json",
            "slides/.json", "slides/.hidden.json", "slides/a.txt", "assets/x.png", "/etc/passwd",
            "C:/x.json", "slides/C:x.json", "project.json/..", "",
        ] {
            assert!(safe_relative(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn opening_returns_text_untouched_and_skips_missing_and_repeated_slides() {
        let dir = temp_project("open");
        let opened = open_project_at(&dir).unwrap();
        assert_eq!(opened.slides.len(), 1);
        assert_eq!(opened.slides[0].id, "slide-001");
        assert_eq!(opened.slides[0].text, "{ \"id\": \"slide-001\" }");
        assert!(opened.project.starts_with("{\n  \"scenes\""));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn saving_replaces_the_file_and_leaves_no_temp_file() {
        let dir = temp_project("save");
        let files = vec![FileText { path: "slides/slide-001.json".into(), text: "{\"id\":\"slide-001\",\"x\":1}\n".into() }];
        write_files(&dir, &files, &[]).unwrap();
        assert_eq!(fs::read_to_string(dir.join("slides/slide-001.json")).unwrap(), "{\"id\":\"slide-001\",\"x\":1}\n");
        assert!(!dir.join("slides/slide-001.json.tmp").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn saving_refuses_other_folders_and_other_paths() {
        let dir = std::env::temp_dir().join(format!("openstage-test-notproject-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = vec![FileText { path: "project.json".into(), text: "{}".into() }];
        assert!(write_files(&dir, &file, &[]).is_err(), "no project.json here");
        let project = temp_project("refuse");
        let bad = vec![FileText { path: "../escape.json".into(), text: "{}".into() }];
        assert!(write_files(&project, &bad, &[]).is_err());
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(project);
    }

    /// Runs the real validator through the same path the editor uses. Needs a Python with
    /// jsonschema, so it only runs when OPENSTAGE_PYTHON is set.
    #[test]
    fn validation_runs_the_real_validator_on_unsaved_files() {
        if std::env::var("OPENSTAGE_PYTHON").is_err() {
            eprintln!("skipped: OPENSTAGE_PYTHON is not set");
            return;
        }
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        let minimal = repo.join("examples").join("minimal.osproj");
        let files: Vec<FileText> = ["project.json", "theme.json", "slides/slide-001.json", "slides/slide-002.json"]
            .iter()
            .map(|p| FileText { path: p.to_string(), text: fs::read_to_string(minimal.join(p)).unwrap() })
            .collect();
        let out = validate_blocking(&minimal, &files).unwrap();
        let findings: serde_json::Value = serde_json::from_str(&out).unwrap();
        let rules: Vec<&str> = findings.as_array().unwrap().iter().filter_map(|f| f["rule"].as_str()).collect();
        assert_eq!(rules, vec!["provenance-mixed"]);

        // Break it in memory: the validator must see the unsaved text, not the file on disk.
        let broken: Vec<FileText> = files
            .iter()
            .map(|f| FileText { path: f.path.clone(), text: f.text.replace("\"altText\": \"Continue to the next slide\"", "\"altText\": \"\"") })
            .collect();
        let out = validate_blocking(&minimal, &broken).unwrap();
        assert!(out.contains("alt-text-missing"), "expected the edited text to be validated: {out}");
    }

    fn new_files() -> Vec<FileText> {
        vec![
            FileText { path: "project.json".into(), text: "{\"scenes\":[]}\n".into() },
            FileText { path: "slides/slide-001.json".into(), text: "{}\n".into() },
        ]
    }

    #[test]
    fn a_new_project_is_made_in_a_new_or_empty_folder() {
        let base = std::env::temp_dir().join(format!("openstage-test-new-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        // A folder that does not exist yet is created.
        let fresh = base.join("fresh");
        create_project_at(&fresh, &new_files()).unwrap();
        assert!(fresh.join("project.json").is_file());
        assert!(fresh.join("slides/slide-001.json").is_file());
        assert!(fresh.join("assets/images/.gitkeep").is_file());
        assert!(fresh.join("assets/audio").is_dir() && fresh.join("assets/video").is_dir());
        // An existing empty folder is fine.
        let empty = base.join("empty");
        fs::create_dir_all(&empty).unwrap();
        create_project_at(&empty, &new_files()).unwrap();
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn a_new_project_never_overwrites_a_folder_that_has_files() {
        let dir = temp_project("create-refuse");
        assert!(create_project_at(&dir, &new_files()).is_err());
        assert_eq!(fs::read_to_string(dir.join("slides/slide-001.json")).unwrap(), "{ \"id\": \"slide-001\" }");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_new_project_checks_paths_before_writing_anything() {
        let base = std::env::temp_dir().join(format!("openstage-test-newbad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let mut files = new_files();
        files.push(FileText { path: "../escape.json".into(), text: "{}".into() });
        assert!(create_project_at(&base, &files).is_err());
        assert!(!base.exists(), "nothing should have been created");
        let no_manifest = vec![FileText { path: "slides/slide-001.json".into(), text: "{}".into() }];
        assert!(create_project_at(&base, &no_manifest).is_err());
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn saving_can_remove_deleted_slide_files_but_nothing_else() {
        let dir = temp_project("remove");
        fs::write(dir.join("slides/slide-002.json"), "{}").unwrap();
        write_files(&dir, &[], &["slides/slide-002.json".to_string()]).unwrap();
        assert!(!dir.join("slides/slide-002.json").exists());
        assert!(dir.join("slides/slide-001.json").exists(), "other slides untouched");
        for bad in ["project.json", "assets/x.png", "../x", "slides/../project.json"] {
            assert!(write_files(&dir, &[], &[bad.to_string()]).is_err(), "should refuse {bad:?}");
        }
        assert!(dir.join("project.json").exists());
        // A bad removal must stop the whole save before anything is written.
        let files = vec![FileText { path: "slides/slide-001.json".into(), text: "CHANGED".into() }];
        assert!(write_files(&dir, &files, &["project.json".to_string()]).is_err());
        assert_eq!(fs::read_to_string(dir.join("slides/slide-001.json")).unwrap(), "{ \"id\": \"slide-001\" }");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn importing_an_image_copies_it_safely_and_never_overwrites() {
        let dir = temp_project("import");
        let src = std::env::temp_dir().join(format!("My Photo (1)-{}.PNG", std::process::id()));
        fs::write(&src, [9u8, 9, 9]).unwrap();
        let first = import_image_at(&dir, &src).unwrap();
        assert!(first.starts_with("assets/images/My-Photo--1--"), "{first}");
        assert!(first.ends_with(".png"), "extension is lower-cased: {first}");
        let second = import_image_at(&dir, &src).unwrap();
        assert_ne!(first, second);
        assert!(second.ends_with("-2.png"), "{second}");
        assert_eq!(fs::read(dir.join(&first)).unwrap(), vec![9, 9, 9]);
        let _ = fs::remove_file(&src);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn importing_refuses_other_file_types_and_non_projects() {
        let dir = temp_project("import-bad");
        let exe = std::env::temp_dir().join(format!("tool-{}.exe", std::process::id()));
        fs::write(&exe, [1u8]).unwrap();
        assert!(import_image_at(&dir, &exe).is_err());
        let png = std::env::temp_dir().join(format!("ok-{}.png", std::process::id()));
        fs::write(&png, [1u8]).unwrap();
        let elsewhere = std::env::temp_dir().join(format!("openstage-test-notproj2-{}", std::process::id()));
        fs::create_dir_all(&elsewhere).unwrap();
        assert!(import_image_at(&elsewhere, &png).is_err());
        let _ = fs::remove_file(&exe);
        let _ = fs::remove_file(&png);
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(elsewhere);
    }

    #[test]
    fn a_picture_from_a_deck_is_saved_under_its_own_name_once_and_only_if_it_is_what_it_says() {
        let dir = temp_project("deck-picture");
        let png = [0x89u8, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3];
        let name = "pptx-0123456789abcd.png";
        assert_eq!(save_deck_picture_at(&dir, name, &png).unwrap(), "assets/images/pptx-0123456789abcd.png");
        assert_eq!(fs::read(dir.join("assets/images").join(name)).unwrap(), png);
        // The same picture again is the same file, left as it is.
        fs::write(dir.join("assets/images").join(name), b"kept").unwrap();
        save_deck_picture_at(&dir, name, &png).unwrap();
        assert_eq!(fs::read(dir.join("assets/images").join(name)).unwrap(), b"kept");
        for bad in ["../pptx-0123456789abcd.png", "pptx-0123456789abcd.svg", "pptx-0123456789abcd.exe", "pptx-0123456789abc.png", "pptx-0123456789ABCD.png", "x.png", "pptx-0123456789abcd", "pptx-0123456789abcd.png/x"] {
            assert!(save_deck_picture_at(&dir, bad, &png).is_err(), "{bad}");
        }
        assert!(save_deck_picture_at(&dir, "pptx-0123456789abce.png", b"<svg onload=alert(1)>").is_err(), "not a png inside");
        assert!(save_deck_picture_at(&dir, "pptx-0123456789abce.jpg", &png).is_err(), "a png is not a jpg");
        assert!(save_deck_picture_at(&dir, "pptx-0123456789abcf.jpg", &[0xff, 0xd8, 0xff, 0xe0]).is_ok());
        assert!(save_deck_picture_at(&dir, "pptx-0123456789abc0.gif", b"GIF89a....").is_ok());
        assert!(save_deck_picture_at(&dir, "pptx-0123456789abc1.webp", b"RIFF\0\0\0\0WEBPVP8 ").is_ok());
        let elsewhere = std::env::temp_dir().join("openstage-not-a-project-deck");
        let _ = fs::create_dir_all(&elsewhere);
        assert!(save_deck_picture_at(&elsewhere, name, &png).is_err(), "not a project");
        let _ = fs::remove_dir_all(elsewhere);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_asset_comes_back_as_a_data_url_with_the_right_type() {
        let dir = temp_project("dataurl");
        fs::create_dir_all(dir.join("assets/images")).unwrap();
        fs::write(dir.join("assets/images/a.png"), [1u8, 2, 3]).unwrap();
        fs::write(dir.join("assets/images/b.SVG"), b"<svg/>").unwrap();
        assert_eq!(asset_data_url(&dir, "assets/images/a.png").unwrap(), "data:image/png;base64,AQID");
        assert!(asset_data_url(&dir, "assets/images/b.SVG").unwrap().starts_with("data:image/svg+xml;base64,"));
        assert!(asset_data_url(&dir, "../project.json").is_err());
        assert!(asset_data_url(&dir, "assets/images/missing.png").is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_theme_file_may_be_read_and_written_like_the_project_file() {
        assert!(safe_relative("theme.json").is_ok());
        for bad in ["themes.json", "theme.json/..", "sub/theme.json", "../theme.json", "Theme.json "] {
            assert!(safe_relative(bad).is_err(), "should reject {bad:?}");
        }
        let dir = temp_project("theme");
        fs::write(dir.join("project.json"), "{ \"theme\": { \"ref\": \"theme.json\" }, \"scenes\": [] }").unwrap();
        assert!(open_project_at(&dir).unwrap().theme.is_none(), "no file yet");
        fs::write(dir.join("theme.json"), "{ \"id\": \"x\" }").unwrap();
        assert_eq!(open_project_at(&dir).unwrap().theme.as_deref(), Some("{ \"id\": \"x\" }"));
        write_files(&dir, &[FileText { path: "theme.json".into(), text: "{\"id\":\"y\"}\n".into() }], &[]).unwrap();
        assert_eq!(fs::read_to_string(dir.join("theme.json")).unwrap(), "{\"id\":\"y\"}\n");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_project_that_names_no_theme_opens_without_one() {
        let dir = temp_project("notheme");
        fs::write(dir.join("project.json"), "{ \"theme\": null, \"scenes\": [] }").unwrap();
        fs::write(dir.join("theme.json"), "{}").unwrap();
        assert!(open_project_at(&dir).unwrap().theme.is_none(), "a theme file nobody refers to is not used");
        let _ = fs::remove_dir_all(dir);
    }

    /// Runs the real migrate.py on a copy of the 0.1.0 fixture. Needs Python, so only when OPENSTAGE_PYTHON is set.
    #[test]
    fn an_old_project_can_be_updated_through_the_same_path_the_editor_uses() {
        if std::env::var("OPENSTAGE_PYTHON").is_err() {
            eprintln!("skipped: OPENSTAGE_PYTHON is not set");
            return;
        }
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        let fixture = repo.join("tools").join("fixtures").join("v0.1.0.osproj");
        let dir = std::env::temp_dir().join(format!("openstage-test-migrate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("slides")).unwrap();
        for f in ["project.json", "slides/slide-001.json", "slides/slide-002.json"] {
            fs::copy(fixture.join(f), dir.join(f)).unwrap();
        }
        let report: serde_json::Value = serde_json::from_str(&migrate_blocking(&dir).unwrap()).unwrap();
        assert_eq!(report["status"], "updated");
        assert_eq!(report["to"], "0.52.0");
        let opened = open_project_at(&dir).unwrap();
        assert!(opened.project.contains("\"0.52.0\""));
        assert!(opened.theme.is_some(), "the updated project has a theme");
        assert!(dir.join(".openstage-backup").join("0.1.0").join("project.json").is_file());
        // A second update has nothing to do.
        let again: serde_json::Value = serde_json::from_str(&migrate_blocking(&dir).unwrap()).unwrap();
        assert_eq!(again["status"], "current");
        let _ = fs::remove_dir_all(dir);
    }

    /// Runs the real xliff.py on the minimal example the way the Translate dialog does. Needs Python, so only when OPENSTAGE_PYTHON is set.
    #[test]
    fn a_course_can_be_sent_for_translation_and_the_translation_brought_back_through_the_editors_path() {
        if std::env::var("OPENSTAGE_PYTHON").is_err() {
            eprintln!("skipped: OPENSTAGE_PYTHON is not set");
            return;
        }
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        let example = repo.join("examples").join("minimal.osproj");
        let work = std::env::temp_dir().join(format!("openstage-test-translate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&work);
        fs::create_dir_all(&work).unwrap();
        let xlf = work.join("minimal-fr-FR.xlf");
        let said: serde_json::Value = serde_json::from_str(&translation_export_blocking(&example, "fr-FR", &xlf, true).unwrap()).unwrap();
        assert_eq!(said["ok"], true);
        assert!(said["units"].as_i64().unwrap() > 0);
        assert_eq!(said["targetLanguage"], "fr-FR");
        assert!(xlf.is_file());

        let made: serde_json::Value = serde_json::from_str(&translation_import_blocking(&example, &xlf, &work).unwrap()).unwrap();
        assert_eq!(made["ok"], true);
        assert_eq!(made["language"], "fr-FR");
        assert_eq!(made["validator"]["errors"], 0);
        assert!(work.join("minimal-fr-FR.osproj").join("project.json").is_file(), "named after the project and the language");

        // A second time the folder is taken: the tool answers with a reason, and nothing is overwritten.
        let refused: serde_json::Value = serde_json::from_str(&translation_import_blocking(&example, &xlf, &work).unwrap()).unwrap();
        assert_eq!(refused["ok"], false);
        assert!(refused["message"].as_str().unwrap().contains("not empty"));
        // The same language is refused with a reason too.
        let same: serde_json::Value = serde_json::from_str(&translation_export_blocking(&example, "en-US", &work.join("same.xlf"), false).unwrap()).unwrap();
        assert_eq!(same["ok"], false);

        // Things the shell itself refuses before the tool is asked.
        assert!(translation_export_blocking(&example, "fr-FR", &work.join("not-xliff.txt"), false).is_err());
        assert!(translation_export_blocking(&work, "fr-FR", &work.join("x.xlf"), false).is_err(), "not a project");
        assert!(translation_import_blocking(&example, &work.join("missing.xlf"), &work).is_err());
        let _ = fs::remove_dir_all(work);
    }

    #[test]
    fn assets_must_be_under_assets_and_cannot_climb_out() {
        let dir = temp_project("asset");
        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/a.png"), [1u8, 2, 3]).unwrap();
        assert_eq!(read_asset_at(&dir, "assets/a.png").unwrap(), vec![1, 2, 3]);
        for bad in ["project.json", "assets/../project.json", "../x", "/abs", "assets"] {
            assert!(read_asset_at(&dir, bad).is_err(), "should reject {bad:?}");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn assets_json_is_a_writable_project_file_and_opens_with_the_project() {
        assert!(safe_relative("assets.json").is_ok());
        let dir = temp_project("assetsjson");
        assert!(open_project_at(&dir).unwrap().assets.is_none());
        write_files(&dir, &[FileText { path: "assets.json".into(), text: "{\"assets\":[]}".into() }], &[]).unwrap();
        assert_eq!(open_project_at(&dir).unwrap().assets.as_deref(), Some("{\"assets\":[]}"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn each_kind_of_asset_goes_in_its_own_folder_and_only_with_an_allowed_extension() {
        let dir = temp_project("kinds");
        for (kind, file, folder) in [("video", "clip.MP4", "video"), ("audio", "song.mp3", "audio"), ("captions", "clip.vtt", "captions"), ("image", "a.png", "images"), ("document", "Guide.PDF", "documents"), ("document", "notes.docx", "documents")] {
            let src = std::env::temp_dir().join(format!("{}-{file}", std::process::id()));
            fs::write(&src, [1u8, 2]).unwrap();
            let got = import_asset_at(&dir, &src, kind).unwrap();
            assert!(got.starts_with(&format!("assets/{folder}/")), "{got}");
            assert!(got.ends_with(&file[file.rfind('.').unwrap()..].to_ascii_lowercase()), "{got}");
            let _ = fs::remove_file(&src);
        }
        let wrong = std::env::temp_dir().join(format!("{}-x.png", std::process::id()));
        fs::write(&wrong, [1u8]).unwrap();
        assert!(import_asset_at(&dir, &wrong, "video").is_err(), "a picture is not a video");
        assert!(import_asset_at(&dir, &wrong, "nonsense").is_err());
        let _ = fs::remove_file(&wrong);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn leftovers_are_cleared_once_they_are_old_and_only_ours_in_the_temporary_folder() {
        let base = std::env::temp_dir().join(format!("openstage-test-sweep-{}", std::process::id()));
        let (work, temp) = (base.join("work"), base.join("temp"));
        for d in [work.join("openstage-author-narrate-7-1"), work.join("openstage-speech"), temp.join("openstage-speech"), temp.join("openstage-author-make-7-1"), temp.join("someone-else")] {
            fs::create_dir_all(&d).unwrap();
        }
        fs::write(work.join("openstage-speech").join("a.wav"), "x").unwrap();
        fs::write(temp.join("openstage-capture-warmup-7.mp4"), "x").unwrap();
        fs::write(temp.join("not-ours.txt"), "x").unwrap();
        // Just made: nothing is old enough yet.
        sweep_leftovers(&work, &temp, std::time::SystemTime::now());
        assert!(work.join("openstage-author-narrate-7-1").exists() && work.join("openstage-speech").join("a.wav").exists() && temp.join("openstage-speech").exists());
        // Two hours on: ours go, the shared folder stays (emptied), and what is not ours in the temporary folder stays.
        sweep_leftovers(&work, &temp, std::time::SystemTime::now() + Duration::from_secs(2 * 60 * 60));
        assert!(!work.join("openstage-author-narrate-7-1").exists());
        assert!(work.join("openstage-speech").is_dir() && !work.join("openstage-speech").join("a.wav").exists());
        for gone in ["openstage-speech", "openstage-author-make-7-1", "openstage-capture-warmup-7.mp4"] {
            assert!(!temp.join(gone).exists(), "{gone}");
        }
        assert!(temp.join("someone-else").exists() && temp.join("not-ours.txt").exists());
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn closing_removes_only_what_this_copy_made_for_itself() {
        let work = std::env::temp_dir().join(format!("openstage-test-own-{}", std::process::id()));
        for d in ["openstage-author-narrate-41-99", "openstage-validate-41-5", "openstage-author-narrate-410-1", "openstage-author-preview", "openstage-speech"] {
            fs::create_dir_all(work.join(d)).unwrap();
        }
        fs::write(work.join("openstage-capture-warmup-41.mp4"), "x").unwrap();
        remove_own_work(&work, 41);
        let left: std::collections::BTreeSet<String> = fs::read_dir(&work).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left, ["openstage-author-narrate-410-1", "openstage-author-preview", "openstage-speech"].iter().map(|s| s.to_string()).collect());
        let _ = fs::remove_dir_all(work);
    }

    #[test]
    fn an_imported_svg_picture_is_saved_without_its_script_and_one_that_is_not_a_picture_is_refused() {
        let dir = temp_project("svg");
        let src = std::env::temp_dir().join(format!("{}-drawing.svg", std::process::id()));
        fs::write(&src, br#"<svg xmlns="http://www.w3.org/2000/svg" onload="alert(1)"><script>alert(2)</script><circle r="4" onclick="alert(3)"/></svg>"#).unwrap();
        let got = import_asset_at(&dir, &src, "image").unwrap();
        let saved = fs::read_to_string(dir.join(&got)).unwrap();
        assert_eq!(saved, r#"<svg xmlns="http://www.w3.org/2000/svg"><circle r="4"/></svg>"#);
        fs::write(&src, b"<html><script>alert(1)</script></html>").unwrap();
        let err = import_asset_at(&dir, &src, "image").unwrap_err();
        assert!(err.starts_with("That SVG picture could not be used"), "{err}");
        assert_eq!(fs::read_dir(dir.join("assets/images")).unwrap().filter(|e| e.as_ref().unwrap().path().extension().is_some_and(|x| x == "svg")).count(), 1, "nothing was kept of the refused one");
        let _ = fs::remove_file(&src);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_to_download_is_a_document_kind_and_a_program_is_refused() {
        let dir = temp_project("documents");
        for good in ["guide.pdf", "Handbook.DOCX", "old.doc", "data.csv", "slides.pptx", "bundle.zip"] {
            let src = std::env::temp_dir().join(format!("{}-doc-{good}", std::process::id()));
            fs::write(&src, [1u8, 2]).unwrap();
            let got = import_asset_at(&dir, &src, "document").unwrap();
            assert!(got.starts_with("assets/documents/"), "{got}");
            let _ = fs::remove_file(&src);
        }
        for bad in ["setup.exe", "run.bat", "script.js", "page.html", "tool.ps1", "noextension", "picture.png", "clip.mp4"] {
            let src = std::env::temp_dir().join(format!("{}-doc-{bad}", std::process::id()));
            fs::write(&src, [1u8, 2]).unwrap();
            let err = import_asset_at(&dir, &src, "document").unwrap_err();
            assert!(err.starts_with("Files to download must be one of:"), "{bad}: {err}");
            let _ = fs::remove_file(&src);
        }
        assert!(!dir.join("assets/documents/setup.exe").exists());
        let listed: Vec<String> = list_assets_at(&dir).unwrap().into_iter().filter(|a| a.kind == "document").map(|a| a.path).collect();
        assert_eq!(listed.len(), 6, "{listed:?}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_kinds_of_file_to_download_match_the_shared_list() {
        let path = find_tool("download-types.json").expect("tools/download-types.json");
        let shared: serde_json::Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        let from_file: Vec<&str> = shared["types"].as_array().unwrap().iter().map(|t| t["ext"].as_str().unwrap()).collect();
        assert_eq!(from_file, DOWNLOAD_EXTS, "tools/download-types.json and DOWNLOAD_EXTS in lib.rs must be the same list in the same order");
        for dangerous in ["exe", "bat", "cmd", "js", "html", "htm", "ps1", "sh", "msi", "jar", "vbs", "scr", "dll", "svg"] {
            assert!(!DOWNLOAD_EXTS.contains(&dangerous), "{dangerous} must never be offered");
        }
    }

    #[test]
    fn the_library_lists_every_asset_and_can_remove_one_safely() {
        let dir = temp_project("library");
        for (sub, name) in [("images", "b.png"), ("images", "a.png"), ("video", "v.mp4"), ("audio", "s.wav"), ("images", ".gitkeep")] {
            fs::create_dir_all(dir.join("assets").join(sub)).unwrap();
            fs::write(dir.join("assets").join(sub).join(name), [0u8; 3]).unwrap();
        }
        let got: Vec<(String, String)> = list_assets_at(&dir).unwrap().into_iter().map(|a| (a.kind, a.path)).collect();
        assert_eq!(got, vec![
            ("image".to_string(), "assets/images/a.png".to_string()), ("image".to_string(), "assets/images/b.png".to_string()),
            ("video".to_string(), "assets/video/v.mp4".to_string()), ("audio".to_string(), "assets/audio/s.wav".to_string()),
        ]);
        delete_asset_at(&dir, "assets/images/a.png").unwrap();
        assert!(!dir.join("assets/images/a.png").exists());
        for bad in ["project.json", "assets/../project.json", "../x", "/abs", "assets/images/missing.png"] {
            assert!(delete_asset_at(&dir, bad).is_err(), "should refuse {bad:?}");
        }
        assert!(dir.join("project.json").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn only_the_stock_libraries_can_be_contacted() {
        for ok in [
            "https://api.unsplash.com/search/photos?query=a", "https://images.unsplash.com/x.jpg", "https://pixabay.com/api/?key=k", "https://cdn.pixabay.com/photo/a.jpg",
            "https://api.pexels.com/v1/search?query=a", "https://videos.pexels.com/video-files/1/a.mp4", "https://images.pexels.com/photos/1/a.jpeg",
            "https://cdn.freesound.org/previews/1/1-hq.mp3", "https://freesound.org/apiv2/search/?query=a",
        ] {
            assert!(allowed_url(ok), "{ok}");
        }
        for bad in [
            "http://api.unsplash.com/x", "https://evil.example/x", "https://api.unsplash.com.evil.example/x", "https://user@api.unsplash.com/x",
            "https://pixabay.com.evil.example/", "file:///C:/secret", "https://localhost/x", "ftp://pixabay.com/x", "https:///x",
            "https://notpexels.com/x", "https://evilfreesound.org/x", "https://pexels.com:8443/x", "https://api.pexels.com.evil.example/x",
            "https://commons.wikimedia.org/w/api.php", "https://api.openverse.org/v1/images/",
        ] {
            assert!(!allowed_url(bad), "{bad}");
        }
        assert!(http_get_text("https://example.com/", &[]).is_err());
        assert_eq!(service_detail("{\"detail\":\"page_size may not exceed 20\"}"), "page_size may not exceed 20");
        assert_eq!(service_detail("[ERROR 400] bad key"), "[ERROR 400] bad key");
        assert_eq!(service_detail("<!DOCTYPE html><html><title>Some Service Error</title></html>"), "", "a web page is not an explanation");
        assert_eq!(service_detail(&"x".repeat(500)).len(), 160);
    }

    /// A one-shot local web server, so the download path is tested without the internet.
    fn serve_once(body: &'static [u8], content_type: &'static str) -> String {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let head = format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        format!("http://127.0.0.1:{port}/photo")
    }

    #[test]
    fn a_stock_picture_downloads_into_the_project_and_never_overwrites() {
        let dir = temp_project("download");
        let url = serve_once(&[137, 80, 78, 71], "image/png");
        let first = download_asset_at(&dir, &url, "A lovely view!", "image").unwrap();
        assert_eq!(first, "assets/images/A-lovely-view.png");
        assert_eq!(fs::read(dir.join(&first)).unwrap(), vec![137, 80, 78, 71]);
        let url2 = serve_once(&[1, 2, 3], "image/jpeg");
        assert_eq!(download_asset_at(&dir, &url2, "A lovely view!", "image").unwrap(), "assets/images/A-lovely-view.jpg");
        let url3 = serve_once(&[1], "image/png");
        assert_eq!(download_asset_at(&dir, &url3, "A lovely view!", "image").unwrap(), "assets/images/A-lovely-view-2.png");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn sounds_and_videos_download_into_their_own_folders_by_what_the_server_says_they_are() {
        let dir = temp_project("download-media");
        let sound = serve_once(&[1, 2, 3, 4], "audio/mpeg");
        assert_eq!(download_asset_at(&dir, &sound, "Rain on a roof", "audio").unwrap(), "assets/audio/Rain-on-a-roof.mp3");
        let ogg = serve_once(&[1], "application/ogg");
        assert_eq!(download_asset_at(&dir, &ogg, "Rain on a roof", "audio").unwrap(), "assets/audio/Rain-on-a-roof.ogg");
        let video = serve_once(&[9, 9], "video/webm");
        assert_eq!(download_asset_at(&dir, &video, "Waves", "video").unwrap(), "assets/video/Waves.webm");
        assert_eq!(fs::read(dir.join("assets/video/Waves.webm")).unwrap(), vec![9, 9]);
        let _ = fs::remove_dir_all(dir);
    }

    /// A local server that answers each connection in turn with a given status line and body.
    fn serve_in_turn(replies: Vec<(&'static str, &'static str, &'static [u8])>) -> String {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for (status, extra, body) in replies {
                let Ok((mut stream, _)) = listener.accept() else { return };
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let head = format!("HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        format!("http://127.0.0.1:{port}/file")
    }

    #[test]
    fn a_service_that_says_wait_a_second_is_waited_for_and_then_asked_again() {
        let url = serve_in_turn(vec![
            ("429 Too many requests", "Retry-After: 0\r\nContent-Type: text/html\r\n", b"<html></html>"),
            ("200 OK", "Content-Type: text/plain\r\n", b"hello"),
        ]);
        assert_eq!(http_get_text(&url, &[]).unwrap(), "hello");
    }

    #[test]
    fn a_service_that_asks_for_a_long_wait_is_not_waited_for() {
        let url = serve_in_turn(vec![("429 Too many requests", "Retry-After: 600\r\n", b"{\"detail\":\"slow down\"}")]);
        let started = std::time::Instant::now();
        let err = http_get_text(&url, &[]).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5), "it must not sleep for a minute");
        assert!(err.contains("too many requests") && err.contains("10 minutes") && err.contains("slow down"), "{err}");
        assert_eq!(human_wait(45), "45 seconds");
        assert_eq!(human_wait(600), "10 minutes");
        assert_eq!(human_wait(100), "2 minutes");
    }

    #[test]
    fn errors_say_what_the_service_said_but_not_a_web_page() {
        let url = serve_in_turn(vec![("400 Bad Request", "", b"{\"detail\":\"page_size may not exceed 20\"}")]);
        assert!(http_get_text(&url, &[]).unwrap_err().contains("page_size may not exceed 20"));
        let url = serve_in_turn(vec![("403 Forbidden", "", b"<html><title>Nope</title></html>")]);
        let err = http_get_text(&url, &[]).unwrap_err();
        assert!(err.contains("refused") && !err.contains("<html>"), "{err}");
    }

    #[test]
    fn a_download_of_the_wrong_kind_is_refused_and_leaves_nothing_behind() {
        let dir = temp_project("download-wrong");
        let picture = serve_once(&[137, 80], "image/png");
        assert!(download_asset_at(&dir, &picture, "x", "video").is_err(), "a picture is not a video");
        let page = serve_once(b"<html></html>", "text/html");
        assert!(download_asset_at(&dir, &page, "x", "audio").is_err());
        assert!(download_asset_at(&dir, "https://evil.example/a.mp3", "x", "audio").is_err());
        assert!(download_asset_at(&dir, "http://127.0.0.1:1/a.png", "x", "nonsense").is_err());
        for sub in ["images", "audio", "video"] {
            let any = dir.join("assets").join(sub).read_dir().map(|mut d| d.next().is_some()).unwrap_or(false);
            assert!(!any, "{sub} should be empty");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_address_is_used_when_the_server_gives_no_useful_type() {
        assert_eq!(ext_for("audio", "application/octet-stream", "https://cdn.freesound.org/previews/1/2-hq.mp3?x=1"), Some("mp3"));
        assert_eq!(ext_for("audio", "", "https://cdn.freesound.org/a/Rain.OGG"), Some("ogg"));
        assert_eq!(ext_for("image", "application/octet-stream", "https://x/photo.JPEG"), Some("jpg"));
        assert_eq!(ext_for("video", "text/html", "https://x/page"), None);
        assert_eq!(ext_for("captions", "text/vtt", "https://x/a.vtt"), None, "stock libraries never supply captions");
    }

    #[test]
    fn a_download_that_is_not_a_picture_is_refused() {
        let dir = temp_project("download-bad");
        let url = serve_once(b"<html>nope</html>", "text/html");
        assert!(download_asset_at(&dir, &url, "x", "image").is_err());
        assert!(!dir.join("assets/images").read_dir().map(|mut d| d.next().is_some()).unwrap_or(false));
        assert!(download_asset_at(&dir, "https://evil.example/x.png", "x", "image").is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn repository_files_are_found_by_looking_upward() {
        let root = std::env::temp_dir().join(format!("openstage-test-find-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("player")).unwrap();
        fs::create_dir_all(root.join("deep/er/still")).unwrap();
        fs::write(root.join("player/publish.ts"), "x").unwrap();
        let elsewhere = std::env::temp_dir().join("openstage-test-find-elsewhere-nothing-here");
        let found = find_from(&[elsewhere, root.join("deep/er/still")], "player/publish.ts", true).expect("found from a folder inside the repository");
        assert_eq!(found, root.join("player/publish.ts"));
        assert!(find_from(&[root.join("deep")], "tools/nothing.py", true).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_installed_copy_runs_only_the_tools_in_its_own_folder_never_a_stand_in_above_it() {
        // C:\tools\slideset.py, which a standard account can make, above an install folder that has no tools\slideset.py of its own
        let root = std::env::temp_dir().join(format!("openstage-test-installed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let program = root.join("Program Files/OpenStage Author");
        fs::create_dir_all(program.join("tools")).unwrap();
        fs::create_dir_all(root.join("tools")).unwrap();
        fs::write(root.join("tools/slideset.py"), "stand-in").unwrap();
        fs::write(program.join("tools/validate.py"), "x").unwrap();
        assert_eq!(find_from(&[program.clone()], "tools/slideset.py", false), None);
        assert_eq!(find_from(&[program.clone()], "tools/validate.py", false), Some(program.join("tools/validate.py")));
        // a build for working on OpenStage does look upward, which is how it finds the repository it was built in
        assert_eq!(find_from(&[program.clone()], "tools/slideset.py", true), Some(root.join("tools/slideset.py")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_course_folder_is_named_after_the_project_folder() {
        assert_eq!(course_folder_name(Path::new("D:/Courses/Intro to Stats.osproj")), "Intro-to-Stats");
        assert_eq!(course_folder_name(Path::new("D:/Courses/minimal.OSPROJ")), "minimal");
        assert_eq!(course_folder_name(Path::new("D:/Courses/plain")), "plain");
        assert_eq!(course_folder_name(Path::new("D:/")), "course");
    }

    #[test]
    fn publishing_refuses_places_it_could_harm() {
        let project = temp_project("publish-project");
        // outside the project: fine, and the folder it makes is named after the project
        let elsewhere = std::env::temp_dir().join(format!("openstage-test-publish-out-{}", std::process::id()));
        let _ = fs::remove_dir_all(&elsewhere);
        let out = publish_target(&project, &elsewhere).unwrap();
        assert_eq!(out.file_name().unwrap().to_str().unwrap(), course_folder_name(&project));
        assert!(!out.exists() && !elsewhere.exists(), "choosing the target writes nothing, not even the folder chosen");
        // the project itself, a folder inside it, and the folder that holds it
        assert!(publish_target(&project, &project).is_err());
        assert!(publish_target(&project, &project.join("slides")).is_err());
        assert!(publish_target(&project, &project.join("not").join("made").join("yet")).is_err(), "a place inside the project that does not exist yet is refused too");
        assert!(!project.join("not").exists(), "and a refused place is not created");
        let holder = project.parent().unwrap().to_path_buf();
        let named_like_it = holder.join(course_folder_name(&project));
        // the holder's child with the project's own name is the project itself
        assert_eq!(named_like_it, holder.join(project.file_name().unwrap().to_str().unwrap()));
        assert!(publish_target(&project, &holder).is_err(), "publishing beside the project under the same name would replace it");
        // not a project
        assert!(publish_target(&elsewhere, &elsewhere).is_err());
        // a relative folder
        assert!(publish_target(&project, Path::new("relative/place")).is_err());
        let _ = fs::remove_dir_all(&elsewhere);
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn publishing_does_not_empty_a_folder_that_holds_other_things() {
        let project = temp_project("publish-guard");
        let folder = std::env::temp_dir().join(format!("openstage-test-publish-guard-out-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let name = course_folder_name(&project);
        // someone's own folder with the same name: refused
        fs::create_dir_all(folder.join(&name)).unwrap();
        fs::write(folder.join(&name).join("thesis.docx"), "mine").unwrap();
        assert!(publish_target(&project, &folder).is_err());
        assert!(folder.join(&name).join("thesis.docx").is_file());
        // an earlier publish: fine to replace
        fs::remove_file(folder.join(&name).join("thesis.docx")).unwrap();
        fs::write(folder.join(&name).join("index.html"), "").unwrap();
        fs::write(folder.join(&name).join("player.js"), "").unwrap();
        assert!(publish_target(&project, &folder).is_ok());
        // an empty folder: fine
        fs::remove_dir_all(folder.join(&name)).unwrap();
        fs::create_dir_all(folder.join(&name)).unwrap();
        assert!(publish_target(&project, &folder).is_ok());
        // a file in the way
        fs::remove_dir_all(folder.join(&name)).unwrap();
        fs::write(folder.join(&name), "a file").unwrap();
        assert!(publish_target(&project, &folder).is_err());
        let _ = fs::remove_dir_all(&folder);
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn a_preview_copy_holds_the_editors_files_and_links_the_assets() {
        let project = temp_project("preview-src");
        fs::create_dir_all(project.join("assets/images")).unwrap();
        fs::write(project.join("assets/images/a.png"), [1u8, 2, 3]).unwrap();
        fs::create_dir_all(project.join(".cache")).unwrap();
        fs::write(project.join(".cache/n.wav"), [9u8]).unwrap();
        fs::write(project.join("slides/stale.json"), "{}").unwrap();
        let on_disk = fs::read_to_string(project.join("project.json")).unwrap();
        let root = std::env::temp_dir().join(format!("openstage-test-preview-root-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let files = vec![
            FileText { path: "project.json".into(), text: "{\"unsaved\":true}".into() },
            FileText { path: "slides/s1.json".into(), text: "{\"slide\":1}".into() },
        ];
        let (copy, out) = prepare_preview(&project, &files, &root).unwrap();
        assert_eq!(fs::read_to_string(copy.join("project.json")).unwrap(), "{\"unsaved\":true}", "the unsaved text, not the file on disk");
        assert!(copy.join("slides/s1.json").is_file());
        assert!(!copy.join("slides/stale.json").exists(), "a slide the editor has deleted is not in the preview");
        assert_eq!(fs::read(copy.join("assets/images/a.png")).unwrap(), vec![1, 2, 3]);
        assert_eq!(fs::read(copy.join(".cache/n.wav")).unwrap(), vec![9]);
        assert!(out.starts_with(copy.parent().unwrap()) && !out.starts_with(&copy));
        // the project on disk is untouched
        assert_eq!(fs::read_to_string(project.join("project.json")).unwrap(), on_disk);
        // clearing a preview never reaches the project's own files, however the files were linked
        clear_old_previews(&root, Duration::from_secs(0));
        assert!(!copy.exists());
        assert_eq!(fs::read(project.join("assets/images/a.png")).unwrap(), vec![1, 2, 3]);
        assert_eq!(fs::read(project.join(".cache/n.wav")).unwrap(), vec![9]);
        // a path that is not a project file is refused
        let bad = vec![FileText { path: "../escape.json".into(), text: "x".into() }];
        assert!(prepare_preview(&project, &bad, &root).is_err());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn old_previews_are_cleared_and_new_ones_are_kept() {
        let root = std::env::temp_dir().join(format!("openstage-test-clear-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("one")).unwrap();
        clear_old_previews(&root, Duration::from_secs(3600));
        assert!(root.join("one").is_dir(), "a preview from a moment ago stays");
        clear_old_previews(&root, Duration::from_secs(0));
        assert!(!root.join("one").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_running_job_can_be_cancelled_and_only_one_runs_at_a_time() {
        let _turn = JOB_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let slot = JobSlot::take().ok().expect("nothing else is running in this test");
        assert!(JobSlot::take().is_err(), "a second job is refused while one runs");
        assert!(cancel_job_now(), "there is a job to cancel");
        drop(slot);
        assert!(!cancel_job_now(), "and nothing to cancel afterwards");
        // a real process, stopped part way
        let Ok(node) = Command::new("node").arg("--version").output() else {
            eprintln!("skipped: node is not available");
            return;
        };
        assert!(node.status.success());
        let slot = JobSlot::take().ok().expect("free again");
        let stopper = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(1500));
            cancel_job_now()
        });
        let mut cmd = Command::new("node");
        cmd.args(["-e", "setTimeout(() => {}, 60000)"]);
        let started = std::time::Instant::now();
        let result = run_job(cmd);
        assert!(matches!(result, Err(JobError::Cancelled)), "the job reports that it was cancelled");
        assert!(started.elapsed() < Duration::from_secs(20), "it did not wait for the 60 seconds");
        assert!(stopper.join().unwrap());
        drop(slot);
        // and the slot is free again
        assert!(JobSlot::take().is_ok());
    }

    #[test]
    fn a_preview_that_cannot_run_leaves_no_folder_behind() {
        let _turn = JOB_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let project = temp_project("preview-fail");
        let root = std::env::temp_dir().join("openstage-author-preview");
        let count = || fs::read_dir(&root).map(|d| d.flatten().count()).unwrap_or(0);
        let before = count();
        std::env::set_var("OPENSTAGE_NODE", "openstage-no-such-node-xyz");
        let result = preview_blocking(&project, &[FileText { path: "project.json".into(), text: "{}".into() }]);
        std::env::remove_var("OPENSTAGE_NODE");
        assert!(result.is_err(), "no Node: the preview cannot be made");
        assert!(result.unwrap_err().contains("need Node.js"));
        assert!(count() <= before, "the temporary folder it made is gone again");
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn the_speech_recogniser_is_found_by_the_setting_then_in_the_speech_folder_and_a_missing_one_says_what_to_do() {
        let dir = std::env::temp_dir().join(format!("openstage-speechfind-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let name = if cfg!(windows) { "whisper-cli.exe" } else { "whisper-cli" };
        fs::create_dir_all(dir.join("repo/speech")).unwrap();
        fs::create_dir_all(dir.join("repo/editor/src-tauri/target/release")).unwrap();
        let editor = dir.join("repo/editor/src-tauri/target/release/openstage-editor.exe");
        // nothing built: the message says how to build it
        let missing = speech_program_in(None, &[editor.clone()]).unwrap_err();
        assert!(missing.contains("BUILD SPEECH RECOGNISER.bat") && missing.contains("OPENSTAGE_WHISPER"), "{missing}");
        // built into the speech folder of the repository, found by looking upward from the editor
        fs::write(dir.join("repo/speech").join(name), b"x").unwrap();
        assert_eq!(speech_program_in(None, &[editor.clone()]), Ok(dir.join("repo/speech").join(name)));
        // an empty setting is none; a setting wins wherever it points; one that points at nothing is an error that names it
        assert_eq!(speech_program_in(Some(" "), &[editor.clone()]), Ok(dir.join("repo/speech").join(name)));
        fs::write(dir.join("elsewhere.exe"), b"x").unwrap();
        assert_eq!(speech_program_in(Some(dir.join("elsewhere.exe").to_str().unwrap()), &[editor.clone()]), Ok(dir.join("elsewhere.exe")));
        let bad = speech_program_in(Some(dir.join("nope.exe").to_str().unwrap()), &[editor]).unwrap_err();
        assert!(bad.starts_with("OPENSTAGE_WHISPER is set to") && bad.contains("nope.exe"), "{bad}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_video_or_a_sound_directly_in_the_courses_assets_can_be_read_for_listening() {
        let dir = temp_project("listen-read");
        fs::create_dir_all(dir.join("assets/video")).unwrap();
        fs::create_dir_all(dir.join("assets/audio")).unwrap();
        fs::create_dir_all(dir.join("assets/images")).unwrap();
        fs::write(dir.join("assets/video/Lesson.MP4"), [1u8, 2, 3]).unwrap();
        fs::write(dir.join("assets/audio/voice.wav"), [9u8]).unwrap();
        fs::write(dir.join("assets/images/pic.png"), [5u8]).unwrap();
        fs::write(dir.join("assets/video/notes.txt"), [5u8]).unwrap();
        assert_eq!(read_media_at(&dir, "assets/video/Lesson.MP4").unwrap(), vec![1, 2, 3]);
        assert_eq!(read_media_at(&dir, "assets/audio/voice.wav").unwrap(), vec![9]);
        for bad in [
            "assets/images/pic.png", "assets/video/notes.txt", "assets/video/../../project.json", "assets/video/sub/Lesson.MP4", "project.json", "../x.mp4",
            "assets/video/..\\Lesson.MP4", "assets/video/C:Lesson.mp4", "assets/video/.hidden.mp4", "assets/video/missing.mp4", "assets\\video\\Lesson.MP4", "",
        ] {
            assert!(read_media_at(&dir, bad).is_err(), "{bad}");
        }
        assert!(read_media_at(&std::env::temp_dir(), "assets/video/Lesson.MP4").unwrap_err().contains("not an OpenStage project"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_recorder_is_found_by_the_setting_then_beside_the_editor_and_a_missing_one_says_what_to_do() {
        let dir = std::env::temp_dir().join(format!("openstage-test-capture-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        let name = if cfg!(windows) { "openstage-capture.exe" } else { "openstage-capture" };
        // nothing anywhere: the message tells the author what to do
        let none = capture_program_in(None, &[dir.join("bin").join("editor.exe")]);
        assert_eq!(none, Err(NO_CAPTURE.to_string()));
        assert!(NO_CAPTURE.contains("OPENSTAGE_CAPTURE"));
        // beside the editor
        fs::write(dir.join("bin").join(name), b"x").unwrap();
        assert_eq!(capture_program_in(None, &[dir.join("bin").join("editor.exe")]), Ok(dir.join("bin").join(name)));
        // an empty setting is the same as none
        assert_eq!(capture_program_in(Some("  "), &[dir.join("bin").join("editor.exe")]), Ok(dir.join("bin").join(name)));
        // the setting wins, wherever it points
        fs::write(dir.join("elsewhere.exe"), b"x").unwrap();
        assert_eq!(capture_program_in(Some(dir.join("elsewhere.exe").to_str().unwrap()), &[dir.join("bin").join("editor.exe")]), Ok(dir.join("elsewhere.exe")));
        // a setting that points at nothing is an error that names the setting and the place, and does not quietly fall back
        let bad = capture_program_in(Some(dir.join("nope.exe").to_str().unwrap()), &[dir.join("bin").join("editor.exe")]);
        let message = bad.unwrap_err();
        assert!(message.starts_with("OPENSTAGE_CAPTURE is set to"), "{message}");
        assert!(message.contains("nope.exe"));
        // the repository's usual build folder
        let repo = dir.join("repo");
        fs::create_dir_all(repo.join("capture/target/release")).unwrap();
        fs::write(repo.join("capture/target/release").join(name), b"x").unwrap();
        assert_eq!(capture_program_in(None, &[repo.join("editor/src-tauri/target/debug/x.exe")]), Ok(repo.join("capture/target/release").join(name)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn key_combinations_are_checked_before_they_are_registered() {
        for good in ["Ctrl+Shift+F9", "CommandOrControl+Shift+F10", "Alt+F11", "F12", "ctrl+alt+r"] {
            assert!(parse_hotkey(good).is_ok(), "{good} should be accepted");
        }
        let plain = parse_hotkey("R").unwrap_err();
        assert!(plain.contains("not pressed by accident"), "{plain}");
        assert!(parse_hotkey("Shift").is_err());
        assert!(parse_hotkey("").is_err());
        assert!(parse_hotkey("   ").is_err());
        assert!(parse_hotkey("Ctrl+Banana").unwrap_err().contains("not a key combination"));
        assert!(parse_hotkey(&format!("Ctrl+{}", "A".repeat(80))).is_err());
        assert_eq!(parse_hotkey("Ctrl+Shift+F9").unwrap(), parse_hotkey("control + shift + f9").unwrap(), "case and spaces do not matter");
    }

    #[test]
    fn a_key_id_is_a_short_plain_word() {
        for good in ["start", "pause", "stop", "start-again", "f9"] {
            assert!(hotkey_id_ok(good), "{good}");
        }
        for bad in ["", "Start", "has space", "x\"y", "a".repeat(33).as_str(), "../x"] {
            assert!(!hotkey_id_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_missing_program_is_reported_as_missing() {
        let _turn = JOB_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _slot = JobSlot::take().ok().expect("free");
        assert!(matches!(run_job(Command::new("openstage-no-such-program-xyz")), Err(JobError::Missing)));
    }

    /// Runs the real publish.ts in preview mode on a copy of the minimal example. Needs Node and Python, so it
    /// only runs when OPENSTAGE_PYTHON is set.
    #[test]
    fn a_preview_runs_the_real_publishing_tool() {
        let _turn = JOB_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        if std::env::var("OPENSTAGE_PYTHON").is_err() || Command::new("node").arg("--version").output().is_err() {
            eprintln!("skipped: OPENSTAGE_PYTHON is not set, or node is missing");
            return;
        }
        let Some(script) = find_repo_file("player/publish.ts") else {
            eprintln!("skipped: publish.ts not found");
            return;
        };
        let example = script.parent().unwrap().parent().unwrap().join("examples/minimal.osproj");
        let mut files = vec![FileText { path: "project.json".into(), text: read_text(&example.join("project.json")).unwrap() }];
        for entry in fs::read_dir(example.join("slides")).unwrap().flatten() {
            files.push(FileText { path: format!("slides/{}", entry.file_name().to_str().unwrap()), text: read_text(&entry.path()).unwrap() });
        }
        if example.join("theme.json").is_file() {
            files.push(FileText { path: "theme.json".into(), text: read_text(&example.join("theme.json")).unwrap() });
        }
        let json = preview_blocking(&example, &files).expect("the preview is made");
        assert!(json.contains("\"ok\":true") && json.contains("\"preview\":true"), "{json}");
        let index = json.split("\"indexHtml\":\"").nth(1).and_then(|s| s.split('"').next()).expect("the page is named").replace("\\\\", "\\");
        assert!(Path::new(&index).is_file(), "{index}");
        assert!(Path::new(&index).parent().unwrap().join("player.js").is_file());
        // a project with problems still previews: a preview is for looking
        let _ = fs::remove_dir_all(Path::new(&index).parent().unwrap().parent().unwrap());
    }

    #[test]
    fn the_audio_cache_lists_only_complete_pairs() {
        let project = temp_project("narr-cache");
        let folder = project.join(".cache").join("narration");
        assert!(narration_cache_at(&project).unwrap().is_empty(), "no cache folder: nothing made yet");
        fs::create_dir_all(&folder).unwrap();
        let (a, b, c) = ("a".repeat(64), "b".repeat(64), "c".repeat(64));
        // a: sound and timings; b: sound only; c: timings only; plus junk
        fs::write(folder.join(format!("{a}.wav")), b"RIFF").unwrap();
        fs::write(folder.join(format!("{a}.json")), r#"{"duration": 12.345, "exactTimings": true, "cues": []}"#).unwrap();
        fs::write(folder.join(format!("{b}.wav")), b"RIFF").unwrap();
        fs::write(folder.join(format!("{c}.json")), r#"{"duration": 1}"#).unwrap();
        fs::write(folder.join("notes.json"), "{}").unwrap();
        // capitals are not a key (and Windows file names ignore case, so these must not share a letter with a, b or c)
        fs::write(folder.join(format!("{}.json", "E".repeat(64))), "{}").unwrap();
        fs::write(folder.join(format!("{}.wav", "E".repeat(64))), "x").unwrap();
        let listed = narration_cache_at(&project).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].hash, a);
        assert_eq!(listed[0].duration, 12.345);
        assert!(listed[0].exact_timings);
        // damaged timings are skipped, not fatal
        fs::write(folder.join(format!("{b}.json")), "{not json").unwrap();
        assert_eq!(narration_cache_at(&project).unwrap().len(), 1);
        // an estimate is reported as one
        fs::write(folder.join(format!("{b}.json")), r#"{"duration": 2.5, "exactTimings": false}"#).unwrap();
        let both = narration_cache_at(&project).unwrap();
        assert_eq!(both.iter().map(|n| (n.hash.clone(), n.exact_timings)).collect::<Vec<_>>(), vec![(a.clone(), true), (b.clone(), false)]);
        assert!(narration_cache_at(&std::env::temp_dir().join("openstage-no-such-folder-xyz")).is_err(), "not a project");
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn audio_is_read_by_its_key_and_nothing_else_can_be_named() {
        let project = temp_project("narr-read");
        let folder = project.join(".cache").join("narration");
        fs::create_dir_all(&folder).unwrap();
        let key = "d".repeat(64);
        fs::write(folder.join(format!("{key}.wav")), [1u8, 2, 3]).unwrap();
        fs::write(project.join("secret.txt"), "private").unwrap();
        assert_eq!(read_narration_audio_at(&project, &key).unwrap(), vec![1, 2, 3]);
        for bad in ["", "d", "../../secret", "..\\..\\secret", &format!("{key}.wav"), &"D".repeat(64), &format!("{}g", "d".repeat(63)), &"d".repeat(65)] {
            assert!(read_narration_audio_at(&project, bad).is_err(), "{bad}");
        }
        assert!(read_narration_audio_at(&project, &"e".repeat(64)).is_err(), "a key with no audio");
        assert!(read_narration_audio_at(&std::env::temp_dir(), &key).is_err(), "not a project");
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn a_place_for_the_about_window_is_the_one_found_or_what_would_be_used() {
        assert_eq!(about_where(Some(PathBuf::from("C:/x/python.exe")), "python, found on the PATH"), "C:/x/python.exe");
        assert_eq!(about_where(None, "python, found on the PATH"), "python, found on the PATH");
    }

    #[test]
    fn the_time_is_written_as_iso_in_utc() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(iso_utc(951_782_400), "2000-02-29T00:00:00Z", "a leap day");
        assert_eq!(iso_utc(1_792_000_000), "2026-10-14T17:46:40Z");
    }

    #[cfg(windows)]
    #[test]
    fn a_command_is_read_line_by_line_from_both_streams_and_a_failure_is_seen() {
        let _guard = JOB_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _slot = JobSlot::take().expect("a free slot");
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "echo one& echo two 1>&2& echo three& exit 3"]);
        let mut lines = Vec::new();
        let status = run_streaming(cmd, |l| lines.push(l.to_string())).ok().expect("it ran");
        lines.sort();
        assert_eq!(lines, vec!["one", "three", "two"]);
        assert_eq!(status.code(), Some(3));
        let missing = run_streaming(Command::new("openstage-no-such-program-xyz"), |_| {});
        assert!(matches!(missing, Err(JobError::Missing)));
    }

    #[cfg(windows)]
    #[test]
    fn stopping_a_streamed_command_stops_it() {
        let _guard = JOB_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _slot = JobSlot::take().expect("a free slot");
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "ping -n 30 127.0.0.1"]);
        let stopper = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(800));
            cancel_job_now();
        });
        let started = std::time::Instant::now();
        let outcome = run_streaming(cmd, |_| {});
        stopper.join().unwrap();
        assert!(matches!(outcome, Err(JobError::Cancelled)), "cancelled");
        assert!(started.elapsed() < Duration::from_secs(15), "it did not run to the end");
    }

    #[test]
    fn python_and_node_that_travel_with_the_program_are_found_beside_it() {
        let dir = std::env::temp_dir().join(format!("openstage-bundled-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("python")).unwrap();
        assert!(bundled_helper_in(&dir, "python", "python.exe").is_none(), "an empty folder holds nothing");
        fs::write(dir.join("python").join("python.exe"), b"x").unwrap();
        assert_eq!(bundled_helper_in(&dir, "python", "python.exe"), Some(dir.join("python").join("python.exe")));
        assert!(bundled_helper_in(&dir, "node", "node.exe").is_none(), "no node folder");
        fs::create_dir_all(dir.join("node").join("node.exe")).unwrap();
        assert!(bundled_helper_in(&dir, "node", "node.exe").is_none(), "a folder is not a program");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_is_kept_under_a_second_key_when_the_two_name_the_same_sound() {
        let project = temp_project("narr-reuse");
        let folder = project.join(".cache").join("narration");
        fs::create_dir_all(&folder).unwrap();
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        fs::write(folder.join(format!("{a}.wav")), [9u8, 8, 7]).unwrap();
        fs::write(folder.join(format!("{a}.json")), format!(r#"{{"hash": "sha256:{a}", "duration": 3.5, "exactTimings": false, "cues": [{{"text": "Hi"}}]}}"#)).unwrap();
        assert!(reuse_narration_audio_at(&project, &a, &b).unwrap(), "copied");
        assert_eq!(fs::read(folder.join(format!("{b}.wav"))).unwrap(), vec![9, 8, 7]);
        assert!(folder.join(format!("{a}.wav")).is_file(), "the first is still there");
        let meta: serde_json::Value = serde_json::from_str(&fs::read_to_string(folder.join(format!("{b}.json"))).unwrap()).unwrap();
        assert_eq!(meta["hash"], format!("sha256:{b}"), "the copy names itself");
        assert_eq!(meta["duration"], 3.5);
        assert_eq!(meta["cues"][0]["text"], "Hi");
        let listed = narration_cache_at(&project).unwrap();
        assert_eq!(listed.iter().map(|n| n.hash.clone()).collect::<Vec<_>>(), vec![a.clone(), b.clone()]);
        assert!(!folder.join(format!("{b}.wav.part")).exists(), "no temporary file is left");
        // Nothing is overwritten, and nothing is copied that is not there.
        fs::write(folder.join(format!("{b}.wav")), [1u8]).unwrap();
        assert!(!reuse_narration_audio_at(&project, &a, &b).unwrap(), "the new key already has its own audio");
        assert_eq!(fs::read(folder.join(format!("{b}.wav"))).unwrap(), vec![1]);
        assert!(!reuse_narration_audio_at(&project, &"c".repeat(64), &"d".repeat(64)).unwrap(), "no audio for the old key");
        assert!(!reuse_narration_audio_at(&project, &a, &a).unwrap(), "the same key");
        for bad in ["", "../x", &"A".repeat(64), &format!("{a}.wav")] {
            assert!(reuse_narration_audio_at(&project, bad, &b).is_err(), "{bad}");
            assert!(reuse_narration_audio_at(&project, &a, bad).is_err(), "{bad}");
        }
        assert!(reuse_narration_audio_at(&std::env::temp_dir(), &a, &b).is_err(), "not a project");
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn a_failing_speech_engine_is_explained_plainly() {
        let said = engine_failure("Kokoro is not available in this Python (kokoro). Set OPENSTAGE_KOKORO_PYTHON to a Python that has it, or use --no-generate.\n");
        assert!(said.starts_with("The speech engine is set up, but Kokoro is not installed in it."), "{said}");
        assert!(!said.contains("--no-generate"), "no command-line words for the author");
        let other = engine_failure("noise\nTraceback (most recent call last):\n  File x\nValueError: bad voice\n");
        assert!(other.starts_with("The speech engine stopped before it finished.") && other.contains("ValueError: bad voice"), "{other}");
        assert!(!other.contains("noise"), "only the last few lines");
        assert_eq!(engine_failure(""), "The speech engine stopped before it finished.");
    }

    #[test]
    fn making_audio_refuses_what_it_should_before_it_starts() {
        let _turn = JOB_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let project = temp_project("narr-make-checks");
        let engine = Path::new("python");
        assert!(make_narration_blocking(engine, &std::env::temp_dir(), &[], &[]).is_err(), "not a project");
        for bad in ["", "a,b", "a b", "../x", "a;b", "obj\"1", "a//b", "/a", "a/", "a/b/c", "a/../b", "a\\b"] {
            assert!(make_narration_blocking(engine, &project, &[], &[bad.to_string()]).is_err(), "{bad}");
        }
        // A voice that is not a listed one is refused before any engine starts (this engine does not even exist).
        let files: Vec<FileText> = narrated_slide_files("Hello.").into_iter().map(|mut f| { f.text = f.text.replace("af_heart", "\\\\\\\\server\\\\share\\\\voice.pt"); f }).collect();
        let refused = make_narration_blocking(Path::new("no-such-python-anywhere"), &project, &files, &[]).unwrap_err();
        assert!(refused.contains("is not one of the narration voices"), "{refused}");
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn only_listed_kokoro_voices_or_well_formed_engine_voices_are_narrated() {
        let list = r#"{"voices": ["af_heart", "bm_george"]}"#;
        let slide = |voice: &str| FileText {
            path: "slides/s1.json".into(),
            text: serde_json::json!({"baseLayer": {"objects": [{"id": "o", "narration": {"voice": voice, "script": "Hi"}}]}, "layers": []}).to_string(),
        };
        for voice in ["af_heart", "bm_george", "openai:alloy", "my-plugin:Voice_1.2"] {
            assert!(narration_voices_ok(&[slide(voice)], list).is_ok(), "{voice}");
        }
        for voice in ["af_heart,bm_george", "C:\\x\\voice.pt", "\\\\server\\share\\v.pt", "//server/share/v.pt", "../v.pt", "af_heart.pt",
                      "voices/af_heart", "AF_HEART", " af_heart", "", "openai:../x", "openai:a/b", "openai:a\\b", "Openai:alloy", ":alloy", "x:", "x:y", "openai:"] {
            let refused = narration_voices_ok(&[slide(voice)], list).unwrap_err();
            assert!(refused.contains("is not one of the narration voices"), "{voice}: {refused}");
        }
        // A cast member's voice counts too.
        let cast = FileText { path: "project.json".into(), text: r#"{"characters":[{"name":"A","voice":"\\\\server\\v.pt"}]}"#.into() };
        assert!(narration_voices_ok(&[cast], list).is_err());
        assert!(narration_voices_ok(&[slide("af_heart")], "not json").is_err(), "an unreadable list refuses rather than lets through");
    }

    #[test]
    fn an_object_or_an_interaction_item_can_be_named_but_nothing_else() {
        for good in ["obj-0001", "obj_1", "obj-0012/item-3", "a/b"] {
            assert!(narration_key_ok(good), "{good}");
        }
        for bad in ["", "/", "a/", "/b", "a//b", "a/b/c", "..", "../x", "a/..", "a b", "a,b", "a;b", "a\\b", "a/b c"] {
            assert!(!narration_key_ok(bad), "{bad}");
        }
    }

    fn narrated_slide_files(script: &str) -> Vec<FileText> {
        let slide = format!(
            r#"{{"baseLayer":{{"objects":[{{"id":"obj-1","narration":{{"script":"{script}","voice":"af_heart","speed":1.0,"lang":"en-US","pronunciations":[],"audioCache":null}}}}]}},"layers":[]}}"#
        );
        vec![
            FileText { path: "project.json".into(), text: r#"{"scenes":[{"slides":["s1"]}]}"#.into() },
            FileText { path: "slides/s1.json".into(), text: slide },
        ]
    }

    /// A speech engine that is a Python without Kokoro: the failure has to come back as a plain message, and
    /// the temporary copy of the project must not be left behind. Needs Python, so only with OPENSTAGE_PYTHON.
    #[test]
    fn an_engine_without_kokoro_says_so_and_cleans_up() {
        let _turn = JOB_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(python) = std::env::var("OPENSTAGE_PYTHON") else {
            eprintln!("skipped: OPENSTAGE_PYTHON is not set");
            return;
        };
        let project = temp_project("narr-nokokoro");
        let leftovers = || fs::read_dir(std::env::temp_dir()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with(&format!("openstage-author-narrate-{}-", std::process::id()))).count();
        let found = std::process::Command::new(&python).arg("-c").arg("import kokoro").output().map(|o| o.status.success()).unwrap_or(false);
        if found {
            eprintln!("skipped: this Python has Kokoro, so it would really make audio");
            let _ = fs::remove_dir_all(&project);
            return;
        }
        let engine = PathBuf::from(&python);
        let json = make_narration_blocking(&engine, &project, &narrated_slide_files("A sentence nobody has narrated yet."), &["obj-1".to_string()]).expect("a failing engine is a result, not a crash");
        assert!(json.contains("\"ok\":false") && json.contains("Kokoro is not installed"), "{json}");
        assert_eq!(leftovers(), 0, "the temporary copy is removed");
        assert!(!project.join(".cache").exists(), "nothing was made, so nothing was cached");
        let _ = fs::remove_dir_all(&project);
    }

    /// Audio that already exists needs no speech model at all, so this can run with any Python.
    #[test]
    fn audio_that_exists_is_found_without_the_speech_model() {
        let _turn = JOB_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(python) = std::env::var("OPENSTAGE_PYTHON") else {
            eprintln!("skipped: OPENSTAGE_PYTHON is not set");
            return;
        };
        let Some(script) = find_repo_file("player/publish.ts") else {
            eprintln!("skipped: repository not found");
            return;
        };
        let example = script.parent().unwrap().parent().unwrap().join("examples/minimal.osproj");
        let mut files = vec![FileText { path: "project.json".into(), text: read_text(&example.join("project.json")).unwrap() }];
        for entry in fs::read_dir(example.join("slides")).unwrap().flatten() {
            files.push(FileText { path: format!("slides/{}", entry.file_name().to_str().unwrap()), text: read_text(&entry.path()).unwrap() });
        }
        let before = narration_cache_at(&example).unwrap();
        assert!(!before.is_empty(), "the example comes with its audio");
        let json = make_narration_blocking(Path::new(&python), &example, &files, &["obj-0002".to_string()]).expect("runs");
        assert_eq!(json, r#"{"ok":true}"#);
        assert_eq!(narration_cache_at(&example).unwrap().len(), before.len(), "nothing new was made or lost");
    }

    // ---- AI services and voice plugins

    fn args_of(cmd: &Command) -> Vec<String> {
        cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect()
    }
    fn env_of(cmd: &Command, name: &str) -> Option<String> {
        cmd.get_envs().find(|(k, _)| *k == std::ffi::OsStr::new(name)).and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
    }

    const AI_JSON: &str = r#"{"keys":{"pexels":"stock-key"},"ai":{
        "keys":{"openai":" sk-live-1 ","elevenlabs":"xi-2","somewhere":"else"},
        "allowed":{"openai":"2026-10-14T10:00:00Z","elevenlabs":"2026-10-14T10:00:00Z"},
        "models":{"openai":{"speech":"tts-1","picture":"bad name!"}},
        "plugins":{"tone-voice":true,"Evil One":true,"off-one":false,"../x":true}}}"#;

    #[test]
    fn what_the_author_allowed_is_read_from_the_settings() {
        let ai = AiSettings::parse(AI_JSON);
        assert_eq!(ai.keys.get("openai").map(String::as_str), Some("sk-live-1"), "the key is trimmed");
        assert!(ai.keys.contains_key("openai") && !ai.keys.contains_key("elevenlabs") && !ai.keys.contains_key("somewhere") && !ai.keys.contains_key("pexels"), "only the services OpenStage knows; an old file that names another is not trusted");
        assert!(ai.allowed.contains("openai") && !ai.allowed.contains("elevenlabs"), "a yes to a service OpenStage does not know means nothing");
        assert_eq!(ai.models.get(&("openai".to_string(), "speech".to_string())).map(String::as_str), Some("tts-1"));
        assert!(!ai.models.contains_key(&("openai".to_string(), "picture".to_string())), "a model name with odd characters is dropped");
        assert_eq!(ai.plugins, vec!["tone-voice".to_string()], "only valid ids that are switched on");
    }

    #[test]
    fn nothing_is_allowed_when_the_settings_say_nothing() {
        for text in ["", "{}", "not json", r#"{"ai":[]}"#, r#"{"ai":{"keys":{"openai":"k"}}}"#] {
            let ai = AiSettings::parse(text);
            assert!(!ai.may_use("openai") && !ai.may_use("elevenlabs"), "{text}");
            assert!(ai.plugins.is_empty());
        }
        let ai = AiSettings::parse(r#"{"ai":{"allowed":{"openai":true}}}"#);
        assert!(!ai.may_use("openai"), "yes without a key is still nothing to send with");
        assert!(AiSettings::parse(r#"{"ai":{"keys":{"openai":"k"},"allowed":{"openai":true}}}"#).may_use("openai"));
    }

    #[test]
    fn a_tool_is_given_the_key_only_of_a_service_that_was_allowed_and_never_on_the_command_line() {
        let ai = AiSettings::parse(AI_JSON);
        let mut cmd = Command::new("python");
        apply_ai(&mut cmd, &ai, Some(Path::new("C:\\plugins")));
        assert_eq!(env_of(&cmd, "OPENSTAGE_KEY_OPENAI").as_deref(), Some("sk-live-1"));
        assert_eq!(env_of(&cmd, "OPENSTAGE_KEY_ELEVENLABS"), None, "a key for a service OpenStage does not know is not handed over, even with a yes beside it");
        assert_eq!(env_of(&cmd, "OPENSTAGE_MODEL_OPENAI_SPEECH").as_deref(), Some("tts-1"));
        assert_eq!(env_of(&cmd, "PYTHONIOENCODING").as_deref(), Some("utf-8"));
        let args = args_of(&cmd);
        assert_eq!(args, vec!["--allow-network", "openai", "--plugins-dir", "C:\\plugins", "--plugins-enabled", "tone-voice"]);
        assert!(!args.iter().any(|a| a.contains("sk-live-1")), "no key where other programs can read it");
    }

    #[test]
    fn nothing_is_offered_to_a_tool_when_nothing_is_allowed() {
        let mut cmd = Command::new("python");
        apply_ai(&mut cmd, &AiSettings::default(), None);
        assert!(args_of(&cmd).is_empty());
        assert_eq!(env_of(&cmd, "OPENSTAGE_KEY_OPENAI"), None);
    }

    #[test]
    fn a_picture_that_came_back_is_checked_before_it_is_saved() {
        let project = temp_project("ai-save");
        let png = [&[0x89u8, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a][..], &[0u8; 16][..]].concat();
        let webp = [&b"RIFF"[..], &[36u8, 0, 0, 0][..], &b"WEBPVP8 "[..], &[0u8; 28][..]].concat();
        let first = save_generated_picture_at(&project, "a-red-barn", &webp).unwrap();
        assert_eq!(first, "assets/images/ai-a-red-barn.webp");
        let second = save_generated_picture_at(&project, "a-red-barn", &webp).unwrap();
        assert_eq!(second, "assets/images/ai-a-red-barn-2.webp", "never overwrites");
        assert_eq!(fs::read(project.join(&first)).unwrap(), webp);
        assert!(save_generated_picture_at(&project, "x", &png).is_err(), "a PNG is not what was asked for");
        assert!(save_generated_picture_at(&project, "x", b"<html>not a picture</html>").is_err());
        assert!(save_generated_picture_at(&project, "x", &[]).is_err());
        assert!(save_generated_picture_at(&project, "x", b"ID3\x04\0\0\0\0\0\0").is_err(), "a sound is not a picture");
        assert!(save_generated_picture_at(&std::env::temp_dir(), "x", &webp).is_err(), "not a project");
        let odd = save_generated_picture_at(&project, "../../Windows/System32 evil", &webp).unwrap();
        assert!(odd.starts_with("assets/images/ai-") && !odd.contains(".."), "{odd}");
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn a_name_for_the_file_comes_from_the_first_words() {
        assert_eq!(name_from_prompt("A red barn in the snow at dawn, painted"), "A-red-barn-in-the");
        assert_eq!(name_from_prompt("   "), "");
    }

    #[test]
    fn a_narration_failure_is_explained_in_the_engines_own_words() {
        let said = engine_failure("  failed      a  (OpenAI did not accept the key.)\nNOT MADE: OpenAI did not accept the key. Check the key in Settings.\nNOT MADE: The plugin 'x' stopped before it answered.\n");
        assert_eq!(said, "OpenAI did not accept the key. Check the key in Settings. The plugin 'x' stopped before it answered.");
        let both = engine_failure("NOT MADE: Kokoro is not available in this Python (kokoro). Set OPENSTAGE_KOKORO_PYTHON to a Python that has it, or use --no-generate.\nNOT MADE: Kokoro is not available in this Python (kokoro). Set OPENSTAGE_KOKORO_PYTHON to a Python that has it, or use --no-generate.\n");
        assert!(both.starts_with("The speech engine is set up, but Kokoro is not installed in it.") && !both.contains("--no-generate"), "{both}");
    }

    #[test]
    fn plugins_are_listed_and_a_service_that_was_not_allowed_is_refused_by_the_tool() {
        let _turn = JOB_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(python) = std::env::var("OPENSTAGE_PYTHON") else {
            eprintln!("skipped: OPENSTAGE_PYTHON is not set");
            return;
        };
        let Some(script) = find_repo_file("tools/generate.py") else {
            eprintln!("skipped: repository not found");
            return;
        };
        let plugins = script.parent().unwrap().parent().unwrap().join("examples").join("plugins");
        let ai = AiSettings::parse(r#"{"ai":{"plugins":{"tone-voice":true}}}"#);
        let listed = run_generate(Path::new(&python), "plugins", &serde_json::json!({}), &ai, Some(&plugins)).expect("runs");
        assert_eq!(listed["ok"], true);
        assert_eq!(listed["plugins"][0]["id"], "tone-voice");
        assert_eq!(listed["plugins"][0]["enabled"], true);
        let refused = run_generate(Path::new(&python), "check", &serde_json::json!({ "service": "openai" }), &AiSettings::default(), None).expect("runs");
        assert_eq!(refused["ok"], false);
        assert!(refused["message"].as_str().unwrap().contains("has not been allowed"), "{refused}");
    }

    #[test]
    fn making_a_picture_refuses_what_it_should_before_it_starts() {
        let project = temp_project("ai-make-checks");
        let ai = AiSettings::default();
        let request = serde_json::json!({ "service": "openai", "prompt": "a barn" });
        assert!(ai_make_blocking(Path::new("python"), &std::env::temp_dir(), "picture", &request, &ai).is_err(), "not a project");
        assert!(ai_make_blocking(Path::new("python"), &project, "video", &request, &ai).is_err(), "only a picture can be made");
        assert!(ai_make_blocking(Path::new("python"), &project, "sound", &request, &ai).is_err(), "a sound maker is not built");
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn a_path_becomes_a_safe_file_address() {
        assert_eq!(file_url(r"C:\Users\Example\AppData\Local\Temp\openstage-author-preview\index.html"), "file:///C:/Users/Example/AppData/Local/Temp/openstage-author-preview/index.html");
        assert_eq!(file_url(r"D:\My Course & Notes #1\a%b.html"), "file:///D:/My%20Course%20%26%20Notes%20%231/a%25b.html");
        assert_eq!(file_url("C:\\caf\u{e9}\\x.html"), "file:///C:/caf%C3%A9/x.html");
        for hostile in ["a\"b", "a^b", "a|b", "a<b>", "a b", "a;b", "a'b"] {
            let url = file_url(hostile);
            assert!(url.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/' | b':' | b'%')), "{url}");
        }
    }

    #[test]
    fn a_registry_answer_is_read_for_its_value() {
        let prog = "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\Shell\\Associations\\UrlAssociations\\https\\UserChoice\r\n    ProgId    REG_SZ    ChromeHTML\r\n\r\n";
        assert_eq!(reg_value(prog).as_deref(), Some("ChromeHTML"));
        let cmd = "\r\nHKEY_CLASSES_ROOT\\ChromeHTML\\shell\\open\\command\r\n    (Default)    REG_SZ    \"C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe\" --single-argument %1\r\n\r\n";
        assert_eq!(reg_value(cmd).as_deref(), Some("\"C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe\" --single-argument %1"));
        let expand = "    (Default)    REG_EXPAND_SZ    %ProgramFiles%\\Mozilla Firefox\\firefox.exe -osint -url \"%1\"";
        assert_eq!(reg_value(expand).as_deref(), Some("%ProgramFiles%\\Mozilla Firefox\\firefox.exe -osint -url \"%1\""));
        assert_eq!(reg_value(""), None);
        assert_eq!(reg_value("ERROR: The system was unable to find the specified registry key or value."), None);
    }

    #[test]
    fn a_browsers_own_command_is_given_the_page_in_place_of_its_percent_one() {
        let url = "file:///C:/p/index.html";
        assert_eq!(browser_command_line("\"C:\\chrome.exe\" --single-argument %1", url), "\"C:\\chrome.exe\" --single-argument file:///C:/p/index.html");
        assert_eq!(browser_command_line("firefox.exe -osint -url \"%1\"", url), "firefox.exe -osint -url \"file:///C:/p/index.html\"");
        assert_eq!(browser_command_line("\"C:\\edge.exe\" --app=%L", url), "\"C:\\edge.exe\" --app=file:///C:/p/index.html");
        assert_eq!(browser_command_line("\"C:\\odd.exe\"", url), "\"C:\\odd.exe\" file:///C:/p/index.html", "a command with no place for it gets it on the end");
    }

    #[test]
    fn only_a_plain_program_id_is_used_in_a_registry_path() {
        for good in ["ChromeHTML", "MSEdgeHTM", "FirefoxURL-308046B0AF4A39CB", "AppXabc123"] {
            assert!(plain_prog_id(good), "{good}");
        }
        for bad in ["", "a\\b", "a b", "a\"b", "..\\x", "a&b", &"x".repeat(81)] {
            assert!(!plain_prog_id(bad), "{bad}");
        }
    }

    #[test]
    fn unused_narration_audio_is_deleted_by_key_and_nothing_else_is_touched() {
        let project = temp_project("clear-audio");
        let folder = project.join(".cache").join("narration");
        fs::create_dir_all(&folder).unwrap();
        let (a, b, c) = ("a".repeat(64), "b".repeat(64), "c".repeat(64));
        for key in [&a, &b, &c] {
            fs::write(folder.join(format!("{key}.wav")), [1u8, 2, 3, 4]).unwrap();
            fs::write(folder.join(format!("{key}.json")), "{}").unwrap();
        }
        fs::write(folder.join("notes.txt"), "mine").unwrap();
        fs::write(project.join("project.json.keep"), "mine").unwrap();
        let listed = narration_cache_at(&project).unwrap();
        assert!(listed.iter().all(|c| c.size == 4), "the size of each audio file is reported");

        assert_eq!(delete_narration_audio_at(&project, &[a.clone(), b.clone()]).unwrap(), 2);
        assert!(!folder.join(format!("{a}.wav")).exists() && !folder.join(format!("{a}.json")).exists());
        assert!(!folder.join(format!("{b}.wav")).exists());
        assert!(folder.join(format!("{c}.wav")).exists() && folder.join(format!("{c}.json")).exists(), "audio not named is kept");
        assert!(folder.join("notes.txt").exists() && project.join("project.json.keep").exists() && project.join("project.json").exists(), "nothing else is touched");
        assert_eq!(delete_narration_audio_at(&project, &[a.clone()]).unwrap(), 0, "audio that is already gone counts for nothing");
        assert_eq!(delete_narration_audio_at(&project, &[]).unwrap(), 0);

        for bad in ["", "d", "../../project", "..\\..\\project", &format!("{c}.wav"), &"D".repeat(64), &"c".repeat(63), &"c".repeat(65)] {
            assert!(delete_narration_audio_at(&project, &[c.clone(), bad.to_string()]).is_err(), "{bad}");
        }
        assert!(folder.join(format!("{c}.wav")).exists(), "one bad key stops everything: nothing is deleted");
        assert!(delete_narration_audio_at(&std::env::temp_dir(), &[c.clone()]).is_err(), "not a project");
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn a_voice_and_a_language_are_checked_before_anything_is_asked_of_the_tool() {
        for good in ["af_heart", "openai:alloy", "my-plugin:narrator", "ef_dora"] {
            assert!(voice_name_ok(good), "{good}");
        }
        for bad in ["", "bad\nvoice", "bad\u{0}voice", &"v".repeat(101)] {
            assert!(!voice_name_ok(bad), "{bad:?}");
        }
        for good in ["en-US", "fr", "pt-BR", "zh"] {
            assert!(language_ok(good), "{good}");
        }
        for bad in ["", "en US", "en_US", "../x", &"l".repeat(17), "\u{e9}n"] {
            assert!(!language_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_sample_is_read_only_if_it_is_named_like_one_and_is_a_sensible_size() {
        let cache = temp_project("sample-read");
        let key = "a".repeat(64);
        fs::write(cache.join(format!("{key}.wav")), b"RIFFdata").unwrap();
        assert_eq!(read_sample_at(&cache, &format!("{key}.wav")).unwrap(), b"RIFFdata");
        fs::write(cache.join("project.json.bak"), "mine").unwrap();
        for bad in ["", "project.json", "project.json.bak", "../project.json", "..\\project.json", &format!("{key}.json"), &format!("{key}.wav.wav"), &format!("{}.wav", "A".repeat(64)), &format!("{}.wav", "a".repeat(63)), &format!("sub/{key}.wav")] {
            assert!(read_sample_at(&cache, bad).is_err(), "{bad}");
        }
        assert!(read_sample_at(&cache, &format!("{}.wav", "b".repeat(64))).is_err(), "named like a sample but not there");
        let big = cache.join(format!("{}.wav", "c".repeat(64)));
        fs::File::create(&big).unwrap().set_len(MAX_SAMPLE_BYTES + 1).unwrap();
        assert!(read_sample_at(&cache, &format!("{}.wav", "c".repeat(64))).unwrap_err().contains("larger"));
        let _ = fs::remove_dir_all(&cache);
    }

    #[test]
    fn a_voice_sample_is_made_by_the_tool_kept_and_asks_nothing_of_a_service_that_was_not_allowed() {
        use base64::Engine;
        let _turn = JOB_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(python) = std::env::var("OPENSTAGE_PYTHON") else {
            eprintln!("skipped: OPENSTAGE_PYTHON is not set");
            return;
        };
        let Some(script) = find_repo_file("tools/voice_sample.py") else {
            eprintln!("skipped: repository not found");
            return;
        };
        let plugins = script.parent().unwrap().parent().unwrap().join("examples").join("plugins");
        let cache = temp_project("sample-tool").join("samples");
        let ai = AiSettings::parse(r#"{"ai":{"plugins":{"tone-voice":true}}}"#);

        let first: serde_json::Value = serde_json::from_str(&voice_sample_blocking(Path::new(&python), "tone-voice:low", "en-US", &cache, &ai, Some(&plugins)).expect("runs")).unwrap();
        assert_eq!(first["ok"], true, "{first}");
        assert_eq!(first["cached"], false);
        assert_eq!((first["engine"].as_str(), first["where"].as_str()), (Some("tone-voice"), Some("computer")));
        let wav = base64::engine::general_purpose::STANDARD.decode(first["audio"].as_str().unwrap()).unwrap();
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        let second: serde_json::Value = serde_json::from_str(&voice_sample_blocking(Path::new(&python), "tone-voice:low", "en-US", &cache, &ai, Some(&plugins)).expect("runs")).unwrap();
        assert_eq!((second["ok"].clone(), second["cached"].clone()), (true.into(), true.into()), "the sample is kept");

        let off: serde_json::Value = serde_json::from_str(&voice_sample_blocking(Path::new(&python), "openai:alloy", "en-US", &cache, &AiSettings::default(), None).expect("runs")).unwrap();
        assert_eq!(off["ok"], false);
        assert!(off["message"].as_str().unwrap().contains("has not been allowed"), "{off}");
        assert!(voice_sample_blocking(Path::new(&python), "bad\nvoice", "en-US", &cache, &ai, None).is_err());
        assert!(voice_sample_blocking(Path::new(&python), "af_heart", "en US", &cache, &ai, None).is_err());
        let _ = fs::remove_dir_all(cache.parent().unwrap());
    }

    fn recording_in(project: &Path, name: &str) -> PathBuf {
        let folder = project.join("captures").join(name);
        fs::create_dir_all(folder.join("takes").join("take-001")).unwrap();
        fs::write(folder.join("capture.json"), "{\"format\":\"openstage-capture-project\",\"title\":\"Demo\"}").unwrap();
        fs::write(folder.join("takes").join("take-001").join("take.json"), "{\"id\":1}").unwrap();
        fs::write(folder.join("takes").join("take-001").join("screen.mp4"), [0u8, 1, 2]).unwrap();
        folder
    }

    #[test]
    fn a_recording_is_named_by_one_plain_folder_name() {
        for good in ["Demo.capture", "Week 3 demo.capture", "Caf\u{e9}.capture", "a-b_c.capture"] {
            assert!(recording_name_ok(good), "{good}");
        }
        for bad in ["", ".capture", " .capture", "Demo", "Demo.capture.txt", "../Demo.capture", "a/b.capture", "a\\b.capture", "C:.capture", "x..y.capture", "bad\u{0}.capture", "a*b.capture", &format!("{}.capture", "x".repeat(100))] {
            assert!(!recording_name_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_place_inside_a_recording_is_plain_names_and_nothing_that_climbs_out() {
        assert_eq!(recording_rel("").unwrap(), PathBuf::new());
        assert_eq!(recording_rel("takes/take-001/take.json").unwrap(), PathBuf::from("takes").join("take-001").join("take.json"));
        for bad in ["/takes", "takes/", "takes//x", "..", "../x", "takes/../x", "./x", "a\\b", "C:/x", "takes/x:y", "a/b/c/d/e/f/g", "x\u{0}y"] {
            assert!(recording_rel(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_recordings_of_a_course_are_listed_and_read_and_nothing_else_is_reachable() {
        let project = temp_project("recordings");
        assert_eq!(list_recordings_at(&project).unwrap(), Vec::<String>::new(), "no captures folder yet");
        recording_in(&project, "B demo.capture");
        recording_in(&project, "A demo.capture");
        fs::create_dir_all(project.join("captures").join("not a recording")).unwrap();
        fs::create_dir_all(project.join("captures").join("empty.capture")).unwrap();
        assert_eq!(list_recordings_at(&project).unwrap(), vec!["A demo.capture".to_string(), "B demo.capture".to_string()], "only real recordings, in order");

        assert!(read_recording_text_at(&project, "A demo.capture", "capture.json").unwrap().unwrap().contains("openstage-capture-project"));
        assert_eq!(read_recording_text_at(&project, "A demo.capture", "takes/take-001/take.json").unwrap().as_deref(), Some("{\"id\":1}"));
        assert_eq!(read_recording_text_at(&project, "A demo.capture", "edit.json").unwrap(), None, "no edit yet");
        assert_eq!(recording_folders_at(&project, "A demo.capture", "takes").unwrap(), vec!["take-001".to_string()]);
        assert_eq!(recording_folders_at(&project, "A demo.capture", "nothing").unwrap(), Vec::<String>::new());

        assert!(read_recording_text_at(&project, "A demo.capture", "takes/take-001/screen.mp4").is_err(), "a video is not text");
        assert!(read_recording_text_at(&project, "A demo.capture", "../../project.json").is_err(), "cannot climb out");
        assert!(read_recording_text_at(&project, "../x.capture", "capture.json").is_err(), "a name is not a path");
        assert!(read_recording_text_at(&project, "Missing.capture", "capture.json").is_err());
        assert!(read_recording_text_at(&std::env::temp_dir(), "A demo.capture", "capture.json").is_err(), "not a project");
        assert!(list_recordings_at(&std::env::temp_dir()).is_err());
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn a_takes_interaction_log_can_be_read_as_text_and_no_other_file_that_is_not_json() {
        let project = temp_project("interaction-log");
        let folder = recording_in(&project, "Demo.capture");
        let log = "{\"t\":0,\"type\":\"window\",\"title\":\"x\",\"process\":\"x.exe\"}\n";
        fs::write(folder.join("takes").join("take-001").join("events.jsonl"), log).unwrap();
        assert_eq!(read_recording_text_at(&project, "Demo.capture", "takes/take-001/events.jsonl").unwrap().as_deref(), Some(log));
        assert_eq!(read_recording_text_at(&project, "Demo.capture", "takes/take-002/events.jsonl").unwrap(), None, "no such take, no log");
        for bad in ["events.jsonl", "takes/events.jsonl", "takes/take-001/other.jsonl", "takes/take-/events.jsonl", "takes/take-1a/events.jsonl", "takes/take-001/sub/events.jsonl", "takes/take-001/screen.mp4", "takes/take-001/mic.wav"] {
            assert!(read_recording_text_at(&project, "Demo.capture", bad).is_err() || read_recording_text_at(&project, "Demo.capture", bad).unwrap().is_none(), "{bad:?}");
        }
        assert!(read_recording_text_at(&project, "Demo.capture", "takes/take-001/screen.mp4").is_err(), "a video is still not text");
        assert!(read_recording_text_at(&project, "Demo.capture", "takes/take-001/other.jsonl").is_err(), "only the interaction log");
        assert!(read_recording_text_at(&project, "Demo.capture", "takes/take-001/../take-001/events.jsonl").is_err(), "no climbing");
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn the_picture_of_a_step_is_saved_as_a_real_png_under_a_safe_name_and_nothing_is_overwritten() {
        let project = temp_project("step-picture");
        let png: Vec<u8> = [&[0x89u8, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a][..], &[0u8; 40][..]].concat();
        let first = save_step_picture_at(&project, "Sample lesson step-3!", &png).unwrap();
        assert_eq!(first, "assets/images/Sample-lesson-step-3.png");
        assert_eq!(fs::read(project.join(&first)).unwrap(), png);
        let second = save_step_picture_at(&project, "Sample lesson step-3!", &png).unwrap();
        assert_eq!(second, "assets/images/Sample-lesson-step-3-2.png", "a name that is taken is never overwritten");
        assert_eq!(save_step_picture_at(&project, "///", &png).unwrap(), "assets/images/step.png", "a hint with nothing usable still gets a name");
        let names: Vec<String> = fs::read_dir(project.join("assets").join("images")).unwrap().flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
        assert!(names.iter().all(|n| n.ends_with(".png")), "no half-written file is left: {names:?}");
        for bad in [&b"GIF89a......"[..], &b"\x89PNG"[..], &b""[..], &[0xffu8, 0xd8, 0xff, 0xe0][..], &b"<svg></svg>"[..]] {
            assert!(save_step_picture_at(&project, "x", bad).is_err(), "{bad:?}");
        }
        let huge = [&png[..8], &vec![0u8; DECK_PICTURE_MAX + 1][..]].concat();
        assert!(save_step_picture_at(&project, "x", &huge).is_err(), "too large");
        assert!(save_step_picture_at(&std::env::temp_dir(), "x", &png).is_err(), "not a project");
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn steps_are_saved_whole_into_steps_json_and_only_the_edit_and_the_steps_are_ever_written() {
        let project = temp_project("recording-steps");
        let folder = recording_in(&project, "Demo.capture");
        write_recording_steps_at(&project, "Demo.capture", "{\"steps\":[]}").unwrap();
        assert_eq!(fs::read_to_string(folder.join("steps.json")).unwrap(), "{\"steps\":[]}");
        write_recording_steps_at(&project, "Demo.capture", "{\"steps\":[1]}").unwrap();
        assert_eq!(read_recording_text_at(&project, "Demo.capture", "steps.json").unwrap().as_deref(), Some("{\"steps\":[1]}"), "replaced");
        assert!(!folder.join("steps.json.tmp").exists(), "no half-written file is left");
        for bad in ["", "not json", "[1,2]", "{\"unfinished\":"] {
            assert!(write_recording_steps_at(&project, "Demo.capture", bad).is_err(), "{bad:?}");
        }
        assert_eq!(fs::read_to_string(folder.join("steps.json")).unwrap(), "{\"steps\":[1]}", "a refused list changes nothing");
        assert!(write_recording_steps_at(&project, "../Demo.capture", "{}").is_err());
        assert!(write_recording_steps_at(&project, "Missing.capture", "{}").is_err());
        for bad_file in ["capture.json", "../edit.json", "edit.json.tmp", "takes/take-001/take.json", ""] {
            assert!(write_recording_json_at(&project, "Demo.capture", bad_file, "x", "{}").is_err(), "{bad_file:?}");
        }
        assert_eq!(fs::read_to_string(folder.join("capture.json")).unwrap(), "{\"format\":\"openstage-capture-project\",\"title\":\"Demo\"}", "nothing else was touched");
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn an_edit_is_saved_whole_into_edit_json_and_nothing_else_is_written() {
        let project = temp_project("recording-edit");
        let folder = recording_in(&project, "Demo.capture");
        write_recording_edit_at(&project, "Demo.capture", "{\"version\":1,\"tracks\":[]}").unwrap();
        assert_eq!(fs::read_to_string(folder.join("edit.json")).unwrap(), "{\"version\":1,\"tracks\":[]}");
        write_recording_edit_at(&project, "Demo.capture", "{\"version\":2}").unwrap();
        assert_eq!(read_recording_text_at(&project, "Demo.capture", "edit.json").unwrap().as_deref(), Some("{\"version\":2}"), "replaced");
        assert!(!folder.join("edit.json.tmp").exists(), "no half-written file is left");
        for bad in ["", "not json", "[1,2]", "5", "{\"unfinished\":"] {
            assert!(write_recording_edit_at(&project, "Demo.capture", bad).is_err(), "{bad:?}");
        }
        assert_eq!(fs::read_to_string(folder.join("edit.json")).unwrap(), "{\"version\":2}", "a refused edit changes nothing");
        assert!(write_recording_edit_at(&project, "../Demo.capture", "{}").is_err());
        assert!(write_recording_edit_at(&project, "Missing.capture", "{}").is_err());
        assert!(write_recording_edit_at(&project, "Demo.capture", &format!("{{\"x\":\"{}\"}}", "a".repeat(9 * 1024 * 1024))).is_err(), "too large");
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn the_edit_a_new_edit_replaces_is_kept_under_one_name_and_never_written_over() {
        let project = temp_project("recording-keep");
        let folder = recording_in(&project, "Demo.capture");
        for good in ["edit-before-take-2.json", "edit-before-take-12.json", "edit-before-take-9999.json"] {
            assert!(kept_edit_name_ok(good), "{good}");
        }
        for bad in ["edit.json", "steps.json", "capture.json", "edit-before-take-.json", "edit-before-take-12345.json", "edit-before-take-2.json.tmp", "edit-before-take-x.json", "../edit-before-take-2.json", "edit-before-take-2/x.json", "Edit-before-take-2.json", ""] {
            assert!(!kept_edit_name_ok(bad), "{bad:?}");
            assert!(keep_recording_edit_at(&project, "Demo.capture", bad, "{}").is_err(), "{bad:?}");
        }
        keep_recording_edit_at(&project, "Demo.capture", "edit-before-take-2.json", "{\"version\":1}").unwrap();
        assert_eq!(fs::read_to_string(folder.join("edit-before-take-2.json")).unwrap(), "{\"version\":1}");
        assert!(!folder.join("edit-before-take-2.json.tmp").exists(), "no half-written file is left");
        keep_recording_edit_at(&project, "Demo.capture", "edit-before-take-2.json", "{\"version\":1}").expect("the same text again is what a save tried again asks for");
        let refused = keep_recording_edit_at(&project, "Demo.capture", "edit-before-take-2.json", "{\"version\":2}").unwrap_err();
        assert!(refused.contains("not written over"), "{refused}");
        assert_eq!(fs::read_to_string(folder.join("edit-before-take-2.json")).unwrap(), "{\"version\":1}", "the older copy is still there");
        for bad in ["", "not json", "[1,2]", "{\"unfinished\":"] {
            assert!(keep_recording_edit_at(&project, "Demo.capture", "edit-before-take-3.json", bad).is_err(), "{bad:?}");
        }
        assert!(!folder.join("edit-before-take-3.json").exists(), "a refused copy leaves nothing");
        assert!(keep_recording_edit_at(&project, "../Demo.capture", "edit-before-take-4.json", "{}").is_err());
        assert!(keep_recording_edit_at(&project, "Missing.capture", "edit-before-take-4.json", "{}").is_err());
        assert!(!folder.join("edit.json").exists(), "keeping a copy does not write the edit");
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn a_table_of_questions_is_read_however_a_spreadsheet_saved_it_and_the_template_is_written_for_excel() {
        let dir = std::env::temp_dir().join(format!("openstage-test-questions-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // UTF-8 with Excel's byte order mark: the mark is not part of the words.
        fs::write(dir.join("a.csv"), b"\xEF\xBB\xBFQuestion,A\nCaf\xC3\xA9?,x\n").unwrap();
        assert_eq!(read_question_file_at(&dir.join("a.csv")).unwrap(), "Question,A\nCaf\u{e9}?,x\n");
        // Excel's plain "CSV (Comma delimited)": the Windows Western code page, with a curly quote and an accent.
        fs::write(dir.join("b.CSV"), b"Question\nIt\x92s caf\xE9\n").unwrap();
        assert_eq!(read_question_file_at(&dir.join("b.CSV")).unwrap(), "Question\nIt\u{2019}s caf\u{e9}\n");
        // Excel's "Unicode Text": UTF-16 with a mark, tab separated.
        let mut utf16 = vec![0xFF, 0xFE];
        for u in "Question\tA\n\u{e9}\ty\n".encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        fs::write(dir.join("c.txt"), utf16).unwrap();
        assert_eq!(read_question_file_at(&dir.join("c.txt")).unwrap(), "Question\tA\n\u{e9}\ty\n");
        // Only a table, of a sensible size.
        fs::write(dir.join("d.xlsx"), b"PK").unwrap();
        assert!(read_question_file_at(&dir.join("d.xlsx")).unwrap_err().contains("CSV UTF-8"));
        fs::write(dir.join("big.csv"), vec![b'a'; (MAX_QUESTION_FILE + 1) as usize]).unwrap();
        assert!(read_question_file_at(&dir.join("big.csv")).unwrap_err().contains("larger than 2 MB"));
        fs::create_dir_all(dir.join("folder.csv")).unwrap();
        assert!(read_question_file_at(&dir.join("folder.csv")).is_err(), "a folder is not a file");
        assert!(read_question_file_at(&dir.join("missing.csv")).is_err());
        // A QTI file is read as the bytes it is, a zip as well as a .xml file; other kinds are refused.
        fs::write(dir.join("q.zip"), [0x50u8, 0x4B, 0x03, 0x04, 0x00]).unwrap();
        assert_eq!(read_qti_file_at(&dir.join("q.zip")).unwrap(), vec![0x50u8, 0x4B, 0x03, 0x04, 0x00]);
        fs::write(dir.join("q.XML"), "<questestinterop/>").unwrap();
        assert_eq!(read_qti_file_at(&dir.join("q.XML")).unwrap(), b"<questestinterop/>".to_vec());
        assert!(read_qti_file_at(&dir.join("a.csv")).unwrap_err().contains(".zip"));
        assert!(read_qti_file_at(&dir.join("missing.xml")).is_err());
        // The template: a .csv, the editor's own text, with the byte order mark put in front.
        write_question_template_at(&dir.join("t.csv"), "Type,Question,A\r\nMC,Why?,x\r\n").unwrap();
        assert_eq!(fs::read(dir.join("t.csv")).unwrap(), b"\xEF\xBB\xBFType,Question,A\r\nMC,Why?,x\r\n");
        // A quiz board's table names the category and the value first.
        write_question_template_at(&dir.join("board.csv"), "Category,Value,Type,Question,A
Colour,100,MC,Why?,x
").unwrap();
        assert!(fs::read(dir.join("board.csv")).unwrap().starts_with(b"\xEF\xBB\xBFCategory,Value"));
        assert!(write_question_template_at(&dir.join("t.txt"), "Type,Question").is_err(), "only a .csv");
        assert!(write_question_template_at(&dir.join("u.csv"), "anything else at all").is_err(), "only the template");
        assert!(!dir.join("u.csv").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn captions_are_saved_as_webvtt_under_assets_captions_and_nothing_else_is_reachable() {
        let project = temp_project("captions");
        let text = "WEBVTT\n\n1\n00:00:00.000 --> 00:00:02.000\nHello\n";
        let first = write_captions_at(&project, "My lesson!", None, text).unwrap();
        assert_eq!(first, "assets/captions/My-lesson.vtt");
        assert_eq!(read_captions_at(&project, &first).unwrap().as_deref(), Some(text));
        let second = write_captions_at(&project, "My lesson!", None, text).unwrap();
        assert_eq!(second, "assets/captions/My-lesson-2.vtt", "a new file never overwrites one that is there");
        let changed = "WEBVTT\n\n1\n00:00:00.000 --> 00:00:03.000\nChanged\n";
        assert_eq!(write_captions_at(&project, "ignored", Some(&first), changed).unwrap(), first, "an existing file is replaced in place");
        assert_eq!(read_captions_at(&project, &first).unwrap().as_deref(), Some(changed));
        assert_eq!(read_captions_at(&project, &second).unwrap().as_deref(), Some(text), "the other file is untouched");
        let gone = write_captions_at(&project, "fresh", Some("assets/captions/gone.vtt"), text).unwrap();
        assert_eq!(gone, "assets/captions/fresh.vtt", "an existing path that is not there makes a new file instead");
        assert_eq!(read_captions_at(&project, "assets/captions/none.vtt").unwrap(), None);
        let names: Vec<String> = fs::read_dir(project.join("assets").join("captions")).unwrap().flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
        assert!(names.iter().all(|n| n.ends_with(".vtt")), "no half-written file is left: {names:?}");

        for bad in ["", "not captions", "wEBVTT\n", " WEBVTT\n", "1\n00:00:00,000 --> 00:00:01,000\nHi\n"] {
            assert!(write_captions_at(&project, "x", None, bad).is_err(), "{bad:?}");
        }
        assert!(write_captions_at(&project, "x", None, &format!("WEBVTT\n\n{}", "a".repeat(6 * 1024 * 1024))).is_err(), "too large");
        for bad in ["", "assets/captions/", "assets/captions/.vtt", "assets/captions/../project.json", "assets/captions/a/b.vtt", "assets/captions/a.srt", "assets/images/a.vtt", "../assets/captions/a.vtt", "assets\\captions\\a.vtt", "assets/captions/a:b.vtt", "/assets/captions/a.vtt"] {
            assert!(read_captions_at(&project, bad).is_err(), "{bad:?}");
            assert!(write_captions_at(&project, "x", Some(bad), text).is_err(), "{bad:?}");
        }
        assert!(read_captions_at(&std::env::temp_dir(), &first).is_err(), "not a project");
        assert!(write_captions_at(&std::env::temp_dir(), "x", None, text).is_err(), "not a project");
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn a_caption_file_the_author_picked_is_read_as_text_and_only_if_it_is_one() {
        let dir = std::env::temp_dir().join(format!("openstage-test-caption-source-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.srt"), "1\n00:00:01,000 --> 00:00:02,000\nHi\n").unwrap();
        fs::write(dir.join("b.VTT"), "WEBVTT\n").unwrap();
        fs::write(dir.join("c.txt"), "WEBVTT\n").unwrap();
        fs::write(dir.join("d.srt"), [0x31u8, 0x0a, 0xe9, 0xff]).unwrap();
        fs::create_dir_all(dir.join("e.vtt")).unwrap();
        assert!(read_caption_source_at(&dir.join("a.srt")).unwrap().contains("Hi"));
        assert_eq!(read_caption_source_at(&dir.join("b.VTT")).unwrap(), "WEBVTT\n");
        assert!(read_caption_source_at(&dir.join("c.txt")).is_err(), "only .vtt and .srt");
        let e = read_caption_source_at(&dir.join("d.srt")).unwrap_err();
        assert!(e.contains("UTF-8"), "{e}");
        assert!(read_caption_source_at(&dir.join("e.vtt")).is_err(), "a folder is not a file");
        assert!(read_caption_source_at(&dir.join("missing.vtt")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- character packs

    fn temp_pack(name: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("openstage-test-pack-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let pack = root.join("people");
        fs::create_dir_all(pack.join("ann")).unwrap();
        fs::write(pack.join("pack.json"), "{}").unwrap();
        let mut png = vec![0x89u8, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
        png.extend_from_slice(b"not really a picture, but it starts like one");
        fs::write(pack.join("ann").join("head.png"), &png).unwrap();
        let mut webp = b"RIFF    WEBPVP8X".to_vec();
        webp.extend_from_slice(b"not really a picture, but it starts like one");
        fs::write(pack.join("ann").join("pose.webp"), &webp).unwrap();
        fs::write(pack.join("ann").join("fake.png"), b"<script>alert(1)</script>").unwrap();
        fs::write(pack.join("secret.txt"), "not a picture").unwrap();
        (root, pack)
    }

    #[test]
    fn a_pack_folder_is_one_plain_name() {
        for good in ["openstage-people-1", "my pack", "Pack_2.0"] {
            assert!(pack_folder_ok(good), "{good}");
        }
        for bad in ["", ".hidden", "..", "a/b", "a\\b", "C:x", "a..b", "x\u{0}y", &"a".repeat(101)] {
            assert!(!pack_folder_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_pack_is_found_only_in_the_two_places_and_only_if_it_has_a_pack_json() {
        let (root, _) = temp_pack("find");
        assert_eq!(pack_dir_in(Some(&root), None, "bundled", "people").unwrap(), root.join("people"));
        assert_eq!(pack_dir_in(None, Some(&root), "yours", "people").unwrap(), root.join("people"));
        assert!(pack_dir_in(Some(&root), None, "yours", "people").is_err(), "the wrong place");
        assert!(pack_dir_in(Some(&root), None, "elsewhere", "people").is_err());
        assert!(pack_dir_in(Some(&root), None, "bundled", "../people").is_err());
        assert!(pack_dir_in(Some(&root), None, "bundled", "missing").is_err());
        assert!(pack_dir_in(Some(&root), None, "bundled", "").is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_picture_is_read_from_inside_a_pack_and_nowhere_else() {
        let (root, pack) = temp_pack("read");
        let (bytes, mime) = read_pack_picture_at(&pack, "ann/head.png").unwrap();
        assert_eq!(mime, "image/png");
        assert!(bytes.starts_with(&[0x89, 0x50]));
        assert!(pack_picture_data_url(&pack, "ann/head.png").unwrap().starts_with("data:image/png;base64,"));
        assert_eq!(read_pack_picture_at(&pack, "ann/pose.webp").unwrap().1, "image/webp");
        assert!(pack_picture_data_url(&pack, "ann/pose.webp").unwrap().starts_with("data:image/webp;base64,"));
        for bad in [
            "", "ann", "ann/", "../people/ann/head.png", "ann/../ann/head.png", "/ann/head.png", "ann\\head.png", "C:/x.png", "ann/.head.png",
            "ann/head.gif", "secret.txt", "ann/fake.png", "ann/missing.png", "a/b/c/d.png", "ann/head.png/",
        ] {
            assert!(read_pack_picture_at(&pack, bad).is_err(), "{bad:?}");
        }
        fs::write(pack.join("ann").join("big.png"), vec![0x89u8; (PACK_PICTURE_MAX + 1) as usize]).unwrap();
        assert!(read_pack_picture_at(&pack, "ann/big.png").unwrap_err().contains("larger"));
        let _ = fs::remove_dir_all(&root);
    }

    fn temp_set_project(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("openstage-test-set-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("project.json"), "{}").unwrap();
        dir
    }

    fn temp_stage(name: &str) -> PathBuf {
        let stage = sets_stage_root().join(format!("test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&stage);
        fs::create_dir_all(stage.join("assets").join("images")).unwrap();
        fs::write(stage.join("assets").join("images").join("room.png"), b"png bytes").unwrap();
        fs::create_dir_all(stage.join("assets").join("captions")).unwrap();
        fs::write(stage.join("assets").join("captions").join("talk.vtt"), b"WEBVTT").unwrap();
        stage
    }

    #[test]
    fn a_file_of_an_unpacked_set_is_copied_into_the_project_under_a_name_not_taken_and_nothing_else_is() {
        let project = temp_set_project("copy");
        let stage = temp_stage("copy");
        let canon = fs::canonicalize(&stage).unwrap();
        assert_eq!(copy_set_asset_at(&canon, &project, "assets/images/room.png").unwrap(), "assets/images/room.png");
        assert_eq!(copy_set_asset_at(&canon, &project, "assets/images/room.png").unwrap(), "assets/images/room-2.png", "never over a file that is there");
        assert_eq!(copy_set_asset_at(&canon, &project, "assets/captions/talk.vtt").unwrap(), "assets/captions/talk.vtt");
        assert_eq!(fs::read(project.join("assets").join("images").join("room-2.png")).unwrap(), b"png bytes");
        for bad in ["assets/images/../../x.png", "assets/other/room.png", "images/room.png", "assets/images/.hidden.png", "assets/images/room.exe", "assets/images/missing.png", "/etc/x.png", "assets\\images\\room.png", ""] {
            assert!(copy_set_asset_at(&canon, &project, bad).is_err(), "{bad}");
        }
        assert!(copy_set_asset_at(&canon, &stage, "assets/images/room.png").is_err(), "not a project");
        let _ = fs::remove_dir_all(&stage);
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn only_a_folder_made_for_a_set_can_be_named_as_where_it_was_unpacked_and_taken_away() {
        let stage = temp_stage("discard");
        assert!(set_stage_dir(&stage.to_string_lossy()).is_ok());
        let elsewhere = std::env::temp_dir().join(format!("openstage-test-elsewhere-{}", std::process::id()));
        fs::create_dir_all(&elsewhere).unwrap();
        assert!(set_stage_dir(&elsewhere.to_string_lossy()).is_err(), "a folder that is not in the stage folder");
        assert!(set_stage_dir(&sets_stage_root().to_string_lossy()).is_err(), "the stage folder itself");
        assert!(set_stage_dir(&stage.join("assets").to_string_lossy()).is_err(), "a folder inside one");
        assert!(set_stage_dir("C:/Windows").is_err());
        set_discard(stage.to_string_lossy().into_owned()).unwrap();
        assert!(!stage.exists());
        assert!(elsewhere.exists(), "and nothing else was touched");
        let _ = fs::remove_dir_all(&elsewhere);
    }

    #[test]
    fn the_real_tool_makes_a_set_from_an_example_and_reads_it_back_and_a_bad_file_is_refused_in_words() {
        if Command::new(tools_python()).arg("--version").output().is_err() {
            eprintln!("skipped: no Python to run tools/slideset.py");
            return;
        }
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        let out = std::env::temp_dir().join(format!("openstage-test-set-{}.osset", std::process::id()));
        let _ = fs::remove_file(&out);
        let example = repo.join("examples").join("conversation.osproj");
        let made = run_json_tool("slideset.py", &["make", &example.to_string_lossy(), "--slides", "slide-001,slide-002", "--out", &out.to_string_lossy(), "--title", "Test set", "--licence", "Free to use"]).unwrap();
        let v: serde_json::Value = serde_json::from_str(&made).unwrap();
        assert_eq!(v["ok"], true, "{made}");
        assert_eq!(v["assets"].as_array().unwrap().len(), 5);
        let stage = sets_stage_root().join(format!("test-read-{}", std::process::id()));
        let _ = fs::remove_dir_all(&stage);
        fs::create_dir_all(&stage).unwrap();
        let read = run_json_tool("slideset.py", &["read", &out.to_string_lossy(), "--stage", &stage.to_string_lossy()]).unwrap();
        let r: serde_json::Value = serde_json::from_str(&read).unwrap();
        assert_eq!(r["ok"], true, "{read}");
        assert_eq!(r["slides"].as_array().unwrap().len(), 2);
        let project = temp_set_project("real");
        let first = r["assets"][0]["path"].as_str().unwrap();
        let copied = copy_set_asset_at(&fs::canonicalize(&stage).unwrap(), &project, first).unwrap();
        assert!(project.join(&copied).is_file());
        let junk = std::env::temp_dir().join(format!("openstage-test-junk-{}.osset", std::process::id()));
        fs::write(&junk, b"not a zip file").unwrap();
        let bad = run_json_tool("slideset.py", &["check", &junk.to_string_lossy()]).unwrap();
        let b: serde_json::Value = serde_json::from_str(&bad).unwrap();
        assert_eq!(b["ok"], false);
        assert!(b["message"].as_str().unwrap().contains("not a zip file"));
        for p in [&out, &junk] {
            let _ = fs::remove_file(p);
        }
        let _ = fs::remove_dir_all(&stage);
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn the_real_tool_lists_the_pack_that_comes_with_the_program_and_refuses_what_is_not_a_pack() {
        if Command::new(tools_python()).arg("--version").output().is_err() {
            eprintln!("skipped: no Python to run tools/charpack.py");
            return;
        }
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        let bundled = repo.join("character-packs");
        let yours = std::env::temp_dir().join(format!("openstage-test-yours-{}", std::process::id()));
        let _ = fs::remove_dir_all(&yours);
        let listed = run_charpack(&["list", "--bundled", &bundled.to_string_lossy(), "--yours", &yours.to_string_lossy()]).unwrap();
        let v: serde_json::Value = serde_json::from_str(&listed).unwrap();
        assert_eq!(v["ok"], true);
        let packs = v["packs"].as_array().unwrap();
        assert_eq!(packs.len(), 2, "{listed}");
        let ids: Vec<&str> = packs.iter().map(|p| p["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["openstage-offices-1", "openstage-people-1"], "{listed}");
        assert!(packs.iter().all(|p| p["source"] == "bundled"));
        assert_eq!(packs[0]["backgrounds"].as_array().unwrap().len(), 58);
        assert_eq!(packs[0]["people"].as_array().unwrap().len(), 0);
        assert_eq!(packs[1]["people"].as_array().unwrap().len(), 15);
        assert!(v["broken"].as_array().unwrap().is_empty(), "{listed}");
        // The page may then ask for a picture of a pack, and only of it.
        let folder = packs[1]["folder"].as_str().unwrap();
        let head = packs[1]["people"][0]["head"].as_str().unwrap();
        assert!(pack_picture_data_url(&bundled.join(folder), head).unwrap().starts_with("data:image/webp;base64,"), "the pack that comes with the program is WebP");
        let room_folder = packs[0]["folder"].as_str().unwrap();
        let room = packs[0]["backgrounds"][0]["file"].as_str().unwrap();
        assert!(pack_picture_data_url(&bundled.join(room_folder), room).unwrap().starts_with("data:image/webp;base64,"), "a background is a picture of a pack too");
        // Something that is not a zip file is refused in words, and nothing is made.
        let fake = std::env::temp_dir().join(format!("openstage-test-fake-{}.zip", std::process::id()));
        fs::write(&fake, "not a zip").unwrap();
        let refused = run_charpack(&["install", &fake.to_string_lossy(), "--bundled", &bundled.to_string_lossy(), "--yours", &yours.to_string_lossy()]).unwrap();
        let r: serde_json::Value = serde_json::from_str(&refused).unwrap();
        assert_eq!(r["ok"], false);
        assert!(r["message"].as_str().unwrap().contains("zip"), "{refused}");
        assert!(!yours.join("openstage-people-1").exists());
        let _ = fs::remove_file(&fake);
        let _ = fs::remove_dir_all(&yours);
    }

    #[test]
    fn a_picture_of_a_pack_is_copied_into_the_project_without_overwriting_anything() {
        let (root, pack) = temp_pack("copy");
        let project = temp_project("copy-into-project");
        let first = copy_pack_picture_at(&project, &pack, "ann/head.png", "Ann Lee").unwrap();
        assert_eq!(first, "assets/images/Ann-Lee.png");
        assert!(project.join(&first).is_file());
        let second = copy_pack_picture_at(&project, &pack, "ann/head.png", "Ann Lee").unwrap();
        assert_eq!(second, "assets/images/Ann-Lee-2.png");
        assert_eq!(copy_pack_picture_at(&project, &pack, "ann/head.png", "../../x").unwrap(), "assets/images/x.png");
        assert_eq!(copy_pack_picture_at(&project, &pack, "ann/pose.webp", "Ann Lee").unwrap(), "assets/images/Ann-Lee.webp", "a WebP picture keeps being WebP");
        assert!(copy_pack_picture_at(&project, &pack, "ann/fake.png", "x").is_err());
        assert!(copy_pack_picture_at(&root, &pack, "ann/head.png", "x").is_err(), "not a project");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn the_connection_for_an_assistant_names_the_node_the_script_and_the_settings_and_what_the_voice_needs() {
        let bare = mcp_connection(None, Some(PathBuf::from("C:/OpenStage/mcp/openstage-mcp.mjs")), "C:/Users/Jo/settings.json".into(), None, vec![("HF_HOME".into(), "x".into())]);
        assert!(bare.found && bare.note.is_empty());
        assert_eq!((bare.node.as_str(), bare.script.as_str(), bare.settings.as_str()), ("node", "C:/OpenStage/mcp/openstage-mcp.mjs", "C:/Users/Jo/settings.json"));
        assert!(bare.env.is_empty(), "with no voice set up, the voice's settings are not passed on");
        let voiced = mcp_connection(Some("C:/OpenStage/node/node.exe".into()), Some(PathBuf::from("s.mjs")), "set.json".into(), Some(PathBuf::from("C:/OpenStage/python/python.exe")), vec![("PYTHONUTF8".into(), "1".into())]);
        assert_eq!(voiced.node, "C:/OpenStage/node/node.exe");
        assert_eq!(voiced.env.get("OPENSTAGE_KOKORO_PYTHON").map(String::as_str), Some("C:/OpenStage/python/python.exe"));
        assert_eq!(voiced.env.get("PYTHONUTF8").map(String::as_str), Some("1"));
        let missing = mcp_connection(None, None, "set.json".into(), None, vec![]);
        assert!(!missing.found && missing.script.is_empty() && missing.note.contains("was not found"));
        let json = serde_json::to_string(&voiced).unwrap();
        assert!(json.contains("\"found\":true") && json.contains("\"env\":{"));
    }

    #[test]
    fn the_publishing_tool_is_told_about_the_video_only_in_a_real_publish_that_asked_for_one() {
        assert_eq!(review_flags(None, None).unwrap(), Vec::<String>::new());
        assert_eq!(review_flags(Some("slide"), Some("Calibri")).unwrap(), Vec::<String>::new(), "the usual style passes nothing, so publishing is as it was");
        assert_eq!(review_flags(Some("outline"), Some("Times New Roman")).unwrap(), vec!["--review-headings=outline".to_string(), "--review-font=Times New Roman".to_string()]);
        assert!(review_flags(Some("fancy"), None).is_err());
        assert!(review_flags(None, Some("Comic Sans MS")).is_err());
        assert!(review_flags(None, Some("Arial --targets=mp4")).is_err(), "nothing but a font on the list gets through");
        // The hosts a course may report to: none passes nothing, so publishing is as it was.
        assert_eq!(lrs_hosts_flag(None).unwrap(), None);
        assert_eq!(lrs_hosts_flag(Some(&[])).unwrap(), None);
        assert_eq!(lrs_hosts_flag(Some(&["  ".to_string()])).unwrap(), None);
        let listed = ["LRS.Example.org".to_string(), " *.learn.example.net ".to_string(), "localhost".to_string()];
        assert_eq!(lrs_hosts_flag(Some(&listed)).unwrap().as_deref(), Some("--lrs-hosts=lrs.example.org,*.learn.example.net,localhost"));
        for bad in ["https://lrs.example.org", "lrs.example.org/xapi", "lrs.example.org:8443", "a,b.example.org", "x --targets=mp4", "*.", "a*.example.org", "lrs.example.org=1"] {
            assert!(lrs_hosts_flag(Some(&[bad.to_string()])).is_err(), "{bad} must be refused");
        }
        let many: Vec<String> = (0..=MAX_LRS_HOSTS).map(|i| format!("h{i}.example.org")).collect();
        assert!(lrs_hosts_flag(Some(&many)).is_err());
        assert_eq!(publish_flags(false, false), vec!["--json"]);
        assert_eq!(publish_flags(false, true), vec!["--json", "--targets=scorm12,scorm2004,xapi,cmi5,review,mp4"]);
        // A preview is a quick look at the page: it never makes a video, whatever was asked.
        assert_eq!(publish_flags(true, true), vec!["--json", "--preview"]);
        assert_eq!(publish_flags(true, false), vec!["--json", "--preview"]);
    }

    #[test]
    fn a_publishing_style_name_is_made_safe_and_used_for_the_published_folder() {
        assert_eq!(safe_publish_name("CMM-360_Introduction-to-Communication_v2.1").as_deref(), Some("CMM-360_Introduction-to-Communication_v2.1"));
        assert_eq!(safe_publish_name("CMM 360 / Intro: v2.1").as_deref(), Some("CMM-360-Intro-v2.1"));
        assert_eq!(safe_publish_name("..\\..\\escape").as_deref(), Some("escape"), "no way out of the folder");
        assert_eq!(safe_publish_name("../../escape").as_deref(), Some("escape"));
        assert_eq!(safe_publish_name("___"), None);
        assert_eq!(safe_publish_name("con"), None, "a name Windows keeps for itself");
        assert_eq!(safe_publish_name("COM1.v2"), None);
        assert_eq!(safe_publish_name("Console").as_deref(), Some("Console"));
        assert!(safe_publish_name(&"a".repeat(200)).unwrap().len() <= 80);

        let base = std::env::temp_dir().join(format!("os-style-name-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let project = base.join("course.osproj");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("project.json"), "{}").unwrap();
        let elsewhere = base.join("published");
        let out = publish_target_named(&project, &elsewhere, Some("CMM 360_Intro_v2.1")).unwrap();
        assert_eq!(out.file_name().unwrap().to_str().unwrap(), "CMM-360_Intro_v2.1");
        assert_eq!(publish_target(&project, &elsewhere).unwrap().file_name().unwrap().to_str().unwrap(), "course", "no style: the folder's name, as always");
        assert!(publish_target_named(&project, &elsewhere, Some("///")).is_err());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_new_version_is_a_copy_of_the_project_in_an_empty_folder_outside_it() {
        let base = std::env::temp_dir().join(format!("os-copy-project-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let project = base.join("course.osproj");
        fs::create_dir_all(project.join("slides")).unwrap();
        fs::create_dir_all(project.join(".openstage-backup").join("0.1.0")).unwrap();
        fs::create_dir_all(project.join(".cache").join("narration")).unwrap();
        fs::write(project.join("project.json"), "{\"v\":1}").unwrap();
        fs::write(project.join("slides").join("slide-001.json"), "{}").unwrap();
        fs::write(project.join(".cache").join("narration").join("a.wav"), "sound").unwrap();
        fs::write(project.join(".openstage-backup").join("0.1.0").join("project.json"), "old").unwrap();

        let copy = base.join("course-v2.osproj");
        copy_project_blocking(&project, &copy).unwrap();
        assert_eq!(fs::read_to_string(copy.join("project.json")).unwrap(), "{\"v\":1}");
        assert!(copy.join("slides").join("slide-001.json").is_file());
        assert!(copy.join(".cache").join("narration").join("a.wav").is_file(), "the narration audio comes along, so it need not be made again");
        assert!(!copy.join(".openstage-backup").exists(), "the backup an update keeps does not");

        assert!(copy_project_blocking(&project, &copy).is_err(), "never over a folder that is not empty");
        assert!(copy_project_blocking(&project, &project.join("inside")).is_err(), "never inside the project");
        assert!(copy_project_blocking(&project, &base).is_err(), "never into a folder that holds it");
        assert!(copy_project_blocking(&base.join("nothing"), &base.join("x")).is_err(), "only a project");
        assert!(copy_project_blocking(&project, Path::new("relative")).is_err());
        let _ = fs::remove_dir_all(&base);
    }
}

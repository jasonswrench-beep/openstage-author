// What a published package may carry of the project itself (src/sourcecopy.ts).
import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { avatarCaptions, editableCopyFiles, includeCourseAsset, mayBePublished, referencedAssets } from "./sourcecopy.ts";

test("offline caption copies are bounded and limited to published Avatar tracks", () => {
  const dir = mkdtempSync(path.join(os.tmpdir(), "avatar-captions-"));
  try {
    mkdirSync(path.join(dir, "assets/captions"), {recursive:true});
    const valid = "assets/captions/avatar-1-2.vtt";
    const vtt = "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHello\n";
    const entries = new Map([
      [valid, vtt], ["assets/captions/avatar-1-3.vtt", "not a track"],
      ["assets/captions/avatar-1-4.vtt", vtt + "x".repeat(256001)],
      ["assets/captions/private.vtt", vtt], ["project.json", vtt],
    ]);
    for (const [name, text] of entries) writeFileSync(path.join(dir, name), text);
    writeFileSync(path.join(dir, "assets/captions/avatar-1-5.vtt"), vtt);
    assert.deepEqual(avatarCaptions(dir, new Set([...entries.keys(), "../private.vtt", "assets/captions/avatar-1-6.vtt"])), {[valid]:vtt});
  } finally {
    rmSync(dir, {recursive:true, force:true});
  }
});

test("hidden, reserved, recording and operating-system paths are never published", () => {
  for (const rel of [
    "avatar-sources/avatar-1-2.osavatar", "explainer-sources/explainer-1-2.osexplain", "explainer-sources/explainer-1-2.json", "assets/lesson.OSEXPLAIN", "assets/video/private.OSAVATAR", "assets/Avatar-Sources/source.json",
    "", ".git/config", "assets/.git/HEAD", ".openstage-backup/project.json", ".cache/narration/a.wav", "assets/images/.gitkeep",
    "captures/take-1/events.jsonl", "assets/captures/take-1/frame.png", "assets/Capture/x.png", "assets/events.jsonl", "recording/EVENTS.JSONL",
    "desktop.ini", "assets/images/Thumbs.db", "assets/ehthumbs.db", "assets/.DS_Store", "assets//x.png", "assets/./x.png", "assets/../x.png",
    "/etc/passwd", "C:/Windows/win.ini", "c:x.png",
  ]) {
    assert.equal(mayBePublished(rel), false, rel);
  }
  for (const rel of ["project.json", "slides/slide-001.json", "assets/images/maya.png", "assets/audio/intro.wav", "assets/images/desktop.ini.png", "assets/captured.png"]) {
    assert.equal(mayBePublished(rel), true, rel);
  }
});

test("publishing skips obsolete Avatar takes but keeps referenced files and unrelated videos", () => {
  const dir = mkdtempSync(path.join(os.tmpdir(), "avatar-publish-"));
  try {
    const movie = "assets/video/avatar-1-2.mp4";
    const track = "assets/captions/avatar-1-2.vtt";
    const source = "avatar-sources/avatar-1-2.osavatar";
    for (const folder of ["assets/video", "assets/captions", "avatar-sources"]) mkdirSync(path.join(dir, folder), { recursive: true });
    writeFileSync(path.join(dir, movie), "clip");
    const used = new Set<string>();
    assert.ok(includeCourseAsset(dir, movie, used));
    writeFileSync(path.join(dir, source), "private");
    assert.equal(includeCourseAsset(dir, movie, used), false);
    writeFileSync(path.join(dir, track), "WEBVTT");
    rmSync(path.join(dir, source));
    assert.equal(includeCourseAsset(dir, movie, used), false);
    assert.equal(includeCourseAsset(dir, track, used), false);
    const transparent = movie.replace(".mp4", ".webm");
    rmSync(path.join(dir, movie));
    writeFileSync(path.join(dir, transparent), "cutout");
    assert.equal(includeCourseAsset(dir, transparent, used), false);
    assert.equal(includeCourseAsset(dir, track, used), false);
    used.add(transparent);
    assert.ok(includeCourseAsset(dir, transparent, used));
    used.add(movie);
    used.add(track);
    assert.ok(includeCourseAsset(dir, movie, used));
    assert.ok(includeCourseAsset(dir, track, used));
    assert.equal(includeCourseAsset(dir, source, new Set([source])), false);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("explainer takes follow the same rules as avatar takes, and their captions are kept for pages opened from a folder", () => {
  const dir = mkdtempSync(path.join(os.tmpdir(), "explainer-publish-"));
  try {
    const put = (rel: string, text: string) => { mkdirSync(path.dirname(path.join(dir, rel)), { recursive: true }); writeFileSync(path.join(dir, rel), text); };
    const files = (n: number) => [`assets/video/explainer-1-${n}.mp4`, `assets/captions/explainer-1-${n}.vtt`] as const;
    for (const n of [2, 3]) {
      put(files(n)[0], "clip");
      put(files(n)[1], "WEBVTT\n");
      put(`explainer-sources/explainer-1-${n}.osexplain`, "private");
    }
    const used = new Set<string>(files(3));
    assert.deepEqual([...files(2), ...files(3)].map((f) => includeCourseAsset(dir, f, used)), [false, false, true, true]);
    assert.deepEqual(avatarCaptions(dir, used), { [files(3)[1]]: "WEBVTT\n" });
    put("assets/video/explainer-intro.mp4", "the author's own file");
    assert.ok(includeCourseAsset(dir, "assets/video/explainer-intro.mp4", used));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("the assets a project names are every string that starts with assets/, wherever it sits", () => {
  const found = referencedAssets([
    JSON.stringify({ assets: [{ path: "assets/images/maya.png" }, { path: "assets/images/alex.png" }] }),
    "\uFEFF" + JSON.stringify({ objects: [{ src: "assets/caf\u00e9.png", nested: { deep: ["assets/audio/a.wav"] } }], note: "not assets/ at the start" }),
    "this is not JSON",
  ]);
  assert.deepEqual(found, ["assets/audio/a.wav", "assets/caf\u00e9.png", "assets/images/alex.png", "assets/images/maya.png"]);
});

test("the editable copy holds the format's own files and the assets they name, nothing else from the folder", () => {
  const dir = mkdtempSync(path.join(os.tmpdir(), "openstage-sourcecopy-test-"));
  try {
    const put = (rel: string, text = "x") => {
      const full = path.join(dir, ...rel.split("/"));
      mkdirSync(path.dirname(full), { recursive: true });
      writeFileSync(full, text);
    };
    put("project.json", JSON.stringify({ title: "T", theme: { ref: "theme.json" } }));
    put("theme.json", JSON.stringify({ logo: { src: "assets/images/logo.png" } }));
    put("assets.json", JSON.stringify({ assets: [{ path: "assets/images/maya.png" }, { path: "assets/images/missing.png" }, { path: "assets/captures/take.png" }] }));
    put("slides/slide-001.json", JSON.stringify({ objects: [{ src: "assets/audio/intro.wav" }] }));
    put("slides/notes.txt", "not a slide");
    for (const rel of ["assets/images/logo.png", "assets/images/maya.png", "assets/audio/intro.wav", "assets/images/unused.png", "assets/captures/take.png"]) put(rel);
    for (const rel of [".git/config", ".openstage-backup/project.json", ".cache/narration/a.wav", "captures/take-1/events.jsonl", "desktop.ini", "notes.txt", "draft.pptx"]) put(rel);

    assert.deepEqual(editableCopyFiles(dir, "theme.json"), [
      "assets.json",
      "assets/audio/intro.wav",
      "assets/images/logo.png",
      "assets/images/maya.png",
      "project.json",
      "slides/slide-001.json",
      "theme.json",
    ]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("a project with no slides folder, no theme and no assets file still gives just what is there", () => {
  const dir = mkdtempSync(path.join(os.tmpdir(), "openstage-sourcecopy-test-"));
  try {
    writeFileSync(path.join(dir, "project.json"), "{}");
    assert.deepEqual(editableCopyFiles(dir), ["project.json"]);
    assert.deepEqual(editableCopyFiles(dir, "../outside.json"), ["project.json"], "a theme reference that leaves the folder is not followed");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

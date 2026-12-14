import assert from "node:assert/strict";
import { test } from "node:test";
import { Model } from "./model.ts";
import { newProjectFiles } from "./template.ts";

function fresh() {
  const files = newProjectFiles({ title: "T", author: "", language: "en-US", today: "2026-12-13" });
  return new Model({ dir: "D:/x", project: files[0]!.text, theme: files[1]!.text, slides: [{ id: "slide-001", text: files[2]!.text }] });
}
const clip = (i: number) => ({ src: "assets/video/avatar-10-" + i + ".mp4",
  captions: "assets/captions/avatar-10-" + i + ".vtt", transcript: "Version <" + i + ">" });

test("round trip keeps placement and other settings and undoes all text with the video", () => {
  const m = fresh();
  const n = m.objects.length;
  const o = m.applyAvatar(clip(1), null)!;
  assert.equal(m.selectedAvatar, clip(1).src);
  assert.equal(m.objects.length, n + 1);
  assert.ok(o.geometry.height > o.geometry.width);
  o.name = "Instructor";
  o.accessibility.altText = "Instructor in a lab";
  o.geometry.x = 42;
  const original = JSON.stringify(o);
  assert.equal(m.applyAvatar(clip(2), clip(1).src), o);
  assert.equal(m.objects.length, n + 1);
  assert.equal(o.name, "Instructor");
  assert.equal(o.geometry.x, 42);
  assert.equal(o.accessibility.altText, "Instructor in a lab");
  assert.equal(o.content["captions"], clip(2).captions);
  assert.match(String(o.content["transcript"]), /&lt;2&gt;/);
  m.undo();
  assert.equal(JSON.stringify(m.object), original);
  m.redo();
  assert.equal(m.selectedAvatar, clip(2).src);
  m.undo(); m.undo();
  assert.equal(m.objects.length, n);
});

test("locked, stale or ordinary videos cannot receive another clip's edits", () => {
  const m = fresh();
  const o = m.applyAvatar(clip(1), null)!;
  assert.equal(m.applyAvatar(clip(2), clip(3).src), null);
  o.locked = true;
  assert.equal(m.applyAvatar(clip(2), clip(1).src), null);
  assert.equal(o.content["src"], clip(1).src);
  m.addMedia("video", "assets/video/ordinary.mp4");
  assert.equal(m.selectedAvatar, null);
  assert.equal(m.applyAvatar(clip(2), clip(1).src), null);
});

test("a selected paragraph can seed the script without changing the slide text", () => {
  const m = fresh();
  const t = m.addObject("text")!;
  t.content["html"] = "<p>Doors &amp; windows</p><p>Start here.</p>";
  assert.equal(m.avatarSeed, "Doors & windows\n\nStart here.");
  const o = m.applyAvatar({ ...clip(1), description: "Presenter in a lab" }, null)!;
  assert.equal(o.accessibility.altText, "Presenter in a lab");
  assert.equal(m.avatarSeed, null);
  m.applyAvatar({ ...clip(2), description: "Presenter at a desk" }, clip(1).src);
  assert.equal(m.object?.accessibility.altText, "Presenter at a desk");
  m.undo();
  assert.equal(m.object?.accessibility.altText, "Presenter in a lab");
  assert.equal(t.content["html"], "<p>Doors &amp; windows</p><p>Start here.</p>");
});

test("a saved video reopens for editing without another object or a generated description", () => {
  const m = fresh();
  const first = m.applyAvatar(clip(1), null)!;
  assert.equal(first.accessibility.altText, "");
  const files = new Map(m.allFiles().map(f => [f.path, f.text]));
  const reopened = new Model({
    dir: m.dir, project: files.get("project.json")!, theme: files.get("theme.json")!,
    slides: [{ id: "slide-001", text: files.get("slides/slide-001.json")! }],
  });
  reopened.selectObject(first.id);
  assert.equal(reopened.selectedAvatar, clip(1).src);
  const count = reopened.objects.length;
  const updated = reopened.applyAvatar({ ...clip(2), description: "Speaker at a desk" }, reopened.selectedAvatar)!;
  assert.equal(updated.id, first.id);
  assert.equal(reopened.objects.length, count);
  assert.equal(updated.accessibility.altText, "Speaker at a desk");
  reopened.undo();
  assert.equal(reopened.dirty, false);
});

test("transparent avatars start at the slide baseline and remain editable after moving", () => {
  const m = fresh();
  const cutout = { ...clip(4), src: "assets/video/avatar-10-4.webm" };
  const o = m.applyAvatar(cutout, null)!;
  assert.equal(m.selectedAvatar, cutout.src);
  assert.equal(o.geometry.y + o.geometry.height, m.project.stage.height);
  o.geometry.y = 35;
  assert.equal(m.applyAvatar(clip(5), cutout.src), o);
  assert.equal(o.geometry.y, 35);
  m.undo();
  assert.equal(m.selectedAvatar, cutout.src);
});

function lesson() {
  const m = fresh();
  const first = m.addSlide();
  m.addSlide();
  m.addObject("text");
  m.selectSlide(first.id);
  return m;
}

const batch = { clips: [1, 2].map(i => ({ ...clip(i), src: clip(i).src.replace(".mp4", ".webm"), description: "A presenter" })),
  size: "Full height" as const, side: "Left" as const };

test("a batch starts on the selected slide with distinct editable clips and one undo", () => {
  const m = lesson();
  const before = JSON.stringify(m.slides);
  const targets = m.avatarTargets();
  assert.deepEqual(targets.map(t => t.number), [2, 3]);
  assert.ok(m.applyAvatarBatch(batch, targets));
  const videos = m.slides.flatMap(s => s.baseLayer.objects.filter(o => o.type === "video"));
  assert.equal(videos.length, 2);
  assert.notEqual(videos[0]!.id, videos[1]!.id);
  assert.equal(m.selectedAvatar, batch.clips[0]!.src);
  for (const [i, video] of videos.entries()) {
    assert.equal(m.slides[i + 1]!.baseLayer.objects.at(-1), video);
    assert.equal(video.content["captions"], batch.clips[i]!.captions);
    assert.equal(video.accessibility.altText, "A presenter");
    assert.match(String(video.content["transcript"]), /&lt;/);
    assert.equal(video.geometry.y, 0);
    assert.equal(video.geometry.height, m.project.stage.height);
    assert.equal(video.geometry.x, Math.round(m.project.stage.width * 0.04));
  }
  const after = JSON.stringify(m.slides);
  m.undo();
  assert.equal(JSON.stringify(m.slides), before);
  m.redo();
  assert.equal(JSON.stringify(m.slides), after);
  m.selectObject(videos[0]!.id);
  const saved = m.object!.geometry;
  assert.ok(m.applyAvatar(clip(5), batch.clips[0]!.src));
  assert.deepEqual(m.object!.geometry, saved);
  assert.equal(m.slides[2]!.baseLayer.objects.at(-1)!.content["src"], batch.clips[1]!.src);
});

test("a stale, occupied or missing destination prevents every insertion", () => {
  const m = lesson();
  const first = m.slide!.id;
  const targets = m.avatarTargets();
  m.selectSlide(targets[1]!.id);
  assert.equal(m.applyAvatarBatch(batch, m.avatarTargets()), false);
  m.addLayer();
  assert.deepEqual(m.avatarTargets(), []);
  m.applyAvatar(clip(7), null)!.locked = true;
  m.selectSlide(first);
  assert.ok(m.avatarTargets()[1]!.occupied);
  const before = JSON.stringify(m.slides);
  assert.equal(m.applyAvatarBatch(batch, targets), false);
  assert.equal(JSON.stringify(m.slides), before);
  const changed = lesson();
  changed.moveSlide(targets[1]!.id, -1);
  changed.selectSlide(first);
  assert.equal(changed.applyAvatarBatch(batch, targets), false);
  assert.equal(changed.applyAvatarBatch({ ...batch, clips: batch.clips.slice(0, 1) }, targets), false);
});

test("bottom placements fit the stage and preserve the portrait aspect ratio", () => {
  for (const size of ["Corner", "Medium", "Full height"] as const) {
    for (const side of ["Left", "Center", "Right"] as const) {
      const m = lesson();
      if (size === "Full height") m.project.stage.width = 320;
      assert.ok(m.applyAvatarBatch({ ...batch, size, side }, m.avatarTargets()));
      const { x, y, height, width } = m.object!.geometry;
      const stage = m.project.stage;
      assert.equal(y + height, stage.height);
      assert.ok(x >= 0 && x + width <= stage.width && y >= 0);
      assert.ok(Math.abs(width - height * 960 / 1192) <= 1);
      if (side === "Center") assert.ok(Math.abs(2 * x + width - stage.width) <= 1);
    }
  }
});

test("update only the requested scripts and restore them together, even for shared sources", () => {
  const m = lesson();
  const a = m.applyAvatar(clip(1), null)!;
  a.geometry.x = 70;
  a.accessibility.altText = "Retain this";
  a.name = "Course host";
  m.addLayer();
  const same = m.applyAvatar(clip(1), null)!;
  const keep = JSON.stringify(same);
  m.selectSlide(m.slides[2]!.id);
  m.applyAvatar(clip(3), null)!.locked = true;
  const b = m.applyAvatar(clip(4), null)!;
  const before = JSON.stringify(m.slides);
  const scripts = m.avatarScripts();
  assert.deepEqual(scripts.map(s => s.number), [2, 2, 3]);
  assert.ok(m.applyAvatarRevisions({changed: [0, 2], updates: [{ ...clip(6), description: "Discard" }, clip(7)]}, scripts));
  assert.equal(a.content["src"], clip(6).src);
  assert.equal(a.geometry.x, 70);
  assert.equal(a.accessibility.altText, "Retain this");
  assert.equal(a.name, "Course host");
  assert.equal(b.content["captions"], clip(7).captions);
  assert.match(String(b.content["transcript"]), /&lt;7&gt;/);
  assert.equal(JSON.stringify(same), keep);
  const after = JSON.stringify(m.slides);
  m.undo();
  assert.equal(JSON.stringify(m.slides), before);
  m.redo();
  assert.equal(JSON.stringify(m.slides), after);
});

test("reject missing, duplicate, or stale script destinations before changing any video", () => {
  const m = lesson();
  m.applyAvatar(clip(1), null);
  m.selectSlide(m.slides[2]!.id);
  const last = m.applyAvatar(clip(2), null)!;
  const targets = m.avatarScripts();
  const before = JSON.stringify(m.slides);
  for (const changed of [[0], [0,0], [0,2], [-1,1]]) {
    assert.equal(m.applyAvatarRevisions({changed, updates: [clip(3), clip(4)]}, targets), false);
  }
  assert.equal(JSON.stringify(m.slides), before);
  last.geometry.x++;
  assert.equal(m.applyAvatarRevisions({changed: [0,1], updates: [clip(3), clip(4)]}, targets), false);
  assert.deepEqual(m.avatarScripts().map(o => o.src), [clip(1).src, clip(2).src]);
});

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

// Tests for explainer videos: that a take changes only the video, its text and the times the author agreed to, in one undo step, and where times go.
import assert from "node:assert/strict";
import { test } from "node:test";
import { movedTime, proposeMoves, type SceneTimes } from "./explainermoments.ts";
import { moveLine } from "./explainerdialogs.ts";
import { parseChapters } from "./interactivevideo.ts";
import { Model, type ExplainerClip } from "./model.ts";
import { newProjectFiles } from "./template.ts";

const scenes = (durationMs: number, ...list: [string, number][]): SceneTimes => ({ durationMs, scenes: list.map(([id, start]) => ({ id, start, title: id })) });
const first = scenes(30_000, ["a", 0], ["b", 10_000], ["c", 20_000]);
const longer = scenes(40_000, ["a", 0], ["b", 20_000], ["c", 30_000]);
const clip = (n: number, timing: SceneTimes, before: SceneTimes | null = null): ExplainerClip => ({
  src: `assets/video/explainer-10-${n}.mp4`, captions: `assets/captions/explainer-10-${n}.vtt`, transcript: `Version <${n}>`,
  description: "Two people at a desk", title: "Deadlines", width: 1920, height: 1080, timing, before,
});

function fresh() {
  const files = newProjectFiles({ title: "T", author: "", language: "en-US", today: "2026-12-23" });
  return new Model({ dir: "D:/x", project: files[0]!.text, theme: files[1]!.text, slides: [{ id: "slide-001", text: files[2]!.text }] });
}

test("a new lesson goes in the middle of the slide with its captions, transcript and alt text", () => {
  const m = fresh();
  const o = m.applyExplainer(clip(1, first), null)!;
  assert.equal(m.selectedExplainer, clip(1, first).src);
  assert.equal(m.selectedAvatar, null);
  assert.equal(o.name, "Deadlines");
  assert.equal(o.accessibility.altText, "Two people at a desk");
  assert.match(String(o.content["transcript"]), /Version &lt;1&gt;/);
  const { stage } = m.project, g = o.geometry;
  assert.ok(Math.abs(g.width / g.height - 16 / 9) < 0.01 && Math.abs(g.x * 2 + g.width - stage.width) <= 1 && Math.abs(g.y * 2 + g.height - stage.height) <= 1);
  assert.equal(m.applyExplainer({ ...clip(2, first), description: "  " }, null)!.accessibility.altText, "", "a missing description is left for the author");
});

test("a new take keeps everything else, moves what the author agreed to, and one undo brings it all back", () => {
  const m = fresh();
  const o = m.applyExplainer(clip(1, first), null)!;
  o.name = "My lesson";
  o.geometry.x = 42;
  o.content["description"] = { cues: [{ id: "c1", time: 21_000, text: "A chart", pause: true, narration: null }] };
  assert.ok(m.addVideoMoment(o.id, { kind: "question", atMs: 15_000, question: "Why?", answers: ["Yes", "No"], correct: 0 }).ok);
  assert.ok(m.addVideoMoment(o.id, { kind: "chapter", ...parseChapters("0:00 Start\n0:20 The end") }).ok);
  m.selectObject(o.id);
  const before = JSON.stringify(m.slide);
  const next = clip(2, longer, first);
  const moves = m.explainerMoves(next);
  assert.deepEqual(moves.map((x) => [x.label, x.from, x.to]), [
    ["Chapter: 0:00 Start", 0, 0], ["Question at 0:15", 15_000, 25_000], ["Chapter: 0:20 The end", 20_000, 30_000], ["Audio description: A chart", 21_000, 31_000],
  ]);
  assert.equal(JSON.stringify(m.slide), before, "asking changes nothing");

  assert.equal(m.applyExplainer(next, clip(1, first).src, moves), o);
  assert.deepEqual([o.name, o.geometry.x, o.content["captions"]], ["My lesson", 42, next.captions]);
  const all = m.slide!.baseLayer.objects;
  assert.deepEqual(all.filter((x) => x.group === "vm-question-0001").map((x) => x.timing.start), [25_000, 25_000, 25_000]);
  assert.ok(all.some((x) => x.name === "Question at 0:25") && all.some((x) => x.name === "Answers at 0:25"));
  const chapter = all.find((x) => x.name === "Chapter: 0:30 The end")!;
  assert.equal(chapter.content["label"], "0:30 The end");
  assert.equal(chapter.accessibility.altText, "0:30 The end");
  assert.deepEqual(chapter.triggers.filter((t) => t.action === "seekMedia").map((t) => t.value), [30_000, 30_000]);
  assert.equal((o.content["description"] as { cues: { time: number }[] }).cues[0]!.time, 31_000);
  m.undo();
  assert.equal(JSON.stringify(m.slide), before);
  m.redo();
  assert.equal(m.object!.content["src"], next.src);
});

test("times stay when the author leaves them, and nothing is asked when nothing would change", () => {
  const m = fresh();
  const o = m.applyExplainer(clip(1, first), null)!;
  m.addVideoMoment(o.id, { kind: "question", atMs: 5_000, question: "Why?", answers: ["Yes", "No"], correct: 0 });
  m.selectObject(o.id);
  assert.deepEqual(m.explainerMoves(clip(2, first, first)), [], "the same scenes");
  assert.deepEqual(m.explainerMoves(clip(2, longer, null)), [], "still inside a video whose old scenes are not known");
  assert.equal(m.explainerMoves(clip(2, scenes(3_000, ["a", 0]), null))[0]!.pastEnd, true);
  assert.ok(m.applyExplainer(clip(2, longer, first), clip(1, first).src));
  assert.equal(m.videoMoments(o.id)[0]!.atMs, 5_000);
  assert.equal(m.applyExplainer({ ...clip(3, first), description: "" }, clip(2, first).src)!.accessibility.altText, "Two people at a desk", "existing alt text is never emptied");
});

test("a take is refused when the selection changed, the video is locked or the file is not one of Explainer's", () => {
  const m = fresh();
  const o = m.applyExplainer(clip(1, first), null)!;
  const before = JSON.stringify(m.slide);
  assert.equal(m.applyExplainer(clip(3, first), clip(2, first).src), null);
  assert.equal(m.applyExplainer({ ...clip(3, first), src: "assets/video/other.mp4" }, clip(1, first).src), null);
  o.locked = true;
  assert.equal(m.applyExplainer(clip(3, first), clip(1, first).src), null);
  delete o.locked;
  assert.equal(JSON.stringify(m.slide), before);
});

test("a time keeps its place in its scene, and a deleted scene gives its place to the next one", () => {
  assert.deepEqual(movedTime(5_000, first, longer), { to: 10_000, sceneGone: false });
  assert.deepEqual(movedTime(20_000, first, longer), { to: 30_000, sceneGone: false });
  assert.deepEqual(movedTime(30_000, first, longer), { to: 39_500, sceneGone: false });
  assert.deepEqual(movedTime(30_000, first, first), { to: 30_000, sceneGone: false });
  const cut = scenes(20_000, ["a", 0], ["c", 10_000]);
  assert.deepEqual(movedTime(15_000, first, cut), { to: 10_000, sceneGone: true });
  assert.deepEqual(movedTime(25_000, first, scenes(10_000, ["a", 0])), { to: 9_500, sceneGone: true });
  const turned = scenes(30_000, ["c", 0], ["a", 10_000], ["b", 20_000]);
  assert.deepEqual(movedTime(25_000, first, turned), { to: 5_000, sceneGone: false });
});

test("the list says plainly what moves, what was deleted and what is out of reach", () => {
  const time = (at: number) => [{ key: "k", label: "Question at 0:15", at, set: () => {} }];
  const line = (at: number, before: SceneTimes | null, after: SceneTimes) => { const [m] = proposeMoves(time(at), before, after); return moveLine(m!, m!.to !== m!.from); };
  assert.equal(line(15_000, first, longer), "Question at 0:15, from 0:15.0 to 0:25.0.");
  assert.match(line(15_000, first, scenes(20_000, ["a", 0], ["c", 10_000])), /from 0:15\.0 to 0:10\.0\. Its scene was deleted/);
  assert.match(line(15_000, null, scenes(9_000, ["a", 0])), /stays at 0:15\.0\. This is after the new video ends/);
});

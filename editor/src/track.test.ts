// Tests for what Test in Track says to the author, and the packages it offers.
import assert from "node:assert/strict";
import { test } from "node:test";
import { MISSING_NOTE, NOT_FOUND, notTestedText, openedLine, TRACK_PACKAGES, TRACK_PAGE } from "./trackdialog.ts";

test("the four kinds of package a publish makes can be tested, SCORM 1.2 first", () => {
  assert.deepEqual(TRACK_PACKAGES.map(([kind]) => kind), ["scorm12", "scorm2004", "xapi", "cmi5"]);
});

test("the author hears that the course is in another window, and when it has no audio", () => {
  assert.equal(openedLine({ ok: true, findings: [] }), "Your course is opening in OpenStage Track, in its own window.");
  assert.match(openedLine({ ok: true, findings: [], narration: { objects: 2, withAudio: 0, engine: "none" } }), /own window\. 2 narrated objects have a transcript but no audio/);
});

test("a cancelled test and a course with errors say so", () => {
  assert.equal(notTestedText({ ok: false, cancelled: true, message: "Publishing was cancelled.", findings: [] }), "The test was cancelled.");
  assert.equal(notTestedText({ ok: false, message: "The problem check found 1 error. Fix it and publish again.", findings: [] }), "The problem check found 1 error. Fix it and test again.");
});

test("Track comes from its own releases page", () => {
  assert.equal(TRACK_PAGE, "https://github.com/jasonswrench-beep/openstage_track/releases/latest");
});

test("without Track, both messages name the button that gets it", () => {
  for (const text of [MISSING_NOTE, NOT_FOUND]) assert.match(text, /Choose Get OpenStage Track/);
});

// The keys in a Mac's words: Command for Ctrl, Option for the Alt key, and "Alt text" left alone. Each test says which computer it
// means, so the results are the same whichever computer runs them.
import { test } from "node:test";
import assert from "node:assert/strict";
import { ariaKeysFor, keyWords, macKeys, onMac } from "./platform.ts";
import { CANVAS_DESCRIPTION, KEY_GROUPS } from "./keys.ts";

test("a Mac is found from the platform or the user agent, and Windows and Linux are not", () => {
  assert.equal(onMac({ platform: "MacIntel", userAgent: "" }), true);
  assert.equal(onMac({ platform: "", userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15" }), true);
  assert.equal(onMac({ platform: "Win32", userAgent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Edg/131.0" }), false);
  assert.equal(onMac({ platform: "Linux x86_64", userAgent: "Mozilla/5.0 (X11; Linux x86_64)" }), false);
  assert.equal(onMac(undefined), false);
});

test("Ctrl becomes Command and the Alt key becomes Option", () => {
  assert.equal(macKeys("Ctrl+Shift+P"), "Command+Shift+P");
  assert.equal(macKeys("Ctrl+Y, or Ctrl+Shift+Z"), "Command+Y, or Command+Shift+Z");
  assert.equal(macKeys("Alt+Up, Alt+Down"), "Option+Up, Option+Down");
  assert.equal(macKeys("Alt and click"), "Option and click");
  assert.equal(macKeys("Alt while dragging"), "Option while dragging");
  assert.equal(macKeys("F10, or Alt pressed and let go on its own"), "F10, or Option pressed and let go on its own");
  assert.equal(macKeys("Hold Alt and click to choose just one"), "Hold Option and click to choose just one");
  assert.equal(macKeys("Hold Alt while dragging to turn it off"), "Hold Option while dragging to turn it off");
});

test("Alt text keeps its name, and Ctrl+Space stays on Control, which Spotlight does not take", () => {
  assert.equal(macKeys("Describe it in the Alt text field"), "Describe it in the Alt text field");
  assert.equal(macKeys("Alt text"), "Alt text");
  assert.equal(macKeys("Ctrl+Space"), "Control+Space");
});

test("on Windows and Linux nothing changes", () => {
  assert.equal(keyWords("Ctrl+K, Alt+Up", false), "Ctrl+K, Alt+Up");
  assert.equal(keyWords("Ctrl+K, Alt+Up", true), "Command+K, Option+Up");
});

test("aria-keyshortcuts names Meta for Command on a Mac and Control elsewhere", () => {
  assert.equal(ariaKeysFor("Ctrl+Z", false), "Control+Z");
  assert.equal(ariaKeysFor("Ctrl+Z", true), "Meta+Z");
  assert.equal(ariaKeysFor("Ctrl+Space", true), "Control+Space");
  assert.equal(ariaKeysFor("Alt+Up", true), "Alt+ArrowUp");
  assert.equal(ariaKeysFor("Alt+Down", false), "Alt+ArrowDown");
});

test("on a Mac no Ctrl, and no Alt as a key, is left in the list of keys or the slide's description", () => {
  const all = [CANVAS_DESCRIPTION, ...KEY_GROUPS.flatMap((g) => [g.title, ...g.rows.flatMap((r) => [r.keys, r.does])])].map((t) => macKeys(t));
  for (const t of all) {
    assert.ok(!/\bCtrl\b/.test(t), t);
    assert.ok(!/\bAlt\b(?! text)/.test(t), t);
  }
});

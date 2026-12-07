// SPDX-License-Identifier: Apache-2.0
// Which system the editor runs on, for the few words and keys that differ on a Mac (docs/MAC.md).
//
// The keys as a Mac names them. The editor's shortcuts are written once, the Windows way ("Ctrl+S", "Alt+Up"), and every key
// handler already takes Command where it takes Ctrl (e.ctrlKey || e.metaKey) and Option is the key a browser calls Alt. So on a Mac
// only the words change: "Ctrl" becomes "Command" and "Alt" (the key, never "Alt text") becomes "Option".

/** True on a Mac, where the editor runs in Safari's engine (WebKit), whose user agent names the Macintosh. */
export function onMac(nav: { platform?: string; userAgent?: string } | undefined = globalThis.navigator): boolean {
  if (!nav) return false;
  return /^Mac/i.test(nav.platform ?? "") || /Macintosh|Mac OS X/i.test(nav.userAgent ?? "");
}

/** Whether the editor runs on a Mac. Read from the browser engine; false where there is none. */
export const IS_MAC: boolean = onMac();

/** Where saved keys are kept, in the words the dialogs use (src-tauri/src/secrets.rs). */
export const KEY_STORE: string = IS_MAC ? "the Mac's keychain" : "Windows Credential Manager";

/**
 * A shortcut, or a sentence that names one, in a Mac's words. Ctrl+Space stays on Control, because Command+Space opens Spotlight on a
 * Mac before the editor sees it (the editor takes either key there). "Alt" is changed only where it is a key: before "+", or before
 * "and click", "while", "pressed", "with" or "with arrow keys", so "Alt text" and the "Alt text field" keep their names.
 */
export function macKeys(text: string): string {
  return text
    .replace(/\bCtrl\+Space\b/g, "Control+Space")
    .replace(/\bCtrl\b/g, "Command")
    .replace(/\bAlt(?=\+| and | while | pressed | with )/g, "Option");
}

/** The words for this computer: unchanged on Windows and Linux, in a Mac's words on a Mac. */
export function keyWords(text: string, mac = IS_MAC): string {
  return mac ? macKeys(text) : text;
}

/**
 * The way aria-keyshortcuts writes a shortcut shown as "Ctrl+Z" or "Alt+Up": Control, or Meta on a Mac, where Command is the key
 * (the ARIA name for Option is Alt, as it is for the key of that name elsewhere).
 */
export function ariaKeysFor(keys: string, mac = IS_MAC): string {
  const ctrl = mac ? (/\bCtrl\+Space\b/.test(keys) ? "Control" : "Meta") : "Control";
  return keys.replace(/\bCtrl\b/g, ctrl).replace(/\bUp\b/, "ArrowUp").replace(/\bDown\b/, "ArrowDown");
}

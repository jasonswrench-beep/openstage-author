// SPDX-License-Identifier: Apache-2.0
// Which system the editor runs on, for the few words and keys that differ on a Mac (docs/MAC.md).

/** Whether the editor runs on a Mac. Read from the browser engine; false where there is none (the tests). */
export const IS_MAC: boolean = /Mac/i.test(globalThis.navigator?.platform ?? "");

/** Where saved keys are kept, in the words the dialogs use (src-tauri/src/secrets.rs). */
export const KEY_STORE: string = IS_MAC ? "the Mac's keychain" : "Windows Credential Manager";

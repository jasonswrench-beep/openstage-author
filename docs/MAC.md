# OpenStage Author on a Mac

Started 2026-12-06, following `C:\Dev\Mac-Port-Research\MAC-PORT-PLAN.md` and the owner's answers of 2026-12-05. Apple silicon Macs only (arm64),
macOS 13 or later. **Nothing here has run on a real Mac yet.** GitHub's Mac builds it and runs its tests (`.github/workflows/mac.yml`); what to
try by hand is in `TESTING-TODO.md`, "The Mac version".

## What is in the app

`OpenStage Author.app`, made by `tools/build_mac.py` (which reuses the Windows installer's lists in `tools/build_installer.py`):

| Where in the app | What | Where it comes from |
|---|---|---|
| `Contents/MacOS/openstage-editor` | the editor | this repository |
| `Contents/MacOS/openstage-capture` | the recorder (OpenScreen) and the video exporter | `capture/`, the core's tag `capture-v0.2.0` |
| `Contents/Resources/tools`, `schema`, `themes`, `examples`, `character-packs`, `docs` | the course tools and what they read | this repository |
| `Contents/Resources/player`, `mcp` | the player, the publishing tool, the MCP server | this repository, with esbuild's Mac program |
| `Contents/Resources/python` | Python 3.14.10 with jsonschema, for the course tools | python-build-standalone, release 20261201 |
| `Contents/Resources/python-narration` | Python 3.12.16 with pip, for the narration voice | python-build-standalone, release 20261201 |
| `Contents/Resources/node` | Node 24.22.3, which publishes | nodejs.org |
| `Contents/Resources/speech/whisper-cli` | the speech recogniser | whisper.cpp v1.9.5 (the Windows commit), built with Apple's Metal, one program |

On Windows everything sits beside the editor program; a Mac app keeps its program in `Contents/MacOS` and everything else in
`Contents/Resources`. The editor looks there (`program_folder` in `editor/src-tauri/src/lib.rs`), and finds the recorder beside itself in
`Contents/MacOS`. The publishing tool looks for the exporter in both places too (`player/src/video.ts`).

**python-build-standalone** (Astral, https://github.com/astral-sh/python-build-standalone) is Python built to travel inside a program. Its build
scripts are under the Mozilla Public License 2.0 and are not shipped; the Python it makes is the Python Software Foundation's, with OpenSSL
(Apache-2.0), SQLite (public domain), libffi, zlib, bzip2, xz and libedit (permissive licences). It leaves out the GNU libraries (readline, gdbm);
the build checks that on every run (`no_gpl` in `tools/build_mac.py`). Its window toolkit (Tk), tests and build files are left out of the app.

**The Python packages** are locked separately for the Mac, because their compiled parts differ: `tools/python-requirements-mac.txt`,
`tools/narration-python-requirements-mac.txt` and `tools/narration-requirements-mac.txt`. They are made on a GitHub Mac: Actions, "Mac app",
Run workflow with **lock** ticked. That run also installs the narration voice from its new list and asks it to speak, so the Kokoro stack is
known to install and speak on Apple silicon before the lists are taken. The lists are then copied into `tools/` by hand. Until they are there,
a push builds and tests but does not put the app together.

## What differs from Windows, and why

* **Saved keys** (the stock libraries, the AI services) are kept in the Mac's login keychain, as generic passwords of the service
  "OpenStage Author" (`src/secrets.rs`, through the `security-framework` crate, MIT or Apache-2.0). The dialogs name the keychain.
* **Shared speech models** go in `/Users/Shared/Voice Models/speech` (the owner's decision of 2026-12-05). The trust rule is the same as
  Windows': the folder and each model are used only while this person (or root) owns them and no one else may change them, and the editor
  makes them that way (0755, files 0644). A folder another account made first is never used; the editor then keeps its models in its own
  folder, as before. This means a second account on the same Mac downloads its own copy rather than sharing the first account's. The plan
  suggested making the folder writable by everyone instead; that would let any account replace a model another account then loads, which
  the Windows rule was written to prevent, so the Windows rule was kept. Say if you want the other way.
* **Stopping a helper** (a publish, a preview, the speech recogniser, the recorder when it does not stop by itself): each is started in a
  process group of its own and the whole group is stopped, so Node's Python goes too (`kill_tree`). It is stopped with KILL, because the
  recorder takes a polite TERM as "stop and save".
* **The narration voice** needs no Visual C++ runtime on a Mac, so that check is skipped. Its Python is signed so that it may load the
  libraries pip installs later (`editor/src-tauri/mac/narration-python.entitlements.plist`).
* **Course to MP4** looks for Microsoft Edge, Google Chrome or Chromium in `/Applications` and `~/Applications` (`player/src/cdp.ts`), and
  stops the browser by its process group.
* **About** shows the macOS version.
* **A web page** the editor made opens with the Mac's default program for `.html` files (usually the default browser). Windows asks the
  registry for the default browser by name; a Mac has no such registry.

* **The keys are written in a Mac's words.** The menus, the Keyboard keys list, the command search, the buttons' tips and the notes that
  name a key say Command where Windows says Ctrl, and Option where Windows says Alt ("Alt text" keeps its name). Every shortcut answers
  to Command as well as Control, so only the words change (`editor/src/platform.ts`). Two keep Control on a Mac: Control+Space in the list
  of objects, because Command+Space opens Spotlight, and the learner's own shortcuts in a Keyboard shortcut question, which are the
  author's to write. Screen readers are told the Mac key too (`aria-keyshortcuts` says Meta for Command).

## Not done yet on the Mac

* The outline around a recorded region and choosing a region by dragging are not in the recorder's Mac side yet (see the core's notes).
* The Presenter add-on has no Mac build (its roadmap lists it under Phase 4).
* `OPEN EDITOR.bat` and the other double-click scripts are for Windows; there are no Mac versions of them.

## Building it

`.github/workflows/mac.yml` ("Mac app"):

* Every push to `main` that changes the program: the tests on a Mac (the recorder's, the editor's in Rust and TypeScript, the player's and
  the MCP server's, the licence and rule checks), then an **unsigned check build** of the app, checked for its contents and that each helper
  starts.
* **Run workflow** with the tag box empty: a **signed and notarized test build** of `main`, kept on the run's page as
  `OpenStage-Author-test-<commit>-mac-apple-silicon.dmg`. No release is touched.
* **Run workflow** with a release tag: a signed, notarized build of exactly that tag, attached to that tag's **draft** release (made if there
  is none). It never publishes and never changes a published release. The owner is asked before any Mac release is published.
* **Run workflow** with **lock** ticked: the Python lists, as above.

**Signing.** Tauri signs the editor, the recorder and the app, but not programs among the resources, and Apple's notary service refuses an
app with any program unsigned. So `tools/build_mac.py` signs every program and library in the payload first (the Pythons and their libraries,
Node, esbuild, whisper-cli), the deepest first, each with the hardened runtime and a secure timestamp; Node gets the entitlements its
JavaScript engine needs (`mac/node.entitlements.plist`) and the narration voice's Python the ones above. The editor and the recorder carry
the microphone and camera entitlements (`mac/Entitlements.plist`) and the words the Mac shows when it asks (`mac/Info.plist`).

It uses the repository secrets `APPLE_CERTIFICATE`, `APPLE_CERTIFICATE_PASSWORD`, `APPLE_ID` and `APPLE_PASSWORD` (set 2026-12-05); the
signing identity and team ID (5TXPT7BQN2) are read from the certificate.

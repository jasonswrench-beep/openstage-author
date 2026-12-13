# Editing a talking avatar

This Windows development feature uses a separate local OpenStage Avatar installation.
The editor checks for it when it starts. The browser preview, release builds and builds without
the companion hide these commands. Courses play in the ordinary player without Avatar.

## Transparent presenters

The Windows development host writes a capability marker named `supports-webm` with the value 1 in the session folder.
Compatible Avatar versions can return a VP9 WebM with the original stock portrait transparency. New transparent videos sit at the bottom of the slide. Editing a previous take preserves its placement. Use a player that can display VP9 alpha. Older companions can still return MP4.

## Add or revise a video

1. Open an Author project and choose **Insert > Add talking avatar**. Select an unnarrated plain
   heading or paragraph first to copy its text into the script. Later edits to the script leave the slide text alone.
2. Choose a stock presenter or your own photo and a voice in Avatar. Enter the script and useful video alt text.
   Choose **Save to Author** (Ctrl+S) or close Avatar without saving to cancel.
3. Check the returned video, caption timing, transcript, alt text and placement. Save the Author project.
4. Select the unlocked video and choose **Insert > Edit avatar video** to make a new take.
   The video keeps its identity and placement. One Undo restores the preceding take and text.

The toolbar and Insert menu work with the keyboard. Escape or Dismiss closes the waiting message.
It leaves Avatar open. Keep the same layer selected and the original video unchanged. If the target changes,
Author leaves the slide alone and reports where it saved the returned media. Only one edit runs at a time.

## Keep a working copy

Back up the whole project including `avatar-sources/`. Someone with that folder may be able to recover
a personal photo if you chose to include it. Otherwise a local photo may need to be restored or replaced on
another computer. A published package, even with the editable course option, omits those working files.
The rendered video, spoken words, captions, transcript and alt text remain visible to learners.
Older takes remain on disk. Do not distribute the working directory as the learner package.

## Build and test on Windows

Use the usual Author development prerequisites. For the local preview only, point these build-time
variables at a trusted installation before compiling. For example, from the repository root in PowerShell

~~~powershell
$env:OPENSTAGE_AVATAR_DEV = (Resolve-Path 'C:\Apps\AvatarPreview').Path
$env:OPENSTAGE_AVATAR_PYTHON = (Resolve-Path "$env:OPENSTAGE_AVATAR_DEV\Runtime\Python\pythonw.exe").Path
Set-Location editor
node build.mjs
node --test src/avatar.test.ts ../player/src/sourcecopy.test.ts
Set-Location src-tauri
cargo test --lib avatar::tests::paths_and_rollback
cargo build
~~~

Rebuild if the paths move. The interpreter starts `OpenStage_Avatar.pyw --author <session>`.
Neither the project nor the webview chooses an executable. This change ships no runtime, portrait, model or voice.
The ignored native round-trip test needs a scripted companion that saves two distinct takes and an absolute,
unused directory in `OSAVATAR_TEST_DIR`. Use a disposable test build for it.

## Local exchange

Author creates a fresh temporary directory. It supplies optional UTF-8 `seed.txt` for a new script, or
`input.osavatar` and the current `description.txt` for an edit. Avatar finishes a save by placing
one video (`clip.mp4`, or `clip.webm` for a transparent presenter), `clip.vtt`, `source.osavatar`, `transcript.txt` and optional `description.txt` in a
`result/` directory. A successful exit without that directory means cancel. On error the slide is unchanged.
Author checks the active project, uses new filenames, rolls back partial copies and removes the temporary
directory after the companion exits. The next project save writes the slide changes.

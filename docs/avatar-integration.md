# Editing a talking avatar

The Windows editor can use a separately installed copy of OpenStage Avatar.
Author checks for a compatible companion at startup and again when opening an edit.
The browser preview and builds without a matching companion hide the editing commands.
Courses play in the ordinary player without Avatar.

## Before the first recording

Open **Media setup** from Avatar's welcome screen or **Project** menu. If both programs
are verified, close the dialog. If they are missing, choose **How to get FFmpeg** for
the separate Gyan FFmpeg 9.1 full build for Windows. You can also get the extracted
folder from your IT team. Keep the folder in a permanent location on a local drive.

Choose **Choose folder** and select either the extracted folder or its **bin** folder.
Avatar checks FFmpeg and FFprobe before changing the saved location. If you moved the
tools, choose their new folder. **Use automatic** clears a manual selection and checks
the standard locations again. Learners do not need to install these tools.

## Transparent presenters

The Windows host writes a capability marker named `supports-webm` with the value 1 in the session folder.
Compatible Avatar versions can return a VP9 WebM with the original stock portrait transparency. New transparent videos sit at the bottom of the slide. Editing a previous take preserves its placement. Use a player that can display VP9 alpha. Older companions can still return MP4.

For your own presenter, start with a well-lit, front-facing portrait with a relaxed
expression. Leave both shoulders and the portion of the torso you want to show inside
the original frame. Preview the result over a light and a dark slide background.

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

## Send one script to consecutive slides

1. Select the base layer of the first destination slide and choose **Insert > Add talking avatar**.
2. Leave a blank line between slide scripts. Choose **Send to slides** in a compatible Avatar window.
3. Review slide numbers and titles. Choose Corner (36%), Half height (50%), Medium (72%) or Full height and a horizontal position.
   Each video rests on the bottom edge and scales down to fit narrow stages.
4. Choose **Send to Author**. Save the project after reviewing each slide. One Undo removes the group.
   Each video has its own source, so **Edit avatar video** updates just that slide.

The slides must already exist. A talking avatar on any destination layer, even a locked one, blocks the group.
Other objects remain in place. Check for overlap and competing audio. Keep the destination order and names
unchanged while Avatar is open. Author checks them again before inserting anything.

## Revise scripts across the project

Choose **Insert > Edit avatar scripts** with an Avatar companion that supports script review.
The list includes unlocked avatar videos on base and additional layers. The selected video opens first.
A missing editable source leaves its row unavailable. Edit any scripts, review the changed rows,
then choose **Update videos**. Author changes only their video, captions and transcript. It preserves
the original object IDs, position, other media settings and alt text. One Undo restores the previous set.
Save the Author project after reviewing timing and accessibility.

The script editor reads the saved Avatar narration. Custom changes made directly to a transcript or
caption file will be replaced for a revised video. Use **Edit avatar video** to change voices or presenters.
Closing the script editor and confirming discard leaves the project unchanged.

## Keep a working copy

Back up the whole project including `avatar-sources/`. Someone with that folder may be able to recover
a personal photo if you chose to include it. Otherwise a local photo may need to be restored or replaced on
another computer. A published package, even with the editable course option, omits those working files.
The rendered video, spoken words, captions, transcript and alt text remain visible to learners.
Older takes remain on disk. Do not distribute the working directory as the learner package.
Use **Project > Clear cached media** in Avatar to remove temporary media. Check the
Author project and any exported clips separately when retiring a recording.

## Install and update

OpenStage Avatar is a separate program with its own installer. Author works without it, and the Avatar commands
appear only when a copy that Author trusts is installed. Author looks for Avatar when it starts, so restart
Author after installing, updating or removing Avatar. Either program can be updated without the other.
Removing Avatar leaves projects, personal presenters and finished videos alone. The videos keep playing in
Author and in published courses. Editing them again needs Avatar.

## How Author decides to trust a copy

Avatar's installer writes its folder to **InstallFolder** under **HKEY_CURRENT_USER\Software\OpenStage\Avatar**.
That value only tells Author where to look. In that folder **AuthorBridge.dll** holds no code. It carries Avatar's
launch catalog as a resource, and it is signed like every OpenStage program. Author starts Avatar only when

* Windows accepts the signature on **AuthorBridge.dll**, with a timestamp
* the signature has the OpenStage signer's name, issuing authority and identity number (`companion/trust.rs`)
* the catalog has protocol 1, and every file it names is present and has the hash it gives.

The catalog is a JSON object with a numeric **protocol** and a **files** object mapping relative paths to lowercase
SHA-256 hashes. It covers the desktop Python launcher, its DLLs and path configuration, the app entry point, all
top-level Python modules and the runtime manifest. Change the protocol number when an Avatar release can no longer
work with the Author versions already installed. Nothing is looked up online. The check covers the named launch
files. Dependency review, signing and testing the complete installation remain separate release tasks.

## Build and test on Windows

A release of Author is built as before and carries none of Avatar.

```powershell
python tools/build_installer.py
```

An unsigned trial cannot ask for a signature. It is tied to one exact Avatar copy instead, and it looks only for
the trial copy of Avatar (**Software\OpenStage\Avatar Trial**). Supply the frozen Avatar folder and its index.

```powershell
python tools/build_installer.py --trial --avatar-from "D:\Frozen\Avatar" --avatar-index "D:\Frozen\Avatar-index.json"
```

The index is an object keyed by forward-slash paths relative to the Avatar folder. Each value has an integer
`bytes` count and a lowercase `sha256` digest, and it covers every file. The build refuses missing, extra and
changed files, sets **OPENSTAGE_AVATAR_BRIDGE_SHA256** to the hash of **AuthorBridge.json** for the compiler, and
refuses these options for a signed build.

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
Only debug builds use those two development paths. The project and webview cannot choose an executable.
The ignored native round-trip test needs a scripted companion that saves two distinct takes and an absolute,
unused directory in `OSAVATAR_TEST_DIR`. Use a disposable test build for it.

## Local exchange

Author creates a fresh temporary directory. It supplies optional UTF-8 `seed.txt` for a new script, or
`input.osavatar` and the current `description.txt` for an edit. Avatar finishes a save by placing
one video (`clip.mp4`, or `clip.webm` for a transparent presenter), `clip.vtt`, `source.osavatar`, `transcript.txt` and optional `description.txt` in a
`result/` directory. A successful exit without a result or batch means cancel. On error the slide is unchanged.
Author checks the active project, uses new filenames, rolls back partial copies and removes the temporary
directory after the companion exits. The next project save writes the slide changes.
On a new base-layer insertion Author can also supply `slides.json`, an ordered list of slide numbers,
titles and occupancy flags starting at the current slide. A companion may return a completed `batch/`
directory instead of the single result. The file `batch/batch.json` contains count, size and side.
Numbered folders starting at `batch/1/result/` follow the single-clip format. Author assigns the paths,
checks each clip and rolls back earlier copies if a later clip fails. The slide update uses one undo step.

For script review Author sends a separate `scripts.json` list with a private numbered copy of each available
editable source (`input-0.osavatar`, `input-1.osavatar` and so on). The revision manifest lists the zero-based
indices of changed rows in ascending order in `changed`. Only those rows return numbered results beginning
at `batch/1/result/`. Author validates the indices, the original slide and layer, and the target video
before applying the updates. Duplicated videos can share a source and still receive separate revisions.

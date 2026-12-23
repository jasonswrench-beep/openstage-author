# Editing an explainer video

The Windows editor can use a separately installed copy of OpenStage Explainer to turn a script into an illustrated, narrated lesson, and to change that
lesson later. Courses play in the ordinary player. Learners never need Explainer, and Author works the same without it.

## Add a video

1. Open an Author project and choose **Insert > Add explainer video**. Select a plain, unnarrated heading or paragraph first to start the script with its
   words. The slide text stays as it is.
2. Make the lesson in the Explainer window. It takes the shape of your slide.
3. Choose **Save to Author** and describe what the video shows. Close Explainer without saving to cancel.
4. Check the video, captions, transcript, alt text and placement on the slide. Save the Author project.

If you leave the description empty, Author says that the video has no alt text. It never writes one for you.

## Change it later

Select the unlocked video and choose **Insert > Edit explainer video** (also under **Properties** and in the object's menu). Explainer opens the same
lesson. Change a sentence, a voice or a scene and choose **Save to Author**.

The new take replaces the video, its captions and its transcript. The object keeps its identity, name, position, size, layer, triggers, audio description
and other settings. One Undo restores the old take, with the old times.

If the new take has other times, Author lists what is tied to the video: questions, hotspots, chapters, choices, cues of the audio description and other
objects that follow its time. For each it shows the time now and the time that keeps the same place in the same scene.

* **Move with their scenes** uses the suggested times. Chapter buttons and the names that carry a time are updated too.
* **Leave their times** (also Escape) changes only the video.

Something whose scene was deleted is marked, and its suggested place is the start of the next scene that is left. Play the video through afterwards:
only you can say whether a question still belongs.

The commands work with the keyboard. Escape or **Dismiss** closes the waiting message and leaves Explainer open. Keep the same slide and layer selected and the
video unchanged until the lesson returns. If the target changes, Author leaves the slide alone and says where it saved the video. Only one edit runs
at a time, in Explainer or in Avatar.

## When the lesson or the program is missing

The video on the slide always plays. If the editable lesson is not in the project, Author asks whether to find a copy of it (a file ending in `.osexplain`),
to make a new lesson in its place starting from the transcript, or to cancel. A new lesson shares no scenes with the old one, so its times are only checked, not moved.

Without Explainer, a video made with it shows a note under **Properties**. You can still replace it with any MP4 and captions file.

## Keep a working copy

Back up the whole project including `explainer-sources/`. Each saved take has its editable lesson there (`.osexplain`), with its script, recordings and
pictures, and a small `.json` file with the times of its scenes. A published package leaves both out, even with the editable course option.
The rendered video, captions, transcript and alt text are visible to learners. Older takes stay on disk for Undo, and publishing
skips the ones no slide uses. Do not hand out the working folder as the learner package.

Explainer also keeps the lesson under its own recent projects, so work is not lost if Author refuses a return.

## Install and update

OpenStage Explainer has its own installer and releases. Author looks for it at startup, so restart Author after installing or removing it. Either
program can be updated without the other.

## How Author decides to trust a copy

Explainer's installer writes its folder to **InstallFolder** under **HKEY_CURRENT_USER\Software\OpenStage\Explainer**. That value only tells Author
where to look. Each time an edit starts, Author holds `openstage-explainer.exe` open so that it cannot be replaced, and starts it only when

* Windows accepts the signature on the program, with a timestamp
* the signature has the OpenStage signer's name, issuing authority and identity number (`companion/trust.rs`)
* the program carries `{"app":"openstage-explainer","protocol":1}` as a resource, so another OpenStage program in its place is refused.

Nothing is looked up online. A consent or a key given to Author is not passed to Explainer.

## Build and test on Windows

A release of Author is built as before and carries none of Explainer. An unsigned trial cannot ask for a signature, so it is tied to the hash of one
program and looks only for a trial copy (**Software\OpenStage\Explainer Trial**).

```powershell
python tools/build_installer.py --trial --explainer-exe "D:\Frozen\openstage-explainer.exe"
```

For a debug build only, set **OPENSTAGE_EXPLAINER_DEV** to the full path of a program you trust before compiling.

The ignored test `explainer::tests::native_round_trip` drives a real Explainer through a new lesson, a cancelled edit and two edits. It needs Explainer's test
build (its `qa` feature) in a folder of its own, named by **OPENSTAGE_EXPLAINER_TEST_EXE**, and **OSEXPLAIN_TEST_DIR**, a folder that does not exist yet.

## Local exchange, protocol 1

Author creates `%TEMP%\OpenStage-Explainer-Sessions\explainer-<process>-<timestamp>` and starts `openstage-explainer.exe --author <folder>`. Each side
holds a lock file in the folder, so what a crash leaves behind is removed at the next start and a session in use is not.

Author writes `job.json`:

| Field | Meaning |
| --- | --- |
| `protocol` | 1 |
| `job` | The folder's name |
| `mode` | `new` or `edit` |
| `stage` | `width` and `height` of the slide |
| `limits` | The largest `video`, `captions` and `source` Author takes, in bytes |
| `seed`, `description` | Optional words for a new script, and the alt text now on the slide |
| `base` | For an edit, the SHA-256 of `input.osexplain` |

Explainer returns a folder named `result`, put in place with one rename, holding `clip.mp4`, `clip.vtt`, `transcript.txt`, `source.osexplain` and
`result.json`. The manifest has `format` (`openstage.explainer-return`), `protocol`, `status` (`complete`), the same `job` and `base`, `project` (id and
revision), `title`, `description`, `durationMs`, `width`, `height`, `scenes` (`id`, `start` in milliseconds and `title`, in order from 0) and `files`
(the `bytes` and `sha256` of each file). Exit code 0 without a `result` folder means cancelled.

Author checks the job, the base, every size and hash, the length of the video against its own header, the caption times and the scenes. It then copies the files
under new names of its own. If anything is wrong it removes what it copied and the slide is unchanged. A scene keeps its `id` when the lesson is edited,
which is what lets times follow their scenes.

Raise the protocol number in both programs when one can no longer read what the other writes.

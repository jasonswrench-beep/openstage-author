# Testing a course in OpenStage Track

OpenStage Track is a separate free program that plays a course package the way an LMS would, on your own computer, and shows what the course reports. The
Windows editor can hand it the course you are working on. Author works the same without it.

## Test the course

1. Choose **Test in Track** in the top bar, or **File > Test in Track...** (also in the **Review** menu).
2. Choose the package your LMS uses: SCORM 1.2, SCORM 2004, xAPI or cmi5. Author offers the same one next time, until you close it.
3. Choose **Test**. Author saves your project, checks it for problems, makes that package and opens it in Track, in a window of its own.

Errors stop the test and are listed, as they stop a publish. Warnings do not. Missing narration audio is made first, if a speech engine is set up, and
Publish uses that audio afterwards. **Cancel the test** (also Escape) stops the work.

Each test opens another Track window. Close the ones you have finished with.

Your published files are not changed. The package goes in Author's own working folder and is cleared away later, so use **Publish** for the one you upload.
If your publishing style lists learning record store hosts, the test package leaves that list out, because it would stop an xAPI or cmi5 course from
reporting to Track.

## If Track is not installed

The dialog says so, in a status message that screen readers can announce, and offers **Get OpenStage Track**, which opens its releases page. Install it and
choose **Test** again. Author looks each time, so it does not have to be restarted.

The commands are not shown on a Mac, where Author does not look for Track yet.

## How Author finds and starts Track

Track's installer writes its folder to the default value of **HKEY_CURRENT_USER\Software\Jason Wrench\OpenStage Track**. The key can stay behind after Track is
uninstalled, so Author also checks that `openstage-track.exe` is in that folder. It starts the program only when Windows accepts its signature and the signature is
OpenStage's own (`companion/trust.rs`), and holds the file open in between so that it cannot be swapped.

Author runs `openstage-track.exe <package>` and does not wait for it. Nothing comes back. The code is in `editor/src-tauri/src/track.rs`.

For a debug build only, set **OPENSTAGE_TRACK_DEV** to a folder with a signed Track in it before compiling. The ignored test
`track::tests::a_released_track_is_trusted` checks a real Track's signature; name its folder in **OPENSTAGE_TRACK_FOLDER**.

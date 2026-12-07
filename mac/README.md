# Double-click scripts for a Mac

The Mac versions of the scripts you would run yourself on a Mac (the owner's choice 8a, 2026-12-06): open the editor from this
folder, and run its tests. Building the release `.dmg` is done by GitHub (`.github/workflows/mac.yml`), so there is no build
script here.

- **Open Editor.command** builds the recorder, the player's tools and the editor, and opens the editor with its Mac settings,
  finding its tools in this folder (as `OPEN EDITOR.bat` does on Windows). Started this way, the Mac asks to let **Terminal**
  record the screen, because Terminal started it; the installed app from the `.dmg` asks for itself.
- **Test Author.command** runs the recorder's tests and rule checks, then the player's and the editor's tests, as GitHub's Mac does.

Each needs Apple's command line tools (the script asks the Mac to install them; they bring Python 3), Node.js (nodejs.org) and
Rust (rustup.rs), and says what is missing. The course tools' Python is made once in this folder, in `.mac-python`. The first run
takes several minutes. Narration (Kokoro) is not set up by these scripts.

If the Mac says a script "cannot be opened", Control-click it in the Finder, choose Open, then Open again. That happens when
the folder came from a downloaded ZIP; a folder fetched with git is not asked about.

Not yet run on a real Mac.

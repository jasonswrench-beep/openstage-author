#!/bin/bash
# Double-click in the Finder to build the OpenStage Author editor from this folder and open it (the Mac version of OPEN EDITOR.bat).
# Nothing is installed: everything is built inside this folder. Needs Apple's command line tools, Node.js and Rust.
cd "$(dirname "$0")/.." || exit 1
finish() { echo; read -n 1 -s -r -p "Press any key to close this window."; echo; exit "$1"; }
if ! xcode-select -p >/dev/null 2>&1; then
  echo "Apple's command line tools are not installed. A window will ask to install them: say Install, wait for it to finish, then double-click this again."
  xcode-select --install >/dev/null 2>&1
  finish 1
fi
command -v node >/dev/null 2>&1 || { echo "Node.js is not installed. Get the macOS installer from nodejs.org, then double-click this again."; finish 1; }
[ -x "$HOME/.cargo/bin/cargo" ] && export PATH="$HOME/.cargo/bin:$PATH"
command -v cargo >/dev/null 2>&1 || { echo "Rust is not installed. Get it from rustup.rs (it shows one line to paste in Terminal), then double-click this again."; finish 1; }
# The course tools' Python, kept in this folder (.mac-python), with the packages the tools want. Apple's command line tools bring python3.
if [ ! -x .mac-python/bin/python ]; then
  echo "Getting the course tools' Python ready in this folder, once."
  python3 -m venv .mac-python && .mac-python/bin/pip install --quiet --disable-pip-version-check -r tools/python-wants.txt || { echo; echo "PYTHON COULD NOT BE MADE READY. Copy the text above and send it to the AI assistant."; finish 1; }
fi
export OPENSTAGE_PYTHON="$PWD/.mac-python/bin/python"
export PATH="$PWD/.mac-python/bin:$PATH"
echo "OpenStage Author: build and open the editor from this folder. The first time takes several minutes."
echo
echo "Step 1 of 3: the tools Preview and Publish use, and the recorder."
(cd player && { [ -d node_modules ] || npm ci --no-audit --no-fund; }) || { echo; echo "THAT DID NOT WORK. Copy the text above and send it to the AI assistant."; finish 1; }
(cd capture && cargo build --release -p openstage-capture-cli) || { echo; echo "THE RECORDER DID NOT BUILD. Copy the text above and send it to the AI assistant."; finish 1; }
cp capture/target/release/openstage-capture editor/src-tauri/mac/openstage-capture-aarch64-apple-darwin || finish 1
echo
echo "Step 2 of 3: the editor's pages."
cd editor || finish 1
[ -d node_modules ] || npm ci --no-audit --no-fund || { echo; echo "THAT DID NOT WORK. Copy the text above and send it to the AI assistant."; finish 1; }
npm run build || { echo; echo "THE PAGES DID NOT BUILD. Copy the text above and send it to the AI assistant."; finish 1; }
echo
echo "Step 3 of 3: the editor, with its Mac settings, finding its tools in this folder."
npx tauri build --no-bundle --features dev-addons,dev-repo --config src-tauri/tauri.mac.conf.json || { echo; echo "THE EDITOR DID NOT BUILD. Copy the text above and send it to the AI assistant."; finish 1; }
echo
echo "Opening the editor. Started from here, the Mac asks to let Terminal record the screen (not OpenStage Author),"
echo "because Terminal started it. Close the editor's window to finish."
./src-tauri/target/release/openstage-editor
finish $?

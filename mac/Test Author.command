#!/bin/bash
# Double-click in the Finder to run the tests of OpenStage Author on this Mac, as GitHub's Mac does: the recorder's tests and rule
# checks, the player's and the editor's. Nothing of yours is changed. Needs Apple's command line tools, Node.js and Rust.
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
echo "OpenStage Author: run the tests. Leave the mouse and keyboard alone for a few minutes."
echo
failed=""
echo "Step 1 of 3: the recorder's tests and the rule checks (the first time builds it, which takes several minutes)."
(cd capture && cargo test --workspace --no-fail-fast) || failed="$failed recorder"
python3 capture/tools/check_rules.py || failed="$failed rules"
echo
echo "Step 2 of 3: the player's tests."
(cd player && { [ -d node_modules ] || npm ci --no-audit --no-fund; } && npm run typecheck && npm test) || failed="$failed player"
echo
echo "Step 3 of 3: the editor's tests."
(cd editor && { [ -d node_modules ] || npm ci --no-audit --no-fund; } && npm run typecheck && npm test && node build.mjs) || failed="$failed editor"
echo
if [ -n "$failed" ]; then
  echo "SOME TESTS FAILED:$failed. Copy the text above and send it to the AI assistant."
  finish 1
fi
echo "ALL GOOD. Every test passed on this Mac."
finish 0

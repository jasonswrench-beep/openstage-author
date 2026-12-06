#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Builds OpenStage Author for Apple silicon Macs (macOS 13 or later): an app and a .dmg. Runs on a Mac; GitHub's Mac does it
(.github/workflows/mac.yml). docs/MAC.md says what is in it and why.

  python3 tools/build_mac.py build            the app, unsigned (a check that everything builds and is in place)
  python3 tools/build_mac.py build --sign     the app and the .dmg, every program in it signed with the identity in APPLE_SIGNING_IDENTITY,
                                              and the app notarized by Apple (APPLE_ID, APPLE_PASSWORD, APPLE_TEAM_ID)
  python3 tools/build_mac.py stage            only gather the files, into dist/mac-staging/payload
  python3 tools/build_mac.py lock             lock the Mac's three lists of Python packages (tools/*-requirements-mac.txt) into
                                              dist/mac-locks, then install the narration voice from its list into a scratch folder and
                                              check that it speaks. The lists are copied into tools/ by hand after a look.

What goes in is what the Windows installer carries (tools/build_installer.py, whose lists this uses), made for the Mac:
  - the editor program, and beside it in Contents/MacOS the recorder (openstage-capture, Tauri's "external binary");
  - in Contents/Resources: the course tools, the player and the publishing tool, the examples, the character packs, the guides;
  - two Pythons from python-build-standalone (python.org makes no Python for a program to carry on a Mac): 3.14 for the course tools
    with jsonschema, and 3.12 for the narration voice with pip only (the voice itself is installed later, as on Windows);
  - Node for macOS on Apple silicon, from nodejs.org;
  - the speech recogniser, whisper.cpp's whisper-cli, built here from the same tested commit as on Windows, with Apple's Metal.
Everything downloaded is checked against a SHA-256 written here or published beside it.

Signing (--sign): Tauri signs the editor program, the recorder and the app. It does not sign programs placed among the resources, and
Apple's notary service refuses an app with any program in it unsigned, so this signs every program and library in the payload first
(each with the hardened runtime and a secure timestamp), the deepest first, with the entitlements in editor/src-tauri/mac/ where one
needs them: Node runs JavaScript compiled as it goes, and the narration voice's Python loads libraries pip installs later, which are
not signed by this team.
"""

import json
import os
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import build_installer as win  # noqa: E402  (its lists of what goes in, and its helpers)

ROOT = win.ROOT
TAURI = win.TAURI
MAC = TAURI / "mac"
DIST = ROOT / "dist"
CACHE = DIST / "mac-cache"
STAGING = DIST / "mac-staging"
PAYLOAD = STAGING / "payload"
BUILD = DIST / "mac-build"
LOCKS = DIST / "mac-locks"
TARGET = "aarch64-apple-darwin"

# python-build-standalone (https://github.com/astral-sh/python-build-standalone), release 20261201: CPython built to be carried by a
# program. The digests are the ones GitHub lists for each file of that release.
PBS_RELEASE = "20261201"
PYTHONS = {
    # The course tools' Python: the same version as the Windows installer's.
    "python": ("3.14.10", "ade4bddbbe48904b26c1ac6fd2f54e68e6a33c90ff8dc3f2d45e441a8a950937"),
    # The narration voice's Python: Kokoro does not run on 3.13 or later yet. python.org's Windows build stopped at 3.12.10; this one
    # has the later fixes.
    "python-narration": ("3.12.16", "0e261d16dc690890b864c7e4895dd353b2b90d53177822ad3c16c5949e1417c2"),
}
REQUIREMENTS = {
    "python": ROOT / "tools" / "python-requirements-mac.txt",
    "python-narration": ROOT / "tools" / "narration-python-requirements-mac.txt",
}
WANTS = {
    "python-requirements-mac.txt": ("python", ROOT / "tools" / "python-wants.txt"),
    "narration-python-requirements-mac.txt": ("python-narration", ROOT / "tools" / "narration-python-wants.txt"),
    "narration-requirements-mac.txt": ("python-narration", ROOT / "tools" / "narration-wants.txt"),
}
NARRATION_REQUIREMENTS = ROOT / "tools" / "narration-requirements-mac.txt"

NODE_VERSION = win.NODE_VERSION
NODE_TARBALL = f"node-v{NODE_VERSION}-darwin-arm64.tar.gz"
PLAYER_PACKAGES = [("esbuild",), ("@esbuild", "darwin-arm64"), ("fflate",)]
# The Mac's list of the narration voice's packages goes in beside the Windows one (lib.rs NARRATION_REQUIREMENTS picks it).
TOOLS = win.TOOLS + ["narration-requirements-mac.txt"]

# whisper.cpp, the same tag and commit as BUILD SPEECH RECOGNISER.bat. One program with everything built in (no libraries beside it),
# drawing on Apple's Metal for speed, with Metal's shaders inside the program.
WHISPER_TAG = "v1.9.5"
WHISPER_COMMIT = "d1be6fde11ac6e0407606b4e42fe72d34add8037"
WHISPER_CMAKE = [
    "-DCMAKE_BUILD_TYPE=Release", "-DCMAKE_OSX_ARCHITECTURES=arm64", "-DCMAKE_OSX_DEPLOYMENT_TARGET=13.0",
    "-DBUILD_SHARED_LIBS=OFF", "-DWHISPER_BUILD_TESTS=OFF", "-DWHISPER_BUILD_SERVER=OFF", "-DWHISPER_BUILD_EXAMPLES=ON", "-DWHISPER_SDL2=OFF",
    "-DGGML_METAL=ON", "-DGGML_METAL_EMBED_LIBRARY=ON", "-DGGML_NATIVE=OFF", "-DGGML_OPENMP=OFF",
]

# The entitlements a program in the payload is signed with, by its place in the payload. Anything not named gets none.
ENTITLEMENTS = {
    "node/node": MAC / "node.entitlements.plist",
    "python-narration/bin/python3.12": MAC / "narration-python.entitlements.plist",
    "python-narration/bin/python3": MAC / "narration-python.entitlements.plist",
}

# Parts of python-build-standalone's Python that the program never uses: its tests, its window toolkit (Tk, with its own libraries),
# the files for building against it, and the commands pip leaves (they name the computer that installed them).
PYTHON_LEAVE_OUT_LIB = ["test", "idlelib", "tkinter", "turtledemo", "ensurepip", "lib2to3"]

MACHO_MAGIC = {b"\xcf\xfa\xed\xfe", b"\xce\xfa\xed\xfe", b"\xca\xfe\xba\xbe", b"\xbe\xba\xfe\xca"}


def say(message=""):
    print(message, flush=True)


def fail(message):
    print("\nThe Mac app was not built: " + message, flush=True)
    sys.exit(1)


def run(args, **kw):
    done = subprocess.run([str(a) for a in args], **kw)
    if done.returncode != 0:
        fail(f"{Path(str(args[0])).name} stopped with code {done.returncode}: {' '.join(map(str, args))}")
    return done


def is_macho(path):
    try:
        with open(path, "rb") as f:
            return f.read(4) in MACHO_MAGIC
    except OSError:
        return False


def programs(folder):
    """Every program and library (Mach-O file) under a folder that is a real file, not a link."""
    return sorted(p for p in Path(folder).rglob("*") if p.is_file() and not p.is_symlink() and is_macho(p))


def cached(url, name, wanted_sha256):
    path = CACHE / name
    if not path.is_file():
        win.fetch(url, path)
    if win.sha256(path) != wanted_sha256:
        path.unlink()
        fail(f"{name} did not match its checksum ({wanted_sha256}). It was deleted; run this again, and if it happens again, stop and look.")
    return path


# ---- the Pythons

def pbs_archive(folder):
    version, digest = PYTHONS[folder]
    name = f"cpython-{version}+{PBS_RELEASE}-{TARGET}-install_only.tar.gz"
    url = f"https://github.com/astral-sh/python-build-standalone/releases/download/{PBS_RELEASE}/{name.replace('+', '%2B')}"
    return cached(url, name, digest)


def unpack_python(folder, dest):
    """python-build-standalone's Python, unpacked into `dest` (its archive holds one folder, python/). Returns its program."""
    version = PYTHONS[folder][0]
    short = ".".join(version.split(".")[:2])
    with tempfile.TemporaryDirectory(prefix="openstage-python-") as scratch:
        with tarfile.open(pbs_archive(folder)) as t:
            t.extractall(scratch, filter="tar")
        if dest.exists():
            shutil.rmtree(dest)
        shutil.move(str(Path(scratch) / "python"), dest)
    program = dest / "bin" / f"python{short}"
    if not program.is_file():
        fail(f"the Python {version} download has no bin/python{short}.")
    return program


def site_packages(python_dir):
    found = sorted(python_dir.glob("lib/python3.*/site-packages"))
    if len(found) != 1:
        fail(f"{python_dir} has {len(found)} site-packages folders, not one.")
    return found[0]


def python_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("PYTHON") and k not in ("PIP_REQUIRE_VIRTUALENV",)}
    env.update(PYTHONNOUSERSITE="1", PIP_DISABLE_PIP_VERSION_CHECK="1", PIP_NO_CACHE_DIR="1")
    return env


def no_gpl(program):
    """python-build-standalone leaves out the GNU libraries (readline, gdbm): Python's line editing is built on libedit. Checked, because a
    GPL library linked into a program the installer carries would break the project's licence (CLAUDE.md, Licensing)."""
    check = ("import importlib.util, readline, sys\n"
             "doc = (readline.__doc__ or '') + str(getattr(readline, 'backend', ''))\n"
             "assert 'libedit' in doc or 'editline' in doc, 'readline is GNU readline'\n"
             "assert importlib.util.find_spec('_gdbm') is None, 'gdbm is there'\n"
             "print('no GNU libraries')\n")
    done = subprocess.run([program, "-I", "-c", check], capture_output=True, text=True, env=python_env())
    if done.returncode != 0:
        fail(f"{program} carries a GNU library: {done.stdout}{done.stderr}")


def trim_python(python_dir, short):
    """Leaves out what the program never uses, and turns links into real files (Tauri copies the resources file by file)."""
    lib = python_dir / "lib"
    stdlib = lib / f"python{short}"
    for name in PYTHON_LEAVE_OUT_LIB:
        shutil.rmtree(stdlib / name, ignore_errors=True)
    for p in list(stdlib.glob("config-*")) + list(lib.glob("tcl*")) + list(lib.glob("tk*")) + list(lib.glob("itcl*")) + list(lib.glob("thread*")) + [lib / "pkgconfig", python_dir / "include", python_dir / "share"]:
        if p.is_dir():
            shutil.rmtree(p)
        elif p.exists():
            p.unlink()
    for p in list(lib.glob("libtcl*")) + list(lib.glob("libtk*")) + list((stdlib / "lib-dynload").glob("_tkinter*")):
        p.unlink()
    # bin: only the Python program, and python3 as a copy of it (the editor runs bin/python3).
    bin_dir = python_dir / "bin"
    for p in bin_dir.iterdir():
        if p.name != f"python{short}":
            p.unlink()
    shutil.copy2(bin_dir / f"python{short}", bin_dir / "python3")
    for p in sorted(python_dir.rglob("*"), reverse=True):
        if p.is_symlink():
            target = p.resolve()
            p.unlink()
            if target.is_file():
                shutil.copy2(target, p)
    for cache in python_dir.rglob("__pycache__"):
        shutil.rmtree(cache, ignore_errors=True)


def stage_python(folder):
    """One Python, ready to travel with the program: its packages from the Mac's locked list, the sitecustomize the Windows ones carry, and
    nothing it does not need. The tools' Python keeps no pip (as on Windows); the narration voice's keeps its locked pip."""
    dest = PAYLOAD / folder
    version = PYTHONS[folder][0]
    short = ".".join(version.split(".")[:2])
    program = unpack_python(folder, dest)
    no_gpl(program)
    requirements = REQUIREMENTS[folder]
    if not requirements.is_file():
        fail(f"{requirements.relative_to(ROOT)} is missing. Make it with: python3 tools/build_mac.py lock (docs/MAC.md).")
    run([program, "-I", "-m", "pip", "install", "--quiet", "--no-warn-script-location", "--only-binary=:all:", "--require-hashes", "--no-deps",
         "--no-compile", "-r", requirements], env=python_env())
    if folder == "python":
        run([program, "-I", "-m", "pip", "uninstall", "--quiet", "--yes", "pip"], env=python_env())
    shutil.copy2(win.SITECUSTOMIZE, site_packages(dest) / "sitecustomize.py")
    trim_python(dest, short)
    done = subprocess.run([dest / "bin" / "python3", "-c", "import sys; print(sys.version)"], capture_output=True, text=True, env=python_env())
    if done.returncode != 0 or not done.stdout.startswith(version):
        fail(f"the staged Python {version} does not start: {done.stdout}{done.stderr}")
    return site_packages(dest)


# ---- Node, the recorder, the speech recogniser

def stage_node():
    sums_path = CACHE / f"node-v{NODE_VERSION}-SHASUMS256.txt"
    if not sums_path.is_file():
        win.fetch(win.NODE_SUMS_URL, sums_path)
    wanted = next((parts[0] for parts in (l.split() for l in sums_path.read_text(encoding="utf-8").splitlines()) if len(parts) == 2 and parts[1] == NODE_TARBALL), None)
    if not wanted:
        fail(f"nodejs.org's list of checksums has no entry for {NODE_TARBALL}.")
    tarball = cached(f"https://nodejs.org/dist/v{NODE_VERSION}/{NODE_TARBALL}", NODE_TARBALL, wanted)
    node = PAYLOAD / "node"
    node.mkdir()
    top = NODE_TARBALL[: -len(".tar.gz")]
    with tarfile.open(tarball) as t:
        for inner, out in ((f"{top}/bin/node", "node"), (f"{top}/LICENSE", "LICENSE")):
            with t.extractfile(inner) as src, open(node / out, "wb") as dst:
                shutil.copyfileobj(src, dst)
    (node / "node").chmod(0o755)


def rust_environment(crate, **more):
    """build_installer's path settings (--remap-path-prefix), so the folders it was built in are not written into a program. The crates'
    .cargo/config.toml set flags for Windows only (its C runtime), so nothing else is added for the Mac."""
    env = {k: v for k, v in os.environ.items() if k not in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS")}
    flags = [f for f in win.remap_rustflags(crate) if f.startswith("--remap-path-prefix=")]
    env["CARGO_ENCODED_RUSTFLAGS"] = chr(0x1F).join(flags)  # the separator Cargo reads in CARGO_ENCODED_RUSTFLAGS
    env.update(more)
    return env


def build_recorder():
    """The recorder for Apple silicon, built with the same path settings as the editor. It goes where Tauri looks for an external binary."""
    say("  the recorder")
    target_dir = BUILD / "capture-target"
    run(["cargo", "build", "--release", "--locked", "--target", TARGET, "-p", "openstage-capture-cli"], cwd=win.CAPTURE,
        env=rust_environment(win.CAPTURE, CARGO_TARGET_DIR=str(target_dir)))
    built = target_dir / TARGET / "release" / "openstage-capture"
    MAC.mkdir(exist_ok=True)
    dest = MAC / f"openstage-capture-{TARGET}"
    shutil.copy2(built, dest)
    return dest


def build_whisper():
    """whisper.cpp's whisper-cli, from the tested commit. Returns the program and the licence."""
    say("  the speech recogniser (whisper.cpp)")
    src = BUILD / "whisper.cpp"
    if not (src / "CMakeLists.txt").is_file():
        run(["git", "clone", "--quiet", "--depth", "1", "--branch", WHISPER_TAG, "https://github.com/ggml-org/whisper.cpp.git", src])
    got = subprocess.run(["git", "-C", str(src), "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()
    if got != WHISPER_COMMIT:
        fail(f"the whisper.cpp source is {got}, not the tested {WHISPER_TAG} ({WHISPER_COMMIT}). Delete {src} and run this again.")
    out = BUILD / "whisper-build"
    # The source and build folders are written into the program wherever the code names its own file (in its error messages); they are
    # written as short relative names instead, so the program does not name the folder of the computer that built it.
    mapped = f"-ffile-prefix-map={src}=whisper.cpp -ffile-prefix-map={out}=whisper-build -ffile-prefix-map={ROOT}=openstage-author"
    run(["cmake", "-S", src, "-B", out, *WHISPER_CMAKE, f"-DCMAKE_C_FLAGS={mapped}", f"-DCMAKE_CXX_FLAGS={mapped}", f"-DCMAKE_OBJC_FLAGS={mapped}"])
    run(["cmake", "--build", out, "--target", "whisper-cli", "-j", str(os.cpu_count() or 4)])
    program = out / "bin" / "whisper-cli"
    if not program.is_file():
        fail("whisper.cpp built, but there is no bin/whisper-cli.")
    linked = subprocess.run(["otool", "-L", str(program)], capture_output=True, text=True).stdout
    own = [l.strip() for l in linked.splitlines()[1:] if l.strip() and not l.strip().startswith(("/System/", "/usr/lib/"))]
    if own:
        fail("whisper-cli needs libraries that would have to travel beside it: " + ", ".join(own))
    return program, src / "LICENSE"


# ---- gathering

def stage():
    say("Gathering the files...")
    win.check_tools_named()
    if STAGING.exists():
        shutil.rmtree(STAGING)
    PAYLOAD.mkdir(parents=True)
    CACHE.mkdir(parents=True, exist_ok=True)
    BUILD.mkdir(parents=True, exist_ok=True)

    build_recorder()
    program, licence = build_whisper()
    (PAYLOAD / "speech").mkdir()
    shutil.copy2(program, PAYLOAD / "speech" / "whisper-cli")
    shutil.copy2(licence, PAYLOAD / "speech" / "whisper.cpp-LICENSE.txt")

    (PAYLOAD / "tools").mkdir()
    for name in TOOLS:
        shutil.copy2(ROOT / "tools" / name, PAYLOAD / "tools" / name)
    win.copy_tree(ROOT / "tools" / "engines", PAYLOAD / "tools" / "engines")
    for folder in ("schema", "themes", "third-party", "character-packs"):
        win.copy_tree(ROOT / folder, PAYLOAD / folder)
    (PAYLOAD / "examples").mkdir()
    for name in win.EXAMPLES:
        if (ROOT / "examples" / name).is_dir():
            win.copy_tree(ROOT / "examples" / name, PAYLOAD / "examples" / name)

    player = PAYLOAD / "player"
    (player / "src").mkdir(parents=True)
    for f in (ROOT / "player" / "src").iterdir():
        if f.is_file() and not f.name.endswith(".test.ts"):
            shutil.copy2(f, player / "src" / f.name)
    for name in ("publish.ts", "package.json", "tsconfig.json", "scorm-test.html"):
        if (ROOT / "player" / name).is_file():
            shutil.copy2(ROOT / "player" / name, player / name)
    for package in PLAYER_PACKAGES:
        source = ROOT / "player" / "node_modules" / Path(*package)
        if not source.is_dir():
            fail(f"the player's package {'/'.join(package)} is not installed. Run npm ci in the player folder.")
        win.copy_tree(source, player / "node_modules" / Path(*package))

    say("  MCP server")
    run(["node", "build.mjs"], cwd=ROOT / "mcp")
    (PAYLOAD / "mcp").mkdir()
    shutil.copy2(ROOT / "mcp" / "dist" / win.MCP_SERVER, PAYLOAD / "mcp" / win.MCP_SERVER)

    for name in ("LICENSE", "NOTICE"):
        shutil.copy2(ROOT / name, PAYLOAD / name)

    say("  Python")
    site = stage_python("python")
    say("  the narration voice's Python")
    narration_site = stage_python("python-narration")
    say("  Node")
    stage_node()

    win.copy_tree(ROOT / "docs", PAYLOAD / "docs", skip=("handoff", "capture"))
    for name in ("START-HERE.md", "README.md"):
        shutil.copy2(ROOT / name, PAYLOAD / name)

    # Every program must be for Apple silicon, and none may name the folder of the computer that built it.
    for p in programs(PAYLOAD) + [MAC / f"openstage-capture-{TARGET}"]:
        kinds = subprocess.run(["lipo", "-archs", str(p)], capture_output=True, text=True).stdout.split()
        if "arm64" not in kinds:
            fail(f"{p} is not for Apple silicon ({' '.join(kinds) or 'unknown'}).")
    # Only the programs built here are checked for the folder they were built in. Python, its packages, Node and esbuild are downloaded
    # and checked against their published hashes, so they are as their makers built them; many were built on GitHub's Macs, whose user
    # folder (/Users/runner) is also this build's when it runs there.
    named = win.personal_paths([PAYLOAD / "speech" / "whisper-cli", MAC / f"openstage-capture-{TARGET}"])
    if named:
        fail("these programs name the user folder of the computer that built them:\n  " + "\n  ".join(f"{p} ({hit})" for p, hit in named))

    say("  writing the licence texts")
    done = subprocess.run([sys.executable, str(ROOT / "tools" / "check_licences.py"), "--mac", "--write", "--texts", "--python", os.pathsep.join([str(site), str(narration_site)]),
                           "--out", str(PAYLOAD)], capture_output=True, text=True, encoding="utf-8")
    if done.returncode != 0:
        fail("the licence check failed:\n" + done.stdout + done.stderr)
    say("  " + done.stdout.splitlines()[0])
    files = [f for f in PAYLOAD.rglob("*") if f.is_file()]
    say(f"  {len(files)} files, {sum(f.stat().st_size for f in files) // (1024 * 1024)} MB, {len(programs(PAYLOAD))} programs and libraries")


# ---- signing

def sign_payload(identity):
    """Signs every program and library in the payload, the deepest first, with the hardened runtime and a secure timestamp."""
    found = programs(PAYLOAD)
    say(f"Signing the {len(found)} programs and libraries in the payload as {identity}...")
    for p in sorted(found, key=lambda p: (-len(p.relative_to(PAYLOAD).parts), str(p))):
        place = p.relative_to(PAYLOAD).as_posix()
        args = ["codesign", "--force", "--options", "runtime", "--timestamp", "--sign", identity]
        if place in ENTITLEMENTS:
            args += ["--entitlements", ENTITLEMENTS[place]]
        run(args + [p], stdout=subprocess.DEVNULL)


# ---- building and checking

def tauri_config():
    base = json.loads((TAURI / "tauri.mac.conf.json").read_text(encoding="utf-8"))
    base["bundle"]["resources"] = {os.path.relpath(PAYLOAD, TAURI) + "/": ""}
    path = STAGING / "tauri.mac.build.json"
    path.write_text(json.dumps(base, indent=2), encoding="utf-8")
    return path


def app_path():
    found = sorted((TAURI / "target" / TARGET / "release" / "bundle" / "macos").glob("*.app"))
    if not found:
        fail("Tauri finished, but no app was made.")
    return found[-1]


def check_app(app, signed):
    """What must be true of the app: everything in its place, every program for Apple silicon and (signed) signed with the hardened runtime."""
    say(f"Checking {app.name}...")
    contents = app / "Contents"
    res = contents / "Resources"
    must = [contents / "MacOS" / "openstage-capture", res / "speech" / "whisper-cli", res / "python" / "bin" / "python3", res / "python-narration" / "bin" / "python3",
            res / "node" / "node", res / "tools" / "validate.py", res / "tools" / "narration-requirements-mac.txt", res / "player" / "publish.ts", res / "mcp" / win.MCP_SERVER]
    missing = [str(p.relative_to(app)) for p in must if not p.is_file()]
    if missing:
        fail("the app lacks: " + ", ".join(missing))
    for key in ("NSMicrophoneUsageDescription", "NSCameraUsageDescription"):
        if subprocess.run(["/usr/libexec/PlistBuddy", "-c", f"Print :{key}", str(contents / "Info.plist")], capture_output=True).returncode != 0:
            fail(f"Info.plist has no {key}.")
    run([contents / "MacOS" / "openstage-capture", "--help"], stdout=subprocess.DEVNULL)
    # -B: Python must not write its compiled copies (__pycache__) into the app, which would break the app's signature. The editor keeps
    # them in its own data folder (PYTHONPYCACHEPREFIX), so this check must not add any either. (Those made while the packages were
    # installed are already in the app, and are sealed into its signature with the rest.)
    before = set(res.rglob("*"))
    for py in ("python", "python-narration"):
        run([res / py / "bin" / "python3", "-B", "-c", "import ssl, sqlite3, ctypes, json"])
    run([res / "python" / "bin" / "python3", "-B", "-c", "import jsonschema"])
    added = sorted(set(res.rglob("*")) - before)
    if added:
        fail(f"starting the helpers left files in the app, which breaks its signature: {added[0]}")
    run([res / "node" / "node", "--version"], stdout=subprocess.DEVNULL)
    run([res / "speech" / "whisper-cli", "--help"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    inside = programs(contents)
    say(f"  {len(inside)} programs and libraries inside, all present")
    if not signed:
        return
    run(["codesign", "--verify", "--deep", "--strict", "--verbose=2", app])
    unsigned = []
    for p in inside:
        info = subprocess.run(["codesign", "-dv", "--verbose=2", str(p)], capture_output=True, text=True).stderr
        if "Authority=Developer ID Application" not in info or "Timestamp=" not in info or "runtime" not in info:
            unsigned.append(str(p.relative_to(app)))
    if unsigned:
        fail("these are not signed with the Developer ID, a timestamp and the hardened runtime: " + ", ".join(unsigned))
    for prog in (contents / "MacOS").iterdir():
        ent = subprocess.run(["codesign", "-d", "--entitlements", "-", "--xml", str(prog)], capture_output=True, text=True).stdout
        for want in ("com.apple.security.device.audio-input", "com.apple.security.device.camera"):
            if want not in ent:
                fail(f"{prog.name} is not signed with {want}.")
    run(["xcrun", "stapler", "validate", app])
    run(["spctl", "--assess", "--type", "execute", "--verbose=2", app])


def build(sign):
    identity = os.environ.get("APPLE_SIGNING_IDENTITY", "")
    if sign and not identity:
        fail("--sign needs APPLE_SIGNING_IDENTITY (the workflow reads it from the certificate).")
    stage()
    if sign:
        sign_payload(identity)
    config = tauri_config()
    say("Building the app...")
    run(["node", "build.mjs"], cwd=win.EDITOR)
    args = ["node_modules/.bin/tauri", "build", "--target", TARGET, "--config", config]
    args += ["--bundles", "app,dmg"] if sign else ["--bundles", "app", "--no-sign"]
    run(args, cwd=win.EDITOR, env=rust_environment(TAURI, OPENSTAGE_RELEASE=win.RELEASE))
    app = app_path()
    if win.personal_paths([app / "Contents" / "MacOS" / "openstage-editor"]):
        fail("the editor program names the user folder of the computer that built it.")
    check_app(app, sign)
    say(f"\nBuilt {app}")


# ---- locking the Python packages

def lock():
    """The Mac's three lists of Python packages, each locked with the Python it is for, then the narration voice installed from its list into
    a scratch folder and asked to speak, the way the editor installs and checks it (engine.rs)."""
    LOCKS.mkdir(parents=True, exist_ok=True)
    CACHE.mkdir(parents=True, exist_ok=True)
    scratch = Path(tempfile.mkdtemp(prefix="openstage-lock-"))
    pythons = {folder: unpack_python(folder, scratch / folder) for folder in PYTHONS}
    for program in pythons.values():
        no_gpl(program)
    for out, (folder, wants) in WANTS.items():
        say(f"Locking {out} with Python {PYTHONS[folder][0]}")
        titles = []
        if out == "narration-requirements-mac.txt":
            titles = ["What the narration voice (Kokoro) needs on a Mac: every Python package at one exact version, with the SHA-256 of the one file pip fetches",
                      "for it. The editor installs them with the voice's own Python (3.12) into its own folder, with pip --require-hashes, when the author asks",
                      "for the narration voice (docs/narration-setup.md, docs/MAC.md). Some of it (phonemizer-fork, espeakng-loader) is under the GNU General Public",
                      "License: the editor says so before it installs, and none of it is part of OpenStage Author's own app."]
        args = [sys.executable, ROOT / "tools" / "lock_python_packages.py", "--python", pythons[folder], "--wants", wants, "--out", LOCKS / out]
        if out == "narration-requirements-mac.txt":
            args += ["--find-links", ROOT / "tools"]
        for t in titles:
            args += ["--title", t]
        run(args, env=python_env())
    say("Installing the narration voice from the new list, and asking it to speak")
    narration = pythons["python-narration"]
    run([narration, "-I", "-m", "pip", "install", "--quiet", "--require-hashes", "--no-deps", "-r", LOCKS / "narration-python-requirements-mac.txt"], env=python_env())
    site = scratch / "engine" / "site-packages"
    home = scratch / "engine" / "huggingface"
    env = python_env()
    env.update(PYTHONPATH=str(site), HF_HOME=str(home), PYTHONUTF8="1", HF_HUB_DISABLE_TELEMETRY="1", TMPDIR=str(scratch))
    run([narration, "-m", "pip", "install", "--no-cache-dir", "--progress-bar", "off", "--only-binary", ":all:", "--require-hashes", "--find-links", ROOT / "tools",
         "--target", site, "-r", LOCKS / "narration-requirements-mac.txt"], env=env)
    run([narration, ROOT / "tools" / "kokoro_model.py"], env=env)
    env["HF_HUB_OFFLINE"] = "1"
    run([narration, "-c", "from kokoro import KPipeline; p = KPipeline(lang_code='a', repo_id='hexgrad/Kokoro-82M'); "
         "parts = [a for _, _, a in p('Hello.', voice='af_heart') if a is not None]; assert parts and len(parts[0]) > 1000, 'no sound was made'; print('It speaks.')"], env=env)
    shutil.rmtree(scratch, ignore_errors=True)
    say(f"\nThe lists are in {LOCKS}. Look at them, then copy them into tools/.")


def main():
    if sys.platform != "darwin":
        fail("this runs on a Mac (GitHub's Mac runs it: .github/workflows/mac.yml).")
    command = sys.argv[1] if len(sys.argv) > 1 else ""
    if command == "build":
        build("--sign" in sys.argv)
    elif command == "stage":
        stage()
    elif command == "lock":
        lock()
    else:
        print(__doc__)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())

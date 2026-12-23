# SPDX-License-Identifier: Apache-2.0
"""Check a frozen OpenStage Avatar distribution, and bind its launch catalog to a trial build of the Windows editor.
OpenStage Explainer is a single program, so a trial is bound to the hash of that file.

Avatar has its own installer. A release of Author carries none of it and accepts a copy whose catalog is signed (companion/trust.rs).
A trial build cannot ask for a signature, so it is compiled with the hash of the one catalog it accepts."""
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import stat

BRIDGE = "AuthorBridge.json"
PIN = "OPENSTAGE_AVATAR_BRIDGE_SHA256"
EXPLAINER_PIN = "OPENSTAGE_EXPLAINER_SHA256"
REQUIRED = {"OpenStage_Avatar.pyw", "OpenStage Avatar.exe", "Runtime/Python/pythonw.exe",
            "Runtime/manifest.json", "bridge32.py", "scripts48.py"}


def _plain(path, directory):
    info = path.lstat()
    wanted = stat.S_ISDIR if directory else stat.S_ISREG
    if not wanted(info.st_mode) or getattr(info, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT:
        raise ValueError(f"Expected a regular Avatar {'folder' if directory else 'file'} at {path.name}")


def _unique(items):
    result = {}
    for key, value in items:
        if key in result:
            raise ValueError("Duplicate Avatar manifest key")
        result[key] = value
    return result


def read_index(index):
    """The companion manifest covers every file, including the final bridge."""
    _plain(index, False)
    data = json.loads(index.read_bytes(), object_pairs_hook=_unique)
    if not isinstance(data, dict) or not (REQUIRED | {BRIDGE}) <= data.keys():
        raise ValueError("Incomplete Avatar distribution index")
    seen = set()
    for key, row in data.items():
        path = PurePosixPath(key)
        if (not path.parts or path.is_absolute() or path.as_posix() != key or ":" in key or "\\" in key
                or any(p == ".." or p.endswith((".", " ")) for p in path.parts)
                or key.casefold() in seen or path.suffix.lower() == ".pyc"
                or (len(path.parts) == 1 and path.suffix.lower() in {".cmd", ".bat"})):
            raise ValueError("Unexpected Avatar distribution path")
        seen.add(key.casefold())
        if (not isinstance(row, dict) or set(row) != {"bytes", "sha256"} or type(row["bytes"]) is not int
                or row["bytes"] < 0 or not isinstance(row["sha256"], str)
                or not re.fullmatch("[0-9a-f]{64}", row["sha256"])):
            raise ValueError("Malformed Avatar distribution record")
    return data


def _check_catalog(root, index):
    raw = (root / BRIDGE).read_bytes()
    if len(raw) > 65536 or hashlib.sha256(raw).hexdigest() != index[BRIDGE]["sha256"]:
        raise ValueError("The Avatar launch catalog changed")
    data = json.loads(raw, object_pairs_hook=_unique)
    if (not isinstance(data, dict) or set(data) != {"protocol", "files"} or type(data["protocol"]) is not int
            or data["protocol"] != 1 or not isinstance(data["files"], dict) or not REQUIRED <= data["files"].keys()):
        raise ValueError("Incompatible Avatar launch catalog")
    launch = {k for k in index if ("/" not in k and k.endswith((".py", ".pyw")))
              or (k.startswith("Runtime/Python/") and k.count("/") == 2 and k.endswith((".dll", ".exe", "._pth")))
              or k in {"Runtime/Speech/python312._pth", "Stock/Catalog/index.json", "Stock/Stage/index.json"}}
    if not launch <= data["files"].keys():
        raise ValueError("Avatar launch catalog omits a launch file")
    for key, digest in data["files"].items():
        if key not in index or digest != index[key]["sha256"] or index[key]["bytes"] > 32 * 1024 * 1024:
            raise ValueError("Avatar launch catalog and distribution disagree")
    return index[BRIDGE]["sha256"]


def _check_tree(root, index):
    _plain(root, True)
    def error(exc):
        raise exc
    found = set()
    for folder, dirs, files in os.walk(root, onerror=error):
        for name in dirs:
            _plain(Path(folder) / name, True)
        for name in files:
            file = Path(folder) / name
            _plain(file, False)
            found.add(file.relative_to(root).as_posix())
    if found != set(index):
        raise ValueError("Missing or extra Avatar distribution files")


def verify(source, index_path):
    """Every file against the index, and the launch catalog against both. Returns the catalog's SHA-256."""
    source, index_path = map(Path, (source, index_path))
    index = read_index(index_path)
    _check_tree(source, index)
    pin = _check_catalog(source, index)
    for key, record in index.items():
        digest = hashlib.sha256()
        size = 0
        with (source / key).open("rb") as src:
            while chunk := src.read(1024 * 1024):
                digest.update(chunk)
                size += len(chunk)
        if size != record["bytes"] or digest.hexdigest() != record["sha256"]:
            raise ValueError("Changed Avatar distribution file " + key)
    return pin


def explainer_digest(program):
    """The hash of the one Explainer program a trial accepts."""
    program = Path(program)
    _plain(program, False)
    if program.name != "openstage-explainer.exe":
        raise ValueError("Choose openstage-explainer.exe, under the name its installer gives it")
    with program.open("rb") as src:
        return hashlib.file_digest(src, "sha256").hexdigest()


def editor_env(env, pin=None, explainer=None):
    clean = {k: v for k, v in env.items() if k.upper() not in
             (PIN, "OPENSTAGE_AVATAR_DEV", "OPENSTAGE_AVATAR_PYTHON", EXPLAINER_PIN, "OPENSTAGE_EXPLAINER_DEV")}
    for name, digest in ((PIN, pin), (EXPLAINER_PIN, explainer)):
        if digest:
            if not re.fullmatch("[a-f0-9]{64}", digest):
                raise ValueError("Invalid companion digest")
            clean[name] = digest
    return clean

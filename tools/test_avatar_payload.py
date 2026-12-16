# SPDX-License-Identifier: Apache-2.0
"""Exercise optional companion packaging with tiny disposable fixtures."""
import hashlib
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import avatar_payload as avatar
import build_installer as installer


class Companion(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.base = Path(temp.name)
        self.source = self.base / "Companion & voices"
        self.payload = self.base / "Installer" / "payload"
        self.index = self.base / "files.json"
        self.args = ["--avatar-from", str(self.source), "--avatar-index", str(self.index)]
        self.files = {}
        for key in avatar.REQUIRED | {"Stock/example.png"}:
            self.put(key, key.encode())
        self.catalog = {"protocol": 1, "files": {k: self.files[k]["sha256"] for k in avatar.REQUIRED}}
        self.freeze()

    def put(self, key, data):
        path = self.source / key
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        self.files[key] = {"sha256": hashlib.sha256(data).hexdigest(), "bytes": len(data)}

    def freeze(self):
        self.put(avatar.BRIDGE, json.dumps(self.catalog).encode())
        self.index.write_text(json.dumps(self.files), encoding="utf8")

    def stage(self):
        return avatar.stage(self.source, self.index, self.payload)

    def test_binds_the_exact_catalog_and_preserves_existing_stage(self):
        self.assertEqual(self.stage(), self.files[avatar.BRIDGE]["sha256"])
        target = self.payload / "Avatar"
        for key in self.files:
            self.assertEqual((self.source / key).read_bytes(), (target / key).read_bytes())
        with self.assertRaises(ValueError):
            self.stage()

    def test_same_length_media_change_leaves_no_partial_stage(self):
        image = self.source / "Stock/example.png"
        image.write_bytes(b"x" * image.stat().st_size)
        with self.assertRaisesRegex(ValueError, "Changed"):
            self.stage()
        self.assertFalse((self.payload / "Avatar").exists())

    def test_missing_or_extra_media(self):
        extra = self.source / "more"
        extra.mkdir()
        (extra / "draft.txt").write_bytes(b"x")
        with self.assertRaisesRegex(ValueError, "extra"):
            self.stage()
        (extra / "draft.txt").unlink()
        (self.source / "Stock/example.png").unlink()
        with self.assertRaisesRegex(ValueError, "Missing"):
            self.stage()

    def test_stale_catalog_is_refused_even_when_index_is_new(self):
        self.put("bridge32.py", b"new")
        self.freeze()
        with self.assertRaisesRegex(ValueError, "disagree"):
            self.stage()

    def test_uncatalogued_launch_module(self):
        self.put("workspace41.py", b"new")
        self.freeze()
        with self.assertRaisesRegex(ValueError, "omits"):
            self.stage()

    def test_large_program_inventory_uses_bounded_batches(self):
        sign = installer.sign_windows
        paths = [str((self.base / ("example-" + "a"*92 + str(i) + ".dll")).resolve()) for i in range(400)]
        def read(*args, env, **kwargs):
            raw = env["OPENSTAGE_SIGN_PATHS"]
            self.assertLessEqual(len(raw), 24000)
            return type("Result", (), {"returncode": 0, "stdout": json.dumps([{"path": p} for p in json.loads(raw)])})
        with patch.object(sign.subprocess, "run", side_effect=read) as reader:
            self.assertEqual([r["path"] for r in sign.signatures(paths)], paths)
            self.assertGreater(reader.call_count, 1)

    def test_incomplete_signature_reader_output_fails(self):
        sign = installer.sign_windows
        with patch.object(sign.subprocess, "run") as run:
            run.return_value.returncode = 0
            run.return_value.stdout = "[]"
            with self.assertRaises(sign.SignError):
                sign.signatures([self.source / "OpenStage Avatar.exe"])

    def test_unknown_protocol(self):
        self.catalog["protocol"] = 2
        self.freeze()
        with self.assertRaisesRegex(ValueError, "Incompatible"):
            self.stage()

    def test_bad_paths_and_duplicate_records(self):
        for key in ("../x", "C:/x", "x\\y", "stock/example.png", "Start.cmd", "a.pyc", "/x"):
            with self.subTest(key=key), self.assertRaises(ValueError):
                self.index.write_text(json.dumps({**self.files, key: self.files[avatar.BRIDGE]}))
                avatar.read_index(self.index)
        self.index.write_text('{"x":1,"x":2}')
        with self.assertRaisesRegex(ValueError, "Duplicate"):
            avatar.read_index(self.index)

    def test_no_development_environment_leaks_into_either_build(self):
        env = {"Path": "ok", avatar.PIN: "old", "openstage_avatar_dev": "X", "OPENSTAGE_AVATAR_PYTHON": "Y"}
        self.assertEqual(avatar.editor_env(env), {"Path": "ok"})
        self.assertEqual(avatar.editor_env(env, "b"*64), {"Path": "ok", avatar.PIN: "b"*64})
        with self.assertRaises(ValueError):
            avatar.editor_env(env, "bad")

    def test_incomplete_or_ambiguous_input(self):
        for args in (self.args[:2], self.args[2:], self.args[:-1], self.args*2):
            with self.subTest(args=args), self.assertRaises(SystemExit):
                installer.avatar_inputs(args)
        with patch.object(installer, "STAGING", self.base), self.assertRaises(SystemExit):
            installer.avatar_inputs(self.args)

    def run_build(self, flags):
        with (patch.object(sys, "argv", ["build_installer.py", *flags]),
              patch.object(installer, "PAYLOAD", self.payload),
              patch.object(installer, "check_tools_named"),
              patch.object(installer, "stage"),
              patch.object(installer, "build") as build,
              patch.object(installer, "sign_payload") as sign):
            self.assertEqual(installer.main(), 0)
            sign.assert_not_called()
            return build

    def test_author_only_is_still_the_default(self):
        self.run_build([]).assert_called_once_with(False, None, False, None)
        self.assertFalse((self.payload / "Avatar").exists())

    def test_combined_passes_digest_to_compiler(self):
        self.run_build(self.args).assert_called_once_with(False, None, False, self.files[avatar.BRIDGE]["sha256"])

    def test_stage_only_never_compiles(self):
        self.run_build([*self.args, "--stage-only"]).assert_not_called()
        self.assertTrue((self.payload / "Avatar" / avatar.BRIDGE).is_file())

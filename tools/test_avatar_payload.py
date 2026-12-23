# SPDX-License-Identifier: Apache-2.0
"""Exercise the check of a separately installed companion with tiny disposable fixtures."""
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
        self.args = ["--trial", "--avatar-from", str(self.source), "--avatar-index", str(self.index)]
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

    def verify(self):
        return avatar.verify(self.source, self.index)

    def test_gives_the_exact_catalog_hash(self):
        self.assertEqual(self.verify(), self.files[avatar.BRIDGE]["sha256"])

    def test_same_length_media_change_is_refused(self):
        image = self.source / "Stock/example.png"
        image.write_bytes(b"x" * image.stat().st_size)
        with self.assertRaisesRegex(ValueError, "Changed"):
            self.verify()

    def test_missing_or_extra_media(self):
        extra = self.source / "more"
        extra.mkdir()
        (extra / "draft.txt").write_bytes(b"x")
        with self.assertRaisesRegex(ValueError, "extra"):
            self.verify()
        (extra / "draft.txt").unlink()
        (self.source / "Stock/example.png").unlink()
        with self.assertRaisesRegex(ValueError, "Missing"):
            self.verify()

    def test_stale_catalog_is_refused_even_when_index_is_new(self):
        self.put("bridge32.py", b"new")
        self.freeze()
        with self.assertRaisesRegex(ValueError, "disagree"):
            self.verify()

    def test_uncatalogued_launch_module(self):
        self.put("workspace41.py", b"new")
        self.freeze()
        with self.assertRaisesRegex(ValueError, "omits"):
            self.verify()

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
            self.verify()

    def test_bad_paths_and_duplicate_records(self):
        for key in ("../x", "C:/x", "x\\y", "stock/example.png", "Start.cmd", "a.pyc", "/x"):
            with self.subTest(key=key), self.assertRaises(ValueError):
                self.index.write_text(json.dumps({**self.files, key: self.files[avatar.BRIDGE]}))
                avatar.read_index(self.index)
        self.index.write_text('{"x":1,"x":2}')
        with self.assertRaisesRegex(ValueError, "Duplicate"):
            avatar.read_index(self.index)

    def test_no_development_environment_leaks_into_either_build(self):
        env = {"Path": "ok", avatar.PIN: "old", "openstage_avatar_dev": "X", "OPENSTAGE_AVATAR_PYTHON": "Y",
               avatar.EXPLAINER_PIN: "old", "OPENSTAGE_EXPLAINER_DEV": "Z"}
        self.assertEqual(avatar.editor_env(env), {"Path": "ok"})
        self.assertEqual(avatar.editor_env(env, "b"*64), {"Path": "ok", avatar.PIN: "b"*64})
        with self.assertRaises(ValueError):
            avatar.editor_env(env, "bad")

    def test_incomplete_or_ambiguous_input(self):
        for args in (self.args[:3], ["--trial", *self.args[3:]], self.args[:-1], self.args*2):
            with self.subTest(args=args), self.assertRaises(SystemExit):
                installer.avatar_inputs(args)

    def test_a_release_cannot_be_tied_to_an_unsigned_companion(self):
        for args in (self.args[1:], [*self.args, "--sign"]):
            with self.subTest(args=args), self.assertRaises(SystemExit):
                installer.avatar_inputs(args)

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
        self.run_build([]).assert_called_once_with(False, None, False, None, None)
        self.assertFalse((self.payload / "Avatar").exists())

    def test_a_trial_passes_the_digest_and_carries_no_companion(self):
        self.run_build(self.args).assert_called_once_with(True, None, False, self.files[avatar.BRIDGE]["sha256"], None)
        self.assertFalse((self.payload / "Avatar").exists())

    def test_a_trial_is_tied_to_one_explainer_and_a_release_to_none(self):
        program = self.source.parent / "openstage-explainer.exe"
        program.write_bytes(b"program")
        flags = ["--trial", "--explainer-exe", str(program)]
        digest = avatar.hashlib.sha256(b"program").hexdigest()
        self.run_build(flags).assert_called_once_with(True, None, False, None, digest)
        self.assertEqual(avatar.editor_env({}, None, digest), {avatar.EXPLAINER_PIN: digest})
        renamed = program.with_name("other.exe")
        renamed.write_bytes(b"program")
        for args in (flags[1:], [*flags, "--sign"], flags[:-1], [*flags, *flags[1:]], [*flags[:2], str(renamed)], [*flags[:2], str(program) + "x"]):
            with self.subTest(args=args), self.assertRaises(SystemExit):
                installer.explainer_pin(args)

    def test_stage_only_never_compiles(self):
        self.run_build([*self.args, "--stage-only"]).assert_not_called()

"""Regression checks for the version the in-app updater will compare."""
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "packaging"))
from release_version import fingerprint, select, stamp


class ReleaseTest(unittest.TestCase):
    def test_unchanged_manifest_and_retries(self):
        tags = "aa v2.9.0\nbb v2.15.0\ncc v2.15.1\ndd v3.0.0-beta"
        self.assertEqual(select("2.15.0", tags, "ee", lambda *_: True), "2.15.2")
        self.assertEqual(select("2.15.0", tags, "cc"), "2.15.1")
        self.assertEqual(select("2.16.0", tags, "ee", lambda *_: True), "2.16.0")
        with self.assertRaises(ValueError):
            select("2.15.0", tags, "bb")

    def test_stale_main_cannot_get_a_new_patch_after_a_newer_release(self):
        tags = "aa v2.9.0\nbb v2.15.0"
        for declared in ["2.15.0", "2.16.0"]:
            with self.assertRaises(ValueError):
                select(declared, tags, "superseded", lambda *_: False)
        self.assertEqual(select("2.15.0", tags, "cc", lambda *_: True), "2.15.1")
        self.assertEqual(select("2.15.0", tags, "bb", lambda *_: False), "2.15.0")

    def test_build_version_matches_lockfile(self):
        with tempfile.TemporaryDirectory() as path:
            root = Path(path)
            dep = '[[package]]\nname = "other"\nversion = "2.15.0"\n'
            package = 'name = "myremote"\nversion = "2.15.0"\n'
            (root / "Cargo.toml").write_text("[package]\n" + package)
            (root / "Cargo.lock").write_text(dep + "[[package]]\n" + package)
            original = fingerprint(root)
            stamp("2.15.1", root)
            self.assertEqual(original, fingerprint(root))
            for file in ["Cargo.toml", "Cargo.lock"]:
                self.assertIn('version = "2.15.1"', (root / file).read_text())
            self.assertTrue((root / "Cargo.lock").read_text().startswith(dep))
            lock = root / "Cargo.lock"
            lock.write_text(lock.read_text().replace("2.15.0", "2.16.0"))
            self.assertNotEqual(original, fingerprint(root))


if __name__ == "__main__":
    unittest.main()

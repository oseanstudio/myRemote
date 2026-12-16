"""Regression checks for the version the in-app updater will compare."""
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "packaging"))
from release_version import select, stamp


class ReleaseTest(unittest.TestCase):
    def test_unchanged_manifest_and_retries(self):
        tags = "aa v2.9.0\nbb v2.15.0\ncc v2.15.1\ndd v3.0.0-beta"
        self.assertEqual(select("2.15.0", tags, "ee"), "2.15.2")
        self.assertEqual(select("2.15.0", tags, "cc"), "2.15.1")
        self.assertEqual(select("2.16.0", tags, "ee"), "2.16.0")
        with self.assertRaises(ValueError):
            select("2.15.0", tags, "bb")

    def test_build_version_matches_lockfile(self):
        with tempfile.TemporaryDirectory() as path:
            root = Path(path)
            dep = '[[package]]\nname = "other"\nversion = "2.15.0"\n'
            package = 'name = "myremote"\nversion = "2.15.0"\n'
            (root / "Cargo.toml").write_text("[package]\n" + package)
            (root / "Cargo.lock").write_text(dep + "[[package]]\n" + package)
            stamp("2.15.1", root)
            for file in ["Cargo.toml", "Cargo.lock"]:
                self.assertIn('version = "2.15.1"', (root / file).read_text())
            self.assertTrue((root / "Cargo.lock").read_text().startswith(dep))


if __name__ == "__main__":
    unittest.main()

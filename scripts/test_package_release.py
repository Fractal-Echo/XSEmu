import json
import tempfile
import unittest
import zipfile
from pathlib import Path

from package_release import LAUNCHER_ASSET, MANIFEST_ASSET, build, sha256_of


def make_dist(root: Path) -> Path:
    """A stand-in for the launcher's cmake --install tree."""
    dist = root / "dist"
    (dist / "platforms").mkdir(parents=True)
    (dist / "XSEmuLauncher.exe").write_bytes(b"launcher")
    (dist / "Qt6Core.dll").write_bytes(b"qt")
    (dist / "platforms" / "qwindows.dll").write_bytes(b"platform")
    return dist


class PackageReleaseTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.dist = make_dist(self.root)
        self.out = self.root / "out"

    def tearDown(self):
        self.tmp.cleanup()

    def run_build(self, version="0.1.0-pre.2", tag="v0.1.0-pre.2", out=None):
        notes = self.root / "notes.md"
        manifest = build(version, tag, self.dist, out or self.out, None, notes)
        return manifest, notes

    def names(self, asset):
        with zipfile.ZipFile(self.out / asset) as archive:
            return sorted(archive.namelist())

    def test_bundle_is_the_launcher_alone(self):
        self.run_build()
        self.assertEqual(
            ["XSEmuLauncher/bin/Qt6Core.dll", "XSEmuLauncher/bin/XSEmuLauncher.exe",
             "XSEmuLauncher/bin/platforms/qwindows.dll"],
            self.names(LAUNCHER_ASSET))
        self.assertFalse((self.out / "XSEmuLauncher" / "bin" / "core").exists())

    def test_release_publishes_the_launcher_and_the_manifest_only(self):
        self.run_build()
        self.assertEqual(sorted([LAUNCHER_ASSET, MANIFEST_ASSET]),
                         sorted(p.name for p in self.out.iterdir() if p.is_file()))

    def test_manifest_names_the_launcher_with_its_hash(self):
        manifest, _ = self.run_build()
        self.assertEqual(1, manifest["schema"])
        self.assertEqual("v0.1.0-pre.2", manifest["tag"])
        self.assertTrue(manifest["prerelease"])
        entry = manifest["launcher"]
        self.assertEqual("0.1.0-pre.2", entry["version"])
        self.assertEqual(LAUNCHER_ASSET, entry["asset"])
        self.assertEqual(sha256_of(self.out / LAUNCHER_ASSET), entry["sha256"])
        self.assertEqual((self.out / LAUNCHER_ASSET).stat().st_size, entry["size"])
        self.assertNotIn("core", manifest)
        self.assertEqual(manifest, json.loads((self.out / MANIFEST_ASSET).read_text()))

    def test_a_release_version_is_not_a_prerelease(self):
        manifest, _ = self.run_build(version="0.1.0", tag="v0.1.0")
        self.assertFalse(manifest["prerelease"])

    def test_archives_are_reproducible(self):
        first, _ = self.run_build()
        second, _ = self.run_build(out=self.root / "out2")
        self.assertEqual(first["launcher"]["sha256"], second["launcher"]["sha256"])

    def test_notes_describe_the_launcher_install(self):
        manifest, notes = self.run_build()
        text = notes.read_text()
        self.assertIn(LAUNCHER_ASSET, text)
        self.assertIn("XSEmuLauncher/bin/XSEmuLauncher.exe", text)
        self.assertIn(manifest["launcher"]["sha256"], text)
        self.assertIn("THIRD_PARTY.md", text)
        self.assertNotIn("core/", text)
        self.assertNotIn("XSEmuCore", text)

    def test_notes_open_with_what_is_new_when_given(self):
        changes = self.root / "v0.1.0-pre.2.md"
        changes.write_text("## What's new\n\n- Something new.\n", encoding="utf-8")
        notes = self.root / "notes.md"
        build("0.1.0-pre.2", "v0.1.0-pre.2", self.dist, self.out, None, notes, changes)
        text = notes.read_text()
        self.assertIn("- Something new.", text)
        self.assertLess(text.index("## What's new"), text.index("## Install"))
        _, plain = self.run_build()
        self.assertNotIn("What's new", plain.read_text())

    def test_each_release_note_is_about_the_launcher_and_its_runners(self):
        for page in sorted((Path(__file__).resolve().parent.parent / "docs" / "releases").glob("v*.md")):
            text = page.read_text(encoding="utf-8")
            self.assertTrue(text.startswith("## What's new"), page.name)
            self.assertNotIn("XSEMU_EMULATOR", text, page.name)

    def test_vc_redist_is_included_when_given(self):
        redist = self.root / "vc_redist.x64.exe"
        redist.write_bytes(b"redist")
        build("0.1.0-pre.2", "v0.1.0-pre.2", self.dist, self.out, redist, None)
        self.assertIn("XSEmuLauncher/bin/vc_redist.x64.exe", self.names(LAUNCHER_ASSET))

    def test_a_dist_without_the_launcher_is_refused(self):
        (self.dist / "XSEmuLauncher.exe").unlink()
        with self.assertRaises(SystemExit):
            self.run_build()


if __name__ == "__main__":
    unittest.main()

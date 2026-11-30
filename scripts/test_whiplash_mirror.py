"""Tests for scripts/whiplash_mirror.py: what a source archive keeps and drops, its PROVENANCE.txt,
the index, and that the same zip gives the same bytes."""

import json
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import whiplash_mirror  # noqa: E402


def team_zip(path: Path) -> None:
    with zipfile.ZipFile(path, "w") as z:
        for tree in ("Whiplash-NVIDIA", "Whiplash-AMD", "Whiplash-Launcher"):
            z.writestr(f"Whiplash/Whiplash/{tree}/LICENSE", "GNU GENERAL PUBLIC LICENSE\n")
            z.writestr(f"Whiplash/Whiplash/{tree}/Cargo.toml", "[workspace]\n")
            z.writestr(f"Whiplash/Whiplash/{tree}/._Cargo.toml", "apple double")
            z.writestr(f"Whiplash/Whiplash/{tree}/.DS_Store", "finder")
        z.writestr("Whiplash/Whiplash/Whiplash-Launcher/Whiplash-Launcher.exe", "MZ")
        z.writestr("Whiplash/Whiplash/Whiplash-Launcher/Install-Whiplash.exe", "MZ")
        z.writestr("Whiplash/Whiplash/Whiplash-Launcher/lib/Core.ps1", "# core\n")
        z.writestr("__MACOSX/Whiplash/._Whiplash", "apple double")


class Mirror(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.root = Path(self.dir.name)
        self.zip = self.root / "Whiplash.zip"
        team_zip(self.zip)

    def tearDown(self):
        self.dir.cleanup()

    def build(self, out: str) -> Path:
        self.assertEqual(whiplash_mirror.main([str(self.zip), "--version", "2026.11.30", "--out", str(self.root / out)]), 0)
        return self.root / out

    def test_each_tree_is_its_own_archive_with_sources_only(self):
        out = self.build("m")
        launcher = zipfile.ZipFile(out / "2026.11.30" / "whiplash-launcher-source.zip")
        self.assertEqual(sorted(launcher.namelist()), ["Cargo.toml", "LICENSE", "PROVENANCE.txt", "lib/Core.ps1"])
        nvidia = zipfile.ZipFile(out / "2026.11.30" / "whiplash-nvidia-source.zip")
        self.assertEqual(sorted(nvidia.namelist()), ["Cargo.toml", "LICENSE", "PROVENANCE.txt"])
        provenance = launcher.read("PROVENANCE.txt").decode()
        self.assertIn("Whiplash-Launcher.exe", provenance)
        self.assertIn("Install-Whiplash.exe", provenance)
        self.assertIn(whiplash_mirror.sha256(self.zip.read_bytes()), provenance)
        self.assertIn("Marvisak/VIctory", nvidia.read("PROVENANCE.txt").decode())

    def test_the_index_and_sha256_files_name_the_bytes(self):
        out = self.build("m")
        index = json.loads((out / "index.json").read_text())
        entry = index["versions"][0]
        self.assertEqual(entry["version"], "2026.11.30")
        for key, f in entry["files"].items():
            data = (out / "2026.11.30" / f["name"]).read_bytes()
            self.assertEqual(f["sha256"], whiplash_mirror.sha256(data))
            self.assertEqual(f["size"], len(data))
            self.assertEqual(f["url"], f"https://files.zortos.me/whiplash/2026.11.30/whiplash-{key}-source.zip")
            line = (out / "2026.11.30" / f"{f['name']}.sha256").read_text()
            self.assertEqual(line, f"{f['sha256']}  {f['name']}\n")

    def test_the_same_zip_gives_the_same_bytes(self):
        a, b = self.build("a"), self.build("b")
        for name in ("whiplash-nvidia-source.zip", "whiplash-amd-source.zip", "whiplash-launcher-source.zip"):
            self.assertEqual((a / "2026.11.30" / name).read_bytes(), (b / "2026.11.30" / name).read_bytes())

    def test_an_older_index_keeps_its_versions_newest_first(self):
        old = self.root / "old.json"
        old.write_text(json.dumps({"versions": [{"version": "2026.11.28", "files": {}}]}))
        whiplash_mirror.main([str(self.zip), "--version", "2026.11.30", "--out", str(self.root / "m"), "--index-from", str(old)])
        versions = [v["version"] for v in json.loads((self.root / "m" / "index.json").read_text())["versions"]]
        self.assertEqual(versions, ["2026.11.30", "2026.11.28"])

    def test_a_published_version_is_never_rebuilt_into_other_bytes(self):
        index = self.build("a") / "index.json"
        out = self.root / "b"
        args = [str(self.zip), "--version", "2026.11.30", "--out", str(out), "--index-from", str(index)]
        self.assertEqual(whiplash_mirror.main(args), 0)
        with zipfile.ZipFile(self.zip, "a") as z:
            z.writestr("Whiplash/Whiplash/Whiplash-AMD/src/lib.rs", "// changed\n")
        published = {f.name: f.read_bytes() for f in (out / "2026.11.30").iterdir()}
        self.assertEqual(whiplash_mirror.main(args), 1)
        self.assertEqual({f.name: f.read_bytes() for f in (out / "2026.11.30").iterdir()}, published)
        self.assertEqual(sorted(f.name for f in out.iterdir()), ["2026.11.30", "index.json"])


if __name__ == "__main__":
    unittest.main()

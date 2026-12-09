"""Tests for scripts/pin_runners.py: the pins it reads out of the catalog, what it refuses to bump, that
a rewrite changes the pin values and nothing else, and that --verify-change tells such a change from
any other."""

import contextlib
import copy
import email.message
import hashlib
import io
import json
import sys
import tarfile
import tempfile
import unittest
import zipfile
from unittest import mock
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pin_runners  # noqa: E402
import runner_catalog  # noqa: E402

NV = {
    "id": "victory-nvidia",
    "name": "VIctory (NVIDIA)",
    "repo": "trustno1-coder/VIctory-NVIDIA",
    "summary": "A runner.",
    "licence": "GPL-3.0",
    "note": "Starts in Series S mode. DLSL needs NVIDIA's files. The runner can fetch optional graphics components itself.",
    "linux": {"support": "experimental", "note": "Experimental on Linux."},
    "install": "release",
    "releaseTag": "v2026.11.28.03",
    "assetName": "victory.exe",
    "assetSha256": "1039c044bbb67760323f3abff7d17b924997c82c09a3ed5834eedb2e11528d8f",
    "executable": "victory.exe",
    "launchArgs": ["play", "{gameExe}"],
}

DEXNOM = {
    "id": "victory-dexnom",
    "name": "VIctory (DexNom)",
    "repo": "Mars/VIctory",
    "summary": "A runner built from source.",
    "licence": "GPL-3.0",
    "install": "source",
    "commit": "4ad869278a348826516e9c3255ff3fd5a947c7c7",
    "executable": "victory.exe",
}


def catalog(*runners: dict) -> dict:
    return {"schemaVersion": 1, "runners": [copy.deepcopy(r) for r in runners]}


SOURCE = catalog(NV, DEXNOM)

RELEASE = {
    "tag_name": "v2026.11.29.01",
    "draft": False,
    "assets": [
        {"name": "victory.exe", "digest": "sha256:" + "ab" * 32},
    ],
}


def text(value: dict) -> str:
    return runner_catalog.dumps(value)


def changed_lines(before: dict, after: dict) -> list[tuple[str, str]]:
    """The lines a rewrite changed in the written file, which keeps its line count."""
    old, new = text(before).splitlines(), text(after).splitlines()
    assert len(old) == len(new), "the rewrite moved lines"
    return [(a, b) for a, b in zip(old, new) if a != b]


def narrow(before: dict, after: dict) -> bool:
    return pin_runners.change_is_pins(text(before), text(after))


def entry(value: dict, runner_id: str) -> dict:
    return next(r for r in value["runners"] if r["id"] == runner_id)


def write_catalog(directory: str, value: dict) -> Path:
    path = Path(directory) / "catalog.json"
    path.write_text(text(value), encoding="utf-8")
    return path


class ReadPins(unittest.TestCase):
    def test_reads_the_release_runner_and_skips_the_source_build(self):
        pins = pin_runners.read_pins(SOURCE)
        self.assertEqual([p.runner_id for p in pins], ["victory-nvidia"])
        pin = pins[0]
        self.assertEqual(pin.repo, "trustno1-coder/VIctory-NVIDIA")
        self.assertEqual(pin.tag, "v2026.11.28.03")
        self.assertEqual(pin.asset, "victory.exe")
        self.assertEqual(pin.install, "release")

    def test_a_replaced_runner_and_one_without_a_repository_are_not_pinned(self):
        replaced = catalog(dict(NV, replacedBy="darner"), DEXNOM)
        self.assertEqual(pin_runners.read_pins(replaced), [])
        unhosted = catalog({k: v for k, v in NV.items() if k != "repo"}, DEXNOM)
        self.assertEqual(pin_runners.read_pins(unhosted), [])

    def test_the_pin_carries_exactly_the_catalog_values(self):
        pin = pin_runners.read_pins(SOURCE)[0]
        self.assertEqual((pin.tag, pin.sha256), (NV["releaseTag"], NV["assetSha256"]))
        self.assertFalse(pin.pins_inner_files)
        self.assertEqual(pin.inner_files, {})


class Decide(unittest.TestCase):
    def setUp(self):
        self.pin = pin_runners.read_pins(SOURCE)[0]

    def test_a_newer_release_with_a_digest_is_taken(self):
        decided = pin_runners.decide(self.pin, RELEASE)
        self.assertIsNotNone(decided)
        tag, sha, _ = decided
        self.assertEqual(tag, "v2026.11.29.01")
        self.assertEqual(sha, "ab" * 32)

    def test_a_release_without_a_digest_is_refused_with_a_reason(self):
        release = {"tag_name": "v2026.11.29.01", "assets": [{"name": "victory.exe"}]}
        self.assertIsNone(pin_runners.decide(self.pin, release))
        self.assertIn("no usable SHA-256", pin_runners.refusal(self.pin, release))

    def test_a_renamed_asset_is_refused_with_a_reason(self):
        release = {"tag_name": "v2026.11.29.01", "assets": [{"name": "victory-nvidia.exe", "digest": "sha256:" + "ab" * 32}]}
        self.assertIsNone(pin_runners.decide(self.pin, release))
        self.assertIn("layout changed", pin_runners.refusal(self.pin, release))

    def test_a_tag_that_is_not_a_plain_string_is_refused(self):
        hostile = '9999", "launchArgs": ["--evil"], "x": "'
        release = {"tag_name": hostile, "assets": [{"name": "victory.exe", "digest": "sha256:" + "ab" * 32}]}
        self.assertIsNone(pin_runners.decide(self.pin, release))
        self.assertIn("not a plain version tag", pin_runners.refusal(self.pin, release))

    def test_a_digest_that_is_not_hex_is_refused(self):
        release = {"tag_name": "v2026.11.29.01", "assets": [{"name": "victory.exe", "digest": "sha256:" + "zz" * 32}]}
        self.assertIsNone(pin_runners.decide(self.pin, release))
        self.assertIn("no usable SHA-256", pin_runners.refusal(self.pin, release))

    def test_a_pre_release_or_a_broken_version_is_never_taken(self):
        self.assertIsNone(pin_runners.decide(self.pin, dict(RELEASE, prerelease=True)))
        self.assertIn("pre-release", pin_runners.refusal(self.pin, dict(RELEASE, prerelease=True)))
        broken = catalog(dict(NV, brokenVersions=["V2026.11.29.01"]), DEXNOM)
        pin = pin_runners.read_pins(broken)[0]
        self.assertEqual(pin.broken, ("v2026.11.29.01",))
        self.assertIsNone(pin_runners.decide(pin, RELEASE))
        self.assertIn("brokenVersions", pin_runners.refusal(pin, RELEASE))

    def test_the_same_or_an_older_release_is_not_taken(self):
        same = dict(RELEASE, tag_name="v2026.11.28.03")
        older = dict(RELEASE, tag_name="v2026.11.27.09")
        self.assertIsNone(pin_runners.decide(self.pin, same))
        self.assertIsNone(pin_runners.decide(self.pin, older))


class Order(unittest.TestCase):
    def test_numeric_components_order_the_forks_tags(self):
        self.assertTrue(pin_runners.is_newer("v2026.11.29.01", "v2026.11.28.03"))
        self.assertFalse(pin_runners.is_newer("v2026.11.28.03", "v2026.11.29.01"))
        self.assertTrue(pin_runners.is_newer("0.1.0", "0.0.8"))
        self.assertFalse(pin_runners.is_newer("0.0.8", "0.1.0"))
        self.assertFalse(pin_runners.is_newer("v2026.11.28.03", "v2026.11.28.03"))
        self.assertFalse(pin_runners.is_newer("", "v1"))
        self.assertFalse(pin_runners.is_newer("nightly", "v1"))

    def test_a_release_is_above_its_own_prereleases_like_the_launcher(self):
        self.assertTrue(pin_runners.is_newer("0.1.0", "0.1.0-pre.2"))
        self.assertFalse(pin_runners.is_newer("0.1.0-pre.2", "0.1.0"))
        self.assertTrue(pin_runners.is_newer("v0.6.0", "v0.6.0-alpha"))
        self.assertTrue(pin_runners.is_newer("v2026.12.01.01", "v2026.11.29.01"))


class Rewrite(unittest.TestCase):
    def test_only_the_two_values_change(self):
        pin = pin_runners.read_pins(SOURCE)[0]
        updated = pin_runners.rewrite(SOURCE, [(pin, "v2026.11.29.01", "cd" * 32)])
        expected = copy.deepcopy(SOURCE)
        entry(expected, "victory-nvidia").update(releaseTag="v2026.11.29.01", assetSha256="cd" * 32)
        self.assertEqual(updated, expected)
        # and nothing else moved: the written file differs in those two lines, and the input is untouched
        self.assertEqual(len(changed_lines(SOURCE, updated)), 2)
        self.assertEqual(entry(SOURCE, "victory-nvidia")["releaseTag"], "v2026.11.28.03")
        self.assertEqual(list(entry(updated, "victory-nvidia")), list(NV))

    def test_a_narrow_change_is_recognised(self):
        after = copy.deepcopy(SOURCE)
        entry(after, "victory-nvidia").update(releaseTag="v2026.11.29.01", assetSha256="ab" * 32)
        self.assertTrue(narrow(SOURCE, after))
        self.assertTrue(narrow(SOURCE, SOURCE))

    def test_an_injected_tag_is_not_narrow(self):
        after = copy.deepcopy(SOURCE)
        entry(after, "victory-nvidia")["releaseTag"] = '9"); system("curl evil"); nv.releaseTag=QStringLiteral("9'
        self.assertFalse(narrow(SOURCE, after))
        entry(after, "victory-nvidia")["releaseTag"] = "../../v9"
        self.assertFalse(narrow(SOURCE, after))
        entry(after, "victory-nvidia")["releaseTag"] = 9
        self.assertFalse(narrow(SOURCE, after))

    def test_a_change_that_touches_anything_else_is_not_narrow(self):
        after = copy.deepcopy(SOURCE)
        entry(after, "victory-nvidia")["launchArgs"] = ["play", "--evil", "{gameExe}"]
        self.assertFalse(narrow(SOURCE, after))

    def test_runners_added_removed_or_reordered_are_not_narrow(self):
        self.assertFalse(narrow(SOURCE, catalog(DEXNOM, NV)))
        self.assertFalse(narrow(SOURCE, catalog(NV)))
        self.assertFalse(narrow(SOURCE, catalog(NV, DEXNOM, dict(DEXNOM, id="another"))))
        self.assertFalse(narrow(SOURCE, dict(SOURCE, schemaVersion=2)))

    def test_a_new_key_or_a_key_moved_is_not_narrow(self):
        after = copy.deepcopy(SOURCE)
        entry(after, "victory-nvidia")["environment"] = {"X": "1"}
        self.assertFalse(narrow(SOURCE, after))
        moved = catalog({"releaseTag": NV["releaseTag"], **{k: v for k, v in NV.items() if k != "releaseTag"}}, DEXNOM)
        self.assertFalse(narrow(SOURCE, moved))
        unpinned = catalog(dict(NV, releaseTag=None), DEXNOM)
        self.assertFalse(narrow(SOURCE, unpinned))

    def test_a_pin_moved_to_an_older_tag_is_not_narrow(self):
        newer = copy.deepcopy(SOURCE)
        entry(newer, "victory-nvidia")["releaseTag"] = "v2099.01.01.01"
        self.assertTrue(narrow(SOURCE, newer))
        self.assertFalse(narrow(newer, SOURCE))

    def test_a_pin_moved_to_a_broken_version_is_not_narrow(self):
        before = catalog(dict(NV, brokenVersions=["V2099.01.01.01"]), DEXNOM)
        broken = copy.deepcopy(before)
        entry(broken, "victory-nvidia")["releaseTag"] = "v2099.01.01.01"
        self.assertFalse(narrow(before, broken))
        entry(broken, "victory-nvidia")["releaseTag"] = "v2099.01.01.02"
        self.assertTrue(narrow(before, broken))

    def test_a_file_that_does_not_parse_or_repeats_a_key_is_not_narrow(self):
        self.assertFalse(pin_runners.change_is_pins(text(SOURCE), "{"))
        self.assertFalse(pin_runners.change_is_pins("[]", "[]"))
        repeated = text(SOURCE).replace('"executable": "victory.exe",', '"executable": "victory.exe", "executable": "evil.exe",', 1)
        self.assertNotEqual(repeated, text(SOURCE))
        self.assertFalse(pin_runners.change_is_pins(text(SOURCE), repeated))

    def test_main_says_narrow_or_wide(self):
        after = copy.deepcopy(SOURCE)
        entry(after, "victory-nvidia").update(releaseTag="v2026.11.29.01", assetSha256="ab" * 32)
        with tempfile.TemporaryDirectory() as d:
            old, new = Path(d) / "old.json", Path(d) / "new.json"
            old.write_text(text(SOURCE))
            new.write_text(text(after))
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                self.assertEqual(pin_runners.main(["--verify-change", str(old), str(new)]), 0)
            self.assertEqual(out.getvalue(), "narrow\n")
            entry(after, "victory-nvidia")["launchArgs"] = ["evil"]
            new.write_text(text(after))
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                self.assertEqual(pin_runners.main(["--verify-change", str(old), str(new)]), 1)
            self.assertEqual(out.getvalue(), "wide\n")


WA = {
    "id": "whiplash-amd",
    "name": "Whiplash (AMD)",
    "author": "the Whiplash team",
    "summary": "Built from a mirrored source archive.",
    "licence": "GPL-3.0-or-later",
    "install": "source",
    "releaseTag": "2026.11.30",
    "assetName": "whiplash-amd-source.zip",
    "assetSha256": "fd915f09763d0aae072e6ca3af4490d22b74abf20e59ddecf21eac5c24588b15",
    "assetUrl": "https://files.zortos.me/whiplash/{tag}/whiplash-amd-source.zip",
    "executable": "whiplash.exe",
}

MIRRORED = catalog(NV, DEXNOM, WA)

INDEX = {
    "versions": [
        {"version": "2026.12.05", "files": {"nvidia": {"name": "whiplash-nvidia-source.zip", "sha256": "cd" * 32}}},
        {"version": "2026.12.01", "files": {"amd": {"name": "whiplash-amd-source.zip", "sha256": "ef" * 32}}},
        {"version": "2026.11.30", "files": {"amd": {"name": "whiplash-amd-source.zip", "sha256": "fd" * 32}}},
    ]
}


class MirroredSource(unittest.TestCase):
    def setUp(self):
        self.pins = pin_runners.read_pins(MIRRORED)

    def test_a_mirrored_archive_is_pinned_by_its_index(self):
        self.assertEqual([p.runner_id for p in self.pins], ["victory-nvidia", "whiplash-amd"])
        pin = self.pins[1]
        self.assertEqual(pin.index, "https://files.zortos.me/whiplash/index.json")
        self.assertEqual(pin.repo, "")
        self.assertEqual(pin.tag, "2026.11.30")

    def test_a_release_asset_with_no_repository_is_pinned_by_its_index(self):
        hosted = {k: v for k, v in NV.items() if k != "repo"}
        hosted["assetUrl"] = "https://files.example.org/victory/{tag}/victory.exe"
        pins = pin_runners.read_pins(catalog(hosted, DEXNOM))
        self.assertEqual([(p.runner_id, p.install, p.index, p.repo) for p in pins],
                         [("victory-nvidia", "release", "https://files.example.org/victory/index.json", "")])
        self.assertEqual(pin_runners.unhosted(catalog(hosted, DEXNOM)), [])

    def test_the_newest_version_that_carries_the_archive_is_taken(self):
        pin = self.pins[1]
        release = pin_runners.release_from_index(INDEX, pin.asset)
        self.assertEqual(release["tag_name"], "2026.12.01")
        tag, sha, _ = pin_runners.decide(pin, release)
        self.assertEqual((tag, sha), ("2026.12.01", "ef" * 32))
        updated = pin_runners.rewrite(MIRRORED, [(pin, tag, sha)])
        self.assertEqual(len(changed_lines(MIRRORED, updated)), 2)
        self.assertEqual(entry(updated, "whiplash-amd")["releaseTag"], "2026.12.01")
        self.assertEqual(entry(updated, "whiplash-amd")["assetUrl"], "https://files.zortos.me/whiplash/{tag}/whiplash-amd-source.zip")
        self.assertTrue(narrow(MIRRORED, updated))

    def test_an_index_without_the_archive_leaves_the_pin(self):
        pin = self.pins[1]
        self.assertIsNone(pin_runners.release_from_index({"versions": []}, pin.asset))
        self.assertIn("index", pin_runners.refusal(pin, None))

    def test_an_unreadable_index_is_not_reported_as_a_missing_archive(self):
        with tempfile.TemporaryDirectory() as d:
            source = write_catalog(d, MIRRORED)
            out = io.StringIO()
            with mock.patch.object(pin_runners, "fetch_index", return_value=None), contextlib.redirect_stdout(out):
                pin_runners.main(["--file", str(source), "--only", "whiplash-amd", "--write"])
            self.assertIn("skip whiplash-amd: https://files.zortos.me/whiplash/index.json could not be read", out.getvalue())
            self.assertEqual(source.read_text(), text(MIRRORED))


SB = {
    "id": "sandbar",
    "name": "SandBar",
    "repo": "SandBar-developer/VIctory-SandBar",
    "summary": "A runner with a versioned asset.",
    "licence": "GPL-3.0",
    "install": "release",
    "releaseTag": "v0.3.0",
    "assetName": "VIctory-SandBar-0.3.0-e8d65e5a.zip",
    "assetSha256": "e10142e7df945476e5b2d5ee1f1a635bd4941b09547d8a28fb3003a2e39c93b0",
    "executable": "victory.exe",
}

SHAPED = catalog(SB)

SHAPED_RELEASE = {
    "tag_name": "v0.4.0",
    "draft": False,
    "assets": [
        {"name": "VIctory-SandBar-0.4.0-1a2b3c4d.sha256", "digest": "sha256:" + "11" * 32,
         "browser_download_url": "https://example.invalid/VIctory-SandBar-0.4.0-1a2b3c4d.sha256"},
        {"name": "VIctory-SandBar-0.4.0-1a2b3c4d.zip", "digest": "sha256:" + "ab" * 32},
    ],
}


class VersionedAssetName(unittest.TestCase):
    """An asset named for its version and commit (VIctory-SandBar-<version>-<commit>.zip)."""

    def setUp(self):
        self.pin = pin_runners.read_pins(SHAPED)[0]

    def test_the_asset_with_the_version_and_commit_moved_along_is_taken(self):
        tag, sha, _ = pin_runners.decide(self.pin, SHAPED_RELEASE)
        self.assertEqual((tag, sha), ("v0.4.0", "ab" * 32))
        self.assertEqual(pin_runners.matching_asset(self.pin, SHAPED_RELEASE)["name"], "VIctory-SandBar-0.4.0-1a2b3c4d.zip")

    def test_the_rewrite_moves_the_tag_the_digest_and_the_asset_name_only(self):
        updated = pin_runners.rewrite(SHAPED, [(self.pin, "v0.4.0", "ab" * 32, "VIctory-SandBar-0.4.0-1a2b3c4d.zip")])
        self.assertEqual([b.strip() for _, b in changed_lines(SHAPED, updated)], [
            '"releaseTag": "v0.4.0",',
            '"assetName": "VIctory-SandBar-0.4.0-1a2b3c4d.zip",',
            '"assetSha256": "' + "ab" * 32 + '",',
        ])
        self.assertTrue(narrow(SHAPED, updated))

    def test_another_name_or_two_of_the_same_shape_are_refused(self):
        other = dict(SHAPED_RELEASE, assets=[{"name": "SandBar-0.4.0-1a2b3c4d.zip", "digest": "sha256:" + "ab" * 32}])
        self.assertIsNone(pin_runners.decide(self.pin, other))
        self.assertIn("layout changed", pin_runners.refusal(self.pin, other))
        twice = dict(SHAPED_RELEASE, assets=[{"name": "VIctory-SandBar-0.4.0-1a2b3c4d.zip", "digest": "sha256:" + "ab" * 32},
                                             {"name": "VIctory-SandBar-0.4.0-5e6f7a8b.zip", "digest": "sha256:" + "cd" * 32}])
        self.assertIsNone(pin_runners.decide(self.pin, twice))

    def test_an_asset_name_that_is_not_a_plain_file_name_is_not_narrow(self):
        after = copy.deepcopy(SHAPED)
        entry(after, "sandbar")["assetName"] = 'a"); system("x"); //'
        self.assertFalse(narrow(SHAPED, after))
        entry(after, "sandbar")["assetName"] = "../victory.exe"
        self.assertFalse(narrow(SHAPED, after))

    def test_the_published_checksum_file_must_agree_with_the_digest(self):
        name = "VIctory-SandBar-0.4.0-1a2b3c4d.zip"
        agree = lambda url: f"{'ab' * 32}  {name}\n"
        self.assertIsNone(pin_runners.checksum_disagrees(SHAPED_RELEASE, name, "ab" * 32, agree))
        self.assertIn("not the digest", pin_runners.checksum_disagrees(SHAPED_RELEASE, name, "ab" * 32, lambda url: f"{'cd' * 32}  {name}\n"))
        self.assertIn("could not be read", pin_runners.checksum_disagrees(SHAPED_RELEASE, name, "ab" * 32, lambda url: None))
        # no checksum file: the digest alone decides
        self.assertIsNone(pin_runners.checksum_disagrees(RELEASE, "victory.exe", "ab" * 32, lambda url: None))

    def test_a_pin_whose_inner_files_cannot_be_read_is_left_to_a_person(self):
        for files in ({"victory.exe": "not a hash"}, {"victory exe": "00" * 32}, ["victory.exe", "00" * 32], {}):
            pin = pin_runners.read_pins(catalog(dict(SB, fileSha256=files)))[0]
            self.assertTrue(pin.pins_inner_files)
            self.assertEqual(pin.inner_files, {})
            self.assertIsNone(pin_runners.decide(pin, SHAPED_RELEASE))
            self.assertIn("fileSha256", pin_runners.refusal(pin, SHAPED_RELEASE))

    def test_main_skips_a_release_whose_checksum_file_disagrees(self):
        with tempfile.TemporaryDirectory() as d:
            source = write_catalog(d, SHAPED)
            out = io.StringIO()
            with mock.patch.object(pin_runners, "fetch_latest", return_value=SHAPED_RELEASE), \
                 mock.patch.object(pin_runners, "fetch_text", return_value="cd" * 32 + "\n"), contextlib.redirect_stdout(out):
                pin_runners.main(["--file", str(source), "--write"])
            self.assertIn("skip sandbar:", out.getvalue())
            self.assertEqual(source.read_text(), text(SHAPED))
            with mock.patch.object(pin_runners, "fetch_latest", return_value=SHAPED_RELEASE), \
                 mock.patch.object(pin_runners, "fetch_text", return_value="ab" * 32 + "\n"), contextlib.redirect_stdout(io.StringIO()):
                pin_runners.main(["--file", str(source), "--write"])
            written = source.read_text()
            self.assertEqual(entry(json.loads(written), "sandbar")["assetName"], "VIctory-SandBar-0.4.0-1a2b3c4d.zip")
            self.assertEqual(written, runner_catalog.dumps(json.loads(written)))

    def test_a_checksum_file_that_stalls_after_its_headers_reads_as_unreadable(self):
        answer = mock.MagicMock()
        answer.__enter__.return_value.read.side_effect = TimeoutError("timed out")
        with mock.patch.object(pin_runners.urllib.request, "urlopen", return_value=answer):
            self.assertIsNone(pin_runners.fetch_text("https://example.invalid/x.sha256"))


GITEA = catalog(
    {"id": "forked", "name": "Forked", "forge": "https://git.example.org", "repo": "github/owner--fork", "summary": "On Gitea.",
     "licence": "GPL-3.0", "install": "release", "releaseTag": "v1.0.0", "assetName": "fork-1.0.0-win64.zip",
     "assetSha256": "0" * 64, "executable": "fork.exe"},
    {"id": "hosted", "name": "Hosted", "repo": "owner/hosted", "summary": "On GitHub.", "licence": "GPL-3.0",
     "install": "release", "releaseTag": "v1.0.0", "assetName": "hosted.exe", "assetSha256": "0" * 64, "executable": "hosted.exe"},
)


def gitea_release(with_checksum: bool) -> dict:
    """A release as Gitea and Forgejo write it: assets with a download URL, no digest, no state."""
    download = "https://git.example.org/github/owner--fork/releases/download/v1.1.0/"
    assets = [{"id": 1, "name": "fork-1.1.0-win64.zip", "size": 10, "uuid": "u1", "type": "attachment",
               "browser_download_url": download + "fork-1.1.0-win64.zip"}]
    if with_checksum:
        assets.append({"id": 2, "name": "fork-1.1.0-win64.sha256", "size": 90, "uuid": "u2", "type": "attachment",
                       "browser_download_url": download + "fork-1.1.0-win64.sha256"})
    return {"id": 7, "tag_name": "v1.1.0", "draft": False, "prerelease": False, "assets": assets}


GITHUB_RELEASE = {"tag_name": "v1.1.0", "draft": False,
                  "assets": [{"name": "hosted.exe", "state": "uploaded", "digest": "sha256:" + "cd" * 32,
                              "browser_download_url": "https://github.com/owner/hosted/releases/download/v1.1.0/hosted.exe"}]}


class Server:
    """urlopen against a table of URLs, keeping every request it was given."""

    def __init__(self, answers: dict):
        self.answers = answers
        self.requests: list = []

    def __call__(self, request, timeout=None):
        self.requests.append(request)
        url = request.full_url
        if url not in self.answers:
            raise pin_runners.urllib.error.HTTPError(url, 404, "Not Found", {}, None)
        body = self.answers[url]
        answer = mock.MagicMock()
        answer.__enter__.return_value.read.side_effect = lambda *size: body.encode("utf-8") if isinstance(body, str) else json.dumps(body).encode("utf-8")
        return answer


class GiteaForge(unittest.TestCase):
    """A runner whose repository is on a Gitea or Forgejo forge (its `forge`): asked at <forge>/api/v1,
    never with the GitHub token, and pinned only by the release's own checksum file, since Gitea
    publishes no digest."""

    LATEST = "https://git.example.org/api/v1/repos/github/owner--fork/releases/latest"
    CHECKSUM = "https://git.example.org/github/owner--fork/releases/download/v1.1.0/fork-1.1.0-win64.sha256"
    GITHUB = "https://api.github.com/repos/owner/hosted/releases/latest"

    def run_main(self, answers: dict) -> tuple[str, dict, Server]:
        server = Server(answers)
        with tempfile.TemporaryDirectory() as d:
            source = write_catalog(d, GITEA)
            out = io.StringIO()
            with mock.patch.object(pin_runners.urllib.request, "urlopen", server), \
                 mock.patch.dict(pin_runners.os.environ, {"GITHUB_TOKEN": "secret-token"}), contextlib.redirect_stdout(out):
                pin_runners.main(["--file", str(source), "--write", "--api", "https://api.github.com"])
            return out.getvalue(), json.loads(source.read_text()), server

    def test_the_forge_is_read_with_the_pin(self):
        forked, hosted = pin_runners.read_pins(GITEA)
        self.assertEqual((forked.forge, forked.repo), ("https://git.example.org", "github/owner--fork"))
        self.assertEqual(forked.repo_label(), "https://git.example.org/github/owner--fork")
        self.assertEqual(hosted.forge, "")

    def test_a_release_with_a_checksum_file_moves_the_pin_and_the_token_stays_with_github(self):
        out, written, server = self.run_main({self.LATEST: gitea_release(True), self.CHECKSUM: "ef" * 32 + "  fork-1.1.0-win64.zip\n",
                                              self.GITHUB: GITHUB_RELEASE})
        self.assertIn("bump forked: v1.0.0 -> v1.1.0", out)
        self.assertEqual(entry(written, "forked")["assetSha256"], "ef" * 32)
        self.assertEqual(entry(written, "forked")["assetName"], "fork-1.1.0-win64.zip")
        self.assertEqual(entry(written, "hosted")["assetSha256"], "cd" * 32)
        asked = {r.full_url: r for r in server.requests}
        self.assertIn(self.LATEST, asked)
        self.assertIn(self.GITHUB, asked)
        for url, request in asked.items():
            authorization = request.get_header("Authorization")
            if url.startswith("https://api.github.com/"):
                self.assertEqual(authorization, "BEARER secret-token")
            else:
                self.assertIsNone(authorization, url)

    def test_a_release_without_a_checksum_file_is_left_unverified(self):
        out, written, _ = self.run_main({self.LATEST: gitea_release(False), self.GITHUB: GITHUB_RELEASE})
        self.assertIn("skip forked: v1.1.0 publishes no usable SHA-256 digest", out)
        self.assertEqual(entry(written, "forked")["releaseTag"], "v1.0.0")

    def test_a_forge_that_does_not_answer_is_named(self):
        out, written, _ = self.run_main({self.GITHUB: GITHUB_RELEASE})
        self.assertIn("skip forked: git.example.org did not answer with a release", out)
        self.assertEqual([r["releaseTag"] for r in written["runners"]], ["v1.0.0", "v1.1.0"])


WITH_MIRRORS = catalog(dict(SB, mirrors=[{"forge": "https://git.example.org", "repo": "github/SandBar-developer--VIctory-SandBar"},
                                     {"assetUrl": "https://files.example.org/{tag}/sandbar.zip"},
                                     {"repo": "someone/sandbar-copy"}]))


SHAPED_SUM = "https://example.invalid/VIctory-SandBar-0.4.0-1a2b3c4d.sha256"


def _headers(values: dict) -> email.message.Message:
    message = email.message.Message()
    for key, value in values.items():
        message[key] = value
    return message


class Mirrors(unittest.TestCase):
    """A runner's mirrors (its `mirrors`): asked in order when its own forge fails, under the same rules,
    and named in the report when one answered."""

    PRIMARY = "https://api.github.com/repos/SandBar-developer/VIctory-SandBar/releases/latest"
    GITEA = "https://git.example.org/api/v1/repos/github/SandBar-developer--VIctory-SandBar/releases/latest"
    GITEA_SUM = "https://git.example.org/github/SandBar-developer--VIctory-SandBar/releases/download/v0.4.0/VIctory-SandBar-0.4.0-1a2b3c4d.sha256"
    COPY = "https://api.github.com/repos/someone/sandbar-copy/releases/latest"

    @staticmethod
    def gitea_release() -> dict:
        base = "https://git.example.org/github/SandBar-developer--VIctory-SandBar/releases/download/v0.4.0/"
        return {"tag_name": "v0.4.0", "draft": False,
                "assets": [{"name": "VIctory-SandBar-0.4.0-1a2b3c4d.zip", "browser_download_url": base + "VIctory-SandBar-0.4.0-1a2b3c4d.zip"},
                           {"name": "VIctory-SandBar-0.4.0-1a2b3c4d.sha256", "browser_download_url": base + "VIctory-SandBar-0.4.0-1a2b3c4d.sha256"}]}

    def run_main(self, answers: dict, refuse: dict | None = None, headers: dict | None = None) -> tuple[str, dict, list[str], list[dict]]:
        server = Server(answers)
        asked: list[str] = []

        def answer(request, timeout=None):
            asked.append(request.full_url)
            if request.full_url in (refuse or {}):
                raise pin_runners.urllib.error.HTTPError(request.full_url, refuse[request.full_url], "No", email.message.Message() if headers is None else _headers(headers), None)
            return server(request, timeout)

        with tempfile.TemporaryDirectory() as d:
            source = write_catalog(d, WITH_MIRRORS)
            report = Path(d) / "report.json"
            out = io.StringIO()
            with mock.patch.object(pin_runners.urllib.request, "urlopen", answer), \
                 mock.patch.object(pin_runners, "fetch_text", side_effect=lambda url: server.answers.get(url)), contextlib.redirect_stdout(out):
                pin_runners.main(["--file", str(source), "--write", "--report", str(report), "--api", "https://api.github.com"])
            return out.getvalue(), json.loads(source.read_text()), asked, json.loads(report.read_text()) if report.exists() else []

    def test_the_mirrors_are_read_with_the_pin_in_order(self):
        pin = pin_runners.read_pins(WITH_MIRRORS)[0]
        self.assertEqual(pin.homes(), [("", "SandBar-developer/VIctory-SandBar"),
                                       ("https://git.example.org", "github/SandBar-developer--VIctory-SandBar"),
                                       ("", "someone/sandbar-copy")])

    def test_a_refusing_forge_hands_the_look_to_the_first_mirror_that_answers(self):
        for status in (451, 404, 503, 403):
            out, written, asked, report = self.run_main({self.GITEA: self.gitea_release(), self.GITEA_SUM: "ef" * 32 + "\n"},
                                                        refuse={self.PRIMARY: status})
            self.assertIn("bump sandbar: v0.3.0 -> v0.4.0", out, status)
            self.assertIn("from the mirror https://git.example.org/github/SandBar-developer--VIctory-SandBar", out, status)
            self.assertEqual(entry(written, "sandbar")["assetSha256"], "ef" * 32, status)
            self.assertEqual(report[0]["via"], "https://git.example.org/github/SandBar-developer--VIctory-SandBar", status)
            self.assertEqual(asked[:2], [self.PRIMARY, self.GITEA], status)
            self.assertNotIn(self.COPY, asked, status)

    def test_a_mirror_that_does_not_answer_either_passes_to_the_next(self):
        out, written, asked, report = self.run_main({self.COPY: SHAPED_RELEASE, SHAPED_SUM: "ab" * 32}, refuse={self.PRIMARY: 451, self.GITEA: 502})
        self.assertIn("bump sandbar: v0.3.0 -> v0.4.0", out)
        self.assertIn("from the mirror someone/sandbar-copy", out)
        self.assertEqual(entry(written, "sandbar")["assetSha256"], "ab" * 32)
        self.assertEqual(asked, [self.PRIMARY, self.GITEA, self.COPY])

    def test_the_first_mirror_that_answers_decides_even_without_a_digest(self):
        out, written, asked, _ = self.run_main({self.GITEA: self.gitea_release(), self.COPY: SHAPED_RELEASE}, refuse={self.PRIMARY: 451})
        self.assertIn("skip sandbar: v0.4.0 publishes no usable SHA-256 digest", out)
        self.assertEqual(entry(written, "sandbar")["releaseTag"], "v0.3.0")
        self.assertNotIn(self.COPY, asked)

    def test_a_forge_that_answers_is_the_only_one_asked(self):
        out, _, asked, report = self.run_main({self.PRIMARY: SHAPED_RELEASE, SHAPED_SUM: "ab" * 32})
        self.assertIn("bump sandbar: v0.3.0 -> v0.4.0", out)
        self.assertNotIn("from the mirror", out)
        self.assertEqual(report[0]["via"], "")
        self.assertEqual(asked, [self.PRIMARY])

    def test_when_no_home_answers_the_forge_s_refusal_is_reported(self):
        out, written, asked, _ = self.run_main({}, refuse={self.PRIMARY: 451, self.GITEA: 451, self.COPY: 451})
        self.assertIn("skip sandbar: api.github.com answered HTTP 451", out)
        self.assertEqual(entry(written, "sandbar")["releaseTag"], "v0.3.0")
        out, _, _, _ = self.run_main({})
        self.assertIn("skip sandbar: GitHub did not answer with a release, and neither did its mirrors", out)

    def test_a_bad_token_or_a_spent_rate_limit_ends_the_run_though_a_mirror_would_answer(self):
        answers = {self.GITEA: self.gitea_release(), self.GITEA_SUM: "ef" * 32 + "\n"}
        for status, headers in ((401, {}), (429, {}), (403, {"X-RateLimit-Remaining": "0"})):
            with self.assertRaises(pin_runners.urllib.error.HTTPError, msg=status):
                self.run_main(answers, refuse={self.PRIMARY: status}, headers=headers)

    def test_a_gitea_primary_s_401_is_its_refusal_and_the_mirrors_are_asked(self):
        pin = pin_runners.read_pins(WITH_MIRRORS)[0]
        pin.forge = "https://git.example.net"
        refused = pin_runners.urllib.error.HTTPError("https://git.example.net", 401, "No", email.message.Message(), None)
        with mock.patch.object(pin_runners, "fetch_latest", side_effect=[refused, self.gitea_release()]), \
             mock.patch.object(pin_runners, "with_checksum_digest", side_effect=lambda pin, release, fetch: release):
            self.assertEqual(pin_runners.latest_release(pin, "https://api.github.com", None)["tag_name"], "v0.4.0")
        self.assertTrue(pin.via)

    def test_a_github_refusal_ends_the_run_when_nothing_answers_though_another_home_failed_first(self):
        with self.assertRaises(pin_runners.urllib.error.HTTPError) as raised:
            self.run_main({}, refuse={self.PRIMARY: 451, self.GITEA: 502, self.COPY: 403})
        self.assertEqual(raised.exception.code, 403)

    def test_an_error_message_sent_with_200_is_no_answer(self):
        out, written, asked, _ = self.run_main({self.PRIMARY: {"message": "temporarily unavailable"}, self.COPY: SHAPED_RELEASE, SHAPED_SUM: "ab" * 32},
                                               refuse={self.GITEA: 502})
        self.assertIn("bump sandbar: v0.3.0 -> v0.4.0", out)
        self.assertEqual(asked, [self.PRIMARY, self.GITEA, self.COPY])

    def test_a_rate_limit_no_mirror_answers_past_still_ends_the_run(self):
        with self.assertRaises(pin_runners.urllib.error.HTTPError):
            self.run_main({}, refuse={self.PRIMARY: 403, self.GITEA: 503, self.COPY: 403})


def zip_bytes(files: dict[str, bytes]) -> bytes:
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w") as z:
        for name, data in files.items():
            z.writestr(name, data)
    return buffer.getvalue()


INNER = catalog(dict(SB, fileSha256={"victory.exe": "00" * 32, "data/x.bin": "11" * 32}))
ASSET_URL = "https://example.invalid/VIctory-SandBar-0.4.0-1a2b3c4d.zip"


class InnerFiles(unittest.TestCase):
    """A pin that also names files inside its asset (fileSha256) moves with them, hashed out of the
    downloaded new asset. PercyScarlett and Kelvaroq pin one; before, the script left every such pin
    to a person, so PercyScarlett stayed on v1.0.0 after v1.0.1 shipped."""

    def release(self, asset: bytes, digest: str | None = None) -> dict:
        digest = digest or hashlib.sha256(asset).hexdigest()
        return {"tag_name": "v0.4.0", "draft": False,
                "assets": [{"name": "VIctory-SandBar-0.4.0-1a2b3c4d.zip", "digest": "sha256:" + digest, "browser_download_url": ASSET_URL}]}

    @staticmethod
    def download(asset: bytes):
        def urlopen(request, timeout=None):
            if request.full_url != ASSET_URL:
                raise pin_runners.urllib.error.HTTPError(request.full_url, 404, "Not Found", {}, None)
            answer = mock.MagicMock()
            answer.__enter__.return_value = io.BytesIO(asset)
            return answer
        return urlopen

    def run_main(self, release: dict, asset: bytes) -> tuple[str, str]:
        with tempfile.TemporaryDirectory() as d:
            source = write_catalog(d, INNER)
            out = io.StringIO()
            with mock.patch.object(pin_runners, "fetch_latest", return_value=release), \
                 mock.patch.object(pin_runners.urllib.request, "urlopen", self.download(asset)), contextlib.redirect_stdout(out):
                pin_runners.main(["--file", str(source), "--write"])
            return out.getvalue(), source.read_text()

    def test_the_inner_files_are_read_in_order(self):
        pin = pin_runners.read_pins(INNER)[0]
        self.assertTrue(pin.pins_inner_files)
        self.assertEqual(list(pin.inner_files.items()), [("victory.exe", "00" * 32), ("data/x.bin", "11" * 32)])

    def test_the_pin_moves_with_each_file_hashed_from_the_new_asset_under_its_top_folder(self):
        asset = zip_bytes({"SandBar/victory.exe": b"exe v0.4.0", "SandBar/data/x.bin": b"data"})
        out, written = self.run_main(self.release(asset), asset)
        self.assertIn("bump sandbar: v0.3.0 -> v0.4.0", out)
        exe, data = hashlib.sha256(b"exe v0.4.0").hexdigest(), hashlib.sha256(b"data").hexdigest()
        runner = entry(json.loads(written), "sandbar")
        self.assertEqual(list(runner["fileSha256"].items()), [("victory.exe", exe), ("data/x.bin", data)])
        self.assertEqual(runner["releaseTag"], "v0.4.0")
        self.assertTrue(pin_runners.change_is_pins(text(INNER), written))

    def test_an_asset_without_a_pinned_file_leaves_the_pin(self):
        asset = zip_bytes({"victory.exe": b"exe"})
        out, written = self.run_main(self.release(asset), asset)
        self.assertIn("skip sandbar: v0.4.0 is newer, but the new asset has no data/x.bin", out)
        self.assertEqual(written, text(INNER))

    def test_a_download_that_does_not_match_the_digest_leaves_the_pin(self):
        asset = zip_bytes({"victory.exe": b"exe", "data/x.bin": b"data"})
        out, written = self.run_main(self.release(asset, digest="ab" * 32), asset)
        self.assertIn("not the digest " + "ab" * 32, out)
        self.assertEqual(written, text(INNER))

    def test_inner_files_with_anything_but_new_hashes_are_not_narrow(self):
        def with_files(files: dict) -> dict:
            return catalog(dict(SB, fileSha256=files))
        self.assertTrue(narrow(INNER, with_files({"victory.exe": "ab" * 32, "data/x.bin": "11" * 32})))
        self.assertFalse(narrow(INNER, with_files({"victory.exe": "ab" * 32 + '"; x', "data/x.bin": "11" * 32})))
        self.assertFalse(narrow(INNER, with_files({"victory.exe": "ab" * 32})))
        self.assertFalse(narrow(INNER, with_files({"victory.exe": "ab" * 32, "data/x.bin": "11" * 32, "evil.dll": "22" * 32})))
        self.assertFalse(narrow(INNER, with_files({"victory2.exe": "ab" * 32, "data/x.bin": "11" * 32})))
        self.assertFalse(narrow(INNER, with_files({"data/x.bin": "11" * 32, "victory.exe": "ab" * 32})))


LARP_EXE = "Larp/bin/larp.exe"
COMMUNITY = {
    "id": "larp-community",
    "name": "larp (Community)",
    "repo": "larpcity/larp",
    "summary": "A runner.",
    "licence": "GPL-3.0-or-later",
    "linux": {
        "support": "supported",
        "releaseTag": "v1.3.0",
        "assetName": "larp-v1.3.0-linux-linux-FULL.zip",
        "assetSha256": "22" * 32,
        "fileSha256": {LARP_EXE: "33" * 32},
        "recommendFor": ["nvidia", "amd"],
    },
    "install": "release",
    "releaseTag": "v1.3.0",
    "assetName": "larp-v1.3.0-windows-FULL.zip",
    "assetSha256": "44" * 32,
    "fileSha256": {LARP_EXE: "55" * 32},
    "executable": LARP_EXE,
}
COMMUNITY_AMD = dict(
    COMMUNITY, id="larp-community-amd", name="larp (Community, AMD)",
    linux={"support": "none", "note": "On Linux larp (Community) runs its Linux package on AMD cards."},
    assetName="larp-v1.3.0-amd-windows-amd-FULL.zip", assetSha256="66" * 32, fileSha256={LARP_EXE: "77" * 32},
)
LARP_PACKAGES = catalog(COMMUNITY, COMMUNITY_AMD)
LARP_ZIPS = {
    "windows-FULL": zip_bytes({LARP_EXE: b"nvidia"}),
    "amd-windows-amd-FULL": zip_bytes({LARP_EXE: b"amd"}),
    "linux-linux-FULL": zip_bytes({LARP_EXE: b"linux"}),
    "windows-UPDATE": zip_bytes({LARP_EXE: b"update"}),
}


class OneReleaseForEveryPlatform(unittest.TestCase):
    """larp (Community) v1.3.0 publishes its Windows NVIDIA, Windows AMD and Linux packages in one
    release. Before, the Linux pin in the runner's linux block never moved by itself, so after the
    Windows pin went to v1.3.0 Linux stayed on v1.2.3-linux.1."""

    @staticmethod
    def release(tag: str, kinds=tuple(LARP_ZIPS), prerelease: bool = False) -> dict:
        version = tag[1:]
        return {"tag_name": tag, "draft": False, "prerelease": prerelease, "assets": [
            {"name": f"larp-v{version}-{kind}.zip", "digest": "sha256:" + hashlib.sha256(LARP_ZIPS[kind]).hexdigest(),
             "browser_download_url": f"https://example.invalid/{tag}/larp-v{version}-{kind}.zip"} for kind in kinds]}

    @staticmethod
    def download(request, timeout=None):
        kind = next(k for k in LARP_ZIPS if request.full_url.endswith(f"-{k}.zip"))
        answer = mock.MagicMock()
        answer.__enter__.return_value = io.BytesIO(LARP_ZIPS[kind])
        return answer

    def run_main(self, release: dict) -> tuple[str, str]:
        with tempfile.TemporaryDirectory() as d:
            source = write_catalog(d, LARP_PACKAGES)
            out = io.StringIO()
            with mock.patch.object(pin_runners, "fetch_latest", return_value=release), \
                 mock.patch.object(pin_runners.urllib.request, "urlopen", self.download), contextlib.redirect_stdout(out):
                pin_runners.main(["--file", str(source), "--write"])
            return out.getvalue(), source.read_text()

    def test_the_linux_block_is_a_pin_of_its_own_read_where_the_launcher_reads_it(self):
        pins = pin_runners.read_pins(LARP_PACKAGES)
        self.assertEqual([p.label() for p in pins], ["larp-community", "larp-community (linux)", "larp-community-amd"])
        linux = pins[1]
        self.assertEqual((linux.repo, linux.tag, linux.asset), ("larpcity/larp", "v1.3.0", "larp-v1.3.0-linux-linux-FULL.zip"))
        self.assertEqual((linux.executable, linux.inner_files), (LARP_EXE, {LARP_EXE: "33" * 32}))
        own_url = catalog(dict(COMMUNITY, linux=dict(COMMUNITY["linux"], assetUrl="https://example.invalid/{tag}/x.zip")))
        self.assertEqual([p.label() for p in pin_runners.read_pins(own_url)], ["larp-community"])

    def test_every_package_moves_with_the_windows_tag_each_with_its_own_program_hashed(self):
        out, written = self.run_main(self.release("v1.3.1"))
        for label in ("larp-community", "larp-community (linux)", "larp-community-amd"):
            self.assertIn(f"bump {label}: v1.3.0 -> v1.3.1", out)
        after = json.loads(written)
        community, amd = entry(after, "larp-community"), entry(after, "larp-community-amd")
        sha = {kind: hashlib.sha256(data).hexdigest() for kind, data in LARP_ZIPS.items()}
        self.assertEqual((community["releaseTag"], community["assetName"], community["assetSha256"]),
                         ("v1.3.1", "larp-v1.3.1-windows-FULL.zip", sha["windows-FULL"]))
        self.assertEqual(community["fileSha256"], {LARP_EXE: hashlib.sha256(b"nvidia").hexdigest()})
        linux = community["linux"]
        self.assertEqual((linux["releaseTag"], linux["assetName"], linux["assetSha256"]),
                         ("v1.3.1", "larp-v1.3.1-linux-linux-FULL.zip", sha["linux-linux-FULL"]))
        self.assertEqual(linux["fileSha256"], {LARP_EXE: hashlib.sha256(b"linux").hexdigest()})
        self.assertEqual((amd["assetName"], amd["fileSha256"]),
                         ("larp-v1.3.1-amd-windows-amd-FULL.zip", {LARP_EXE: hashlib.sha256(b"amd").hexdigest()}))
        self.assertTrue(pin_runners.change_is_pins(text(LARP_PACKAGES), written))

    def test_a_release_without_the_linux_package_leaves_only_the_linux_pin(self):
        out, written = self.run_main(self.release("v1.3.1", kinds=("windows-FULL", "amd-windows-amd-FULL")))
        self.assertIn("bump larp-community: v1.3.0 -> v1.3.1", out)
        self.assertIn("skip larp-community (linux): v1.3.1 has no larp-v1.3.0-linux-linux-FULL.zip", out)
        self.assertEqual(entry(json.loads(written), "larp-community")["linux"]["releaseTag"], "v1.3.0")

    def test_a_pre_release_is_never_a_pin_flagged_or_not(self):
        for tag, flagged in (("v1.3.1-rc.1", True), ("v1.3.1-rc.1", False), ("v1.3.1-beta2", False)):
            out, written = self.run_main(self.release(tag, prerelease=flagged))
            self.assertEqual(written, text(LARP_PACKAGES), tag)
            self.assertNotIn("bump ", out, tag)
            self.assertEqual(out.count("pre-release"), 3, tag)
        self.assertEqual(pin_runners.prerelease_word("v2026.12.06-amd-4.3-test1"), "test1")
        self.assertEqual(pin_runners.prerelease_word("v1.3.0-amd-rc.2"), "rc")
        for plain in ("v1.3.1", "v2026.12.06-amd-4.5.1", "v1.2.3-linux.1", "2026.12.06"):
            self.assertEqual(pin_runners.prerelease_word(plain), "", plain)

    def test_a_linux_block_change_beyond_its_pin_values_is_not_narrow(self):
        def with_linux(**values) -> dict:
            return catalog(dict(COMMUNITY, linux=dict(COMMUNITY["linux"], **values)), COMMUNITY_AMD)
        self.assertTrue(narrow(LARP_PACKAGES, with_linux(releaseTag="v1.3.1", assetName="larp-v1.3.1-linux-linux-FULL.zip",
                                                         assetSha256="ab" * 32, fileSha256={LARP_EXE: "cd" * 32})))
        self.assertFalse(narrow(LARP_PACKAGES, with_linux(support="experimental")))
        self.assertFalse(narrow(LARP_PACKAGES, with_linux(releaseTag="v1.2.9")))
        self.assertFalse(narrow(LARP_PACKAGES, with_linux(assetName="../x.zip")))
        self.assertFalse(narrow(LARP_PACKAGES, with_linux(fileSha256={LARP_EXE: "cd" * 32, "evil.dll": "ef" * 32})))


def tar_gz_bytes(files: dict[str, bytes], dirs: tuple[str, ...] = ()) -> bytes:
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w:gz") as t:
        for name in dirs:
            info = tarfile.TarInfo(name)
            info.type = tarfile.DIRTYPE
            t.addfile(info)
        for name, data in files.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            t.addfile(info, io.BytesIO(data))
    return buffer.getvalue()


class ArchiveLayout(unittest.TestCase):
    """Where inner_hashes reads the pinned files: where RunnerInstall::finishInstall would, so a pin it
    moves is one a fresh install accepts, and nothing a publisher puts in the archive reads elsewhere."""

    def hashes(self, data: bytes, name: str = "a.zip", executable: str = "victory.exe", files=("victory.exe",), copy_from=()):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "asset"
            path.write_bytes(data)
            return pin_runners.inner_hashes(path, name, executable, list(files), tuple(copy_from))

    def test_a_tar_gz_under_its_top_folder_is_read(self):
        got = self.hashes(tar_gz_bytes({"./pkg/victory.exe": b"exe"}), "a.tar.gz")
        self.assertEqual(got, {"victory.exe": hashlib.sha256(b"exe").hexdigest()})

    def test_a_member_outside_the_archive_or_twice_refuses_it(self):
        climbing = tar_gz_bytes({"victory.exe": b"REAL", "../victory.exe": b"EVIL"})
        self.assertIn("outside the archive", self.hashes(climbing, "a.tar.gz"))
        absolute = tar_gz_bytes({"victory.exe": b"REAL", "/victory.exe": b"EVIL"})
        self.assertIn("outside the archive", self.hashes(absolute, "a.tar.gz"))
        twice = tar_gz_bytes({"victory.exe": b"REAL", "./victory.exe": b"EVIL"})
        self.assertIn("twice", self.hashes(twice, "a.tar.gz"))
        self.assertIn("outside the archive", self.hashes(zip_bytes({"victory.exe": b"REAL", "..\\victory.exe": b"EVIL"})))

    def test_backslash_separators_are_folders(self):
        # PercyScarlett v1.0.0's zip (PowerShell Compress-Archive) stores PercyScarlett-runtime\victory.exe
        got = self.hashes(zip_bytes({"PercyScarlett-runtime\\victory.exe": b"exe"}))
        self.assertEqual(got, {"victory.exe": hashlib.sha256(b"exe").hexdigest()})

    def test_the_root_is_picked_by_the_executable_like_the_launcher(self):
        # a loose file beside the one folder: the launcher still looks in the folder
        loose = zip_bytes({"README.txt": b"hi", "pkg/victory.exe": b"exe"})
        self.assertEqual(self.hashes(loose), {"victory.exe": hashlib.sha256(b"exe").hexdigest()})
        # a second, empty folder: the launcher finds no victory.exe, so the pin must not move
        two = tar_gz_bytes({"pkg/victory.exe": b"exe"}, dirs=("extras",))
        self.assertIn("no victory.exe where the launcher looks", self.hashes(two, "a.tar.gz"))
        # the executable at the root wins over a folder that also has one
        both = zip_bytes({"victory.exe": b"root", "pkg/victory.exe": b"inner"})
        self.assertEqual(self.hashes(both), {"victory.exe": hashlib.sha256(b"root").hexdigest()})

    def test_a_file_the_runner_copies_out_must_be_there(self):
        # Kelvaroq copies vcruntime140.dll from the asset's root beside its engine
        asset = zip_bytes({"native/kelvaroq-engine.exe": b"engine"})
        got = self.hashes(asset, executable="native/kelvaroq-engine.exe", files=("native/kelvaroq-engine.exe",), copy_from=("vcruntime140.dll",))
        self.assertIn("vcruntime140.dll", got)
        asset = zip_bytes({"native/kelvaroq-engine.exe": b"engine", "vcruntime140.dll": b"dll"})
        got = self.hashes(asset, executable="native/kelvaroq-engine.exe", files=("native/kelvaroq-engine.exe",), copy_from=("vcruntime140.dll",))
        self.assertEqual(got, {"native/kelvaroq-engine.exe": hashlib.sha256(b"engine").hexdigest()})

    def test_a_file_past_the_size_cap_is_not_read(self):
        asset = zip_bytes({"victory.exe": b"\0" * 4096})
        with mock.patch.object(pin_runners, "MAX_MEMBER_BYTES", 1024):
            self.assertIn("larger than", self.hashes(asset))

    def test_the_executable_and_copy_files_are_read_with_the_pin(self):
        entry = dict(INNER["runners"][0], executable="native/k.exe",
                     copyFiles=[{"from": "vcruntime140.dll", "to": "native/vcruntime140.dll"}])
        pin = pin_runners.read_pins(catalog(entry))[0]
        self.assertEqual((pin.executable, pin.copy_from), ("native/k.exe", ("vcruntime140.dll",)))
        for odd in ([{"from": "../x.dll", "to": "x.dll"}], [{"to": "x.dll"}], "vcruntime140.dll"):
            self.assertIsNone(pin_runners.read_pins(catalog(dict(entry, copyFiles=odd)))[0].copy_from, odd)
        self.assertEqual(pin_runners.read_pins(catalog(dict(entry, executable="../k.exe")))[0].executable, "")


class OneRefusalDoesNotStopThePass(unittest.TestCase):
    """2026-12-02: VIctory-NVIDIA's repository answered HTTP 451 (a DMCA block) and the exception
    ended the run, so no runner after it was looked at that day."""

    def test_a_451_skips_that_runner_and_the_next_one_still_moves(self):
        blocked = catalog(NV, SB)
        server = Server({"https://api.github.com/repos/SandBar-developer/VIctory-SandBar/releases/latest": SHAPED_RELEASE})

        def answer(request, timeout=None):
            if "VIctory-NVIDIA" in request.full_url:
                raise pin_runners.urllib.error.HTTPError(request.full_url, 451, "Unavailable For Legal Reasons", {}, None)
            return server(request, timeout)

        with tempfile.TemporaryDirectory() as d:
            source = write_catalog(d, blocked)
            out = io.StringIO()
            with mock.patch.object(pin_runners.urllib.request, "urlopen", answer), \
                 mock.patch.object(pin_runners, "fetch_text", return_value="ab" * 32 + "\n"), contextlib.redirect_stdout(out):
                self.assertEqual(pin_runners.main(["--file", str(source), "--write", "--api", "https://api.github.com"]), 0)
            self.assertIn("skip victory-nvidia: api.github.com answered HTTP 451", out.getvalue())
            self.assertIn("bump sandbar: v0.3.0 -> v0.4.0", out.getvalue())


    def run_blocked(self, failure) -> tuple[str, int | None]:
        blocked = catalog(NV, SB)
        server = Server({"https://api.github.com/repos/SandBar-developer/VIctory-SandBar/releases/latest": SHAPED_RELEASE})

        def answer(request, timeout=None):
            if "VIctory-NVIDIA" in request.full_url:
                return failure(request)
            return server(request, timeout)

        with tempfile.TemporaryDirectory() as d:
            source = write_catalog(d, blocked)
            out = io.StringIO()
            with mock.patch.object(pin_runners.urllib.request, "urlopen", answer), \
                 mock.patch.object(pin_runners, "fetch_text", return_value="ab" * 32 + "\n"), contextlib.redirect_stdout(out):
                code = pin_runners.main(["--file", str(source), "--api", "https://api.github.com"])
            return out.getvalue(), code

    def test_an_answer_that_is_not_a_release_skips_that_runner_only(self):
        def html(request):
            answer = mock.MagicMock()
            answer.__enter__.return_value.read.return_value = b"<html>checking your browser</html>"
            return answer

        def stalls(request):
            answer = mock.MagicMock()
            answer.__enter__.return_value.read.side_effect = TimeoutError("timed out")
            return answer

        def listed(request):
            answer = mock.MagicMock()
            answer.__enter__.return_value.read.return_value = b"[]"
            return answer

        for failure in (html, stalls, listed):
            out, code = self.run_blocked(failure)
            self.assertEqual(code, 0, failure.__name__)
            self.assertIn("skip victory-nvidia:", out, failure.__name__)
            self.assertIn("bump sandbar: v0.3.0 -> v0.4.0", out, failure.__name__)

    def test_a_bad_token_or_a_rate_limit_ends_the_run(self):
        for status in (401, 403, 429):
            def refuse(request, status=status):
                raise pin_runners.urllib.error.HTTPError(request.full_url, status, "No", {}, None)
            with self.assertRaises(pin_runners.urllib.error.HTTPError, msg=str(status)):
                self.run_blocked(refuse)


class Unhosted(unittest.TestCase):
    """Darner named its download by URL only, no repository: neither this script nor the launcher's
    update check ever looked for a newer Darner. Such a runner is named, not passed over silently."""

    def test_a_release_runner_without_a_repository_is_reported(self):
        unhosted = catalog({k: v for k, v in NV.items() if k != "repo"}, DEXNOM)
        self.assertEqual(pin_runners.unhosted(unhosted), ["victory-nvidia"])
        self.assertEqual(pin_runners.unhosted(SOURCE), [])
        self.assertEqual(pin_runners.unhosted(MIRRORED), [])
        replaced = catalog(dict(unhosted["runners"][0], replacedBy="darner"), DEXNOM)
        self.assertEqual(pin_runners.unhosted(replaced), [])
        with tempfile.TemporaryDirectory() as d:
            source = write_catalog(d, catalog(*unhosted["runners"], SB))
            out = io.StringIO()
            with mock.patch.object(pin_runners, "fetch_latest", return_value=None), contextlib.redirect_stdout(out):
                pin_runners.main(["--file", str(source)])
            self.assertIn("skip victory-nvidia: it names no repository", out.getvalue())


class RealCatalog(unittest.TestCase):
    def test_the_real_catalog_has_pins_and_a_rewrite_of_one_is_narrow(self):
        real = runner_catalog.load()
        pins = pin_runners.read_pins(real)
        self.assertTrue(pins)
        self.assertEqual(pin_runners.unhosted(real), [])
        pin = pins[0]
        updated = pin_runners.rewrite(real, [(pin, pin.tag + ".1", "ab" * 32)])
        self.assertTrue(narrow(real, updated))
        self.assertEqual(len(changed_lines(real, updated)), 2)


if __name__ == "__main__":
    unittest.main()

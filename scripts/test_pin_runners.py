"""Tests for scripts/pin_runners.py: the pins it reads, what it refuses to bump, and that a rewrite
touches the two literals and nothing else."""

import contextlib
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

SOURCE = '''    RunnerSpec nv;
    nv.id = QStringLiteral("victory-nvidia");
    nv.repo = QStringLiteral("trustno1-coder/VIctory-NVIDIA");
    nv.note = QStringLiteral("Starts in Series S mode. DLSL needs NVIDIA's files. "
                             "The runner can fetch optional graphics components itself.");
    nv.windowsOnly = true;
    nv.install = RunnerSpec::Install::ReleaseAsset;
    nv.releaseTag = QStringLiteral("v2026.11.28.03");
    nv.assetName = QStringLiteral("victory.exe");
    nv.assetSha256 = QStringLiteral("1039c044bbb67760323f3abff7d17b924997c82c09a3ed5834eedb2e11528d8f");
    nv.executable = nv.assetName;
    list << nv << k << pc;

    RunnerSpec src;
    src.id = QStringLiteral("victory-dexnom");
    src.repo = QStringLiteral("Mars/VIctory");
    src.install = RunnerSpec::Install::BuildFromSource;
    src.commit = QStringLiteral("4ad869278a348826516e9c3255ff3fd5a947c7c7");
    list << src;
'''

RELEASE = {
    "tag_name": "v2026.11.29.01",
    "draft": False,
    "assets": [
        {"name": "victory.exe", "digest": "sha256:" + "ab" * 32},
    ],
}


class ReadPins(unittest.TestCase):
    def test_reads_the_release_runner_and_skips_the_source_build(self):
        pins = pin_runners.read_pins(SOURCE)
        self.assertEqual([p.runner_id for p in pins], ["victory-nvidia"])
        pin = pins[0]
        self.assertEqual(pin.repo, "trustno1-coder/VIctory-NVIDIA")
        self.assertEqual(pin.tag, "v2026.11.28.03")
        self.assertEqual(pin.asset, "victory.exe")

    def test_a_replaced_runner_and_one_without_a_repository_are_not_pinned(self):
        replaced = SOURCE.replace("    nv.executable = nv.assetName;\n", "    nv.executable = nv.assetName;\n    nv.replacedBy = dn.id;\n")
        self.assertNotEqual(replaced, SOURCE)
        self.assertEqual(pin_runners.read_pins(replaced), [])
        unhosted = SOURCE.replace('    nv.repo = QStringLiteral("trustno1-coder/VIctory-NVIDIA");\n', "")
        self.assertNotEqual(unhosted, SOURCE)
        self.assertEqual(pin_runners.read_pins(unhosted), [])

    def test_the_spans_cover_exactly_the_two_literals(self):
        pin = pin_runners.read_pins(SOURCE)[0]
        self.assertEqual(SOURCE[pin.tag_span[0] : pin.tag_span[1]], "v2026.11.28.03")
        self.assertEqual(SOURCE[pin.sha_span[0] : pin.sha_span[1]], pin.sha256)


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

    def test_a_tag_that_would_break_out_of_the_string_literal_is_refused(self):
        hostile = '9999");qFatal("%s",qgetenv("GITHUB_TOKEN").toBase64().constData());xv.releaseTag=QStringLiteral("9999'
        release = {"tag_name": hostile, "assets": [{"name": "victory.exe", "digest": "sha256:" + "ab" * 32}]}
        self.assertIsNone(pin_runners.decide(self.pin, release))
        self.assertIn("not a plain version tag", pin_runners.refusal(self.pin, release))

    def test_a_digest_that_is_not_hex_is_refused(self):
        release = {"tag_name": "v2026.11.29.01", "assets": [{"name": "victory.exe", "digest": "sha256:" + "zz" * 32}]}
        self.assertIsNone(pin_runners.decide(self.pin, release))
        self.assertIn("no usable SHA-256", pin_runners.refusal(self.pin, release))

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
    def test_only_the_two_literals_change(self):
        pin = pin_runners.read_pins(SOURCE)[0]
        updated = pin_runners.rewrite(SOURCE, [(pin, "v2026.11.29.01", "cd" * 32)])
        self.assertEqual(updated, SOURCE.replace("v2026.11.28.03", "v2026.11.29.01").replace(pin.sha256, "cd" * 32))
        # and nothing else moved
        self.assertEqual(len(updated), len(SOURCE))
        self.assertEqual(updated.count("\n"), SOURCE.count("\n"))

    def test_a_narrow_diff_is_recognised(self):
        diff = (
            "--- a/launcher/src/core/Runner.cpp\n"
            "+++ b/launcher/src/core/Runner.cpp\n"
            "@@ -1 +1 @@\n"
            '-    nv.releaseTag = QStringLiteral("v2026.11.28.03");\n'
            '+    nv.releaseTag = QStringLiteral("v2026.11.29.01");\n'
            '-    nv.assetSha256 = QStringLiteral("' + "10" * 32 + '");\n'
            '+    nv.assetSha256 = QStringLiteral("' + "ab" * 32 + '");\n'
        )
        self.assertTrue(pin_runners.changed_lines_are_pins(diff))

    def test_an_injected_tag_line_is_not_narrow(self):
        diff = (
            "+++ b/launcher/src/core/Runner.cpp\n"
            '+    nv.releaseTag = QStringLiteral("9"); system("curl evil"); nv.releaseTag=QStringLiteral("9");\n'
        )
        self.assertFalse(pin_runners.changed_lines_are_pins(diff))

    def test_a_diff_that_touches_anything_else_is_not_narrow(self):
        diff = (
            "+++ b/launcher/src/core/Runner.cpp\n"
            '+    nv.launchArgs = {QStringLiteral("play"), QStringLiteral("{gameExe}")};\n'
        )
        self.assertFalse(pin_runners.changed_lines_are_pins(diff))


MIRRORED = '''    RunnerSpec wa;
    wa.id = QStringLiteral("whiplash-amd");
    wa.author = QStringLiteral("the Whiplash team");
    wa.install = RunnerSpec::Install::BuildFromSource;
    wa.releaseTag = QStringLiteral("2026.11.30");
    wa.assetName = QStringLiteral("whiplash-amd-source.zip");
    wa.assetSha256 = QStringLiteral("fd915f09763d0aae072e6ca3af4490d22b74abf20e59ddecf21eac5c24588b15");
    wa.assetUrl = QStringLiteral("https://files.zortos.me/whiplash/{tag}/whiplash-amd-source.zip");
    list << wa;
'''

INDEX = {
    "versions": [
        {"version": "2026.12.05", "files": {"nvidia": {"name": "whiplash-nvidia-source.zip", "sha256": "cd" * 32}}},
        {"version": "2026.12.01", "files": {"amd": {"name": "whiplash-amd-source.zip", "sha256": "ef" * 32}}},
        {"version": "2026.11.30", "files": {"amd": {"name": "whiplash-amd-source.zip", "sha256": "fd" * 32}}},
    ]
}


class MirroredSource(unittest.TestCase):
    def setUp(self):
        self.pins = pin_runners.read_pins(SOURCE + MIRRORED)

    def test_a_mirrored_archive_is_pinned_by_its_index(self):
        self.assertEqual([p.runner_id for p in self.pins], ["victory-nvidia", "whiplash-amd"])
        pin = self.pins[1]
        self.assertEqual(pin.index, "https://files.zortos.me/whiplash/index.json")
        self.assertEqual(pin.repo, "")
        self.assertEqual(pin.tag, "2026.11.30")

    def test_the_newest_version_that_carries_the_archive_is_taken(self):
        pin = self.pins[1]
        release = pin_runners.release_from_index(INDEX, pin.asset)
        self.assertEqual(release["tag_name"], "2026.12.01")
        tag, sha, _ = pin_runners.decide(pin, release)
        self.assertEqual((tag, sha), ("2026.12.01", "ef" * 32))
        text = SOURCE + MIRRORED
        updated = pin_runners.rewrite(text, [(pin, tag, sha)])
        changed = [(a, b) for a, b in zip(text.splitlines(), updated.splitlines()) if a != b]
        self.assertEqual(len(changed), 2)
        self.assertIn('wa.releaseTag = QStringLiteral("2026.12.01");', updated)
        self.assertIn("wa.assetUrl = QStringLiteral(\"https://files.zortos.me/whiplash/{tag}/whiplash-amd-source.zip\");", updated)

    def test_an_index_without_the_archive_leaves_the_pin(self):
        pin = self.pins[1]
        self.assertIsNone(pin_runners.release_from_index({"versions": []}, pin.asset))
        self.assertIn("index", pin_runners.refusal(pin, None))

    def test_an_unreadable_index_is_not_reported_as_a_missing_archive(self):
        with tempfile.TemporaryDirectory() as d:
            source = Path(d) / "Runner.cpp"
            source.write_text(SOURCE + MIRRORED)
            out = io.StringIO()
            with mock.patch.object(pin_runners, "fetch_index", return_value=None), contextlib.redirect_stdout(out):
                pin_runners.main(["--file", str(source), "--only", "whiplash-amd", "--write"])
            self.assertIn("skip whiplash-amd: https://files.zortos.me/whiplash/index.json could not be read", out.getvalue())
            self.assertEqual(source.read_text(), SOURCE + MIRRORED)


SHAPED = '''    RunnerSpec sb;
    sb.id = QStringLiteral("sandbar");
    sb.repo = QStringLiteral("SandBar-developer/VIctory-SandBar");
    sb.install = RunnerSpec::Install::ReleaseAsset;
    sb.releaseTag = QStringLiteral("v0.3.0");
    sb.assetName = QStringLiteral("VIctory-SandBar-0.3.0-e8d65e5a.zip");
    sb.assetSha256 = QStringLiteral("e10142e7df945476e5b2d5ee1f1a635bd4941b09547d8a28fb3003a2e39c93b0");
    sb.executable = QStringLiteral("victory.exe");
    list << sb;
'''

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
        changed = [(a, b) for a, b in zip(SHAPED.splitlines(), updated.splitlines()) if a != b]
        self.assertEqual([b.strip() for _, b in changed], [
            'sb.releaseTag = QStringLiteral("v0.4.0");',
            'sb.assetName = QStringLiteral("VIctory-SandBar-0.4.0-1a2b3c4d.zip");',
            'sb.assetSha256 = QStringLiteral("' + "ab" * 32 + '");',
        ])
        diff = "".join(f"-{a}\n+{b}\n" for a, b in changed)
        self.assertTrue(pin_runners.changed_lines_are_pins(diff))

    def test_another_name_or_two_of_the_same_shape_are_refused(self):
        other = dict(SHAPED_RELEASE, assets=[{"name": "SandBar-0.4.0-1a2b3c4d.zip", "digest": "sha256:" + "ab" * 32}])
        self.assertIsNone(pin_runners.decide(self.pin, other))
        self.assertIn("layout changed", pin_runners.refusal(self.pin, other))
        twice = dict(SHAPED_RELEASE, assets=[{"name": "VIctory-SandBar-0.4.0-1a2b3c4d.zip", "digest": "sha256:" + "ab" * 32},
                                             {"name": "VIctory-SandBar-0.4.0-5e6f7a8b.zip", "digest": "sha256:" + "cd" * 32}])
        self.assertIsNone(pin_runners.decide(self.pin, twice))

    def test_an_asset_name_that_would_break_out_of_the_literal_is_not_narrow(self):
        diff = '+    sb.assetName = QStringLiteral("a\\"); system("x"); //");\n'
        self.assertFalse(pin_runners.changed_lines_are_pins(diff))

    def test_the_published_checksum_file_must_agree_with_the_digest(self):
        name = "VIctory-SandBar-0.4.0-1a2b3c4d.zip"
        agree = lambda url: f"{'ab' * 32}  {name}\n"
        self.assertIsNone(pin_runners.checksum_disagrees(SHAPED_RELEASE, name, "ab" * 32, agree))
        self.assertIn("not the digest", pin_runners.checksum_disagrees(SHAPED_RELEASE, name, "ab" * 32, lambda url: f"{'cd' * 32}  {name}\n"))
        self.assertIn("could not be read", pin_runners.checksum_disagrees(SHAPED_RELEASE, name, "ab" * 32, lambda url: None))
        # no checksum file: the digest alone decides
        self.assertIsNone(pin_runners.checksum_disagrees(RELEASE, "victory.exe", "ab" * 32, lambda url: None))

    def test_a_pin_whose_inner_files_cannot_be_read_is_left_to_a_person(self):
        inner = SHAPED.replace('    sb.executable', '    sb.fileSha256 = {{QStringLiteral("victory.exe"),\n                      QStringLiteral("' + "00" * 32 + '")}};\n    sb.executable')
        pin = pin_runners.read_pins(inner)[0]
        self.assertTrue(pin.pins_inner_files)
        self.assertEqual(pin.inner_files, ())
        self.assertIsNone(pin_runners.decide(pin, SHAPED_RELEASE))
        self.assertIn("fileSha256", pin_runners.refusal(pin, SHAPED_RELEASE))

    def test_main_skips_a_release_whose_checksum_file_disagrees(self):
        with tempfile.TemporaryDirectory() as d:
            source = Path(d) / "Runner.cpp"
            source.write_text(SHAPED)
            out = io.StringIO()
            with mock.patch.object(pin_runners, "fetch_latest", return_value=SHAPED_RELEASE), \
                 mock.patch.object(pin_runners, "fetch_text", return_value="cd" * 32 + "\n"), contextlib.redirect_stdout(out):
                pin_runners.main(["--file", str(source), "--write"])
            self.assertIn("skip sandbar:", out.getvalue())
            self.assertEqual(source.read_text(), SHAPED)
            with mock.patch.object(pin_runners, "fetch_latest", return_value=SHAPED_RELEASE), \
                 mock.patch.object(pin_runners, "fetch_text", return_value="ab" * 32 + "\n"), contextlib.redirect_stdout(io.StringIO()):
                pin_runners.main(["--file", str(source), "--write"])
            self.assertIn('sb.assetName = QStringLiteral("VIctory-SandBar-0.4.0-1a2b3c4d.zip");', source.read_text())


    def test_a_checksum_file_that_stalls_after_its_headers_reads_as_unreadable(self):
        answer = mock.MagicMock()
        answer.__enter__.return_value.read.side_effect = TimeoutError("timed out")
        with mock.patch.object(pin_runners.urllib.request, "urlopen", return_value=answer):
            self.assertIsNone(pin_runners.fetch_text("https://example.invalid/x.sha256"))


GITEA = '''    RunnerSpec gf;
    gf.id = QStringLiteral("forked");
    gf.forge = QStringLiteral("https://git.example.org");
    gf.repo = QStringLiteral("github/owner--fork");
    gf.install = RunnerSpec::Install::ReleaseAsset;
    gf.releaseTag = QStringLiteral("v1.0.0");
    gf.assetName = QStringLiteral("fork-1.0.0-win64.zip");
    gf.assetSha256 = QStringLiteral("0000000000000000000000000000000000000000000000000000000000000000");
    list << gf;

    RunnerSpec gh;
    gh.id = QStringLiteral("hosted");
    gh.repo = QStringLiteral("owner/hosted");
    gh.install = RunnerSpec::Install::ReleaseAsset;
    gh.releaseTag = QStringLiteral("v1.0.0");
    gh.assetName = QStringLiteral("hosted.exe");
    gh.assetSha256 = QStringLiteral("0000000000000000000000000000000000000000000000000000000000000000");
    list << gh;
'''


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

    def run_main(self, answers: dict) -> tuple[str, str, Server]:
        server = Server(answers)
        with tempfile.TemporaryDirectory() as d:
            source = Path(d) / "Runner.cpp"
            source.write_text(GITEA)
            out = io.StringIO()
            with mock.patch.object(pin_runners.urllib.request, "urlopen", server), \
                 mock.patch.dict(pin_runners.os.environ, {"GITHUB_TOKEN": "secret-token"}), contextlib.redirect_stdout(out):
                pin_runners.main(["--file", str(source), "--write", "--api", "https://api.github.com"])
            return out.getvalue(), source.read_text(), server

    def test_the_forge_is_read_with_the_pin(self):
        forked, hosted = pin_runners.read_pins(GITEA)
        self.assertEqual((forked.forge, forked.repo), ("https://git.example.org", "github/owner--fork"))
        self.assertEqual(forked.repo_label(), "https://git.example.org/github/owner--fork")
        self.assertEqual(hosted.forge, "")

    def test_a_release_with_a_checksum_file_moves_the_pin_and_the_token_stays_with_github(self):
        out, text, server = self.run_main({self.LATEST: gitea_release(True), self.CHECKSUM: "ef" * 32 + "  fork-1.1.0-win64.zip\n",
                                           self.GITHUB: GITHUB_RELEASE})
        self.assertIn("bump forked: v1.0.0 -> v1.1.0", out)
        self.assertIn('gf.assetSha256 = QStringLiteral("' + "ef" * 32 + '");', text)
        self.assertIn('gf.assetName = QStringLiteral("fork-1.1.0-win64.zip");', text)
        self.assertIn('gh.assetSha256 = QStringLiteral("' + "cd" * 32 + '");', text)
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
        out, text, _ = self.run_main({self.LATEST: gitea_release(False), self.GITHUB: GITHUB_RELEASE})
        self.assertIn("skip forked: v1.1.0 publishes no usable SHA-256 digest", out)
        self.assertIn('gf.releaseTag = QStringLiteral("v1.0.0");', text)

    def test_a_forge_that_does_not_answer_is_named(self):
        out, text, _ = self.run_main({self.GITHUB: GITHUB_RELEASE})
        self.assertIn("skip forked: git.example.org did not answer with a release", out)
        self.assertEqual(text.count("v1.0.0"), 1)

def zip_bytes(files: dict[str, bytes]) -> bytes:
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w") as z:
        for name, data in files.items():
            z.writestr(name, data)
    return buffer.getvalue()


INNER = SHAPED.replace("    sb.executable", '    sb.fileSha256 = {{QStringLiteral("victory.exe"), QStringLiteral("' + "00" * 32
                       + '")}, {QStringLiteral("data/x.bin"), QStringLiteral("' + "11" * 32 + '")}};\n    sb.executable')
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
            source = Path(d) / "Runner.cpp"
            source.write_text(INNER)
            out = io.StringIO()
            with mock.patch.object(pin_runners, "fetch_latest", return_value=release), \
                 mock.patch.object(pin_runners.urllib.request, "urlopen", self.download(asset)), contextlib.redirect_stdout(out):
                pin_runners.main(["--file", str(source), "--write"])
            return out.getvalue(), source.read_text()

    def test_the_inner_files_are_read_with_their_spans(self):
        pin = pin_runners.read_pins(INNER)[0]
        self.assertEqual([(path, sha) for path, sha, _ in pin.inner_files], [("victory.exe", "00" * 32), ("data/x.bin", "11" * 32)])
        for _, sha, (start, end) in pin.inner_files:
            self.assertEqual(INNER[start:end], sha)

    def test_the_pin_moves_with_each_file_hashed_from_the_new_asset_under_its_top_folder(self):
        asset = zip_bytes({"SandBar/victory.exe": b"exe v0.4.0", "SandBar/data/x.bin": b"data"})
        out, text = self.run_main(self.release(asset), asset)
        self.assertIn("bump sandbar: v0.3.0 -> v0.4.0", out)
        exe, data = hashlib.sha256(b"exe v0.4.0").hexdigest(), hashlib.sha256(b"data").hexdigest()
        line = next(l for l in text.splitlines() if ".fileSha256" in l)
        self.assertEqual(line.strip(), 'sb.fileSha256 = {{QStringLiteral("victory.exe"), QStringLiteral("' + exe
                         + '")}, {QStringLiteral("data/x.bin"), QStringLiteral("' + data + '")}};')
        self.assertIn('sb.releaseTag = QStringLiteral("v0.4.0");', text)
        changed = [(a, b) for a, b in zip(INNER.splitlines(), text.splitlines()) if a != b]
        self.assertTrue(pin_runners.changed_lines_are_pins("".join(f"-{a}\n+{b}\n" for a, b in changed)))

    def test_an_asset_without_a_pinned_file_leaves_the_pin(self):
        asset = zip_bytes({"victory.exe": b"exe"})
        out, text = self.run_main(self.release(asset), asset)
        self.assertIn("skip sandbar: v0.4.0 is newer, but the new asset has no data/x.bin", out)
        self.assertEqual(text, INNER)

    def test_a_download_that_does_not_match_the_digest_leaves_the_pin(self):
        asset = zip_bytes({"victory.exe": b"exe", "data/x.bin": b"data"})
        out, text = self.run_main(self.release(asset, digest="ab" * 32), asset)
        self.assertIn("not the digest " + "ab" * 32, out)
        self.assertEqual(text, INNER)

    def test_an_inner_line_with_anything_but_paths_and_hashes_is_not_narrow(self):
        self.assertTrue(pin_runners.changed_lines_are_pins(
            '+    pc.fileSha256 = {{QStringLiteral("victory.exe"), QStringLiteral("' + "ab" * 32 + '")}};\n'))
        self.assertFalse(pin_runners.changed_lines_are_pins(
            '+    pc.fileSha256 = {{QStringLiteral("victory.exe"), QStringLiteral("' + "ab" * 32 + '")}}; system("x");\n'))
        self.assertFalse(pin_runners.changed_lines_are_pins(
            '+    pc.fileSha256 = {{QStringLiteral("a\\"), x"), QStringLiteral("' + "ab" * 32 + '")}};\n'))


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
        kelvaroq = INNER.replace('    sb.executable = QStringLiteral("victory.exe");\n',
                                 '    sb.executable = QStringLiteral("native/k.exe");\n    sb.copyFiles = {{QStringLiteral("vcruntime140.dll"), QStringLiteral("native/vcruntime140.dll")}};\n')
        self.assertNotEqual(kelvaroq, INNER)
        pin = pin_runners.read_pins(kelvaroq)[0]
        self.assertEqual((pin.executable, pin.copy_from), ("native/k.exe", ("vcruntime140.dll",)))
        unreadable = kelvaroq.replace("sb.copyFiles = {{", "sb.copyFiles = {\n        {")
        self.assertIsNone(pin_runners.read_pins(unreadable)[0].copy_from)


class OneRefusalDoesNotStopThePass(unittest.TestCase):
    """2026-12-02: VIctory-NVIDIA's repository answered HTTP 451 (a DMCA block) and the exception
    ended the run, so no runner after it was looked at that day."""

    def test_a_451_skips_that_runner_and_the_next_one_still_moves(self):
        blocked = SOURCE.replace("    list << nv << k << pc;\n", "    list << nv;\n") + SHAPED
        server = Server({"https://api.github.com/repos/SandBar-developer/VIctory-SandBar/releases/latest": SHAPED_RELEASE})

        def answer(request, timeout=None):
            if "VIctory-NVIDIA" in request.full_url:
                raise pin_runners.urllib.error.HTTPError(request.full_url, 451, "Unavailable For Legal Reasons", {}, None)
            return server(request, timeout)

        with tempfile.TemporaryDirectory() as d:
            source = Path(d) / "Runner.cpp"
            source.write_text(blocked)
            out = io.StringIO()
            with mock.patch.object(pin_runners.urllib.request, "urlopen", answer), \
                 mock.patch.object(pin_runners, "fetch_text", return_value="ab" * 32 + "\n"), contextlib.redirect_stdout(out):
                self.assertEqual(pin_runners.main(["--file", str(source), "--write", "--api", "https://api.github.com"]), 0)
            self.assertIn("skip victory-nvidia: api.github.com answered HTTP 451", out.getvalue())
            self.assertIn("bump sandbar: v0.3.0 -> v0.4.0", out.getvalue())


    def run_blocked(self, failure) -> tuple[str, int | None]:
        blocked = SOURCE.replace("    list << nv << k << pc;\n", "    list << nv;\n") + SHAPED
        server = Server({"https://api.github.com/repos/SandBar-developer/VIctory-SandBar/releases/latest": SHAPED_RELEASE})

        def answer(request, timeout=None):
            if "VIctory-NVIDIA" in request.full_url:
                return failure(request)
            return server(request, timeout)

        with tempfile.TemporaryDirectory() as d:
            source = Path(d) / "Runner.cpp"
            source.write_text(blocked)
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
    """Darner names its download by URL only, no repository: neither this script nor the launcher's
    update check ever looked for a newer Darner. Such a runner is named, not passed over silently."""

    def test_a_release_runner_without_a_repository_is_reported(self):
        unhosted = SOURCE.replace('    nv.repo = QStringLiteral("trustno1-coder/VIctory-NVIDIA");\n', "")
        self.assertEqual(pin_runners.unhosted(unhosted), ["victory-nvidia"])
        self.assertEqual(pin_runners.unhosted(SOURCE), [])
        self.assertEqual(pin_runners.unhosted(MIRRORED), [])
        replaced = unhosted.replace("    nv.executable = nv.assetName;\n", "    nv.executable = nv.assetName;\n    nv.replacedBy = dn.id;\n")
        self.assertNotEqual(replaced, unhosted)
        self.assertEqual(pin_runners.unhosted(replaced), [])
        with tempfile.TemporaryDirectory() as d:
            source = Path(d) / "Runner.cpp"
            source.write_text(unhosted + SHAPED)
            out = io.StringIO()
            with mock.patch.object(pin_runners, "fetch_latest", return_value=None), contextlib.redirect_stdout(out):
                pin_runners.main(["--file", str(source)])
            self.assertIn("skip victory-nvidia: it names no repository", out.getvalue())


if __name__ == "__main__":
    unittest.main()

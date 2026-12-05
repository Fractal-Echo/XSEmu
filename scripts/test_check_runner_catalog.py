"""Tests for scripts/check_runner_catalog.py: the real catalog passes, and each kind of broken entry is
refused with the runner it is in named."""

import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import check_runner_catalog  # noqa: E402
import runner_catalog  # noqa: E402

try:
    import jsonschema  # noqa: F401
    HAVE_JSONSCHEMA = True
except ImportError:
    HAVE_JSONSCHEMA = False

NEEDS_JSONSCHEMA = "jsonschema is not installed (CI installs it; locally: pip install jsonschema==4.23.0)"


def run(text: str) -> tuple[int, str]:
    """check_runner_catalog's exit code and output for a catalog file holding `text`."""
    with tempfile.TemporaryDirectory() as d:
        path = Path(d) / "catalog.json"
        path.write_text(text, encoding="utf-8")
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            code = check_runner_catalog.main([str(path)])
        return code, out.getvalue()


def edited(change) -> str:
    """The real catalog with `change` applied to it, in canonical form."""
    catalog = runner_catalog.load()
    change(catalog)
    return runner_catalog.dumps(catalog)


def runner(catalog: dict, runner_id: str) -> dict:
    return next(r for r in catalog["runners"] if r["id"] == runner_id)


@unittest.skipUnless(HAVE_JSONSCHEMA, NEEDS_JSONSCHEMA)
class Check(unittest.TestCase):
    def assertRefused(self, text: str, runner_id: str, words: str):
        code, out = run(text)
        self.assertEqual(code, 1, out)
        self.assertTrue(any(line.startswith(runner_id + ": ") and words in line for line in out.splitlines()), out)

    def test_the_real_catalog_passes(self):
        code, out = run(runner_catalog.CATALOG.read_text(encoding="utf-8"))
        self.assertEqual(code, 0, out)
        self.assertEqual(out, f"ok: {len(runner_catalog.load()['runners'])} runners\n")

    def test_a_duplicate_id_is_refused(self):
        def twice(catalog):
            catalog["runners"].append(dict(runner(catalog, "sandbar")))
        self.assertRefused(edited(twice), "sandbar", "more than one runner")

    def test_a_sha256_that_is_not_hex_is_refused(self):
        self.assertRefused(edited(lambda c: runner(c, "sandbar").update(assetSha256="zz" * 32)), "sandbar", "assetSha256")

    def test_a_sha256_inside_the_asset_that_is_too_short_is_refused(self):
        self.assertRefused(edited(lambda c: runner(c, "kelvaroq").update(fileSha256={"native/kelvaroq-engine.exe": "ab"})),
                           "kelvaroq", "fileSha256")

    def test_a_plain_http_url_is_refused(self):
        self.assertRefused(edited(lambda c: runner(c, "whiplash-amd").update(
            assetUrl="http://files.zortos.me/whiplash/{tag}/whiplash-amd-source.zip")), "whiplash-amd", "assetUrl")

    def test_an_asset_url_without_a_tag_is_fine(self):
        code, out = run(edited(lambda c: runner(c, "whiplash-amd").update(
            assetUrl="https://files.zortos.me/whiplash/2026.11.30/whiplash-amd-source.zip")))
        self.assertEqual(code, 0, out)

    def test_an_unknown_install_is_refused(self):
        self.assertRefused(edited(lambda c: runner(c, "sandbar").update(install="custom")), "sandbar", "install")

    def test_a_file_not_in_canonical_form_is_refused(self):
        code, out = run(json.dumps(runner_catalog.load(), indent=4) + "\n")
        self.assertEqual(code, 1, out)
        self.assertIn("canonical form", out)

    def test_replaced_by_a_runner_not_in_the_list_is_refused(self):
        self.assertRefused(edited(lambda c: runner(c, "victory-nvidia").update(replacedBy="nobody")), "victory-nvidia", "nobody")

    def test_carry_settings_from_a_runner_not_in_the_list_is_refused(self):
        self.assertRefused(edited(lambda c: runner(c, "darner")["carrySettings"][0].update(fromRunner="nobody")), "darner", "nobody")

    def test_a_path_the_launcher_writes_outside_the_runners_folders_is_refused(self):
        self.assertRefused(edited(lambda c: runner(c, "mandy").update(configFile="{runnerDir}/../../Startup/x.cmd")), "mandy", "configFile")
        self.assertRefused(edited(lambda c: runner(c, "sandbar").update(cacheDir="{gameDir}/cache")), "sandbar", "cacheDir")
        self.assertRefused(edited(lambda c: runner(c, "mandy")["configPaths"][0].update(value="C:/Windows", create=True)),
                           "mandy", "configPaths")
        self.assertRefused(edited(lambda c: runner(c, "mandy")["configPaths"][0].update(create=True)), "mandy", "configPaths")
        self.assertRefused(edited(lambda c: runner(c, "mandy")["configPaths"][0].update(key="x\n[run]")), "mandy", "configPaths")

    def test_broken_versions_never_name_the_pin_and_caches_to_clear_stay_in_the_runners_folders(self):
        self.assertRefused(edited(lambda c: runner(c, "larp")["brokenVersions"].append(runner(c, "larp")["releaseTag"])), "larp", "pinned version")
        self.assertRefused(edited(lambda c: runner(c, "larp").update(brokenVersions=[""])), "larp", "brokenVersions")
        self.assertRefused(edited(lambda c: runner(c, "larp")["clearOnVersionChange"].append("{runnerDir}/../NVIDIA/DXCache")),
                           "larp", "clearOnVersionChange")
        self.assertRefused(edited(lambda c: runner(c, "larp")["clearOnVersionChange"].append("C:/Users")), "larp", "clearOnVersionChange")
        self.assertRefused(edited(lambda c: runner(c, "larp")["clearOnVersionChange"].append("{runnerDir}/.")), "larp", "clearOnVersionChange")
        self.assertRefused(edited(lambda c: runner(c, "larp")["clearOnVersionChange"].append("{installDir}/")), "larp", "clearOnVersionChange")
        self.assertRefused(edited(lambda c: runner(c, "victory-nvidia").update(brokenVersions=["v0.0.1"])), "victory-nvidia", "replaced runner")

    def test_a_source_builds_pin_is_its_commit_not_a_tag_it_also_names(self):
        def both(catalog, broken):
            dexnom = runner(catalog, "victory-dexnom")
            dexnom.update(releaseTag="v9.9.9", brokenVersions=[broken(dexnom)])
        code, out = run(edited(lambda c: both(c, lambda r: "v9.9.9")))
        self.assertEqual(code, 0, out)
        self.assertRefused(edited(lambda c: both(c, lambda r: r["commit"][:7])), "victory-dexnom", "pinned version")

    def test_the_launchers_own_ids_are_refused(self):
        self.assertRefused(edited(lambda c: runner(c, "sandbar").update(id="xsemu")), "xsemu", "id")
        self.assertRefused(edited(lambda c: runner(c, "sandbar").update(id="custom-0123456789abcdef0123")), "custom-0123456789abcdef0123", "id")

    def test_a_release_runner_without_a_repo_is_refused_unless_it_is_replaced(self):
        def unhosted(catalog):
            del runner(catalog, "darner")["forge"], runner(catalog, "darner")["repo"]
        self.assertRefused(edited(unhosted), "darner", "must name a repo")
        def replaced(catalog):
            del runner(catalog, "victory-nvidia")["forge"], runner(catalog, "victory-nvidia")["repo"]
        code, out = run(edited(replaced))
        self.assertEqual(code, 0, out)

    def test_a_release_runner_without_a_repo_passes_when_a_mirror_index_lists_its_versions(self):
        def indexed(catalog):
            darner = runner(catalog, "darner")
            del darner["forge"], darner["repo"], darner["mirrors"]
            darner["assetUrl"] = "https://files.example.org/darner/{tag}/darner.exe"
        code, out = run(edited(indexed))
        self.assertEqual(code, 0, out)
        def fixed(catalog):
            indexed(catalog)
            runner(catalog, "darner")["assetUrl"] = "https://files.example.org/darner/v1/darner.exe"
        self.assertRefused(edited(fixed), "darner", "must name a repo")

    def test_arguments_after_a_switch_that_passes_the_separator_are_refused(self):
        def after(catalog):
            runner(catalog, "larp")["options"].append({"key": "late", "label": "Late", "on": False, "arguments": ["--late"]})
        self.assertRefused(edited(after), "larp", "passes \"--\"")
        def setting(catalog):
            runner(catalog, "larp")["settings"][0]["arguments"] = ["--fps", "{value}"]
        self.assertRefused(edited(setting), "larp", "passes \"--\"")
        def malformed(catalog):
            runner(catalog, "larp")["options"][0]["arguments"] = "--stream-budget"
            runner(catalog, "larp")["settings"] = "none"
        code, out = run(edited(malformed))
        self.assertEqual(code, 1, out)
        self.assertNotIn("Traceback", out)

    def test_a_mirror_is_checked_like_the_runners_own_home(self):
        def mirror(value):
            return lambda c: runner(c, "kelvaroq").__setitem__("mirrors", value)
        self.assertRefused(edited(mirror([{"forge": "http://git.example.org", "repo": "a/b"}])), "kelvaroq", "does not match")
        self.assertRefused(edited(mirror([{"repo": "not a repo"}])), "kelvaroq", "does not match")
        self.assertRefused(edited(mirror([{"forge": "https://git.example.org"}])), "kelvaroq", "mirrors/0")
        self.assertRefused(edited(mirror([{"repo": "a/b", "token": "x"}])), "kelvaroq", "Additional properties")
        self.assertRefused(edited(mirror([{"repo": "stellarr-studio/kelvaroq"}])), "kelvaroq", "the runner's own repository")
        twice = {"forge": "https://git.gtahub.st/", "repo": "github/fablinoo--kelvaroq"}
        self.assertRefused(edited(mirror([twice, dict(twice, forge="https://git.gtahub.st")])), "kelvaroq", "listed twice")
        code, out = run(edited(mirror([{"assetUrl": "https://files.example.org/{tag}/k.zip"}, {"repo": "someone/kelvaroq"}])))
        self.assertEqual(code, 0, out)
        # a wrong type is named by the schema, not a crash
        self.assertRefused(edited(mirror([{"repo": "a/b", "forge": 123}])), "kelvaroq", "is not of type")
        self.assertRefused(edited(mirror({"repo": "a/b"})), "kelvaroq", "is not of type")

    def test_a_file_that_is_not_json_is_named(self):
        code, out = run("{")
        self.assertEqual(code, 1)
        self.assertIn("not JSON", out)


class WithoutJsonschema(unittest.TestCase):
    def test_a_missing_jsonschema_is_said_and_never_passes(self):
        with mock.patch.dict(sys.modules, {"jsonschema": None}):
            code, out = run(runner_catalog.CATALOG.read_text(encoding="utf-8"))
        self.assertEqual(code, 2)
        self.assertIn("jsonschema is not installed", out)


if __name__ == "__main__":
    unittest.main()

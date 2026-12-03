"""Tests for wording_sweep.py, and the sweep itself as a check: nothing is left for it to list, and no
text people see in the launcher or the runner catalog holds the community mirror's host."""

from __future__ import annotations

import json
import sys
import unittest
from pathlib import Path
from urllib.parse import urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parent))

import wording_sweep  # noqa: E402

ROOT = wording_sweep.ROOT


def catalog() -> dict:
    return json.loads((ROOT / "runners" / "catalog.json").read_text(encoding="utf-8"))


def mirror_forges() -> list[str]:
    forges = [r["forge"] for r in catalog()["runners"] if r.get("forge")]
    return [f for f in forges if wording_sweep.MIRROR_HOST.search(f)]


class Sweep(unittest.TestCase):
    def test_the_repository_has_nothing_left_to_list(self) -> None:
        left = {rel: found.hits for rel, found in wording_sweep.sweep().items() if found.hits}
        self.assertEqual(left, {}, "rewrite these neutrally (python3 scripts/wording_sweep.py lists them)")

    def test_no_text_people_see_holds_the_mirrors_host(self) -> None:
        self.assertEqual(wording_sweep.user_visible_problems(), [])


class Rules(unittest.TestCase):
    def test_a_full_address_on_the_mirror_is_data_and_its_bare_host_is_not(self) -> None:
        forges = mirror_forges()
        self.assertTrue(forges, "the catalog still fetches from the community mirror")
        address = forges[0].rstrip("/") + "/owner/name"
        self.assertEqual(wording_sweep.user_visible_hits(f"from {address}."), [])
        self.assertTrue(wording_sweep.user_visible_hits(f"from {urlsplit(address).netloc}."))
        found = wording_sweep.scan_text(f"see {address} or {urlsplit(address).netloc}")
        self.assertEqual(found.hits, {})
        self.assertEqual(found.kept, {"URL": 1, "mirror hostname": 1})

    def test_plain_text_has_no_hits(self) -> None:
        found = wording_sweep.scan_text("A console title runs with a runner; see https://example.org/x.")
        self.assertEqual(found.hits, {})
        self.assertEqual(found.kept, {"URL": 1})

    def test_a_runners_interface_is_not_text(self) -> None:
        texts = wording_sweep.catalog_texts({"runners": [{"note": "n", "environment": ["A=1"], "options": [{"label": "l", "variable": "V"}]}]})
        self.assertEqual(texts, [("note", "n"), ("label", "l")])

    def test_cpp_string_literals(self) -> None:
        source = 'f(QStringLiteral("one"), "two \\"quoted\\"", \'c\'); // "comment"'
        self.assertEqual(wording_sweep.cpp_string_literals(source)[:2], ["one", 'two \\"quoted\\"'])
        self.assertEqual(wording_sweep.cpp_string_literals(source), ["one", 'two \\"quoted\\"'])
        raw = 'QRegularExpression(QStringLiteral(R"((?<![\\w.-])x(/[^\\s\'"<>]*)?)")); /* "skipped" */ u"after"_s;'
        self.assertEqual(wording_sweep.cpp_string_literals(raw), ['(?<![\\w.-])x(/[^\\s\'"<>]*)?', "after"])

    def test_prefixed_raw_strings_and_digit_separators(self) -> None:
        source = 'int n = 1\'000; f(u8R"x(a"b)x", LR"(c)"); g("d");'
        self.assertEqual(wording_sweep.cpp_string_literals(source), ['a"b', "c", "d"])

    def test_project_names_stay_in_addresses_but_not_in_what_people_see(self) -> None:
        name = next(r["name"] for r in catalog()["runners"] if r["id"] == "mandy")
        self.assertEqual(wording_sweep.display_name_hits(name), [])
        repo = next(r["repo"] for r in catalog()["runners"] if r["id"] == "mandy")
        self.assertEqual(wording_sweep.display_name_hits(f"https://github.com/{repo}"), [])
        self.assertTrue(wording_sweep.display_name_hits(repo))

    def test_the_table_lists_files_with_hits_or_kept_names(self) -> None:
        results = {"a.md": wording_sweep.FileHits(kept={"URL": 2}), "b.md": wording_sweep.FileHits(kept={"project name": 1})}
        table = wording_sweep.table(results)
        self.assertNotIn("a.md", table)
        self.assertIn("b.md", table)


if __name__ == "__main__":
    unittest.main()

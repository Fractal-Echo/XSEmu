#!/usr/bin/env python3
"""Takedown-risk wording sweep: lists every place the repository names the console title XSEmu was
first tried with, its publisher or studio, its characters and places, its identifiers, or uses
own-copy or release-state wording, and checks that none is left.

The words are kept ROT13-encoded below, so this file is not itself a hit.

What is data and stays: full URLs, the community mirror's hostname, a runner's environment variable
names, and the title identifiers the save code needs to find the title's save folders (only in the
files listed in IDENTIFIER_FILES). Each is counted as "kept" in the report but never fails, as are
project names, which the report lists so they can be decided on.

What people see is held to more: a runner catalog text or a string literal in launcher/src may not
hold the mirror's hostname either, only full URLs (USER_VISIBLE).

    python3 scripts/wording_sweep.py            # a Markdown table of what is left, by file
    python3 scripts/wording_sweep.py --check    # exit 1 if anything is left
"""

from __future__ import annotations

import argparse
import codecs
import json
import re
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def _decode(*patterns: str) -> re.Pattern[str]:
    return re.compile("|".join(f"(?:{codecs.decode(p, 'rot13')})" for p in patterns), re.IGNORECASE)


CATEGORIES: dict[str, re.Pattern[str]] = {
    "title name": _decode(r"tgn", r"tenaq\f*gursg", r"ivpr\f*pvgl", r"(?-v:\oIV\o)"),
    "publisher or studio": _decode(r"ebpxfgne", r"gnxr[\f-]*gjb"),
    "characters and places": _decode(r"\ownfba\o", r"\oyhpvn\o", r"tryyubea", r"xnyntn", r"tenffeviref", r"\onzoebfvn\o"),
    "own-copy wording": _decode(
        r"oevat\f+lbhe\f+bja",
        r"lbhe\f+bja\f+(?:qhzc|pbcl|tnzr|svyrf?)\o",
        r"\o(?:gvgyrf?|tnzrf?|pbc(?:l|vrf))\f+(?:gung\f+)?lbh\f+bja\o",
        r"hacnpxrq\f+lbhefrys",
    ),
    "release-state wording": _decode(
        r"\oyrnx(?:rq|f)?\f+(?:ohvyq|pbcl|tnzr|cnpxntr|qhzc)", r"cer-?eryrnfr\f+ohvyq", r"kobk\f+frevrf\f+ohvyq\f+bs"
    ),
    "title identifier": _decode(r"28872443q20n7", r"7952987n", r"\.ecs\o"),
}

URL = re.compile(r"https?://[^\s)\]\"'<>\x60]+")
MIRROR_HOST = _decode(r"(?:tvg\.)?tgnuho\.fg")
ENVIRONMENT_NAMES = _decode(r"IVPGBEL_XOZ_TGN")
PROJECT_NAMES = _decode(r"yrbavqn", r"(?-v:IVpgbel)")
USER_VISIBLE = _decode(r"tgn", r"tenaq\f*gursg")
# project names built from the title's terms: they stay in ids, repositories and URLs, but no runner
# name or other text people see uses them
DISPLAY_NAMES = _decode(r"(?-v:IVpgbel)", r"(?-v:Ivpgbel)(?![\j.])", r"(?-v:Yrbavqn)")
# the title's package identity name and title id, which the save code needs to find its save folders
TITLE_IDENTIFIERS = _decode(r"ebpxfgnetnzrfvap\.28872443q20n7", r"7952987n")

IDENTIFIER_FILES = {
    "launcher/src/core/SaveTransfer.cpp",
    "launcher/tests/tst_savespage.cpp",
    "launcher/tests/tst_savetransfer.cpp",
}

# runner catalog keys whose values are a runner's own interface (variable names, arguments), not text
CATALOG_DATA_KEYS = {"environment", "variable", "arguments", "args", "launchArgs", "clearEnvironment", "offArguments"}
# runner catalog keys the launcher shows people
CATALOG_SHOWN_KEYS = {
    "name", "author", "badge", "summary", "note", "disclaimer", "recommendWhy", "buildNote", "runtimeHint",
    "precacheNote", "nothingNote", "precacheMethod", "label", "description",
}


@dataclass
class FileHits:
    hits: dict[str, int] = field(default_factory=dict)
    kept: dict[str, int] = field(default_factory=dict)

    def add(self, into: dict[str, int], name: str, count: int) -> None:
        if count:
            into[name] = into.get(name, 0) + count


def _strip(pattern: re.Pattern[str], text: str) -> tuple[str, int]:
    return pattern.subn(" ", text)


def scan_text(text: str, identifiers_are_data: bool = False) -> FileHits:
    result = FileHits()
    if identifiers_are_data:
        text, identifiers = _strip(TITLE_IDENTIFIERS, text)
        result.add(result.kept, "title identifier", identifiers)
    text, urls = _strip(URL, text)
    result.add(result.kept, "URL", urls)
    text, hosts = _strip(MIRROR_HOST, text)
    result.add(result.kept, "mirror hostname", hosts)
    text, names = _strip(ENVIRONMENT_NAMES, text)
    result.add(result.kept, "environment variable name", names)
    result.add(result.kept, "project name", len(PROJECT_NAMES.findall(text)))
    for name, pattern in CATEGORIES.items():
        result.add(result.hits, name, len(pattern.findall(text)))
    return result


def tracked_files(root: Path = ROOT) -> list[str]:
    out = subprocess.run(["git", "ls-files", "-z"], cwd=root, check=True, capture_output=True).stdout
    return sorted(p for p in out.decode().split("\0") if p)


def read_text(path: Path) -> str | None:
    data = path.read_bytes()
    if b"\0" in data:
        return None
    return data.decode("utf-8", errors="replace")


def sweep(root: Path = ROOT, files: list[str] | None = None) -> dict[str, FileHits]:
    results: dict[str, FileHits] = {}
    for rel in files if files is not None else tracked_files(root):
        path = root / rel
        if not path.is_file():
            continue
        text = read_text(path)
        if text is None:
            continue
        found = scan_text(text, identifiers_are_data=rel in IDENTIFIER_FILES)
        if found.hits or found.kept:
            results[rel] = found
    return results


def user_visible_hits(text: str) -> list[str]:
    return USER_VISIBLE.findall(URL.sub(" ", text))


def display_name_hits(text: str) -> list[str]:
    return DISPLAY_NAMES.findall(URL.sub(" ", text))


def catalog_texts(catalog: object, key: str = "") -> list[tuple[str, str]]:
    if key in CATALOG_DATA_KEYS:
        return []
    if isinstance(catalog, dict):
        return [t for k, v in catalog.items() for t in catalog_texts(v, k)]
    if isinstance(catalog, list):
        return [t for v in catalog for t in catalog_texts(v, key)]
    return [(key, catalog)] if isinstance(catalog, str) else []


CPP_RAW_STRING = re.compile(r'(?:u8|u|U|L)?R"([^(\s]{0,16})\(')


def cpp_string_literals(source: str) -> list[str]:
    """The string literals of C++ source, raw strings included, with comments and char literals skipped."""
    out: list[str] = []
    i, n = 0, len(source)
    while i < n:
        if source.startswith("//", i):
            i = source.find("\n", i)
            i = n if i < 0 else i
        elif source.startswith("/*", i):
            i = source.find("*/", i + 2)
            i = n if i < 0 else i + 2
        elif (raw := CPP_RAW_STRING.match(source, i)) and (i == 0 or not (source[i - 1].isalnum() or source[i - 1] == "_")):
            close = ")" + raw.group(1) + '"'
            end = source.find(close, raw.end())
            end = n if end < 0 else end
            out.append(source[raw.end() : end])
            i = end + len(close)
        elif source[i] == "'" and i > 0 and source[i - 1] in "0123456789abcdefABCDEF" and i + 1 < n and source[i + 1].isalnum():
            i += 1  # a digit separator (1'000), not a char literal
        elif source[i] in "\"'":
            quote, j = source[i], i + 1
            while j < n and source[j] != quote and source[j] != "\n":
                j += 2 if source[j] == "\\" else 1
            if quote == '"':
                out.append(source[i + 1 : j])
            i = j + 1
        else:
            i += 1
    return out


def user_visible_problems(root: Path = ROOT) -> list[str]:
    problems = []
    catalog = json.loads((root / "runners" / "catalog.json").read_text(encoding="utf-8"))
    for key, text in catalog_texts(catalog):
        if user_visible_hits(text) or (key in CATALOG_SHOWN_KEYS and display_name_hits(text)):
            problems.append(f"runners/catalog.json: {key}: {text[:120]}")
    for path in sorted((root / "launcher" / "src").rglob("*")):
        if path.suffix not in {".cpp", ".h"}:
            continue
        for literal in cpp_string_literals(path.read_text(encoding="utf-8")):
            if user_visible_hits(literal) or display_name_hits(literal):
                problems.append(f"{path.relative_to(root).as_posix()}: \"{literal[:120]}\"")
    return problems


def table(results: dict[str, FileHits]) -> str:
    rows = ["| File | Hits | Kept as data |", "|---|---|---|"]
    for rel, found in results.items():
        if not found.hits and set(found.kept) <= {"URL"}:
            continue
        hits = ", ".join(f"{name} {count}" for name, count in found.hits.items()) or "0"
        kept = ", ".join(f"{name} {count}" for name, count in found.kept.items()) or ""
        rows.append(f"| \x60{rel}\x60 | {hits} | {kept} |")
    total = sum(sum(f.hits.values()) for f in results.values())
    rows.append(f"| **total** | {total} | |")
    return "\n".join(rows)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--check", action="store_true", help="exit 1 if any hit or user-visible problem is left")
    args = parser.parse_args()
    results = sweep()
    print(table(results))
    problems = user_visible_problems()
    for problem in problems:
        print(f"user-visible: {problem}")
    left = any(f.hits for f in results.values()) or problems
    return 1 if args.check and left else 0


if __name__ == "__main__":
    sys.exit(main())

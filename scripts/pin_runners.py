#!/usr/bin/env python3
"""Keep the launcher's pinned runner releases current.

A runner the launcher installs from a release (RunnerSpec::Install::ReleaseAsset) carries the tag,
the asset name and the asset's SHA-256 in launcher/src/core/Runner.cpp. That pin is what a fresh
install downloads, so a fork that publishes every day leaves it behind between launcher releases.

This script reads the pins out of Runner.cpp, asks each runner's GitHub repository for its newest
release, and moves the pin to it when, and only when, nothing else has to change:

  * the runner installs from a release asset, or from a mirrored source archive (below), not from
    a Git commit and not custom,
  * the newest release publishes a digest (`sha256:...`) for its asset,
  * the asset has the same file name the pin names (a renamed asset is a layout change to review),
  * the newest release is newer than the pin by version order.

A runner with no Git home is built from a source archive on a mirror (RunnerSpec::Install::
BuildFromSource with no commit, its assetUrl a literal with {tag} in it, such as Whiplash on
files.zortos.me). Its newest release is read from the index.json beside the {tag} folders, which
scripts/whiplash_mirror.py writes: the newest version that carries the pinned archive name, with that
archive's SHA-256, under the same rules.

Every other case is reported with its reason and left alone. Rewriting touches exactly two lines
per runner, the releaseTag and the assetSha256 assignments, and nothing else in the file.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path

RUNNER_SOURCE = Path(__file__).resolve().parent.parent / "launcher" / "src" / "core" / "Runner.cpp"

# `RunnerSpec nv;` starts a block; the assignments below it are the fields, one per line.
SPEC_START = re.compile(r"^\s*RunnerSpec\s+(\w+)\s*;\s*$")
FIELD = re.compile(r'^\s*(\w+)\.(\w+)\s*=\s*(.+);\s*$')
INSTALL_RELEASE = "RunnerSpec::Install::ReleaseAsset"
INSTALL_SOURCE = "RunnerSpec::Install::BuildFromSource"
# A tag is spliced into a C++ string literal, so only characters that cannot end it are accepted:
# a tag holding a quote, a backslash or a newline would turn the new pin into code the next build runs.
TAG = re.compile(r"^[0-9A-Za-z][0-9A-Za-z._+-]{0,63}$")
SHA256 = re.compile(r"^[0-9a-f]{64}$")


@dataclass
class Pin:
    runner_id: str
    repo: str
    tag: str
    asset: str
    sha256: str
    install: str
    tag_span: tuple[int, int]
    sha_span: tuple[int, int]
    index: str = ""  # a mirrored source archive's index.json; empty: the GitHub repository's releases

    def describe(self) -> str:
        return f"{self.runner_id} ({self.index or self.repo}) {self.tag} {self.asset}"


def _string_literal(value: str) -> str | None:
    match = re.fullmatch(r'QStringLiteral\("([^"]*)"\)', value.strip())
    return match.group(1) if match else None


def read_pins(text: str) -> list[Pin]:
    """Every runner the source pins to a release, with the spans to rewrite."""
    pins: list[Pin] = []
    fields: dict[str, dict[str, str]] = {}
    spans: dict[str, dict[str, tuple[int, int]]] = {}
    current: str | None = None
    offset = 0
    for line in text.splitlines(keepends=True):
        start = offset
        offset += len(line)
        started = SPEC_START.match(line)
        if started:
            current = started.group(1)
            fields[current] = {}
            spans[current] = {}
            continue
        if current is None:
            continue
        if line.lstrip().startswith("list <<"):
            current = None
            continue
        field = FIELD.match(line)
        if not field:
            # a continued string, a comment or a blank line inside the block
            continue
        name, key, value = field.groups()
        if name != current:
            continue
        literal = _string_literal(value)
        if literal is not None:
            fields[current][key] = literal
            if key in ("releaseTag", "assetSha256"):
                # the span of the string between its quotes
                quote = line.index('"', line.index(value)) + 1
                spans[current][key] = (start + quote, start + quote + len(literal))
        else:
            fields[current][key] = value.strip()
    for name, values in fields.items():
        index = ""
        if values.get("install") == INSTALL_SOURCE and not values.get("commit") and "{tag}" in values.get("assetUrl", ""):
            url = values["assetUrl"]
            index = url[: url.index("{tag}")] + "index.json"
        elif values.get("install") != INSTALL_RELEASE or not values.get("repo") or values.get("replacedBy"):
            continue
        if not values.get("releaseTag") or not values.get("assetSha256"):
            continue
        pins.append(
            Pin(
                runner_id=values.get("id", name),
                repo=values.get("repo", ""),
                tag=values["releaseTag"],
                asset=values.get("assetName", ""),
                sha256=values["assetSha256"],
                install=values["install"],
                tag_span=spans[name]["releaseTag"],
                sha_span=spans[name]["assetSha256"],
                index=index,
            )
        )
    return pins


VERSION = re.compile(r"^[vV]?(\d+(?:\.\d+)*)(?:-([0-9A-Za-z.-]+))?$")


def numeric_parts(version: str) -> list[int]:
    return [int(part) for part in re.findall(r"\d+", version)]


def parse_version(version: str) -> tuple[list[int], list[str]] | None:
    match = VERSION.fullmatch(version.strip())
    if not match:
        return None
    numbers = [int(part) for part in match.group(1).split(".")]
    prerelease = match.group(2).split(".") if match.group(2) else []
    return numbers, prerelease


def compare(a: tuple[list[int], list[str]], b: tuple[list[int], list[str]]) -> int:
    """The launcher's ReleaseVersion order: numbers, then a release above its own pre-releases."""
    (left, left_pre), (right, right_pre) = a, b
    width = max(len(left), len(right))
    left = left + [0] * (width - len(left))
    right = right + [0] * (width - len(right))
    if left != right:
        return 1 if left > right else -1
    if not left_pre and not right_pre:
        return 0
    if not left_pre:
        return 1
    if not right_pre:
        return -1
    for x, y in zip(left_pre, right_pre):
        if x == y:
            continue
        x_number, y_number = x.isdigit(), y.isdigit()
        if x_number and y_number:
            return 1 if int(x) > int(y) else -1
        if x_number:
            return -1
        if y_number:
            return 1
        return 1 if x > y else -1
    if len(left_pre) != len(right_pre):
        return 1 if len(left_pre) > len(right_pre) else -1
    return 0


def is_newer(candidate: str, installed: str) -> bool:
    """The same order the launcher uses (`RunnerUpdate::isNewerTag`): a parsed version compares by
    `compare` (so 0.1.0 is above 0.1.0-pre.2), else by numeric components in order."""
    a, b = parse_version(candidate), parse_version(installed)
    if a is not None and b is not None:
        return compare(a, b) > 0
    pa, pb = numeric_parts(candidate), numeric_parts(installed)
    if not pa or not pb:
        return False
    for left, right in zip(pa, pb):
        if left != right:
            return left > right
    return len(pa) > len(pb)


def decide(pin: Pin, release: dict | None) -> tuple[str, str, str] | None:
    """(new tag, new digest, why) when the pin should move, else None with the reason in check()."""
    if release is None:
        return None
    tag = str(release.get("tag_name", "")).strip()
    if not tag or release.get("draft") or not is_newer(tag, pin.tag):
        return None
    assets = release.get("assets") or []
    matching = [a for a in assets if a.get("name") == pin.asset]
    if not matching:
        return None
    if not TAG.fullmatch(tag):
        return None
    digest = str(matching[0].get("digest") or "")
    if not digest.startswith("sha256:"):
        return None
    sha = digest[len("sha256:") :].strip().lower()
    if not SHA256.fullmatch(sha):
        return None
    return tag, sha, f"{tag} is newer than {pin.tag}"


def refusal(pin: Pin, release: dict | None) -> str | None:
    """Why this runner is left alone, when it is worth saying."""
    if release is None:
        return "the index did not list the archive" if pin.index else "GitHub did not answer with a release"
    tag = str(release.get("tag_name", "")).strip()
    if not tag or not is_newer(tag, pin.tag):
        return None
    if not TAG.fullmatch(tag):
        return f"{tag!r} is not a plain version tag, so it is never written into the source"
    assets = release.get("assets") or []
    matching = [a for a in assets if a.get("name") == pin.asset]
    if not matching:
        names = ", ".join(str(a.get("name")) for a in assets) or "none"
        return f"{tag} has no {pin.asset} (assets: {names}): the layout changed, review it"
    digest = str(matching[0].get("digest") or "")
    if not digest.startswith("sha256:") or not SHA256.fullmatch(digest[len("sha256:") :].strip().lower()):
        return f"{tag} publishes no usable SHA-256 digest, so it cannot be verified"
    return None


def rewrite(text: str, moves: list[tuple[Pin, str, str]]) -> str:
    """Replace each pin's tag and digest in place, highest offsets first."""
    edits: list[tuple[int, int, str]] = []
    for pin, tag, sha in moves:
        edits.append((pin.tag_span[0], pin.tag_span[1], tag))
        edits.append((pin.sha_span[0], pin.sha_span[1], sha))
    for start, end, value in sorted(edits, reverse=True):
        text = text[:start] + value + text[end:]
    return text


def changed_lines_are_pins(diff: str) -> bool:
    """Every added or removed line is a releaseTag or assetSha256 assignment, and nothing else."""
    allowed = re.compile(r'^[+-]\s*\w+\.(releaseTag|assetSha256)\s*=\s*QStringLiteral\("[^"]*"\);$')
    for line in diff.splitlines():
        if line.startswith(("+++", "---", "@@", "diff ", "index ")):
            continue
        if not line:
            continue
        if not allowed.match(line):
            return False
    return True


def fetch_latest(repo: str, api: str, token: str | None) -> dict | None:
    url = f"{api.rstrip('/')}/repos/{repo}/releases/latest"
    request = urllib.request.Request(url)
    request.add_header("Accept", "application/vnd.github+json")
    request.add_header("User-Agent", "xsemu-pin-runners")
    if token:
        request.add_header("Authorization", f"BEARER {token}")
    try:
        with urllib.request.urlopen(request, timeout=30) as answer:
            return json.loads(answer.read().decode("utf-8"))
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return None
        raise
    except urllib.error.URLError:
        return None


def release_from_index(index: dict, asset: str) -> dict | None:
    """The newest version of a mirror's index.json that carries this archive, as a GitHub release."""
    for version in index.get("versions") or []:
        for entry in (version.get("files") or {}).values():
            if entry.get("name") == asset:
                return {"tag_name": str(version.get("version", "")), "draft": False,
                        "assets": [{"name": asset, "digest": "sha256:" + str(entry.get("sha256", ""))}]}
    return None


def fetch_index(url: str) -> dict | None:
    request = urllib.request.Request(url)
    request.add_header("User-Agent", "xsemu-pin-runners")
    try:
        with urllib.request.urlopen(request, timeout=30) as answer:
            return json.loads(answer.read().decode("utf-8"))
    except (urllib.error.URLError, ValueError):
        return None


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Move the launcher's runner pins to their newest release.")
    parser.add_argument("--file", type=Path, default=RUNNER_SOURCE, help="the Runner.cpp to read and rewrite")
    parser.add_argument("--api", default=os.environ.get("GITHUB_API_URL", "https://api.github.com"))
    parser.add_argument("--write", action="store_true", help="rewrite the file instead of only reporting")
    parser.add_argument("--only", action="append", default=None, help="restrict to this runner id (repeatable)")
    parser.add_argument("--report", type=Path, default=None, help="write the bumps as JSON here")
    parser.add_argument("--verify-diff", type=Path, default=None,
                        help="read a unified diff and exit 0 only when every changed line is a pin")
    args = parser.parse_args(argv)

    if args.verify_diff is not None:
        narrow = changed_lines_are_pins(args.verify_diff.read_text(encoding="utf-8"))
        print("narrow" if narrow else "wide")
        return 0 if narrow else 1

    text = args.file.read_text(encoding="utf-8")
    pins = read_pins(text)
    if not pins:
        print("no pinned runners found; nothing to do")
        return 1

    token = os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN")
    moves: list[tuple[Pin, str, str]] = []
    for pin in pins:
        if args.only and pin.runner_id not in args.only:
            continue
        if pin.index:
            index = fetch_index(pin.index)
            if index is None:
                print(f"skip {pin.runner_id}: {pin.index} could not be read")
                continue
            release = release_from_index(index, pin.asset)
        else:
            release = fetch_latest(pin.repo, args.api, token)
        decided = decide(pin, release)
        if decided is None:
            reason = refusal(pin, release)
            if reason:
                print(f"skip {pin.runner_id}: {reason}")
            else:
                print(f"keep {pin.runner_id}: {pin.tag} is current")
            continue
        tag, sha, why = decided
        print(f"bump {pin.runner_id}: {pin.tag} -> {tag} ({why})")
        moves.append((pin, tag, sha))

    if args.report is not None:
        args.report.write_text(
            json.dumps([{"id": pin.runner_id, "repo": pin.repo or pin.index, "from": pin.tag, "to": tag, "sha256": sha}
                        for pin, tag, sha in moves], indent=1),
            encoding="utf-8",
        )

    if not moves:
        print("nothing to bump")
        return 0
    updated = rewrite(text, moves)
    if args.write:
        args.file.write_text(updated, encoding="utf-8")
        print(f"wrote {len(moves)} pin(s) to {args.file}")
    else:
        print("dry run: pass --write to apply")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

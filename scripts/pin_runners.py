#!/usr/bin/env python3
"""Keep the launcher's pinned runner releases current.

A runner the launcher installs from a release (RunnerSpec::Install::ReleaseAsset) carries the tag,
the asset name and the asset's SHA-256 in launcher/src/core/Runner.cpp. That pin is what a fresh
install downloads, so a fork that publishes every day leaves it behind between launcher releases.

This script reads the pins out of Runner.cpp, asks each runner's repository for its newest release
(on GitHub, or on the Gitea or Forgejo forge the runner's `forge` names, through <forge>/api/v1), and
moves the pin to it when, and only when, nothing else has to change:

  * the runner installs from a release asset, or from a mirrored source archive (below), not from
    a Git commit and not custom,
  * the newest release publishes a digest (`sha256:...`) for its asset; Gitea and Forgejo publish
    none, so there the release's own checksum file (below) is the digest, and without one the pin stays,
  * the asset has the same file name the pin names, or the same name with the version and a commit
    id moved along (`VIctory-SandBar-0.3.0-e8d65e5a.zip` -> `VIctory-SandBar-0.4.0-1a2b3c4d.zip`);
    any other renamed asset is a layout change to review,
  * when the release also publishes a checksum file for the asset (`<asset stem>.sha256`), it names
    the same SHA-256 as the digest,
  * the newest release is newer than the pin by version order.

A runner with no Git home is built from a source archive on a mirror (RunnerSpec::Install::
BuildFromSource with no commit, its assetUrl a literal with {tag} in it, such as Whiplash on
files.zortos.me). Its newest release is read from the index.json beside the {tag} folders, which
scripts/whiplash_mirror.py writes: the newest version that carries the pinned archive name, with that
archive's SHA-256, under the same rules.

A pin that also names files inside its asset (fileSha256) moves with them: the new asset is
downloaded, must hash to the digest the rules above accepted, and each named file is hashed out of it.
The files are looked for where the launcher's install looks: the archive's root when the runner's
executable is there, else the archive's one top-level folder when the executable is in it. The pin
stays when the asset is not a zip or a tar.gz, lacks the executable, a pinned file or a file the
runner copies (copyFiles), names a member outside the archive or the same member twice, or would take
more than MAX_MEMBER_BYTES per file or MAX_ARCHIVE_MEMBERS members to read.

A forge that refuses one runner (HTTP 451 for a repository under a DMCA block, a 5xx) or answers with
something that is not a release is reported for that runner and the pass goes on with the rest. A
401, 403 or 429 (a bad token, a rate limit) still ends the run, so the job goes red rather than
reporting that nothing is behind. A release runner that names no repository and no
mirror index is reported too: nothing can look for a newer release of it.

Every other case is reported with its reason and left alone. Rewriting touches the releaseTag and
assetSha256 assignments of a runner, its assetName when the asset's name moved, and the SHA-256s of
its fileSha256 line when it has one, and nothing else in the file.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import sys
import tarfile
import tempfile
import zipfile
import urllib.error
import urllib.parse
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
# An asset name goes into a string literal too: the same rule, with room for longer names.
ASSET = re.compile(r"^[0-9A-Za-z][0-9A-Za-z._+-]{0,127}$")
# A commit id inside an asset name: 7 to 40 hex digits between separators.
COMMIT_IN_NAME = re.compile(r"(?<![0-9A-Za-z])[0-9a-f]{7,40}(?![0-9A-Za-z])")
CHECKSUM_SUFFIXES = (".tar.gz", ".zip", ".7z", ".exe")
# `k.fileSha256 = {{QStringLiteral("dir/a.exe"), QStringLiteral("<hex>")}, ...};` on one line
INNER_FILES = re.compile(r'^\s*(\w+)\.fileSha256\s*=')
INNER_FILE = re.compile(r'\{QStringLiteral\("([0-9A-Za-z._+/-]+)"\),\s*QStringLiteral\("([0-9a-f]{64})"\)\}')
INNER_LINE = re.compile(r'^\{(\{QStringLiteral\("[0-9A-Za-z._+/-]+"\),\s*QStringLiteral\("[0-9a-f]{64}"\)\}(,\s*)?)+\}$')
# An asset downloaded to hash the files inside it: runner releases are tens of MB, so this is room enough
MAX_ASSET_BYTES = 1 << 30
# What one file inside it, and the archive as a whole, may take to read: a few deflated GB of zeros would
# otherwise hold the job past its timeout
MAX_MEMBER_BYTES = 1 << 29
MAX_ARCHIVE_MEMBERS = 100_000
MAX_ARCHIVE_BYTES = 4 << 30
# `k.copyFiles = {{QStringLiteral("from"), QStringLiteral("to")}, ...};` on one line
COPY_FILES = re.compile(r'^\s*(\w+)\.copyFiles\s*=')
COPY_FILE = re.compile(r'\{QStringLiteral\("([0-9A-Za-z._+/-]+)"\),\s*QStringLiteral\("[0-9A-Za-z._+/-]+"\)\}')
COPY_LINE = re.compile(r'^\{(\{QStringLiteral\("[0-9A-Za-z._+/-]+"\),\s*QStringLiteral\("[0-9A-Za-z._+/-]+"\)\}(,\s*)?)+\}$')
# a pin's error that says nothing about one runner: a bad token or a rate limit
RUN_ENDING_STATUS = (401, 403, 429)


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
    index: str = ""  # a mirrored source archive's index.json; empty: the repository's releases
    forge: str = ""  # the Gitea or Forgejo the repository is on (its web root); empty: GitHub
    asset_span: tuple[int, int] | None = None
    pins_inner_files: bool = False  # fileSha256: files inside the asset are pinned too, and move with it
    # each fileSha256 entry: (path inside the asset, its SHA-256, the span of that SHA-256); empty while
    # pins_inner_files is set means the line could not be read, so the pin cannot move
    inner_files: tuple[tuple[str, str, tuple[int, int]], ...] = ()
    executable: str | None = None  # the runner's program inside the asset; None when not a literal
    copy_from: tuple[str, ...] | None = ()  # files copyFiles takes from the asset; None: unreadable

    def describe(self) -> str:
        return f"{self.runner_id} ({self.index or self.repo_label()}) {self.tag} {self.asset}"

    def repo_label(self) -> str:
        return f"{self.forge.rstrip('/')}/{self.repo}" if self.forge else self.repo


def _string_literal(value: str) -> str | None:
    match = re.fullmatch(r'QStringLiteral\("([^"]*)"\)', value.strip())
    return match.group(1) if match else None


def _inner_files(line: str, start: int, value: str) -> tuple[tuple[str, str, tuple[int, int]], ...]:
    """The fileSha256 entries of one assignment, each with the span of its SHA-256; empty unless the
    whole value is a list of plain {path, hex} pairs."""
    if not INNER_LINE.fullmatch(value.strip()):
        return ()
    base = start + line.index(value)
    return tuple((m.group(1), m.group(2), (base + m.start(2), base + m.end(2))) for m in INNER_FILE.finditer(value))


def read_runners(text: str) -> tuple[dict[str, dict[str, str]], dict[str, dict[str, tuple[int, int]]], dict[str, tuple], dict[str, dict]]:
    """Each `RunnerSpec x;` block's fields (literals unquoted), the spans of its pin literals, its
    fileSha256 entries, and what it says about the asset's layout: its executable when that is a
    literal, and the files its copyFiles takes (None when that line cannot be read)."""
    fields: dict[str, dict[str, str]] = {}
    spans: dict[str, dict[str, tuple[int, int]]] = {}
    inner: dict[str, tuple] = {}
    layout: dict[str, dict] = {}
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
            layout[current] = {"executable": None, "copy_from": ()}
            continue
        if current is None:
            continue
        if line.lstrip().startswith("list <<"):
            current = None
            continue
        field = FIELD.match(line)
        if not field:
            # a continued string, a comment or a blank line inside the block; a fileSha256 that goes
            # on past its line is still a pin on inner files, one this script cannot move
            started_inner = INNER_FILES.match(line)
            if started_inner and started_inner.group(1) == current:
                fields[current]["fileSha256"] = ""
            started_copy = COPY_FILES.match(line)
            if started_copy and started_copy.group(1) == current:
                layout[current]["copy_from"] = None
            continue
        name, key, value = field.groups()
        if name != current:
            continue
        if key == "fileSha256":
            inner[current] = _inner_files(line, start, value)
        if key == "copyFiles":
            layout[current]["copy_from"] = tuple(COPY_FILE.findall(value)) if COPY_LINE.fullmatch(value.strip()) else None
        literal = _string_literal(value)
        if key == "executable":
            layout[current]["executable"] = literal
        if literal is not None:
            fields[current][key] = literal
            if key in ("releaseTag", "assetSha256", "assetName"):
                # the span of the string between its quotes
                quote = line.index('"', line.index(value)) + 1
                spans[current][key] = (start + quote, start + quote + len(literal))
        else:
            fields[current][key] = value.strip()
    return fields, spans, inner, layout


def read_pins(text: str) -> list[Pin]:
    """Every runner the source pins to a release, with the spans to rewrite."""
    pins: list[Pin] = []
    fields, spans, inner, layout = read_runners(text)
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
                forge=values.get("forge", ""),
                asset_span=spans[name].get("assetName"),
                pins_inner_files="fileSha256" in values,
                inner_files=inner.get(name, ()),
                executable=layout[name]["executable"],
                copy_from=layout[name]["copy_from"],
            )
        )
    return pins


def unhosted(text: str) -> list[str]:
    """Release runners that name no repository and no mirror index (and are not replaced): nothing can
    look for a newer release of them, so their pin only ever moves by hand."""
    fields, _, _, _ = read_runners(text)
    out = []
    for name, values in fields.items():
        if values.get("install") == INSTALL_RELEASE and not values.get("repo") and not values.get("replacedBy"):
            out.append(values.get("id", name))
    return out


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


def _plain_version(tag: str) -> str:
    return tag[1:] if tag[:1] in ("v", "V") else tag


def asset_pattern(pinned: str, old_tag: str, new_tag: str) -> re.Pattern[str]:
    """The pinned asset's name as it would read in the release `new_tag`: the pinned version moved to
    the new one, and each commit id in it any commit id of the same length."""
    version = _plain_version(old_tag)
    parts = pinned.split(version) if version else [pinned]
    pattern = re.escape(_plain_version(new_tag)).join(
        "".join(
            re.escape(piece) if i % 2 == 0 else f"[0-9a-f]{{{len(piece)}}}"
            for i, piece in enumerate(_split_commits(part))
        )
        for part in parts
    )
    return re.compile(pattern)


def _split_commits(text: str) -> list[str]:
    """`text` cut around its commit ids: plain, commit, plain, commit, ..., plain."""
    pieces: list[str] = []
    last = 0
    for match in COMMIT_IN_NAME.finditer(text):
        pieces += [text[last : match.start()], match.group(0)]
        last = match.end()
    return pieces + [text[last:]]


def matching_asset(pin: Pin, release: dict) -> dict | None:
    """The release's asset that stands in for the pinned one: the same name, else the one name of the
    same shape (`asset_pattern`). None when there is none or more than one."""
    assets = [a for a in release.get("assets") or [] if isinstance(a, dict)]
    exact = [a for a in assets if a.get("name") == pin.asset]
    if exact:
        return exact[0]
    if not pin.asset or pin.asset_span is None:
        return None
    tag = str(release.get("tag_name", "")).strip()
    pattern = asset_pattern(pin.asset, pin.tag, tag)
    shaped = [a for a in assets if pattern.fullmatch(str(a.get("name", "")))]
    return shaped[0] if len(shaped) == 1 else None


def checksum_asset(release: dict, asset_name: str) -> dict | None:
    """The checksum file a release publishes beside an asset: `<asset name less its suffix>.sha256`."""
    stem = asset_name
    for suffix in CHECKSUM_SUFFIXES:
        if stem.lower().endswith(suffix):
            stem = stem[: -len(suffix)]
            break
    for candidate in (stem + ".sha256", asset_name + ".sha256"):
        for a in release.get("assets") or []:
            if isinstance(a, dict) and a.get("name") == candidate:
                return a
    return None


def published_sha(text: str, asset_name: str) -> str | None:
    """The SHA-256 a checksum file names for the asset: the first word of its first line that is a
    single word or ends with the asset's name; None when no line does."""
    for line in text.splitlines():
        words = line.replace("*", " ").split()
        if not words:
            continue
        if len(words) == 1 or words[-1] == asset_name:
            return words[0].lower()
    return None


def checksum_disagrees(release: dict, asset_name: str, sha: str, fetch_text) -> str | None:
    """Why the release's own checksum file does not back the digest, or None when it does or there is
    no such file. Its first word, or the word before the asset's name on a line, is the SHA-256."""
    published = checksum_asset(release, asset_name)
    if published is None:
        return None
    url = str(published.get("browser_download_url") or "")
    text = fetch_text(url) if url else None
    if text is None:
        return f"{published.get('name')} could not be read, so the digest cannot be checked against it"
    named = published_sha(text, asset_name)
    if named is None:
        return f"{published.get('name')} names no SHA-256 for {asset_name}"
    if named == sha:
        return None
    return f"{published.get('name')} names {named}, not the digest {sha}"


def with_checksum_digest(pin: Pin, release: dict | None, fetch_text) -> dict | None:
    """A Gitea or Forgejo release with the digest GitHub would publish filled in for the asset that
    stands in for the pin, from the release's own checksum file. Without a readable one that names a
    SHA-256 the asset keeps no digest, and decide() leaves the pin."""
    if release is None:
        return None
    asset = matching_asset(pin, release)
    if asset is None or asset.get("digest"):
        return release
    published = checksum_asset(release, str(asset.get("name", "")))
    url = str((published or {}).get("browser_download_url") or "")
    text = fetch_text(url) if url else None
    sha = published_sha(text, str(asset.get("name", ""))) if text is not None else None
    if sha is not None and SHA256.fullmatch(sha):
        asset["digest"] = "sha256:" + sha
    return release


def decide(pin: Pin, release: dict | None) -> tuple[str, str, str] | None:
    """(new tag, new digest, why) when the pin should move, else None with the reason in check()."""
    if release is None:
        return None
    tag = str(release.get("tag_name", "")).strip()
    if not tag or release.get("draft") or not is_newer(tag, pin.tag) or (pin.pins_inner_files and not pin.inner_files):
        return None
    asset = matching_asset(pin, release)
    if asset is None or not ASSET.fullmatch(str(asset.get("name", ""))):
        return None
    if not TAG.fullmatch(tag):
        return None
    digest = str(asset.get("digest") or "")
    if not digest.startswith("sha256:"):
        return None
    sha = digest[len("sha256:") :].strip().lower()
    if not SHA256.fullmatch(sha):
        return None
    return tag, sha, f"{tag} is newer than {pin.tag}"


def refusal(pin: Pin, release: dict | None) -> str | None:
    """Why this runner is left alone, when it is worth saying."""
    if release is None:
        if pin.index:
            return "the index did not list the archive"
        return f"{urllib.parse.urlsplit(pin.forge).hostname if pin.forge else 'GitHub'} did not answer with a release"
    tag = str(release.get("tag_name", "")).strip()
    if not tag or not is_newer(tag, pin.tag):
        return None
    if not TAG.fullmatch(tag):
        return f"{tag!r} is not a plain version tag, so it is never written into the source"
    if pin.pins_inner_files and not pin.inner_files:
        return f"{tag} is newer, but the pin's fileSha256 is not one line of plain {{path, SHA-256}} pairs, so only a person can move it"
    assets = release.get("assets") or []
    asset = matching_asset(pin, release)
    if asset is None:
        names = ", ".join(str(a.get("name")) for a in assets) or "none"
        return f"{tag} has no {pin.asset} (assets: {names}): the layout changed, review it"
    if not ASSET.fullmatch(str(asset.get("name", ""))):
        return f"{asset.get('name')!r} is not a plain file name, so it is never written into the source"
    digest = str(asset.get("digest") or "")
    if not digest.startswith("sha256:") or not SHA256.fullmatch(digest[len("sha256:") :].strip().lower()):
        return f"{tag} publishes no usable SHA-256 digest, so it cannot be verified"
    return None


def _member_name(name: str) -> str | None:
    """A member's path with / separators and no leading ./ or trailing /; None when it is absolute or
    climbs out of the archive (the launcher's unpacker refuses or places those elsewhere)."""
    name = name.replace("\\", "/")
    while name.startswith("./"):
        name = name[2:]
    if name.startswith("/") or re.match(r"^[A-Za-z]:", name) or ".." in name.split("/"):
        return None
    return name.rstrip("/")


def inner_hashes(archive: Path, asset_name: str, executable: str, files: list[str], copy_from: tuple[str, ...] = ()) -> dict[str, str] | str:
    """The SHA-256 of each of `files` inside the downloaded asset, read from where the launcher's
    install reads them (RunnerInstall::finishInstall): the archive's root when `executable` is there,
    else its one top-level folder when `executable` is in that; a reason string when it cannot be."""
    lower = asset_name.lower()
    try:
        if lower.endswith(".zip"):
            with zipfile.ZipFile(archive) as z:
                infos = z.infolist()
                if len(infos) > MAX_ARCHIVE_MEMBERS:
                    return f"{asset_name} has more than {MAX_ARCHIVE_MEMBERS} members"
                listed = [(i.filename, i.is_dir(), i.file_size, i) for i in infos]
                return _hash_listed(listed, asset_name, executable, files, copy_from, z.open)
        if lower.endswith((".tar.gz", ".tgz")):
            with tarfile.open(archive, "r:gz") as t:
                listed = []
                total = 0
                for m in t:  # one header at a time, never the whole list at once
                    total += m.size
                    if len(listed) >= MAX_ARCHIVE_MEMBERS or total > MAX_ARCHIVE_BYTES:
                        return f"{asset_name} is larger than this script reads"
                    if m.isfile() or m.isdir():
                        listed.append((m.name, m.isdir(), m.size, m))
                    elif m.name:
                        listed.append((m.name, False, 0, None))  # a link or device: present, never hashed
                return _hash_listed(listed, asset_name, executable, files, copy_from, t.extractfile)
    except (OSError, EOFError, zipfile.BadZipFile, tarfile.TarError) as error:
        return f"{asset_name} could not be opened ({error})"
    return f"{asset_name} is not a zip or a tar.gz, so the files it pins inside cannot be hashed"


def _hash_listed(listed: list, asset_name: str, executable: str, files: list[str], copy_from: tuple[str, ...], open_member) -> dict[str, str] | str:
    members: dict[str, tuple] = {}
    top_dirs: set[str] = set()
    for raw, is_dir, size, handle in listed:
        name = _member_name(raw)
        if name is None:
            return f"{asset_name} names {raw!r}, which is outside the archive"
        if not name:
            continue
        if "/" in name:
            top_dirs.add(name.split("/", 1)[0])
        if is_dir:
            top_dirs.add(name.split("/", 1)[0])
            continue
        if name in members:
            return f"{asset_name} holds {name} twice"
        members[name] = (size, handle)
    if executable in members:
        root = ""
    elif len(top_dirs) == 1 and f"{next(iter(top_dirs))}/{executable}" in members:
        root = next(iter(top_dirs)) + "/"
    else:
        return f"the new asset has no {executable} where the launcher looks for it"
    for source in copy_from:
        if root + source not in members:
            return f"the new asset has no {source}, which the runner copies out of it"
    out: dict[str, str] = {}
    for file in files:
        size, handle = members.get(root + file, (0, None))
        if handle is None:
            return f"the new asset has no {file}, which the pin names inside it"
        if size > MAX_MEMBER_BYTES:
            return f"{file} in the new asset is larger than {MAX_MEMBER_BYTES >> 20} MB"
        digest = hashlib.sha256()
        read = 0
        with open_member(handle) as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                read += len(chunk)
                if read > MAX_MEMBER_BYTES:
                    return f"{file} in the new asset is larger than {MAX_MEMBER_BYTES >> 20} MB"
                digest.update(chunk)
        out[file] = digest.hexdigest()
    return out


def fetch_asset(url: str, sha: str, into: Path) -> str | None:
    """Download the asset to `into`; None when it arrived whole and hashes to `sha`, else why not."""
    request = urllib.request.Request(url)
    request.add_header("User-Agent", "xsemu-pin-runners")
    digest = hashlib.sha256()
    size = 0
    try:
        with urllib.request.urlopen(request, timeout=60) as answer, into.open("wb") as out:
            for chunk in iter(lambda: answer.read(1 << 20), b""):
                size += len(chunk)
                if size > MAX_ASSET_BYTES:
                    return f"the asset is larger than {MAX_ASSET_BYTES >> 20} MB"
                digest.update(chunk)
                out.write(chunk)
    except (OSError, ValueError) as error:
        return f"the asset could not be downloaded ({error})"
    if digest.hexdigest() != sha:
        return f"the downloaded asset hashes to {digest.hexdigest()}, not the digest {sha}"
    return None


def moved_inner_files(pin: Pin, asset: dict, sha: str) -> dict[str, str] | str:
    """The new SHA-256 of each file the pin names inside its asset, from the downloaded new asset."""
    if not pin.executable or pin.copy_from is None:
        return "the pin's executable or copyFiles is not a plain literal, so where the launcher reads the asset is unknown"
    url = str(asset.get("browser_download_url") or "")
    if not url.startswith("https://"):
        return "the new asset has no https download URL, so the files it pins inside cannot be hashed"
    with tempfile.TemporaryDirectory() as d:
        archive = Path(d) / "asset"
        why = fetch_asset(url, sha, archive)
        if why:
            return why
        return inner_hashes(archive, str(asset.get("name", "")), pin.executable or "", [path for path, _, _ in pin.inner_files], pin.copy_from or ())


def rewrite(text: str, moves: list[tuple]) -> str:
    """Replace each pin's tag and digest in place, its asset name when a move names another, and the
    SHA-256s of its fileSha256 entries when a move carries them ((pin, tag, sha), (pin, tag, sha,
    asset) or (pin, tag, sha, asset, {path: sha})), highest offsets first."""
    edits: list[tuple[int, int, str]] = []
    for pin, tag, sha, *rest in moves:
        edits.append((pin.tag_span[0], pin.tag_span[1], tag))
        edits.append((pin.sha_span[0], pin.sha_span[1], sha))
        asset = rest[0] if rest else pin.asset
        if asset != pin.asset and pin.asset_span is not None:
            edits.append((pin.asset_span[0], pin.asset_span[1], asset))
        inner = rest[1] if len(rest) > 1 else {}
        for path, old, span in pin.inner_files:
            if inner.get(path, old) != old:
                edits.append((span[0], span[1], inner[path]))
    for start, end, value in sorted(edits, reverse=True):
        text = text[:start] + value + text[end:]
    return text


def changed_lines_are_pins(diff: str) -> bool:
    """Every added or removed line is a releaseTag, assetSha256 or assetName assignment of a plain
    literal, and nothing else."""
    allowed = re.compile(r'^[+-]\s*\w+\.(releaseTag|assetSha256|assetName)\s*=\s*QStringLiteral\("[0-9A-Za-z._+-]*"\);$')
    inner = re.compile(r'^[+-]\s*\w+\.fileSha256\s*=\s*(.+);$')
    for line in diff.splitlines():
        if line.startswith(("+++", "---", "@@", "diff ", "index ")):
            continue
        if not line:
            continue
        if allowed.match(line):
            continue
        files = inner.match(line)
        if not files or not INNER_LINE.fullmatch(files.group(1)):
            return False
    return True


def latest_release(pin: Pin, github_api: str, token: str | None) -> dict | None:
    """The newest release of the pin's repository. A Gitea or Forgejo forge is asked at its own API and
    never sees the GitHub token."""
    if pin.forge:
        api = pin.forge.rstrip("/") + "/api/v1"
        return with_checksum_digest(pin, fetch_latest(pin.repo, api, None, accept="application/json"), fetch_text)
    return fetch_latest(pin.repo, github_api, token)


def fetch_latest(repo: str, api: str, token: str | None, accept: str = "application/vnd.github+json") -> dict | None:
    url = f"{api.rstrip('/')}/repos/{repo}/releases/latest"
    request = urllib.request.Request(url)
    request.add_header("Accept", accept)
    request.add_header("User-Agent", "xsemu-pin-runners")
    if token:
        request.add_header("Authorization", f"BEARER {token}")
    try:
        with urllib.request.urlopen(request, timeout=30) as answer:
            release = json.loads(answer.read().decode("utf-8"))
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return None
        raise
    except urllib.error.URLError:
        return None
    # an HTML challenge page or a list is not a release: the caller reports "did not answer"
    return release if isinstance(release, dict) else None


def release_from_index(index: dict, asset: str) -> dict | None:
    """The newest version of a mirror's index.json that carries this archive, as a GitHub release."""
    for version in index.get("versions") or []:
        for entry in (version.get("files") or {}).values():
            if entry.get("name") == asset:
                return {"tag_name": str(version.get("version", "")), "draft": False,
                        "assets": [{"name": asset, "digest": "sha256:" + str(entry.get("sha256", ""))}]}
    return None


def fetch_text(url: str) -> str | None:
    request = urllib.request.Request(url)
    request.add_header("User-Agent", "xsemu-pin-runners")
    try:
        with urllib.request.urlopen(request, timeout=30) as answer:
            return answer.read(4096).decode("utf-8", "replace")
    except (OSError, ValueError):  # URLError, and a body read that times out after the headers came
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
    moves: list[tuple[Pin, str, str, str, dict[str, str]]] = []
    for runner_id in unhosted(text):
        if not args.only or runner_id in args.only:
            print(f"skip {runner_id}: it names no repository, so nothing can look for a newer release")
    for pin in pins:
        if args.only and pin.runner_id not in args.only:
            continue
        try:
            if pin.index:
                index = fetch_index(pin.index)
                if index is None:
                    print(f"skip {pin.runner_id}: {pin.index} could not be read")
                    continue
                release = release_from_index(index, pin.asset)
            else:
                release = latest_release(pin, args.api, token)
        except urllib.error.HTTPError as error:
            if error.code in RUN_ENDING_STATUS:
                raise  # a bad token or a rate limit says nothing about this runner: the job goes red
            # one repository refused (a DMCA block's 451, a forge's 5xx): the others still get asked
            print(f"skip {pin.runner_id}: {urllib.parse.urlsplit(error.url or '').hostname or 'its forge'} answered HTTP {error.code}")
            continue
        except (OSError, ValueError) as error:
            # a body that is not JSON, or a read that stalled after the headers
            print(f"skip {pin.runner_id}: its forge's answer could not be read ({error.__class__.__name__}: {error})")
            continue
        decided = decide(pin, release)
        if decided is None:
            reason = refusal(pin, release)
            if reason:
                print(f"skip {pin.runner_id}: {reason}")
            else:
                print(f"keep {pin.runner_id}: {pin.tag} is current")
            continue
        tag, sha, why = decided
        picked = matching_asset(pin, release)
        asset = str(picked["name"])
        if not pin.index and (disagrees := checksum_disagrees(release, asset, sha, fetch_text)):
            print(f"skip {pin.runner_id}: {disagrees}")
            continue
        inner: dict[str, str] = {}
        if pin.inner_files:
            hashed = moved_inner_files(pin, picked, sha)
            if isinstance(hashed, str):
                print(f"skip {pin.runner_id}: {tag} is newer, but {hashed}")
                continue
            inner = hashed
        print(f"bump {pin.runner_id}: {pin.tag} -> {tag} ({why}{'; ' + asset if asset != pin.asset else ''}"
              f"{''.join(f'; {path} {digest}' for path, digest in inner.items())})")
        moves.append((pin, tag, sha, asset, inner))

    if args.report is not None:
        args.report.write_text(
            json.dumps([{"id": pin.runner_id, "repo": pin.index or pin.repo_label(), "from": pin.tag, "to": tag, "sha256": sha, "asset": asset,
                         "files": inner}
                        for pin, tag, sha, asset, inner in moves], indent=1),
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

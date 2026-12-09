#!/usr/bin/env python3
"""Keep the launcher's pinned runner releases current.

A runner the launcher installs from a release (install "release") carries the tag, the asset name and
the asset's SHA-256 in runners/catalog.json. That pin is what a fresh install downloads, so a fork that
publishes every day leaves it behind until someone moves it.

This script reads the pins out of the catalog, asks each runner's repository for its newest release
(on GitHub, or on the Gitea or Forgejo forge the runner's `forge` names, through <forge>/api/v1), and
moves the pin to it when, and only when, nothing else has to change:

  * the runner installs from a release asset, or from a mirrored source archive (below), not from
    a Git commit,
  * the newest release publishes a digest (`sha256:...`) for its asset; Gitea and Forgejo publish
    none, so there the release's own checksum file (below) is the digest, and without one the pin stays,
  * the asset has the same file name the pin names, or the same name with the version and a commit
    id moved along (`VIctory-SandBar-0.3.0-e8d65e5a.zip` -> `VIctory-SandBar-0.4.0-1a2b3c4d.zip`);
    any other renamed asset is a layout change to review,
  * when the release also publishes a checksum file for the asset (`<asset stem>.sha256`), it names
    the same SHA-256 as the digest,
  * the newest release is newer than the pin by version order,
  * the newest release is not a pre-release, neither by the forge's flag nor by its tag (a part of the
    tag after the version such as rc.1, beta2 or test1: v1.3.1-rc.1 published without the flag), and
    is not a version the runner lists in brokenVersions (a release its author withdrew, or a test build).

A runner's Linux package (its `linux` block's own releaseTag, assetName and assetSha256, from the same
repository) is a pin of its own under the same rules, asked of the same newest release: when that
release publishes the Linux asset too, the Linux pin moves with the Windows one, and its fileSha256
is hashed out of the Linux asset. The launcher on Linux ignores brokenVersions, and so does this pin.

A runner with no Git home is hosted as archives on a mirror: a source archive (install "source" with
no commit) or a release asset (install "release" with no repo, such as larp), its assetUrl holding
{tag}. Its newest release is read
from the index.json beside the {tag} folders (every version, newest first, each with its archives'
names and SHA-256s): the newest
version that carries the pinned archive name, with that archive's SHA-256, under the same rules.

A pin that also names files inside its asset (fileSha256) moves with them: the new asset is
downloaded, must hash to the digest the rules above accepted, and each named file is hashed out of it.
The files are looked for where the launcher's install looks: the archive's root when the runner's
executable is there, else the archive's one top-level folder when the executable is in it. The pin
stays when the asset is not a zip or a tar.gz, lacks the executable, a pinned file or a file the
runner copies (copyFiles), names a member outside the archive or the same member twice, or would take
more than MAX_MEMBER_BYTES per file or MAX_ARCHIVE_MEMBERS members to read.

A runner's `mirrors` (other homes of the same repository, such as its copy on the community mirror) are
asked in order when its own forge fails: an HTTP error (a DMCA block's 451, a 404, a 5xx), no answer,
or an answer that is not a release. The first home that answers with a release is the answer, under
the same rules as above (a Gitea mirror needs its checksum file), and the report names the mirror.
A forge that refuses one runner and has no mirror that answers is reported for that runner and the
pass goes on with the rest. A 401, 403 or 429 (a bad token, a rate limit) that no mirror answers past
still ends the run, so the job goes red rather than reporting that nothing is behind. A release runner that names no repository and no
mirror index is reported too: nothing can look for a newer release of it.

Every other case is reported with its reason and left alone. A rewrite changes the values of a
runner's (or its linux block's) releaseTag and assetSha256, its assetName when the asset's name moved,
and the SHA-256s in its fileSha256, and nothing else; the file is written with runner_catalog.dumps, so the diff is those
lines. --verify-change compares two catalogs and passes only a change of that kind, which is how the
daily workflow refuses anything wider before it builds.
"""

from __future__ import annotations

import argparse
import copy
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
from dataclasses import dataclass, field
from pathlib import Path

import runner_catalog

INSTALL_RELEASE = "release"
INSTALL_SOURCE = "source"
# A tag ends up in download URLs and folder names, so only a plain version string is accepted: a tag
# holding a slash, a quote or a newline could point an install somewhere else.
TAG = re.compile(r"^[0-9A-Za-z][0-9A-Za-z._+-]{0,63}$")
SHA256 = re.compile(r"^[0-9a-f]{64}$")
# An asset name becomes a URL piece and a file name too: the same rule, with room for longer names.
ASSET = re.compile(r"^[0-9A-Za-z][0-9A-Za-z._+-]{0,127}$")
# A commit id inside an asset name: 7 to 40 hex digits between separators.
COMMIT_IN_NAME = re.compile(r"(?<![0-9A-Za-z])[0-9a-f]{7,40}(?![0-9A-Za-z])")
CHECKSUM_SUFFIXES = (".tar.gz", ".zip", ".7z", ".exe")
# A path inside an asset that fileSha256 may name and this script may move.
INNER_PATH = re.compile(r"^[0-9A-Za-z._+/-]+$")
# The fields a pin move may change; every other value of the catalog stays as it was.
PIN_FIELDS = ("releaseTag", "assetSha256", "assetName", "fileSha256")
# An asset downloaded to hash the files inside it: runner releases are tens of MB, so this is room enough
MAX_ASSET_BYTES = 1 << 30
# What one file inside it, and the archive as a whole, may take to read: a few deflated GB of zeros would
# otherwise hold the job past its timeout
MAX_MEMBER_BYTES = 1 << 29
MAX_ARCHIVE_MEMBERS = 100_000
MAX_ARCHIVE_BYTES = 4 << 30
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
    index: str = ""  # a mirrored source archive's index.json; empty: the repository's releases
    forge: str = ""  # the Gitea or Forgejo the repository is on (its web root); empty: GitHub
    pins_inner_files: bool = False  # fileSha256: files inside the asset are pinned too, and move with it
    # each fileSha256 entry, path inside the asset -> its SHA-256; empty while pins_inner_files is set
    # means the entries are not all plain paths and hashes, so the pin cannot move
    inner_files: dict[str, str] = field(default_factory=dict)
    executable: str = ""  # the runner's program inside the asset; empty: not a plain path
    copy_from: tuple[str, ...] | None = ()  # files copyFiles takes from the asset; None: unreadable
    # (forge, repo) of each mirror with a repository, asked in order when its own forge fails
    mirrors: tuple[tuple[str, str], ...] = ()
    via: str = ""  # the mirror whose answer the last look used; empty: its own forge
    broken: tuple[str, ...] = ()  # brokenVersions, lowercased: never a pin
    part: str = ""  # the catalog block the pin is in: "" the runner's own (Windows), "linux" its linux block

    def label(self) -> str:
        return f"{self.runner_id} ({self.part})" if self.part else self.runner_id

    def describe(self) -> str:
        return f"{self.label()} ({self.index or self.repo_label()}) {self.tag} {self.asset}"

    def repo_label(self) -> str:
        return _label(self.forge, self.repo)

    def homes(self) -> list[tuple[str, str]]:
        return [(self.forge, self.repo), *self.mirrors]


def _label(forge: str, repo: str) -> str:
    return f"{forge.rstrip('/')}/{repo}" if forge else repo


def _mirrors(value) -> tuple[tuple[str, str], ...]:
    if not isinstance(value, list):
        return ()
    return tuple((str(m.get("forge") or ""), str(m["repo"])) for m in value if isinstance(m, dict) and m.get("repo"))


def _runners(catalog: dict) -> list[dict]:
    runners = catalog.get("runners") if isinstance(catalog, dict) else None
    return [r for r in runners if isinstance(r, dict)] if isinstance(runners, list) else []


def _inner_path(value) -> str:
    """A path inside the asset when it is a plain one, else empty."""
    return value if isinstance(value, str) and INNER_PATH.fullmatch(value) and ".." not in value.split("/") else ""


def _copy_from(value) -> tuple[str, ...] | None:
    """The files a copyFiles list takes from the asset; None unless every entry is a plain from/to."""
    if value is None:
        return ()
    if not isinstance(value, list):
        return None
    froms = tuple(_inner_path(entry.get("from")) if isinstance(entry, dict) else "" for entry in value)
    return froms if all(froms) else None


def _inner_files(value) -> dict[str, str]:
    """A fileSha256 object's entries; empty unless every one is a plain path with a SHA-256."""
    if not isinstance(value, dict) or not value:
        return {}
    if not all(isinstance(path, str) and INNER_PATH.fullmatch(path) and isinstance(sha, str) and SHA256.fullmatch(sha)
               for path, sha in value.items()):
        return {}
    return dict(value)


def mirror_index(values: dict) -> str:
    """The index.json beside the {tag} folders of a runner with no Git home (a source archive with no
    commit, or a release asset with no repo, its assetUrl holding {tag}); empty for any other runner."""
    url = str(values.get("assetUrl") or "")
    install = values.get("install")
    homeless = (install == INSTALL_SOURCE and not values.get("commit")) or (install == INSTALL_RELEASE and not values.get("repo"))
    return url[: url.index("{tag}")] + "index.json" if homeless and "{tag}" in url else ""


def _linux_pin(values: dict) -> Pin | None:
    """The pin of a release runner's Linux package (its linux block's own releaseTag, assetName and
    assetSha256, from the runner's repository and its mirrors), read where the launcher on Linux reads
    it (RunnerSpec::forLinux): the block's executable, else the runner's. None without one, or when the
    block downloads from its own assetUrl, which no repository's release answers for."""
    linux = values.get("linux")
    if not isinstance(linux, dict) or linux.get("assetUrl"):
        return None
    if not all(isinstance(linux.get(key), str) and linux.get(key) for key in ("releaseTag", "assetName", "assetSha256")):
        return None
    return Pin(
        runner_id=str(values.get("id", "")),
        repo=str(values["repo"]),
        tag=linux["releaseTag"],
        asset=linux["assetName"],
        sha256=linux["assetSha256"],
        install=str(values["install"]),
        forge=str(values.get("forge") or ""),
        pins_inner_files="fileSha256" in linux,
        inner_files=_inner_files(linux.get("fileSha256")),
        executable=_inner_path(linux.get("executable") or values.get("executable")),
        copy_from=_copy_from(values.get("copyFiles")),
        mirrors=_mirrors(values.get("mirrors")),
        part="linux",
    )


def read_pins(catalog: dict) -> list[Pin]:
    """Every runner the catalog pins to a release or a mirrored archive, and every Linux package a
    release runner pins in its linux block."""
    pins: list[Pin] = []
    for values in _runners(catalog):
        index = mirror_index(values)
        if not index and (values.get("install") != INSTALL_RELEASE or not values.get("repo") or values.get("replacedBy")):
            continue
        linux = None if index else _linux_pin(values)
        if values.get("releaseTag") and values.get("assetSha256"):
            pins.append(
                Pin(
                    runner_id=str(values.get("id", "")),
                    repo=str(values.get("repo") or ""),
                    tag=str(values["releaseTag"]),
                    asset=str(values.get("assetName") or ""),
                    sha256=str(values["assetSha256"]),
                    install=str(values["install"]),
                    index=index,
                    forge=str(values.get("forge") or ""),
                    pins_inner_files="fileSha256" in values,
                    inner_files=_inner_files(values.get("fileSha256")),
                    executable=_inner_path(values.get("executable")),
                    copy_from=_copy_from(values.get("copyFiles")),
                    mirrors=_mirrors(values.get("mirrors")),
                    broken=tuple(v.lower() for v in values.get("brokenVersions") or [] if isinstance(v, str)),
                )
            )
        if linux:
            pins.append(linux)
    return pins


def unhosted(catalog: dict) -> list[str]:
    """Release runners that name no repository and no mirror index (and are not replaced): nothing can
    look for a newer release of them, so their pin only ever moves by hand."""
    return [str(values.get("id", "")) for values in _runners(catalog)
            if values.get("install") == INSTALL_RELEASE and not values.get("repo") and not values.get("replacedBy")
            and not mirror_index(values)]


VERSION = re.compile(r"^[vV]?(\d+(?:\.\d+)*)(?:-([0-9A-Za-z.-]+))?$")


# A word in a tag's part after the version that marks a test build, published flagged or not:
# v1.3.1-rc.1, v1.3.0-amd-rc.2, v2026.12.06-amd-4.3-test1. A plain label (amd, linux) is no such word.
PRERELEASE_WORD = re.compile(r"(?:rc|alpha|beta|pre|preview|test|dev|nightly|snapshot)\d*", re.IGNORECASE)


def prerelease_word(tag: str) -> str:
    """The word that makes `tag` read as a pre-release, else empty."""
    match = VERSION.fullmatch(tag.strip())
    if not match or not match.group(2):
        return ""
    return next((word for word in re.split(r"[.-]", match.group(2)) if PRERELEASE_WORD.fullmatch(word)), "")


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
    if not pin.asset:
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
    if release.get("prerelease") or prerelease_word(tag) or tag.lower() in pin.broken:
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
        host = urllib.parse.urlsplit(pin.forge).hostname if pin.forge else "GitHub"
        return f"{host} did not answer with a release{', and neither did its mirrors' if pin.mirrors else ''}"
    tag = str(release.get("tag_name", "")).strip()
    if not tag or not is_newer(tag, pin.tag):
        return None
    if not TAG.fullmatch(tag):
        return f"{tag!r} is not a plain version tag, so it is never written into the catalog"
    if release.get("prerelease"):
        return f"{tag} is a pre-release, so it is never a pin"
    if word := prerelease_word(tag):
        return f"{tag} reads as a pre-release ({word}), so it is never a pin"
    if tag.lower() in pin.broken:
        return f"{tag} is listed in brokenVersions, so it is never a pin"
    if pin.pins_inner_files and not pin.inner_files:
        return f"{tag} is newer, but the pin's fileSha256 is not all plain paths with SHA-256s, so only a person can move it"
    assets = release.get("assets") or []
    asset = matching_asset(pin, release)
    if asset is None:
        names = ", ".join(str(a.get("name")) for a in assets) or "none"
        return f"{tag} has no {pin.asset} (assets: {names}): the layout changed, review it"
    if not ASSET.fullmatch(str(asset.get("name", ""))):
        return f"{asset.get('name')!r} is not a plain file name, so it is never written into the catalog"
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
        return "the pin's executable or copyFiles is not a plain path, so where the launcher reads the asset is unknown"
    url = str(asset.get("browser_download_url") or "")
    if not url.startswith("https://"):
        return "the new asset has no https download URL, so the files it pins inside cannot be hashed"
    with tempfile.TemporaryDirectory() as d:
        archive = Path(d) / "asset"
        why = fetch_asset(url, sha, archive)
        if why:
            return why
        return inner_hashes(archive, str(asset.get("name", "")), pin.executable, list(pin.inner_files), pin.copy_from or ())


def rewrite(catalog: dict, moves: list[tuple]) -> dict:
    """A copy of the catalog with each pin's tag and digest moved, its asset name when a move names
    another, and the SHA-256s of its fileSha256 entries when a move carries them ((pin, tag, sha),
    (pin, tag, sha, asset) or (pin, tag, sha, asset, {path: sha})). Nothing else changes, keys keep
    their order, and runner_catalog.dumps writes the result."""
    updated = copy.deepcopy(catalog)
    entries = {str(r.get("id", "")): r for r in _runners(updated)}
    for pin, tag, sha, *rest in moves:
        entry = entries[pin.runner_id]
        if pin.part:
            entry = entry[pin.part]
        entry["releaseTag"] = tag
        entry["assetSha256"] = sha
        asset = rest[0] if rest else pin.asset
        if asset != pin.asset and "assetName" in entry:
            entry["assetName"] = asset
        inner = rest[1] if len(rest) > 1 else {}
        for path, old in pin.inner_files.items():
            if inner.get(path, old) != old:
                entry["fileSha256"][path] = inner[path]
    return updated


def _refuse_duplicates(pairs: list[tuple]) -> dict:
    keys = [key for key, _ in pairs]
    if len(set(keys)) != len(keys):
        raise ValueError("a key appears twice in one object")
    return dict(pairs)


def _without_pins(runner: dict) -> dict:
    """The runner with each pin field's value blanked, its linux block's too, keys still in their places."""
    blanked = {key: (None if key in PIN_FIELDS else value) for key, value in runner.items()}
    if isinstance(runner.get("linux"), dict):
        blanked["linux"] = {key: (None if key in PIN_FIELDS else value) for key, value in runner["linux"].items()}
    return blanked


def _pins_narrow(before: dict, after: dict, broken: list) -> bool:
    """True when each pin value that changed between two forms of one block (a runner, or its linux
    block) is a plain tag, asset name or SHA-256, no tag moved back or into `broken`, and fileSha256
    kept its paths."""
    plain = {"releaseTag": TAG, "assetSha256": SHA256, "assetName": ASSET}
    for key, pattern in plain.items():
        if key in after and after[key] != before[key] and not (isinstance(after[key], str) and pattern.fullmatch(after[key])):
            return False
    if "releaseTag" in after and after["releaseTag"] != before["releaseTag"]:
        if _tag_numbers(after["releaseTag"]) < _tag_numbers(before["releaseTag"]):
            return False
        if str(after["releaseTag"]).lower() in {str(v).lower() for v in broken}:
            return False
    if "fileSha256" in after and after["fileSha256"] != before["fileSha256"]:
        files, was = after["fileSha256"], before["fileSha256"]
        if not isinstance(files, dict) or not isinstance(was, dict) or list(files) != list(was):
            return False
        if not all(isinstance(sha, str) and SHA256.fullmatch(sha) for sha in files.values()):
            return False
    return True


def _tag_numbers(tag: str) -> tuple[int, ...]:
    """The numbers in a tag, in order: v0.3.1 and 2026.11.30 compare the way their releases came."""
    return tuple(int(n) for n in re.findall(r"\d+", tag))


def change_is_pins(old_text: str, new_text: str) -> bool:
    """True when both catalogs parse, list the same runners in the same order, and differ only in the
    values of releaseTag, assetSha256, assetName and fileSha256 (the same paths), a runner's or its
    linux block's, each changed value a plain tag, asset name or SHA-256, and no tag moved to an older
    one or (a runner's own) to one in brokenVersions."""
    try:
        old = json.loads(old_text, object_pairs_hook=_refuse_duplicates)
        new = json.loads(new_text, object_pairs_hook=_refuse_duplicates)
    except ValueError:
        return False
    if not isinstance(old, dict) or not isinstance(new, dict):
        return False
    old_runners, new_runners = old.get("runners"), new.get("runners")
    if not isinstance(old_runners, list) or not isinstance(new_runners, list) or len(old_runners) != len(new_runners):
        return False
    if not all(isinstance(r, dict) for r in old_runners + new_runners):
        return False
    # everything but the pin values, ids and order and key order included, must read the same
    def blanked(catalog):
        return json.dumps(dict(catalog, runners=[_without_pins(r) for r in catalog["runners"]]))
    if blanked(old) != blanked(new):
        return False
    for before, after in zip(old_runners, new_runners):
        if not _pins_narrow(before, after, after.get("brokenVersions") or []):
            return False
        if isinstance(after.get("linux"), dict) and not _pins_narrow(before["linux"], after["linux"], []):
            return False
    return True


def latest_release(pin: Pin, github_api: str, token: str | None) -> dict | None:
    """The newest release of the pin's repository, from its own forge or else the first of its mirrors
    that answers with one (pin.via names that mirror). A Gitea or Forgejo forge is asked at its own API
    and never sees the GitHub token. A credential problem at the runner's own GitHub home is raised at
    once, and a 401/403/429 from any GitHub home is raised when no home answers. When no home answers, the first error one raised is raised (so a refusal reads as before),
    else None."""
    pin.via = ""
    first_error: Exception | None = None
    run_ending: Exception | None = None
    for index, (forge, repo) in enumerate(pin.homes()):
        try:
            if forge:
                release = with_checksum_digest(pin, fetch_latest(repo, forge.rstrip("/") + "/api/v1", None, accept="application/json"), fetch_text)
            else:
                release = fetch_latest(repo, github_api, token)
        except (OSError, ValueError) as error:  # HTTPError and URLError are OSErrors; a body that is not JSON
            if index == 0 and not forge and _is_credential_problem(error):
                raise  # a bad token or a spent rate limit is this job's problem, not the forge's: go red
            first_error = first_error or error
            if not forge and isinstance(error, urllib.error.HTTPError) and error.code in RUN_ENDING_STATUS:
                run_ending = run_ending or error
            continue
        # an object without a tag (an error message sent with 200) is no answer: the next home is asked
        if release is not None and release.get("tag_name"):
            pin.via = _label(forge, repo) if index else ""
            return release
    if run_ending is not None:
        raise run_ending  # nothing answered and GitHub refused this job: the run goes red, as before
    if first_error is not None:
        raise first_error
    return None


def _is_credential_problem(error: Exception) -> bool:
    """A 401, a 429, or a 403 that says the rate limit is spent. Any other 403 (a repository GitHub has
    disabled) is the forge refusing that runner, which the mirrors may answer."""
    if not isinstance(error, urllib.error.HTTPError):
        return False
    if error.code in (401, 429):
        return True
    return error.code == 403 and error.headers is not None and error.headers.get("X-RateLimit-Remaining") == "0"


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
    parser.add_argument("--file", type=Path, default=runner_catalog.CATALOG, help="the catalog.json to read and rewrite")
    parser.add_argument("--api", default=os.environ.get("GITHUB_API_URL", "https://api.github.com"))
    parser.add_argument("--write", action="store_true", help="rewrite the file instead of only reporting")
    parser.add_argument("--only", action="append", default=None, help="restrict to this runner id (repeatable)")
    parser.add_argument("--report", type=Path, default=None, help="write the bumps as JSON here")
    parser.add_argument("--verify-change", type=Path, nargs=2, default=None, metavar=("OLD", "NEW"),
                        help="compare two catalogs and exit 0 only when the change is pin values alone")
    args = parser.parse_args(argv)

    if args.verify_change is not None:
        old, new = args.verify_change
        narrow = change_is_pins(old.read_text(encoding="utf-8"), new.read_text(encoding="utf-8"))
        print("narrow" if narrow else "wide")
        return 0 if narrow else 1

    catalog = runner_catalog.load(args.file)
    pins = read_pins(catalog)
    if not pins:
        print("no pinned runners found; nothing to do")
        return 1

    token = os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN")
    moves: list[tuple[Pin, str, str, str, dict[str, str]]] = []
    for runner_id in unhosted(catalog):
        if not args.only or runner_id in args.only:
            print(f"skip {runner_id}: it names no repository, so nothing can look for a newer release")
    for pin in pins:
        if args.only and pin.runner_id not in args.only:
            continue
        try:
            if pin.index:
                index = fetch_index(pin.index)
                if index is None:
                    print(f"skip {pin.label()}: {pin.index} could not be read")
                    continue
                release = release_from_index(index, pin.asset)
            else:
                release = latest_release(pin, args.api, token)
        except urllib.error.HTTPError as error:
            if error.code in RUN_ENDING_STATUS:
                raise  # a bad token or a rate limit says nothing about this runner: the job goes red
            # one repository refused (a DMCA block's 451, a forge's 5xx): the others still get asked
            print(f"skip {pin.label()}: {urllib.parse.urlsplit(error.url or '').hostname or 'its forge'} answered HTTP {error.code}")
            continue
        except (OSError, ValueError) as error:
            # a body that is not JSON, or a read that stalled after the headers
            print(f"skip {pin.label()}: its forge's answer could not be read ({error.__class__.__name__}: {error})")
            continue
        decided = decide(pin, release)
        if decided is None:
            reason = refusal(pin, release)
            if reason:
                print(f"skip {pin.label()}: {reason}")
            else:
                print(f"keep {pin.label()}: {pin.tag} is current")
            continue
        tag, sha, why = decided
        picked = matching_asset(pin, release)
        asset = str(picked["name"])
        if not pin.index and (disagrees := checksum_disagrees(release, asset, sha, fetch_text)):
            print(f"skip {pin.label()}: {disagrees}")
            continue
        inner: dict[str, str] = {}
        if pin.inner_files:
            hashed = moved_inner_files(pin, picked, sha)
            if isinstance(hashed, str):
                print(f"skip {pin.label()}: {tag} is newer, but {hashed}")
                continue
            inner = hashed
        print(f"bump {pin.label()}: {pin.tag} -> {tag} ({why}{'; ' + asset if asset != pin.asset else ''}"
              f"{'; from the mirror ' + pin.via if pin.via else ''}"
              f"{''.join(f'; {path} {digest}' for path, digest in inner.items())})")
        moves.append((pin, tag, sha, asset, inner))

    if args.report is not None:
        args.report.write_text(
            json.dumps([{"id": pin.label(), "repo": pin.index or pin.repo_label(), "from": pin.tag, "to": tag, "sha256": sha, "asset": asset,
                         "files": inner, "via": pin.via}
                        for pin, tag, sha, asset, inner in moves], indent=1),
            encoding="utf-8",
        )

    if not moves:
        print("nothing to bump")
        return 0
    updated = rewrite(catalog, moves)
    if args.write:
        args.file.write_text(runner_catalog.dumps(updated), encoding="utf-8")
        print(f"wrote {len(moves)} pin(s) to {args.file}")
    else:
        print("dry run: pass --write to apply")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

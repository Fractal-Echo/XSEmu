#!/usr/bin/env python3
"""Build the Whiplash source mirror from the team's zip.

Whiplash is not hosted on any Git service: the team hands it out as one zip with three trees in it,
Whiplash-NVIDIA and Whiplash-AMD (Rust workspaces, GPL-3.0-or-later) and Whiplash-Launcher
(PowerShell, MIT). XSEmu Launcher builds the two runtimes from source, so this script turns the zip
into what the mirror at files.zortos.me/whiplash/ serves:

  <out>/<version>/whiplash-nvidia-source.zip   (+ .sha256)
  <out>/<version>/whiplash-amd-source.zip      (+ .sha256)
  <out>/<version>/whiplash-launcher-source.zip (+ .sha256)
  <out>/index.json                             every version, newest first (an existing one is kept)

Each archive holds one tree with its files at the top (the build runs in the archive's root), less
macOS metadata (__MACOSX/, ._*, .DS_Store) and every prebuilt program (*.exe, *.dll), plus a
PROVENANCE.txt naming where it came from. The archives are deterministic: the same zip and version
give the same bytes, so a published SHA-256 can be checked by rebuilding. The zip's file name is one
of those inputs (PROVENANCE.txt names it): 2026.11.30 was built from "Whiplash.zip". A version the
index already lists is never rebuilt into different bytes; a changed zip needs a new version.

Publishing a new version (after the new zip has been audited):

  python3 scripts/whiplash_mirror.py Whiplash.zip --version 2026.12.05 --out mirror \
      --index-from https://files.zortos.me/whiplash/index.json
  for f in mirror/2026.12.05/* mirror/index.json; do
      npx wrangler r2 object put "pub-files/whiplash/${f#mirror/}" --file "$f" --remote
  done
  python3 scripts/pin_runners.py --only whiplash-nvidia --only whiplash-amd --write

pin_runners.py reads index.json and moves the two pins in runners/catalog.json (releaseTag and
assetSha256) to the newest version that carries their archive.
"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import re
import sys
import tempfile
import urllib.request
import zipfile
from pathlib import Path, PurePosixPath

MIRROR = "https://files.zortos.me/whiplash/"
TREES = {
    "nvidia": "Whiplash-NVIDIA",
    "amd": "Whiplash-AMD",
    "launcher": "Whiplash-Launcher",
}
LINEAGE = {
    "nvidia": "Marvisak/VIctory -> fxceless/victory-fork -> trustno1-coder/VIctory-NVIDIA -> the Whiplash team "
              "(the tree's own docs/findings.md names this; its README does not).",
    "amd": "Marvisak/VIctory -> fxceless/victory-fork -> the Whiplash team (README.md, Credits, and "
           "docs/README-fxceless.md name the forks and people it carries).",
    "launcher": "An original MIT work by JordanFromIT for the Whiplash team (LICENSE).",
}
LICENCE = {
    "nvidia": "GPL-3.0-or-later. LICENSE is the original's, unchanged; third-party notices stay in the files that carry them.",
    "amd": "GPL-3.0-or-later. LICENSE is the original's, unchanged; third-party notices stay in the files that carry them.",
    "launcher": "MIT. LICENSE is the original's, unchanged.",
}
VERSION = re.compile(r"^\d{4}\.\d{2}\.\d{2}(\.\d+)?$")


def dropped(name: str) -> bool:
    """macOS metadata and prebuilt programs: never part of a source archive."""
    path = PurePosixPath(name)
    if path.parts and path.parts[0] == "__MACOSX":
        return True
    if path.name.startswith("._") or path.name == ".DS_Store":
        return True
    return path.suffix.lower() in (".exe", ".dll")


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def provenance(key: str, tree: str, version: str, date: str, original: str, original_sha: str, original_size: int,
               removed: list[str]) -> str:
    lines = [
        f"Whiplash ({tree}) source, mirrored for XSEmu Launcher",
        "",
        f"Version:    {version} (the mirror's own label; the tree has no release of its own)",
        f"Mirrored:   {date}",
        f"Mirror:     {MIRROR}{version}/whiplash-{key}-source.zip",
        f"Original:   {original}, sha256 {original_sha}, {original_size} bytes, as the Whiplash team",
        "            handed it out (not hosted on any Git service). This archive is its",
        f"            Whiplash/Whiplash/{tree}/ folder.",
        f"Lineage:    {LINEAGE[key]}",
        f"Licence:    {LICENCE[key]}",
        "Removed:    macOS metadata (__MACOSX/, ._*, .DS_Store) and prebuilt programs:",
    ]
    lines += [f"              {name}" for name in removed] or ["              (none in this tree besides metadata)"]
    lines += [
        "Nothing else was changed or added; this file is the only addition.",
        "",
    ]
    return "\n".join(lines)


def build(original: Path, version: str, date: str, out: Path) -> dict:
    raw = original.read_bytes()
    original_sha = sha256(raw)
    source = zipfile.ZipFile(io.BytesIO(raw))
    stamp = tuple(int(part) for part in date.split("-")) + (0, 0, 0)
    folder = out / version
    folder.mkdir(parents=True, exist_ok=True)
    files = {}
    for key, tree in TREES.items():
        prefix = f"Whiplash/Whiplash/{tree}/"
        members = sorted((i for i in source.infolist() if i.filename.startswith(prefix) and not i.is_dir()), key=lambda i: i.filename)
        removed = sorted(i.filename[len(prefix):] for i in members if dropped(i.filename) and not PurePosixPath(i.filename).name.startswith("._"))
        kept = [i for i in members if not dropped(i.filename)]
        if not kept:
            raise SystemExit(f"{original} has no {prefix} tree")
        buffer = io.BytesIO()
        with zipfile.ZipFile(buffer, "w") as archive:
            def add(name: str, data: bytes) -> None:
                info = zipfile.ZipInfo(name, date_time=stamp)
                info.compress_type = zipfile.ZIP_DEFLATED
                info.external_attr = 0o644 << 16
                info.create_system = 3
                archive.writestr(info, data, compresslevel=9)

            for member in kept:
                add(member.filename[len(prefix):], source.read(member))
            add("PROVENANCE.txt", provenance(key, tree, version, date, original.name, original_sha, len(raw), removed).encode())
        data = buffer.getvalue()
        name = f"whiplash-{key}-source.zip"
        (folder / name).write_bytes(data)
        digest = sha256(data)
        (folder / f"{name}.sha256").write_text(f"{digest}  {name}\n", encoding="utf-8")
        files[key] = {"name": name, "url": f"{MIRROR}{version}/{name}", "sha256": digest, "size": len(data)}
    return {
        "version": version,
        "date": date,
        "original": {"name": original.name, "sha256": original_sha, "size": len(raw)},
        "files": files,
    }


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Build the Whiplash source mirror from the team's zip.")
    parser.add_argument("zip", type=Path, help="the Whiplash zip as the team handed it out")
    parser.add_argument("--version", required=True, help="the mirror's label for it, YYYY.MM.DD[.N]")
    parser.add_argument("--date", default=None, help="the mirror date, YYYY-MM-DD (default: from --version)")
    parser.add_argument("--out", type=Path, required=True, help="the folder to write the mirror into")
    parser.add_argument("--index-from", default=None, help="an index.json (path or URL) whose versions are kept")
    args = parser.parse_args(argv)
    if not VERSION.match(args.version):
        parser.error("--version must look like 2026.11.30 or 2026.11.30.2")
    date = args.date or "-".join(args.version.split(".")[:3])

    versions = []
    if args.index_from:
        if re.match(r"^https?://", args.index_from):
            # the mirror's host refuses Python's default User-Agent
            request = urllib.request.Request(args.index_from, headers={"User-Agent": "xsemu-whiplash-mirror"})
            with urllib.request.urlopen(request, timeout=30) as answer:
                versions = json.loads(answer.read().decode("utf-8")).get("versions", [])
        else:
            versions = json.loads(Path(args.index_from).read_text(encoding="utf-8")).get("versions", [])
    args.out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.out) as staging:
        entry = build(args.zip, args.version, date, Path(staging))
        for published in (v for v in versions if v.get("version") == args.version):
            pinned = {f.get("name"): f.get("sha256") for f in (published.get("files") or {}).values()}
            if pinned != {f["name"]: f["sha256"] for f in entry["files"].values()}:
                print(f"{args.version} is already published with other bytes; give this zip a new --version", file=sys.stderr)
                return 1
        (args.out / args.version).mkdir(exist_ok=True)
        for built in (Path(staging) / args.version).iterdir():
            built.replace(args.out / args.version / built.name)
    versions = [entry] + [v for v in versions if v.get("version") != args.version]
    versions.sort(key=lambda v: [int(p) for p in v["version"].split(".")], reverse=True)
    index = {"name": "Whiplash source mirror for XSEmu Launcher", "mirror": MIRROR, "versions": versions}
    (args.out / "index.json").write_text(json.dumps(index, indent=1) + "\n", encoding="utf-8")
    for key, f in entry["files"].items():
        print(f"{key:8} {f['sha256']}  {f['size']:>9}  {f['url']}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

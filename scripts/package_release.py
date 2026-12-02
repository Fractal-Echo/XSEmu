#!/usr/bin/env python3
"""Package one XSEmu release: the launcher and the manifest.

A release publishes the launcher only; the launcher updates itself from it
(launcher/src/core/UpdateService.cpp). The manifest names the launcher's asset with its SHA-256:

  XSEmuLauncher-windows.zip   XSEmuLauncher/bin/**  the launcher and its Qt runtime
  xsemu-manifest.json         schema 1: the tag and the launcher's entry

The script only assembles files; .github/workflows/release.yml builds them, then hands the result to
`gh release create`. Run it by hand the same way:

  cmake -S launcher -B build -G Ninja -DCMAKE_BUILD_TYPE=Release -DXSEMU_LAUNCHER_VERSION=0.1.0-pre.2
  cmake --build build && cmake --install build --prefix dist
  python3 scripts/package_release.py --dist dist/bin --out out --version 0.1.0-pre.2 --tag v0.1.0-pre.2

Nothing here touches game data, keys or saves: the inputs are the launcher's install tree and
optionally Microsoft's VC++ runtime installer.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import shutil
import sys
import zipfile
from pathlib import Path

LAUNCHER_ASSET = "XSEmuLauncher-windows.zip"
MANIFEST_ASSET = "xsemu-manifest.json"
BUNDLE_DIR = "XSEmuLauncher"
# A zip entry from before 1980 upsets some unpackers; a fixed stamp also keeps the archive
# byte-identical between runs, so the SHA-256 in the manifest is reproducible.
STAMP = (2026, 1, 1, 0, 0, 0)


def sha256_of(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def write_zip(zip_path: Path, files: list[tuple[str, Path]]) -> None:
    """Zip the given (archive name, file) pairs, sorted, with a fixed timestamp."""
    with zipfile.ZipFile(zip_path, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as archive:
        for name, source in sorted(files):
            info = zipfile.ZipInfo(name, STAMP)
            info.compress_type = zipfile.ZIP_DEFLATED
            info.external_attr = (0o755 if source.suffix.lower() == ".exe" else 0o644) << 16
            archive.writestr(info, source.read_bytes())


def tree_files(root: Path) -> list[Path]:
    return sorted(p for p in root.rglob("*") if p.is_file())


def assemble(bundle: Path, dist: Path, vc_redist: Path | None) -> None:
    bin_dir = bundle / "bin"
    if bin_dir.exists():
        shutil.rmtree(bin_dir)
    shutil.copytree(dist, bin_dir)
    if not (bin_dir / "XSEmuLauncher.exe").is_file():
        raise SystemExit(f"{dist} has no XSEmuLauncher.exe; run cmake --install first")
    if vc_redist is not None:
        shutil.copy2(vc_redist, bin_dir / vc_redist.name)


def build(version: str, tag: str, dist: Path, out: Path, vc_redist: Path | None, notes: Path | None,
          changes: Path | None = None) -> dict:
    if out.exists():
        shutil.rmtree(out)
    bundle = out / BUNDLE_DIR
    assemble(bundle, dist, vc_redist)

    launcher_zip = out / LAUNCHER_ASSET
    write_zip(launcher_zip, [(str(p.relative_to(out)).replace("\\", "/"), p) for p in tree_files(bundle)])

    manifest = {
        "schema": 1,
        "tag": tag,
        "version": version,
        "prerelease": "-" in version,
        "launcher": {
            "version": version,
            "asset": LAUNCHER_ASSET,
            "sha256": sha256_of(launcher_zip),
            "size": launcher_zip.stat().st_size,
        },
    }
    (out / MANIFEST_ASSET).write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    if notes is not None:
        what_is_new = changes.read_text(encoding="utf-8").strip() if changes is not None else ""
        notes.write_text(release_notes(manifest, vc_redist is not None, what_is_new), encoding="utf-8")
    return manifest


def release_notes(manifest: dict, with_redist: bool, what_is_new: str = "") -> str:
    launcher = manifest["launcher"]
    version = manifest["version"]
    install = [
        "1. Unzip **%s** anywhere; it holds `%s/bin/`." % (launcher["asset"], BUNDLE_DIR),
        "2. Start `%s/bin/XSEmuLauncher.exe`." % BUNDLE_DIR,
        "3. Add your game folder in the launcher.",
    ]
    if with_redist:
        install.append("")
        install.append("If Windows reports a missing runtime, run `%s/bin/vc_redist.x64.exe`." % BUNDLE_DIR)
    table = [
        "| File | What it is | SHA-256 |",
        "| --- | --- | --- |",
        "| %s | The launcher, Qt 6 / MSVC x64 | `%s` |" % (launcher["asset"], launcher["sha256"]),
    ]
    return "\n".join([
        "# XSEmu %s" % version,
        "",
        "The launcher, built from this tag by the release workflow.",
        "",
        *([what_is_new, ""] if what_is_new else []),
        "## Install",
        "",
        *install,
        "",
        "Updates: Settings → Updates checks this repository's releases and updates the launcher. The "
        "asset is checked against the SHA-256 below before it is used, the previous copy is kept until "
        "the new one has started, and nothing updates while a game runs.",
        "",
        "## Assets",
        "",
        *table,
        "",
        "## Source and licence",
        "",
        "The source is this repository at tag `%s`: **GPL-3.0-or-later** (`LICENSE`), and every file "
        "the project took from elsewhere, with its licence and how it is used, is listed in "
        "`THIRD_PARTY.md`. The launcher ships Qt 6 under the LGPL-3.0. No game files, keys or saves "
        "are included, and none are downloaded." % manifest["tag"],
        "",
    ])


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Package one XSEmu release.")
    parser.add_argument("--version", required=True, help="the release's version, e.g. 0.1.0-pre.2")
    parser.add_argument("--tag", required=True, help="the release's git tag, e.g. v0.1.0-pre.2")
    parser.add_argument("--dist", required=True, type=Path, help="the launcher's install tree (…/bin)")
    parser.add_argument("--out", required=True, type=Path, help="where the assets are written")
    parser.add_argument("--vc-redist", type=Path, default=None, help="Microsoft's VC++ runtime installer")
    parser.add_argument("--notes", type=Path, default=None, help="write the release body here")
    parser.add_argument("--changes", type=Path, default=None,
                        help="what is new in this release (docs/releases/<tag>.md), put at the top of the body")
    args = parser.parse_args(argv)
    manifest = build(args.version, args.tag, args.dist, args.out, args.vc_redist, args.notes, args.changes)
    entry = manifest["launcher"]
    print("%-48s %8d bytes  %s" % (entry["asset"], entry["size"], entry["sha256"]))
    print("%-48s %8d bytes" % (MANIFEST_ASSET, (args.out / MANIFEST_ASSET).stat().st_size))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

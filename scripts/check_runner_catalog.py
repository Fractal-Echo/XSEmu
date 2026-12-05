#!/usr/bin/env python3
"""Check runners/catalog.json before it reaches the launcher.

The launcher reads the catalog from main at every start, so a broken entry reaches players at their
next launch. This script checks the file against runners/catalog.schema.json and then the rules a
schema cannot say:

  * every id is used once (settings, install folders and Runs with choices name runners by id),
  * replacedBy and carrySettings' fromRunner name a runner in the list,
  * a release runner that is not replaced names a repo, or an assetUrl holding {tag} (an index.json
    beside the {tag} folders lists its versions): otherwise nothing (the launcher's update check,
    scripts/pin_runners.py) can look for a newer release of it,
  * a mirror is not the runner's own repository, and no mirror is listed twice,
  * brokenVersions never names the pin (the launcher would refuse to run the version it installs), and
    is not set on a replaced runner (it has no update to offer),
  * a switch that passes "--" (what follows is the game's) is the last to pass arguments: the launcher
    passes each switch's arguments in order and then each setting's, so any that came later would
    reach the game,
  * the file is exactly what runner_catalog.dumps writes for it, so every change is the lines it
    changes and nothing else.

It prints "ok: N runners", or one "<runner id or path>: <message>" line per problem and exits 1. The
schema check needs the jsonschema package; without it the script says so and exits 2 rather than
pass a file it could not check.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

import runner_catalog


def problems(path: Path, validator) -> list[str]:
    """Every problem with the catalog at `path`, each as "<runner id or path>: <message>"."""
    text = path.read_text(encoding="utf-8")
    try:
        catalog = json.loads(text)
    except ValueError as error:
        return [f"{path}: not JSON ({error})"]
    runners = catalog.get("runners") if isinstance(catalog, dict) else None
    runners = [r for r in runners if isinstance(r, dict)] if isinstance(runners, list) else []

    def name(index) -> str:
        entry = catalog["runners"][index]
        runner_id = entry.get("id") if isinstance(entry, dict) else None
        return runner_id if isinstance(runner_id, str) and runner_id else f"runners[{index}]"

    out = []
    for error in validator.iter_errors(catalog):
        where = list(error.absolute_path)
        if len(where) >= 2 and where[0] == "runners" and isinstance(where[1], int):
            field = "/".join(map(str, where[2:]))
            out.append(f"{name(where[1])}: {field + ': ' if field else ''}{error.message}")
        else:
            out.append(f"{path}: {'/'.join(map(str, where)) + ': ' if where else ''}{error.message}")

    ids = [r.get("id") for r in runners if isinstance(r.get("id"), str)]
    seen = set()
    for runner_id in ids:
        if runner_id in seen:
            out.append(f"{runner_id}: the id is used by more than one runner")
        seen.add(runner_id)
    for runner in runners:
        runner_id = runner.get("id")
        replaced_by = runner.get("replacedBy")
        if replaced_by is not None and replaced_by not in ids:
            out.append(f"{runner_id}: replacedBy names {replaced_by!r}, which is not in the list")
        for carry in runner.get("carrySettings") or []:
            source = carry.get("fromRunner") if isinstance(carry, dict) else None
            if source is not None and source not in ids:
                out.append(f"{runner_id}: carrySettings' fromRunner names {source!r}, which is not in the list")
        # a wrong type is the schema's finding; here it only must not stop the other checks
        as_text = lambda value: value if isinstance(value, str) else ""  # noqa: E731
        homes = [(as_text(runner.get("forge")).rstrip("/").lower(), as_text(runner.get("repo")).lower())]
        mirrors = runner.get("mirrors")
        for mirror in mirrors if isinstance(mirrors, list) else []:
            if not isinstance(mirror, dict) or not as_text(mirror.get("repo")):
                continue
            home = (as_text(mirror.get("forge")).rstrip("/").lower(), mirror["repo"].lower())
            if home in homes:
                where = f"{mirror.get('forge') or 'GitHub'} {mirror['repo']}"
                out.append(f"{runner_id}: the mirror {where} is " + ("the runner's own repository" if home == homes[0] else "listed twice"))
            homes.append(home)
        if runner.get("install") == "release" and not runner.get("repo") and not replaced_by and "{tag}" not in as_text(runner.get("assetUrl")):
            out.append(f"{runner_id}: a release runner that is not replaced must name a repo or an assetUrl holding {{tag}}, "
                       "or nothing can look for a newer release")
        as_list = lambda value: value if isinstance(value, list) else []  # noqa: E731
        listed = lambda value: [item for item in as_list(value) if isinstance(item, dict)]  # noqa: E731
        passing = [(o.get("key"), as_list(o.get("arguments")) + as_list(o.get("offArguments"))) for o in listed(runner.get("options"))]
        passing += [(s.get("key"), as_list(s.get("arguments"))) for s in listed(runner.get("settings"))]
        passing = [(key, args) for key, args in passing if args]
        for n, (key, args) in enumerate(passing[:-1]):
            if "--" in args:
                out.append(f"{runner_id}: the switch {key!r} passes \"--\" but {passing[n + 1][0]!r} passes arguments after it, "
                           "which would reach the game")

    for runner in runners:
        broken = runner.get("brokenVersions")
        if not isinstance(broken, list) or not broken:
            continue
        # the pin as the launcher takes it (RunnerSpec::pinnedVersion): a source build's commit, else the tag
        tag, commit = runner.get("releaseTag"), runner.get("commit")
        pin = commit[:7] if runner.get("install") == "source" and isinstance(commit, str) and commit else tag if isinstance(tag, str) else ""
        if pin and any(isinstance(v, str) and v.lower() == pin.lower() for v in broken):
            out.append(f"{runner.get('id')}: brokenVersions names the pinned version {pin!r}")
        if runner.get("replacedBy") is not None:
            out.append(f"{runner.get('id')}: brokenVersions is set on a replaced runner, which has no update to offer")

    canonical = runner_catalog.dumps(catalog)
    if text != canonical:
        line = next((n for n, (a, b) in enumerate(zip(text.splitlines(), canonical.splitlines()), 1) if a != b),
                    min(len(text.splitlines()), len(canonical.splitlines())) + 1)
        out.append(f"{path}: not in the canonical form runner_catalog.dumps writes (first difference at line {line}); "
                   "write it with runner_catalog.dumps")
    return out


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Check the runner catalog against its schema and rules.")
    parser.add_argument("file", nargs="?", type=Path, default=runner_catalog.CATALOG, help="the catalog to check")
    args = parser.parse_args(argv)
    try:
        from jsonschema import Draft202012Validator
    except ImportError:
        print("jsonschema is not installed, so the catalog cannot be checked: pip install jsonschema", file=sys.stderr)
        return 2
    schema = json.loads(runner_catalog.SCHEMA.read_text(encoding="utf-8"))
    found = problems(args.file, Draft202012Validator(schema))
    for problem in found:
        print(problem)
    if found:
        return 1
    print(f"ok: {len(runner_catalog.load(args.file)['runners'])} runners")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

"""runners/catalog.json: where it is, how it is read, and the one way it is written.

The launcher's runner list lives in that file (the schema is runners/catalog.schema.json). Every
script that rewrites it writes it through `dumps`, so a change is the lines it changes and nothing
else, and `scripts/check_runner_catalog.py` refuses a file that is not in this form.
"""

from __future__ import annotations

import json
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CATALOG = ROOT / "runners" / "catalog.json"
SCHEMA = ROOT / "runners" / "catalog.schema.json"
SCHEMA_VERSION = 1
WIDTH = 120


def load(path: Path = CATALOG) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def dumps(value) -> str:
    """Two-space indents; a list or object goes on one line when it fits in WIDTH columns."""
    return _dump(value, 0, 0) + "\n"


def _dump(value, indent: int, used: int) -> str:
    flat = json.dumps(value, ensure_ascii=False, separators=(", ", ": "))
    if not isinstance(value, (list, dict)) or not value or indent + used + len(flat) <= WIDTH:
        return flat
    pad = " " * (indent + 2)
    if isinstance(value, list):
        items = [pad + _dump(item, indent + 2, 0) for item in value]
        return "[\n" + ",\n".join(items) + "\n" + " " * indent + "]"
    items = []
    for key, item in value.items():
        head = json.dumps(key, ensure_ascii=False) + ": "
        items.append(pad + head + _dump(item, indent + 2, len(head)))
    return "{\n" + ",\n".join(items) + "\n" + " " * indent + "}"

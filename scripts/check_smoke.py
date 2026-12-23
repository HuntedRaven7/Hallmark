#!/usr/bin/env python3
"""Check headless Rune smoke artifacts: a real PNG and a populated element tree."""

import json
import struct
import sys
from pathlib import Path


def check_png(path: Path) -> None:
    data = path.read_bytes()
    if not data.startswith(b"\x89PNG\r\n\x1a\n"):
        raise SystemExit(f"ERROR: {path} is not a PNG")
    if len(data) < 24:
        raise SystemExit(f"ERROR: {path} is truncated")
    width, height = struct.unpack(">II", data[16:24])
    if width == 0 or height == 0:
        raise SystemExit(f"ERROR: {path} has zero dimensions")
    print(f"OK: {path} is a {width}x{height} PNG ({len(data)} bytes)")


def check_tree(path: Path) -> None:
    tree = json.loads(path.read_text(encoding="utf-8"))
    text = json.dumps(tree)
    for key in ("hallmark-window", "diff-header", "diff-viewport", "diff-title"):
        if key not in text:
            raise SystemExit(f"ERROR: {path} element tree does not contain key {key!r}")
    print(f"OK: {path} element tree contains the expected diff view keys")


def main() -> int:
    if len(sys.argv) != 3:
        raise SystemExit("usage: check_smoke.py <snap.png> <tree.json>")
    check_png(Path(sys.argv[1]))
    check_tree(Path(sys.argv[2]))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

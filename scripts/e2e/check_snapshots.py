#!/usr/bin/env python3
"""Validate headless E2E PNG + element-tree artifacts produced by the milestone suite.

Usage: python3 scripts/e2e/check_snapshots.py <HALLMARK_E2E_OUT>

Every capture directory is expected to contain `snap.png` and `tree.json`. The check verifies
PNG signature/IHDR dimensions, the presence of keyed elements, and the absence of Rune layout or
duplicate-key warnings. It is deliberately platform-neutral so it runs on Linux, macOS and Windows.
"""

import json
import struct
import sys
from pathlib import Path

PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
REQUIRED_KEYS = ("hallmark-window", "shell-status")


def check_png(path: Path) -> tuple[int, int]:
    data = path.read_bytes()
    if not data.startswith(PNG_SIGNATURE):
        raise SystemExit(f"ERROR: {path} is not a PNG")
    if len(data) < 24 or data[12:16] != b"IHDR":
        raise SystemExit(f"ERROR: {path} is missing a valid IHDR chunk")
    width, height = struct.unpack(">II", data[16:24])
    if width == 0 or height == 0:
        raise SystemExit(f"ERROR: {path} has zero dimensions")
    return width, height


def check_tree(path: Path) -> int:
    tree = json.loads(path.read_text(encoding="utf-8"))
    warnings = tree.get("warnings", [])
    if warnings:
        raise SystemExit(f"ERROR: {path} has element-tree warnings: {warnings}")
    elements = tree.get("elements", [])
    keys = {element.get("key") for element in elements}
    for key in REQUIRED_KEYS:
        if key not in keys:
            raise SystemExit(f"ERROR: {path} missing key {key!r}")
    return len(elements)


def main() -> int:
    if len(sys.argv) != 2:
        raise SystemExit("usage: check_snapshots.py <HALLMARK_E2E_OUT>")
    root = Path(sys.argv[1])
    captures = sorted(path.parent for path in root.rglob("snap.png"))
    if not captures:
        raise SystemExit(f"ERROR: no E2E snapshots found under {root}")
    for capture_dir in captures:
        width, height = check_png(capture_dir / "snap.png")
        tree_path = capture_dir / "tree.json"
        if not tree_path.is_file():
            raise SystemExit(f"ERROR: {capture_dir} is missing tree.json")
        count = check_tree(tree_path)
        rel = capture_dir.relative_to(root)
        print(f"OK: {rel} — {width}x{height} PNG, {count} elements")
    print(f"OK: validated {len(captures)} headless captures")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

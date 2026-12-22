#!/usr/bin/env python3
"""Assert shell element-tree keys, accessibility roles, and labels in headless output."""

import json
import sys
from pathlib import Path

REQUIRED_KEYS = (
    "hallmark-window",
    "diff-header",
    "diff-viewport",
    "diff-title",
    "header-palette-button",
    "shell-sidebar",
    "nav-changes",
    "shell-status",
)

REQUIRED_ROLES = ("application", "banner", "button", "navigation", "main", "region", "status")

REQUIRED_LABELS = (
    "Hallmark",
    "Hallmark toolbar",
    "Open command palette",
    "Main navigation",
    "Main pane",
    "Unified diff",
    "Status bar",
)


def main() -> int:
    if len(sys.argv) != 2:
        raise SystemExit("usage: check_shell.py <tree.json>")
    tree = json.loads(Path(sys.argv[1]).read_text())
    text = json.dumps(tree)
    for key in REQUIRED_KEYS:
        if key not in text:
            raise SystemExit(f"ERROR: element tree missing key {key!r}")
    for role in REQUIRED_ROLES:
        if role not in text:
            raise SystemExit(f"ERROR: element tree missing accessibility role {role!r}")
    for label in REQUIRED_LABELS:
        if label not in text:
            raise SystemExit(f"ERROR: element tree missing accessibility label {label!r}")
    print(f"OK: {sys.argv[1]} contains shell keys, roles and labels")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

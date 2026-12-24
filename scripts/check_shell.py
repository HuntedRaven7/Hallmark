#!/usr/bin/env python3
"""Assert shell element-tree keys, accessibility roles, and labels in headless output."""

import json
import sys
from pathlib import Path

BASE_KEYS = (
    "hallmark-window",
    "diff-header",
    "diff-viewport",
    "diff-title",
    "header-palette-button",
    "shell-sidebar",
    "nav-changes",
    "shell-status",
)
BASE_ROLES = ("application", "banner", "button", "navigation", "main", "region", "status")
BASE_LABELS = (
    "Hallmark",
    "Hallmark toolbar",
    "Open command palette",
    "Main navigation",
    "Main pane",
    "Unified diff",
    "Status bar",
)

# While the modal palette is open, covered background controls leave the accessibility tree.
PALETTE_KEYS = (
    "command-palette",
    "palette-search",
    "palette-results",
    "palette-result-view.history",
    "palette-hint",
)
PALETTE_ROLES = ("dialog", "textbox", "listbox", "option")
PALETTE_LABELS = (
    "Command palette",
    "Search commands",
    "Matching commands",
    "Go to History",
)


def main() -> int:
    args = sys.argv[1:]
    palette = "--palette" in args
    paths = [a for a in args if not a.startswith("--")]
    if len(paths) != 1:
        raise SystemExit("usage: check_shell.py [--palette] <tree.json>")
    tree = json.loads(Path(paths[0]).read_text(encoding="utf-8"))
    text = json.dumps(tree)
    keys = PALETTE_KEYS if palette else BASE_KEYS
    roles = PALETTE_ROLES if palette else BASE_ROLES
    labels = PALETTE_LABELS if palette else BASE_LABELS
    for key in keys:
        if key not in text:
            raise SystemExit(f"ERROR: element tree missing key {key!r}")
    for role in roles:
        if role not in text:
            raise SystemExit(f"ERROR: element tree missing accessibility role {role!r}")
    for label in labels:
        if label not in text:
            raise SystemExit(f"ERROR: element tree missing accessibility label {label!r}")
    print(f"OK: {paths[0]} contains shell keys, roles and labels")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

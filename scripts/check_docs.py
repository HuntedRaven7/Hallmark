#!/usr/bin/env python3
"""Check Hallmark's documentation links, ADR index and generated keyboard reference.

Usage:
    python3 scripts/check_docs.py              # verify everything
    python3 scripts/check_docs.py --update-keyboard  # regenerate docs/keyboard.md

The keyboard reference is generated from the same `Command` definitions that
`default_commands()` in `crates/hallmark-app/src/shell.rs` returns. The authoritative
check is `crates/hallmark-app/tests/keyboard_reference.rs`, which renders the table from
`CommandRegistry`; this script reproduces that rendering so CI's docs job catches stale
docs without a Rust build, and provides an offline regeneration path.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TOP_LEVEL_DOCS = ["README.md", "CONTRIBUTING.md", "SECURITY.md"]
COMMAND_SOURCE_ORDER = [
    "crates/hallmark-app/src/shell.rs",
    "crates/hallmark-app/src/diff_view.rs",
    "crates/hallmark-app/src/history.rs",
    "crates/hallmark-app/src/changes.rs",
    "crates/hallmark-app/src/pre_push.rs",
    "crates/hallmark-app/src/reorder.rs",
    "crates/hallmark-app/src/worktree_dashboard.rs",
    "crates/hallmark-app/src/agent_review.rs",
    "crates/hallmark-app/src/agent_task_tab.rs",
    "crates/hallmark-app/src/tabs.rs",
    "crates/hallmark-app/src/pr_review.rs",
    "crates/hallmark-app/src/lane_board.rs",
    "crates/hallmark-app/src/split_view.rs",
    "crates/hallmark-app/src/focus_pane.rs",
    "crates/hallmark-app/src/desktop.rs",
    "crates/hallmark-app/src/theme.rs",
]
KEYBOARD_TEST = "crates/hallmark-app/tests/keyboard_reference.rs"
KEYBOARD_DOC = "docs/keyboard.md"

LINK_RE = re.compile(r"!?\[[^\]]*\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)")
HEADING_RE = re.compile(r"^(#{1,6})\s+(.+?)\s*#*\s*$", re.MULTILINE)
FENCE_RE = re.compile(r"^```.*?^```", re.MULTILINE | re.DOTALL)
HTML_COMMENT_RE = re.compile(r"<!--.*?-->", re.DOTALL)
INLINE_CODE_RE = re.compile(r"`[^`\n]*`")
COMMAND_RE = re.compile(
    r"Command\s*\{\s*"
    r'id:\s*"([^"]+)",\s*'
    r'title:\s*"([^"]+)",\s*'
    r'category:\s*"([^"]+)",\s*'
    r"chord:\s*(.*?),\s*"
    r"run:",
    re.DOTALL,
)

# Rune key_table::MODS and NAMED_KEYS labels, for Chord::Display / Chord::label_on.
CANONICAL_MODS = [
    ("Primary", "mod"),
    ("Ctrl", "ctrl"),
    ("Alt", "alt"),
    ("Shift", "shift"),
    ("Super", "super"),
    ("Hyper", "hyper"),
]
MAC_MODS = [
    ("Ctrl", "⌃"),
    ("Alt", "⌥"),
    ("Shift", "⇧"),
    ("Primary", "⌘"),
    ("Super", "⌘"),
    ("Hyper", "Hyper"),
]
PC_MODS = [
    ("Primary", "Ctrl"),
    ("Alt", "Alt"),
    ("Shift", "Shift"),
    ("Super", "Super"),
    ("Hyper", "Hyper"),
]
NAMED_KEY_LABELS = {
    # ChordKey variant: (canonical Display, macOS label, PC label)
    "Enter": ("enter", "↩", "Enter"),
    "Tab": ("tab", "⇥", "Tab"),
    "Escape": ("escape", "⎋", "Esc"),
    "Backspace": ("backspace", "⌫", "Backspace"),
    "Delete": ("delete", "⌦", "Delete"),
    "Insert": ("insert", "Insert", "Insert"),
    "Home": ("home", "↖", "Home"),
    "End": ("end", "↘", "End"),
    "PageUp": ("pageup", "⇞", "Page Up"),
    "PageDown": ("pagedown", "⇟", "Page Down"),
    "Left": ("left", "←", "←"),
    "Right": ("right", "→", "→"),
    "Up": ("up", "↑", "↑"),
    "Down": ("down", "↓", "↓"),
}
HELPER_MODS = {
    "mod_key": ["Primary"],
    "mod_alt_key": ["Primary", "Alt"],
    "mod_shift_key": ["Primary", "Shift"],
    "primary_key": ["Primary"],
    "alt_key": ["Alt"],
    "Chord::new": [],
    "shift_alt_key": ["Alt", "Shift"],
    "alt_shift_key": ["Alt", "Shift"],
    "mod_alt_shift_key": ["Primary", "Alt", "Shift"],
}


def strip_markdown_code(text: str) -> str:
    text = HTML_COMMENT_RE.sub("", text)
    text = FENCE_RE.sub("", text)
    return INLINE_CODE_RE.sub("", text)


def slugify(heading: str) -> str:
    heading = INLINE_CODE_RE.sub("", heading)
    heading = re.sub(r"!?\[([^\]]*)\]\([^)]*\)", r"\1", heading)
    heading = re.sub(r"[*_~]", "", heading)
    heading = heading.strip().lower()
    heading = re.sub(r"[^\w\s-]", "", heading)
    return re.sub(r"\s+", "-", heading)


def heading_anchors(text: str) -> set[str]:
    anchors: set[str] = set()
    seen: dict[str, int] = {}
    for _, heading in HEADING_RE.findall(strip_markdown_code(text)):
        base = slugify(heading)
        if not base:
            continue
        count = seen.get(base, 0)
        seen[base] = count + 1
        anchors.add(base if count == 0 else f"{base}-{count}")
    return anchors


def markdown_files() -> list[Path]:
    files = [ROOT / name for name in TOP_LEVEL_DOCS]
    files.extend(sorted((ROOT / "docs").rglob("*.md")))
    return files


def check_links() -> list[str]:
    errors: list[str] = []
    anchor_cache: dict[Path, set[str]] = {}
    link_count = 0
    for path in markdown_files():
        text = path.read_text(encoding="utf-8")
        clean = strip_markdown_code(text)
        for raw_target in LINK_RE.findall(clean):
            target = raw_target.strip()
            if re.match(r"^[a-zA-Z][a-zA-Z0-9+.-]*:", target):
                continue
            link_count += 1
            file_part, sep, anchor = target.partition("#")
            if file_part:
                resolved = (path.parent / file_part).resolve()
                if not resolved.exists():
                    errors.append(f"{path.relative_to(ROOT)}: broken link {target!r}")
                    continue
                if resolved.suffix != ".md":
                    continue
                if resolved not in anchor_cache:
                    anchor_cache[resolved] = heading_anchors(
                        resolved.read_text(encoding="utf-8")
                    )
                valid_anchors = anchor_cache[resolved]
            else:
                resolved = path
                if resolved not in anchor_cache:
                    anchor_cache[resolved] = heading_anchors(text)
                valid_anchors = anchor_cache[resolved]
            if sep and anchor and anchor not in valid_anchors:
                errors.append(
                    f"{path.relative_to(ROOT)}: broken anchor {target!r} "
                    f"(available: {', '.join(sorted(valid_anchors))})"
                )
    print(f"Checked {link_count} relative Markdown links in {len(markdown_files())} files")
    return errors


def check_adrs() -> list[str]:
    errors: list[str] = []
    adr_dir = ROOT / "docs" / "adr"
    index = adr_dir / "README.md"
    if not index.is_file():
        return ["docs/adr/README.md is missing"]
    index_text = index.read_text(encoding="utf-8")
    adrs = sorted(p for p in adr_dir.glob("*.md") if p.name != "README.md")
    if not adrs:
        errors.append("docs/adr/ contains no ADRs")
    for adr in adrs:
        rel = adr.relative_to(ROOT).as_posix()
        if adr.name not in index_text:
            errors.append(f"docs/adr/README.md does not link to {rel}")
        text = adr.read_text(encoding="utf-8")
        if not re.search(r"^-\s*Status:", text, re.MULTILINE):
            errors.append(f"{rel}: missing '- Status:' metadata")
        if not re.search(r"^-\s*Date:", text, re.MULTILINE):
            errors.append(f"{rel}: missing '- Date:' metadata")
    print(f"Checked {len(adrs)} ADRs against docs/adr/README.md")
    return errors


def parse_chord(expr: str) -> tuple[str, str, str]:
    """Return (canonical Display, macOS label, Linux/Windows label) for a Rust Chord expression."""
    expr = re.sub(r"\s+", " ", expr.strip())
    mods: list[str] = []
    key_match = re.search(r"ChordKey::Char\('([^']+)'\)|ChordKey::([A-Za-z]+)", expr)
    if not key_match:
        raise ValueError(f"unrecognized ChordKey in {expr!r}")
    char_key, named_key = key_match.group(1), key_match.group(2)
    helper = re.match(r"^([A-Za-z_:]+)\(", expr)
    if helper and helper.group(1) in HELPER_MODS:
        mods.extend(HELPER_MODS[helper.group(1)])
    mods.extend(re.findall(r"\.with\(ChordMod::([A-Za-z]+)\)", expr))
    if not helper and not expr.startswith("Chord::new("):
        raise ValueError(f"unrecognized Chord expression {expr!r}")
    unique_mods = set(mods)
    if char_key is not None:
        canonical_key = char_key
        mac_key = char_key.upper()
        pc_key = char_key.upper()
    else:
        if named_key not in NAMED_KEY_LABELS:
            raise ValueError(f"unrecognized ChordKey::{named_key}")
        canonical_key, mac_key, pc_key = NAMED_KEY_LABELS[named_key]

    canonical = "+".join(
        [alias for mod, alias in CANONICAL_MODS if mod in unique_mods] + [canonical_key]
    )
    mac_label = "".join(
        [label for mod, label in MAC_MODS if mod in unique_mods] + [mac_key]
    )
    pc_label = "+".join(
        [label for mod, label in PC_MODS if mod in unique_mods] + [pc_key]
    )
    return canonical, mac_label, pc_label


def read_commands() -> list[tuple[str, str, str, str, str, str]]:
    commands: list[tuple[str, str, str, str, str, str]] = []
    for rel in COMMAND_SOURCE_ORDER:
        source = (ROOT / rel).read_text(encoding="utf-8")
        if rel.endswith("shell.rs"):
            start = source.index("pub fn default_commands()")
            end = source.index("commands.extend(diff_view::commands());", start)
            source = source[start:end]
        for match in COMMAND_RE.finditer(source):
            cmd_id, title, category, chord_expr = match.groups()
            canonical, mac_label, pc_label = parse_chord(chord_expr)
            commands.append((category, title, canonical, mac_label, pc_label, cmd_id))
    return commands


def keyboard_header() -> str:
    source = (ROOT / KEYBOARD_TEST).read_text(encoding="utf-8")
    match = re.search(r'const HEADER: &str = r#"(.*?)"#;', source, re.DOTALL)
    if not match:
        raise ValueError(f"could not find HEADER in {KEYBOARD_TEST}")
    return match.group(1)


def generate_keyboard_reference() -> str:
    commands = read_commands()
    categories: dict[str, list[tuple[str, str, str, str, str, str]]] = {}
    for row in commands:
        categories.setdefault(row[0], []).append(row)

    out = keyboard_header() + "\n"
    for index, (category, entries) in enumerate(categories.items()):
        if index > 0:
            out += "\n"
        out += f"## {category}\n\n"
        out += "| Command | Settings chord | macOS | Linux / Windows | Command ID |\n"
        out += "| --- | --- | --- | --- | --- |\n"
        for _, title, canonical, mac_label, pc_label, cmd_id in entries:
            out += f"| {title} | `{canonical}` | `{mac_label}` | `{pc_label}` | `{cmd_id}` |\n"
    return out


def check_keyboard() -> list[str]:
    try:
        expected = generate_keyboard_reference()
    except (ValueError, OSError) as err:
        return [f"could not generate keyboard reference: {err}"]
    path = ROOT / KEYBOARD_DOC
    actual = path.read_text(encoding="utf-8") if path.is_file() else ""
    if actual != expected:
        return [
            f"{KEYBOARD_DOC} is stale; run "
            "`python3 scripts/check_docs.py --update-keyboard` or "
            "`HALLMARK_UPDATE_KEYBOARD_DOCS=1 cargo test -p hallmark-app --test keyboard_reference`"
        ]
    print(
        f"Checked {KEYBOARD_DOC}: {len(read_commands())} commands match "
        "the command registry"
    )
    return []


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--update-keyboard",
        action="store_true",
        help="regenerate docs/keyboard.md from the command definitions",
    )
    args = parser.parse_args()
    if args.update_keyboard:
        content = generate_keyboard_reference()
        (ROOT / KEYBOARD_DOC).write_text(content, encoding="utf-8")
        print(f"Wrote {KEYBOARD_DOC} ({len(read_commands())} commands)")
        return 0

    errors = check_links() + check_adrs() + check_keyboard()
    if errors:
        print("\nDocumentation check failed:", file=sys.stderr)
        for error in errors:
            print(f"  - {error}", file=sys.stderr)
        return 1
    print("Documentation checks passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

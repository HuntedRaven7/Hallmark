#!/usr/bin/env python3
"""Deterministically generate Hallmark's original symbolic icon set (M7, #141).

Every icon is an original Apache-2.0 work drawn on a 16x16 grid, inspired by
Yaru's flat symbolic geometry (ADR 0007). No Yaru SVG/PNG or GPL script is
copied or derived from verbatim. All strokes/fills use `currentColor` so UI
code can recolor them directly from `ThemeTokens` for Light, Dark, Mixed and
High Contrast variants, with distinct silhouettes for non-color cues.

Generates `packaging/icons/symbolic/<name>.svg`, `manifest.json` and `tokens.css`.

Usage:
    python3 scripts/build_symbolic_icons.py
    python3 scripts/build_symbolic_icons.py --check
"""

from __future__ import annotations

import argparse
import json
import sys
import xml.etree.ElementTree as ET
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "packaging" / "icons" / "symbolic"

SPDX = (
    "<!-- SPDX-License-Identifier: Apache-2.0\n"
    "     Original Hallmark artwork; Yaru-inspired geometry (ADR 0007).\n"
    "     No verbatim CC-BY-SA Yaru assets copied. -->"
)

# name -> (category, ThemeTokens color field, human label, SVG body)
ICONS: dict[str, tuple[str, str, str, str]] = {
    # Navigation rail
    "rail-changes": (
        "rail", "text", "Working copy changes",
        '<circle cx="3.5" cy="4" r="1" fill="currentColor" stroke="none"/>\n'
        '  <path d="M6.5 4H13"/>\n'
        '  <circle cx="3.5" cy="8" r="1" fill="currentColor" stroke="none"/>\n'
        '  <path d="M6.5 8H13"/>\n'
        '  <circle cx="3.5" cy="12" r="1" fill="currentColor" stroke="none"/>\n'
        '  <path d="M6.5 12H13"/>',
    ),
    "rail-diff": (
        "rail", "text", "Diff review",
        '<path d="M2.5 2.5H7V13.5H2.5Z"/>\n'
        '  <path d="M9 2.5H13.5V13.5H9Z"/>\n'
        '  <path d="M4 5.5H5.5M4 8.5H5.5M10.5 5.5H12M10.5 8.5H12"/>',
    ),
    "rail-history": (
        "rail", "text", "Commit history",
        '<path d="M13.5 8A5.5 5.5 0 1 1 11.9 4.1"/>\n'
        '  <path d="M12 2V4.5H9.5"/>\n'
        '  <path d="M8 5V8.5L10.5 10"/>',
    ),
    "rail-worktrees": (
        "rail", "text", "Worktrees",
        '<circle cx="4" cy="3.5" r="1.5"/>\n'
        '  <circle cx="4" cy="12.5" r="1.5"/>\n'
        '  <circle cx="12" cy="8" r="1.5"/>\n'
        '  <path d="M4 5V11"/>\n'
        '  <path d="M5.5 8H10.5"/>',
    ),
    "rail-reviews": (
        "rail", "text", "Reviews and pull requests",
        '<path d="M2.5 3.5A1 1 0 0 1 3.5 2.5H10.5A1 1 0 0 1 11.5 3.5V8A1 1 0 0 1 10.5 9H6.5L4 11.5V9H3.5A1 1 0 0 1 2.5 8Z"/>\n'
        '  <path d="M11.5 6H12.5A1 1 0 0 1 13.5 7V11.5A1 1 0 0 1 12.5 12.5H11V14.5L8.5 12.5"/>',
    ),
    "rail-agent": (
        "rail", "secondary_accent", "Agent tasks and review",
        '<rect x="2.5" y="4.5" width="11" height="9" rx="2"/>\n'
        '  <path d="M8 2.5V4.5"/>\n'
        '  <circle cx="8" cy="2" r="1"/>\n'
        '  <path d="M5.5 8.5V9.5M10.5 8.5V9.5"/>\n'
        '  <path d="M5.5 11.5H10.5"/>',
    ),
    "rail-settings": (
        "rail", "text_secondary", "Theme and application settings",
        '<path d="M2.5 4H5M8 4H13.5M2.5 8H9.5M12.5 8H13.5M2.5 12H6.5M9.5 12H13.5"/>\n'
        '  <circle cx="6.5" cy="4" r="1.5"/>\n'
        '  <circle cx="11" cy="8" r="1.5"/>\n'
        '  <circle cx="8" cy="12" r="1.5"/>',
    ),
    # Session kinds
    "session-lane": (
        "session", "accent", "Lane session",
        '<rect x="2.5" y="2.5" width="11" height="11" rx="1.5"/>\n'
        '  <path d="M6 2.5V13.5"/>\n'
        '  <rect x="7.5" y="5" width="4" height="3" rx="0.5"/>\n'
        '  <path d="M7.5 10.5H11.5"/>',
    ),
    "session-stack": (
        "session", "secondary_accent", "Stack session",
        '<path d="M8 2.5L14 5.5L8 8.5L2 5.5Z"/>\n'
        '  <path d="M2 8.5L8 11.5L14 8.5"/>\n'
        '  <path d="M2 11.5L8 14.5L14 11.5"/>',
    ),
    "session-pr": (
        "session", "accent", "Pull request session",
        '<circle cx="4" cy="3.5" r="1.5"/>\n'
        '  <circle cx="4" cy="12.5" r="1.5"/>\n'
        '  <circle cx="12" cy="12.5" r="1.5"/>\n'
        '  <path d="M4 5V11"/>\n'
        '  <path d="M5.5 12.5H10.5"/>\n'
        '  <path d="M8 3.5H13.5"/>\n'
        '  <path d="M11 1.5L13.5 3.5L11 5.5"/>',
    ),
    "session-jj-change": (
        "session", "secondary_accent", "Jujutsu change session",
        '<path d="M8 1.5L14.5 8L8 14.5L1.5 8Z"/>\n'
        '  <circle cx="8" cy="8" r="1.5" fill="currentColor" stroke="none"/>',
    ),
    "session-agent-task": (
        "session", "secondary_accent", "Agent task session",
        '<rect x="2.5" y="2.5" width="11" height="11" rx="2"/>\n'
        '  <path d="M5 6L6.25 7.25L8.5 5"/>\n'
        '  <path d="M5 10.5H11"/>',
    ),
    # Git objects
    "git-commit": (
        "object", "text", "Commit",
        '<circle cx="8" cy="8" r="3"/>\n'
        '  <path d="M2 8H5M11 8H14"/>',
    ),
    "git-branch": (
        "object", "accent", "Branch",
        '<circle cx="4" cy="4" r="1.5"/>\n'
        '  <circle cx="4" cy="12" r="1.5"/>\n'
        '  <circle cx="12" cy="4" r="1.5"/>\n'
        '  <path d="M4 5.5V10.5"/>\n'
        '  <path d="M5.5 4H10.5"/>',
    ),
    "git-bookmark": (
        "object", "warning", "Bookmark",
        '<path d="M4 2.5H12V13.5L8 10.5L4 13.5Z"/>',
    ),
    "git-worktree": (
        "object", "text", "Worktree",
        '<path d="M2 4.5A1 1 0 0 1 3 3.5H6.5L8 5H13A1 1 0 0 1 14 6V12A1 1 0 0 1 13 13H3A1 1 0 0 1 2 12Z"/>\n'
        '  <path d="M5.5 7V10.5"/>\n'
        '  <circle cx="5.5" cy="7" r="1" fill="currentColor" stroke="none"/>\n'
        '  <path d="M5.5 9.5H10.5"/>\n'
        '  <circle cx="10.5" cy="9.5" r="1" fill="currentColor" stroke="none"/>',
    ),
    "git-tag": (
        "object", "text_secondary", "Tag",
        '<path d="M2.5 6.5V3.5A1 1 0 0 1 3.5 2.5H6.5L13.5 9.5L9.5 13.5L2.5 6.5Z"/>\n'
        '  <circle cx="5.5" cy="5.5" r="1"/>',
    ),
    # Diff and hunk
    "diff": (
        "diff", "text", "Side-by-side diff",
        '<rect x="2" y="2.5" width="12" height="11" rx="1.5"/>\n'
        '  <path d="M8 2.5V13.5"/>\n'
        '  <path d="M4 5.5H6M5 4.5V6.5"/>\n'
        '  <path d="M10 5.5H12M10 10.5H12"/>',
    ),
    "diff-hunk": (
        "diff", "diff_hunk_header_text", "Diff hunk",
        '<path d="M5.5 3H3.5V13H5.5"/>\n'
        '  <path d="M10.5 3H12.5V13H10.5"/>\n'
        '  <path d="M6.5 8H9.5"/>',
    ),
    "diff-added": (
        "diff", "diff_add_text", "Added lines",
        '<rect x="2.5" y="2.5" width="11" height="11" rx="2"/>\n'
        '  <path d="M8 5V11M5 8H11"/>',
    ),
    "diff-removed": (
        "diff", "diff_remove_text", "Removed lines",
        '<rect x="2.5" y="2.5" width="11" height="11" rx="2"/>\n'
        '  <path d="M5 8H11"/>',
    ),
    "diff-modified": (
        "diff", "warning", "Modified lines",
        '<rect x="2.5" y="2.5" width="11" height="11" rx="2"/>\n'
        '  <path d="M5 9.5C6 7 7 7 8 8.5C9 10 10 10 11 7.5"/>',
    ),
    "diff-renamed": (
        "diff", "info", "Renamed file",
        '<path d="M3 5H11"/>\n'
        '  <path d="M9 3L11.5 5L9 7"/>\n'
        '  <path d="M13 11H5"/>\n'
        '  <path d="M7 9L4.5 11L7 13"/>',
    ),
    "diff-conflict": (
        "diff", "danger", "Merge conflict",
        '<path d="M8 2.5L14 13H2Z"/>\n'
        '  <path d="M8 6V9"/>\n'
        '  <circle cx="8" cy="11" r="0.75" fill="currentColor" stroke="none"/>',
    ),
    # Risk flags (distinct non-color glyphs)
    "risk-low": (
        "risk", "risk_low", "Low risk flag (dot)",
        '<path d="M8 2L13 4V8.5C13 11 10.8 12.9 8 14C5.2 12.9 3 11 3 8.5V4Z"/>\n'
        '  <circle cx="8" cy="8" r="1" fill="currentColor" stroke="none"/>',
    ),
    "risk-medium": (
        "risk", "risk_medium", "Medium risk flag (single bar)",
        '<path d="M8 2L13 4V8.5C13 11 10.8 12.9 8 14C5.2 12.9 3 11 3 8.5V4Z"/>\n'
        '  <path d="M8 5.5V9"/>\n'
        '  <circle cx="8" cy="11" r="0.75" fill="currentColor" stroke="none"/>',
    ),
    "risk-high": (
        "risk", "risk_high", "High risk flag (double bar)",
        '<path d="M8 2L13 4V8.5C13 11 10.8 12.9 8 14C5.2 12.9 3 11 3 8.5V4Z"/>\n'
        '  <path d="M6.5 5.5V9M9.5 5.5V9"/>\n'
        '  <circle cx="6.5" cy="11" r="0.75" fill="currentColor" stroke="none"/>\n'
        '  <circle cx="9.5" cy="11" r="0.75" fill="currentColor" stroke="none"/>',
    ),
    "risk-critical": (
        "risk", "risk_critical", "Critical risk flag (cross)",
        '<path d="M8 2L13 4V8.5C13 11 10.8 12.9 8 14C5.2 12.9 3 11 3 8.5V4Z"/>\n'
        '  <path d="M6 6L10 10M10 6L6 10"/>',
    ),
    # CI states (distinct non-color glyphs)
    "ci-success": (
        "ci", "ci_success", "CI passed (check)",
        '<circle cx="8" cy="8" r="5.5"/>\n'
        '  <path d="M5.5 8L7.25 9.75L10.75 6"/>',
    ),
    "ci-failure": (
        "ci", "ci_failure", "CI failed (cross)",
        '<circle cx="8" cy="8" r="5.5"/>\n'
        '  <path d="M6 6L10 10M10 6L6 10"/>',
    ),
    "ci-running": (
        "ci", "ci_running", "CI running (spinner arc)",
        '<circle cx="8" cy="8" r="5.5"/>\n'
        '  <path d="M8 4.5A3.5 3.5 0 0 1 11.5 8"/>\n'
        '  <circle cx="11.5" cy="8" r="1" fill="currentColor" stroke="none"/>',
    ),
    "ci-pending": (
        "ci", "ci_pending", "CI pending (clock)",
        '<circle cx="8" cy="8" r="5.5"/>\n'
        '  <path d="M8 5V8L10 9.5"/>',
    ),
    "ci-cancelled": (
        "ci", "ci_cancelled", "CI cancelled (slash)",
        '<circle cx="8" cy="8" r="5.5"/>\n'
        '  <path d="M5 11L11 5"/>',
    ),
    "ci-neutral": (
        "ci", "ci_neutral", "CI neutral (dot)",
        '<circle cx="8" cy="8" r="5.5"/>\n'
        '  <circle cx="8" cy="8" r="1.5" fill="currentColor" stroke="none"/>',
    ),
    # Review approvals
    "review-approved": (
        "review", "review_approved", "Change approved (check bubble)",
        '<path d="M2.5 3.5A1 1 0 0 1 3.5 2.5H12.5A1 1 0 0 1 13.5 3.5V10A1 1 0 0 1 12.5 11H7L4 13.5V11H3.5A1 1 0 0 1 2.5 10Z"/>\n'
        '  <path d="M5.5 6.75L7.25 8.5L10.75 5"/>',
    ),
    "review-changes-requested": (
        "review", "review_changes_requested", "Changes requested (cross bubble)",
        '<path d="M2.5 3.5A1 1 0 0 1 3.5 2.5H12.5A1 1 0 0 1 13.5 3.5V10A1 1 0 0 1 12.5 11H7L4 13.5V11H3.5A1 1 0 0 1 2.5 10Z"/>\n'
        '  <path d="M6 6L9.5 9.5M9.5 6L6 9.5"/>',
    ),
    "review-commented": (
        "review", "review_commented", "Review comment (dots bubble)",
        '<path d="M2.5 3.5A1 1 0 0 1 3.5 2.5H12.5A1 1 0 0 1 13.5 3.5V10A1 1 0 0 1 12.5 11H7L4 13.5V11H3.5A1 1 0 0 1 2.5 10Z"/>\n'
        '  <circle cx="5.5" cy="7" r="0.9" fill="currentColor" stroke="none"/>\n'
        '  <circle cx="8" cy="7" r="0.9" fill="currentColor" stroke="none"/>\n'
        '  <circle cx="10.5" cy="7" r="0.9" fill="currentColor" stroke="none"/>',
    ),
    "review-draft": (
        "review", "review_draft", "Draft review (dashed bubble)",
        '<path stroke-dasharray="2 2" d="M2.5 3.5A1 1 0 0 1 3.5 2.5H12.5A1 1 0 0 1 13.5 3.5V10A1 1 0 0 1 12.5 11H7L4 13.5V11H3.5A1 1 0 0 1 2.5 10Z"/>\n'
        '  <path d="M6 7.5H10"/>',
    ),
    # Timeline
    "timeline": (
        "timeline", "text_secondary", "Timeline",
        '<path d="M8 2V14"/>\n'
        '  <circle cx="8" cy="4" r="1.5"/>\n'
        '  <circle cx="8" cy="8" r="1.5"/>\n'
        '  <circle cx="8" cy="12" r="1.5"/>',
    ),
    "timeline-commit": (
        "timeline", "accent", "Commit on timeline",
        '<path d="M8 2V4.5M8 11.5V14"/>\n'
        '  <circle cx="8" cy="8" r="3"/>',
    ),
    "timeline-review": (
        "timeline", "review_commented", "Review event on timeline",
        '<path d="M8 2V3.5M8 12.5V14"/>\n'
        '  <path d="M4.5 4.5H11.5V10.5H9.5L8 12.5V10.5H4.5Z"/>',
    ),
    "timeline-event": (
        "timeline", "secondary_accent", "Generic event on timeline",
        '<path d="M8 2V4M8 12V14"/>\n'
        '  <path d="M8 4L11 8L8 12L5 8Z"/>',
    ),
    # Theme settings
    "theme-settings": (
        "theme", "text", "Theme settings palette",
        '<path d="M8 2.5A5.5 5.5 0 1 0 8 13.5C9.1 13.5 10 12.6 10 11.5C10 10.9 9.7 10.4 9.3 10.1C8.8 9.7 8.7 9 9 8.5C9.4 7.8 10.2 7.5 11 7.5H11.5A2.5 2.5 0 0 0 13.5 5A5.5 5.5 0 0 0 8 2.5Z"/>\n'
        '  <circle cx="5" cy="6" r="0.9" fill="currentColor" stroke="none"/>\n'
        '  <circle cx="6.5" cy="9" r="0.9" fill="currentColor" stroke="none"/>\n'
        '  <circle cx="9.5" cy="5" r="0.9" fill="currentColor" stroke="none"/>',
    ),
    "theme-light": (
        "theme", "warning", "Yaru Light",
        '<circle cx="8" cy="8" r="3"/>\n'
        '  <path d="M8 1.5V3M8 13V14.5M1.5 8H3M13 8H14.5"/>\n'
        '  <path d="M3.4 3.4L4.5 4.5M11.5 11.5L12.6 12.6M12.6 3.4L11.5 4.5M4.5 11.5L3.4 12.6"/>',
    ),
    "theme-dark": (
        "theme", "secondary_accent", "Yaru Dark",
        '<path d="M12.5 10.5A5.5 5.5 0 0 1 5.5 3.5A5.5 5.5 0 1 0 12.5 10.5Z"/>',
    ),
    "theme-mixed": (
        "theme", "header_accent", "Yaru Mixed",
        '<circle cx="8" cy="8" r="5.5"/>\n'
        '  <path d="M8 2.5V13.5"/>\n'
        '  <path d="M8 2.5A5.5 5.5 0 0 1 8 13.5Z" fill="currentColor" stroke="none"/>',
    ),
    "theme-high-contrast": (
        "theme", "text", "Yaru High Contrast",
        '<rect x="2.5" y="2.5" width="11" height="11" rx="1" stroke-width="2"/>\n'
        '  <path d="M8 2.5V13.5" stroke-width="2"/>\n'
        '  <path d="M8 2.5H11.5A2 2 0 0 1 13.5 4.5V11.5A2 2 0 0 1 11.5 13.5H8Z" fill="currentColor" stroke="none"/>',
    ),
    "theme-accent": (
        "theme", "accent", "Accent color picker",
        '<path d="M8 2L11.5 6.5A4.5 4.5 0 1 1 4.5 6.5Z"/>\n'
        '  <circle cx="8" cy="9.5" r="1.25" fill="currentColor" stroke="none"/>',
    ),
}

CATEGORIES = {
    "rail": "Navigation rail",
    "session": "Session kinds",
    "object": "Commits, branches, bookmarks and worktrees",
    "diff": "Diff and hunk markers",
    "risk": "Risk flags (non-color glyph cues)",
    "ci": "CI states (non-color glyph cues)",
    "review": "Review decisions and approvals",
    "timeline": "Timeline events",
    "theme": "Theme settings and variants",
}

# Representative ADR 0007 token values for CSS consumers. Runtime UI should
# override these custom properties from the active `ThemeTokens`.
THEME_TOKENS = {
    "light": {
        "text": "#333333", "text_secondary": "#666666", "accent": "#c8481c",
        "secondary_accent": "#77216f", "header_accent": "#e95420",
        "success": "#1b5e20", "warning": "#a06600", "danger": "#a50e0e", "info": "#0b5394",
        "diff_add_text": "#1b5e20", "diff_remove_text": "#a50e0e",
        "diff_hunk_header_text": "#77216f",
        "risk_low": "#657b69", "risk_medium": "#9c6500", "risk_high": "#c8481c", "risk_critical": "#a50e0e",
        "ci_success": "#1b5e20", "ci_failure": "#a50e0e", "ci_running": "#0b5394",
        "ci_pending": "#9c6500", "ci_cancelled": "#666666", "ci_neutral": "#666666",
        "review_approved": "#1b5e20", "review_changes_requested": "#a50e0e",
        "review_commented": "#0b5394", "review_draft": "#666666",
    },
    "dark": {
        "text": "#fafafa", "text_secondary": "#bdbdbd", "accent": "#ee7d56",
        "secondary_accent": "#c58bc0", "header_accent": "#ee7d56",
        "success": "#a8e6b8", "warning": "#f2c879", "danger": "#f5b7b1", "info": "#9ad0f5",
        "diff_add_text": "#a8e6b8", "diff_remove_text": "#f5b7b1",
        "diff_hunk_header_text": "#c58bc0",
        "risk_low": "#a8d5b5", "risk_medium": "#f2c879", "risk_high": "#ee7d56", "risk_critical": "#f5b7b1",
        "ci_success": "#a8e6b8", "ci_failure": "#f5b7b1", "ci_running": "#9ad0f5",
        "ci_pending": "#f2c879", "ci_cancelled": "#bdbdbd", "ci_neutral": "#bdbdbd",
        "review_approved": "#a8e6b8", "review_changes_requested": "#f5b7b1",
        "review_commented": "#9ad0f5", "review_draft": "#bdbdbd",
    },
    "mixed": {
        "text": "#333333", "text_secondary": "#666666", "accent": "#c8481c",
        "secondary_accent": "#77216f", "header_accent": "#e95420",
        "success": "#1b5e20", "warning": "#a06600", "danger": "#a50e0e", "info": "#0b5394",
        "diff_add_text": "#1b5e20", "diff_remove_text": "#a50e0e",
        "diff_hunk_header_text": "#77216f",
        "risk_low": "#657b69", "risk_medium": "#9c6500", "risk_high": "#c8481c", "risk_critical": "#a50e0e",
        "ci_success": "#1b5e20", "ci_failure": "#a50e0e", "ci_running": "#0b5394",
        "ci_pending": "#9c6500", "ci_cancelled": "#666666", "ci_neutral": "#666666",
        "review_approved": "#1b5e20", "review_changes_requested": "#a50e0e",
        "review_commented": "#0b5394", "review_draft": "#666666",
    },
    "high-contrast": {
        "text": "#000000", "text_secondary": "#222222", "accent": "#b64219",
        "secondary_accent": "#5e2750", "header_accent": "#b64219",
        "success": "#003b12", "warning": "#663c00", "danger": "#6e0000", "info": "#003c6e",
        "diff_add_text": "#003b12", "diff_remove_text": "#6e0000",
        "diff_hunk_header_text": "#5e2750",
        "risk_low": "#1b4d2e", "risk_medium": "#663c00", "risk_high": "#6e0000", "risk_critical": "#6e0000",
        "ci_success": "#003b12", "ci_failure": "#6e0000", "ci_running": "#003c6e",
        "ci_pending": "#663c00", "ci_cancelled": "#222222", "ci_neutral": "#222222",
        "review_approved": "#003b12", "review_changes_requested": "#6e0000",
        "review_commented": "#003c6e", "review_draft": "#222222",
    },
}


def svg_text(name: str, body: str) -> str:
    return (
        f"{SPDX}\n"
        '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" width="16" height="16"\n'
        '     fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"\n'
        f'     role="img" aria-label="{name}">\n'
        f"  <title>{name}</title>\n"
        f"  {body}\n"
        "</svg>\n"
    )


def manifest_text() -> str:
    data = {
        "name": "Hallmark symbolic icons",
        "license": "Apache-2.0",
        "view_box": "0 0 16 16",
        "recolor": "currentColor",
        "inspiration": "Yaru symbolic geometry (ADR 0007); original artwork, no verbatim CC-BY-SA assets",
        "theme_token_css": "tokens.css",
        "high_contrast": {
            "stroke_width": 2,
            "guidance": "Pair every status icon with a text label; risk, CI and review glyphs have distinct shapes.",
        },
        "categories": CATEGORIES,
        "icons": [
            {
                "name": name,
                "file": f"{name}.svg",
                "category": category,
                "token": token,
                "label": label,
            }
            for name, (category, token, label, _) in sorted(ICONS.items())
        ],
    }
    return json.dumps(data, indent=2, ensure_ascii=False) + "\n"


def tokens_css_text() -> str:
    tokens = sorted({token for _, token, _, _ in ICONS.values()})
    lines = [
        "/* SPDX-License-Identifier: Apache-2.0",
        " * Original Hallmark theme token bindings for symbolic icons (ADR 0007, #141).",
        " * Runtime UI overrides --hallmark-token-* from the active `ThemeTokens`.",
        " * High Contrast reinforces strokes to 2px and removes soft cues. */",
        "",
        ".hallmark-symbolic {",
        "  width: 16px;",
        "  height: 16px;",
        "  flex: none;",
        "  color: var(--hallmark-token-text, #333333);",
        "  stroke-width: var(--hallmark-symbolic-stroke-width, 1.5);",
        "}",
        "",
    ]
    for token in tokens:
        lines.append(
            f'.hallmark-symbolic[data-token="{token}"] {{ '
            f"color: var(--hallmark-token-{token.replace('_', '-')}); }}"
        )
    lines.append("")
    for mode, values in THEME_TOKENS.items():
        lines.append(f'[data-hallmark-theme="{mode}"] {{')
        for token in tokens:
            lines.append(f"  --hallmark-token-{token.replace('_', '-')}: {values[token]};")
        if mode == "high-contrast":
            lines.append("  --hallmark-symbolic-stroke-width: 2;")
        lines.append("}")
        lines.append("")
    lines.append(
        '[data-hallmark-theme="high-contrast"] .hallmark-symbolic { stroke-width: 2; }'
    )
    return "\n".join(lines) + "\n"


def generated() -> dict[str, str]:
    files = {f"{name}.svg": svg_text(name, body) for name, (_, _, _, body) in ICONS.items()}
    files["manifest.json"] = manifest_text()
    files["tokens.css"] = tokens_css_text()
    return files


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="verify generated symbolic assets are up to date")
    args = parser.parse_args()
    expected = generated()
    if args.check:
        problems: list[str] = []
        for name, content in expected.items():
            path = OUT / name
            if not path.is_file():
                problems.append(f"missing symbolic asset: {path.relative_to(ROOT)}")
            elif path.read_text(encoding="utf-8") != content:
                problems.append(f"stale symbolic asset: {path.relative_to(ROOT)}")
        for path in sorted(OUT.iterdir()):
            if path.is_file() and path.name not in expected and path.name != "README.md":
                problems.append(f"unexpected symbolic asset: {path.relative_to(ROOT)}")
        for name in (f"{n}.svg" for n in ICONS):
            root = ET.fromstring(expected[name])
            if root.attrib.get("viewBox") != "0 0 16 16":
                problems.append(f"unexpected viewBox in {name}")
        if problems:
            for problem in problems:
                print(f"ERROR: {problem}", file=sys.stderr)
            return 1
        print(f"OK: {len(ICONS)} symbolic SVGs, manifest.json and tokens.css are reproducible")
        return 0

    OUT.mkdir(parents=True, exist_ok=True)
    for name, content in expected.items():
        (OUT / name).write_text(content, encoding="utf-8")
    print(f"Wrote {len(ICONS)} symbolic SVGs, manifest.json and tokens.css to {OUT.relative_to(ROOT)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

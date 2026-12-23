# Hallmark symbolic icons (M7, #141)

Original **Apache-2.0** icons by Hallmark contributors, inspired by Yaru's flat
symbolic geometry and the palette defined in
[ADR 0007](../../../docs/adr/0007-yaru-inspired-theming.md). No verbatim
CC-BY-SA 4.0 Yaru SVGs, PNGs or GPL scripts were copied or adapted; see
[THIRD_PARTY_NOTICES.md](../../THIRD_PARTY_NOTICES.md).

## Properties

- **48 icons** on a `0 0 16 16` viewBox, `width="16" height="16"`.
- **Recolorable**: every stroke and fill is `currentColor` (no literal colors),
  so icons inherit the active `ThemeTokens` color and can be reused for
  light, dark, Mixed and High Contrast variants without duplicate assets.
- **Sharp at 16px and 32px**: `stroke-width="1.5"`, round caps/joins, minimum
  ~1.5px features, no gradients, shadows or sub-pixel hairlines.
- **Non-color cues**: risk, CI and review glyphs each have a distinct interior
  shape (dot, bar, double bar, cross, check, slash, clock, spinner) so meaning
  survives High Contrast and color-vision differences. Always pair status
  icons with a text label.
- **Accessible**: each SVG has `role="img"`, `aria-label` and `<title>`.

## Naming and token mapping

`<name>.svg` names are stable for UI code. `manifest.json` lists every icon with
its category, human label and the suggested `ThemeTokens` color field for its
default state. See `tokens.css` for CSS custom properties matching the ADR 0007
Light / Dark / Mixed / High Contrast values.

| Prefix | Category | Typical token |
|---|---|---|
| `rail-` | Navigation rail | `text`, `text_secondary`, `secondary_accent` (`accent` when active) |
| `session-` | Session kinds (lane, stack, PR, jj change, agent task) | `accent`, `secondary_accent` |
| `git-` | Commit, branch, bookmark, worktree, tag | `text`, `text_secondary`, `accent`, `warning` |
| `diff-` | Diff, hunk, added, removed, modified, renamed, conflict | `diff_add_text`, `diff_remove_text`, `diff_hunk_header_text`, `warning`, `info`, `danger` |
| `risk-` | Low, medium, high, critical risk flags | `risk_low`, `risk_medium`, `risk_high`, `risk_critical` |
| `ci-` | Success, failure, running, pending, cancelled, neutral | `ci_success`, `ci_failure`, `ci_running`, `ci_pending`, `ci_cancelled`, `ci_neutral` |
| `review-` | Approved, changes requested, commented, draft | `review_approved`, `review_changes_requested`, `review_commented`, `review_draft` |
| `timeline-` | Timeline, commit, review, generic event | `text_secondary`, `accent`, `review_commented`, `secondary_accent` |
| `theme-` | Theme settings, Light, Dark, Mixed, High Contrast, accent | `text`, `warning`, `secondary_accent`, `header_accent`, `accent` |

For active rail items or selected rows, use `accent` (or `text_on_accent` on an
`accent_bg` fill). In Mixed mode, rail/header icons use `header_text` /
`header_accent` against `sidebar_bg` / `header_bg`. In High Contrast, set
`--hallmark-symbolic-stroke-width: 2` (via `[data-hallmark-theme="high-contrast"]`
in `tokens.css`), use `border_strong` for outlines, and prefer opaque semantic
`*_bg` fills over tinted ones.

## Regenerating and validating

```sh
python3 scripts/build_symbolic_icons.py          # regenerate SVGs, manifest.json, tokens.css
python3 scripts/build_symbolic_icons.py --check  # verify deterministic output
python3 scripts/check_packaging.py               # asset, licence and packaging checks
```

All icons are staged alongside the packaged app under
`share/hallmark/icons/symbolic/` (Linux/Flatpak),
`Contents/Resources/icons/symbolic/` (macOS) and `icons/symbolic/` (Windows MSIX),
so UI code can load them from the application's resource directory.

# ADR 0007: Yaru-inspired default theme and theming architecture

- Status: Accepted (M7, issue #136)
- Date: 2026-12-23
- Crate: `crates/hallmark-app`
- Inspiration: [ubuntu/yaru](https://github.com/ubuntu/yaru) (Ubuntu Orange, Aubergine, warm greys, flat GTK chrome)

## Context

M7 turns Hallmark into an Ubuntu × GitButler tabbed workspace UI (see the M7 epic and
[docs/PLAN.md](../PLAN.md)). The current `crates/hallmark-app/src/` rendering code has no theme
abstraction: every view calls `rune::tok::theme(true)` and `rune::tok::accent(n, true)` directly
(dark-only, Rune's default palette), and `syntax.rs` additionally hardcodes
`Color::srgb_u8(148, 163, 184)`. Every affected module repeats alpha tints such as
`accent.alpha(0.24)`, `accent.alpha(0.14)` and `Color::BLACK.alpha(0.45)` inline, so there is no
way to switch light/dark/high-contrast modes, change the accent, or enforce a contrast floor without
editing a dozen view files.

ADR 0001 pins Rune to rev `c62320682976b6886bfdcc3145913c95ab4bb96e`, whose `rune::tok::Theme`
exposes `bg`, `card`, `card_border`, `text`, `text_secondary`, `separator`, `control_track`,
`control_off`, `indicator`, `knob`, `hover`, `press`, `shadow`, `shadow_soft`, `edge`, `knob_shadow`
and `tok::accent(0..=6, dark)`, and whose `rune-text-fonts` bundles Inter and IBM Plex Mono under
SIL OFL 1.1. Rune remains the rendering backend; Hallmark must own its visual tokens instead of
depending on Rune's default palette.

We need one serde-safe, contrast-checked theme model that covers every UI surface (including
semantic review, diff, risk, CI, approval, syntax and word-diff colors), four Yaru-inspired
variants, Yaru's accent choices, and a clean licensing boundary so downstream issues #137–#143 can
implement runtime switching, the full workspace skin, desktop integration, high contrast, original
icons, syntax palettes and E2E gates without renegotiating token names.

## Decision

Adopt a **Yaru-inspired Ubuntu × GitButler** visual identity implemented as a single
`HallmarkTheme` / `ThemeTokens` model owned by `hallmark-app` (proposed module
`crates/hallmark-app/src/theme.rs`), with Rune `Color` values produced only at paint time by
`ThemeColor::to_rune()`. No UI module calls `tok::theme(..)` or `tok::accent(..)` after migration.

### Visual language

| Element | Rule |
|---|---|
| Primary brand / default accent | Ubuntu Orange `#E95420` |
| Secondary highlights | Aubergine `#77216F` (accent), `#5E2750` (mid), `#2C001E` (darkest, Mixed headerbar) |
| Surfaces | Warm greys: `#FAFAFA` light window, `#F2F2F2` light header/sidebar, `#FFFFFF` cards, `~#303030` dark window (`#303030` / `#383838` / `#262626`) |
| Body text | Cool grey `#333333` on light surfaces; `#FAFAFA` on dark surfaces; secondary `#666666` / `#BDBDBD` |
| Buttons and headerbar | Flat: solid fills and 1 px borders, **no gradients, no text shadows**, no glossy bevels |
| Elevation | Subtle drop shadows on popovers, palette and drag previews only; High Contrast replaces shadows with strong borders |
| Focus | One consistent Yaru-style focus border ring: 2 px width, 2 px offset, always visible on keyboard focus |
| Corners | Small/medium/large radii (`4` / `6` / `10` px) on controls, cards and dialogs |
| Fonts | Sans stack led by `Ubuntu`, mono stack led by `Ubuntu Mono`, with cross-OS fallbacks (see below) |

Font stacks are data, not hardcoded `type_::*` calls, and account for Rune's bundled
Inter / IBM Plex Mono (ADR 0001, OFL-1.1):

- `font_sans`: `["Ubuntu", "Inter", "Noto Sans", "Segoe UI", "Helvetica Neue", "DejaVu Sans", sans-serif]`
- `font_mono`: `["Ubuntu Mono", "IBM Plex Mono", "SF Mono", "Cascadia Mono", "Consolas", "DejaVu Sans Mono", monospace]`

Ubuntu / Ubuntu Mono are preferred when installed on the host; Hallmark does **not** bundle
Ubuntu font files in v1, so Rune's embedded Inter / IBM Plex Mono supply the guaranteed cross-OS
fallback and existing OFL-1.1 notices remain sufficient. On Linux, GTK/gsettings accent and
color-scheme preferences are read only as inputs to theme resolution (#137, #139); Hallmark never
loads Yaru CSS or GTK widget code.

### Variants

| `ThemeMode` | Character | Contrast target for accents |
|---|---|---|
| `System` | Resolves to `Light` or `Dark` from OS preference (and GTK/gsettings accent on Linux when available) | Same as resolved variant |
| `Light` (`Yaru Light`) | `#FAFAFA` window, `#F2F2F2` chrome, `#FFFFFF` cards, `#333333` body text, `#E95420`-derived orange | **4.51:1** (Yaru light target) |
| `Dark` (`Yaru Dark`) | `#303030` window, `#262626` chrome, `#383838` cards, `#FAFAFA` body text, lightened orange | **4.8:1** (Yaru dark target) |
| `Mixed` (`Yaru Mixed`) | Dark Aubergine `#2C001E` headerbar and sidebar + light `#FAFAFA` / `#FFFFFF` content; `#FAFAFA` header text and `#E95420` header accent (5.11:1 on `#2C001E`) | 4.51:1 on content, ≥5.11:1 in header |
| `HighContrast` (`Yaru High Contrast`) | `#FFFFFF` / `#000000` high-contrast surfaces (or symmetric dark HC when OS prefers dark), opaque semantic fills, strong borders, no shadows | **≥5.5:1** on every text, accent, focus and badge pair |

WCAG AA targets: **≥4.5:1** for normal text, **≥3:1** for large text and non-text UI boundaries
(focus ring, interactive control borders). Yaru's 4.51 (light) and 4.8 (dark) targets come from
`common/accent-colors.scss.in` in `ubuntu/yaru`; Hallmark adds 5.5:1 for High Contrast and enforces
the relevant target on every registered token pair in CI (#140, #143). Decorative `separator`
hairlines are exempt in normal variants but must meet ≥3:1 in High Contrast.

### Twelve accent choices

`enum Accent` uses `#[serde(rename_all = "snake_case")]`; `UbuntuOrange` is the default. The base
RGB values are Yaru's accent hues; **the values painted into `ThemeTokens` are never the raw base
 hues** — `optimize_accent()` adjusts them to the variant's contrast target before storing
`accent`, `accent_bg`, `accent_hover`, `secondary_accent` and selection/focus tokens.

| `Accent` | Name | Base hue | Baseline ratio on `#FAFAFA` |
|---|---|---|---|
| `UbuntuOrange` | Ubuntu Orange (default) | `#E95420` | 3.50:1 → optimized to ≈`#C8481C` (4.57:1) at 4.51 target |
| `Bark` | Bark | `#787859` | 4.19:1 |
| `Sage` | Sage | `#657B69` | 4.33:1 |
| `Olive` | Olive | `#4B8501` | 4.26:1 |
| `Viridian` | Viridian | `#03875B` | 4.19:1 |
| `PrussianGreen` | Prussian Green | `#308280` | 4.14:1 |
| `Blue` | Blue | `#0073E5` | 4.58:1 |
| `Purple` | Purple | `#7764D8` | 4.65:1 |
| `Magenta` | Magenta | `#B34CB3` | 4.67:1 |
| `Red` | Red | `#DA3450` | 4.57:1 |
| `Yellow` | Yellow | `#C88800` | 3.16:1 → optimized at runtime |
| `WartyBrown` | Warty Brown | `#B39169` | 2.77:1 → optimized at runtime |

These are the 12 accents Hallmark exposes (Ubuntu Orange plus the 11 selectable Yaru accents in
`meson_options.txt`). Yaru's flavour-specific `mate` (`#87A556`) is intentionally excluded from
the picker. On light surfaces `optimize_accent()` darkens along the Oklab lightness axis; on dark
surfaces it lightens (`#E95420` ≈ `#EE7D56`, 4.84:1 on `#303030`); in High Contrast it targets
≥5.5:1 (`#E95420` ≈ `#B64219`, 5.55:1 on `#FFFFFF`). Filled `accent_bg` is optimized against
`text_on_accent` (`#FFFFFF`) so button labels meet the same target, while `#E95420` remains the
brand/illustration color. The algorithm is an original Rust implementation of WCAG relative
luminance plus Oklab-lightness binary search (hue-preserving), inspired by Yaru's
`optimize-contrast()`; **no Yaru Sass/SCSS source is copied** (see Licensing).

### Serde-safe `HallmarkTheme` / `ThemeTokens` model

Config and snapshot types never contain `rune::Color`. Colors are `ThemeColor`, a serde-transparent
`#RRGGBB` / `#RRGGBBAA` hex string newtype with `FromStr`, `Display` and `to_rune() -> rune::Color`
(`Color::srgb_u8(r, g, b).alpha(a)`); malformed hex produces a descriptive deserialization error.
All config structs derive `Serialize`, `Deserialize`, `Debug`, `Clone`, `PartialEq` and use
`#[serde(default, deny_unknown_fields)]`, matching [ADR 0002](0002-domain-model.md). `HallmarkTheme`
carries `version: u32` (starts at `1`) for forward-compatible config migration.

```rust
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HallmarkTheme {
    pub version: u32,                  // 1
    pub mode: ThemeMode,               // System | Light | Dark | Mixed | HighContrast
    pub accent: Accent,                // 12 variants, UbuntuOrange by default
    pub tokens: ThemeTokens,           // fully resolved, concrete colors
}

impl HallmarkTheme {
    pub fn yaru_light() -> Self { /* ... */ }
    pub fn yaru_dark() -> Self { /* ... */ }
    pub fn yaru_mixed() -> Self { /* ... */ }
    pub fn yaru_high_contrast(dark: bool) -> Self { /* ... */ }
    pub fn resolve(mode: ThemeMode, accent: Accent, system_dark: bool) -> Self;
    pub fn with_accent(self, accent: Accent) -> Self;      // re-runs optimize_accent()
    pub fn contrast_violations(&self) -> Vec<ContrastViolation>;
}

/// User overrides deserialize into `ThemeOverride` (all fields `Option<..>`,
/// `deny_unknown_fields`) and are merged over `HallmarkTheme::resolve(..)`, so a
/// custom theme file can set a handful of tokens without redefining the whole palette.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeOverride {
    pub mode: Option<ThemeMode>,
    pub accent: Option<Accent>,
    pub tokens: ThemeTokensOverride,   // same field names, each Option<ThemeColor / f32 / FontStack>
}
```

`ThemeTokens` is **flat**, snake_case, and contains every color and metric a view needs:

| Group | Exact `ThemeTokens` field names | Meaning |
|---|---|---|
| Surfaces | `bg`, `header_bg`, `sidebar_bg`, `card`, `card_hover`, `card_active`, `control`, `control_hover`, `control_press`, `input_bg`, `overlay_bg`, `scrim` | Window, headerbar, rail, cards, flat controls, inputs, modal surface, modal scrim |
| Text | `text`, `text_secondary`, `text_disabled`, `text_on_accent`, `text_selected`, `header_text`, `header_text_secondary` | Primary/muted/disabled text, accent-button label, selected-row label, Mixed headerbar text |
| Borders | `border`, `card_border`, `separator`, `border_strong` | Structural, card/control/input, hairline, High Contrast emphasis |
| Accents | `accent`, `accent_bg`, `accent_hover`, `accent_subtle`, `accent_selection_bg`, `accent_selection_border`, `header_accent`, `secondary_accent`, `secondary_accent_bg` | Contrast-optimized foreground, filled button, hover, subtle tint, active nav/palette fill and border, headerbar accent, Aubergine secondary highlight |
| Semantic review | `success`, `success_bg`, `warning`, `warning_bg`, `danger`, `danger_bg`, `info`, `info_bg` | Badge/status foreground and tinted background pairs |
| Diff | `diff_add_bg`, `diff_add_text`, `diff_add_word_bg`, `diff_remove_bg`, `diff_remove_text`, `diff_remove_word_bg`, `diff_context_bg`, `diff_context_text`, `diff_hunk_header_bg`, `diff_hunk_header_text` | Added/removed/context line rows, word-diff highlights, hunk headers |
| Risk severity | `risk_low`, `risk_low_bg`, `risk_medium`, `risk_medium_bg`, `risk_high`, `risk_high_bg`, `risk_critical`, `risk_critical_bg` | Risk flag foreground/background pairs (always paired with icon + label) |
| CI states | `ci_success`, `ci_failure`, `ci_running`, `ci_pending`, `ci_cancelled`, `ci_neutral` | CheckRun state foregrounds on `card` |
| Review states | `review_approved`, `review_changes_requested`, `review_commented`, `review_draft` | Review decision colors |
| Focus ring | `focus_ring`, `focus_ring_width`, `focus_ring_offset` | Consistent Yaru-style focus border (`2.0` px, `2.0` px offset) |
| Radii | `radius_sm`, `radius_md`, `radius_lg` | `4.0` / `6.0` / `10.0` px |
| Elevation | `shadow`, `shadow_soft`, `elevation_offset`, `elevation_blur` | Subtle popover shadows (transparent with offset/blur `0.0` in High Contrast) |
| Typography | `font_sans: FontStack`, `font_mono: FontStack`, `font_size_body`, `font_size_label`, `font_size_caption`, `font_size_title`, `font_line_height` | `FontStack { primary: String, fallbacks: Vec<String> }`; sizes in px and unitless line height |
| Syntax | `syntax_keyword`, `syntax_string`, `syntax_comment`, `syntax_number`, `syntax_type`, `syntax_function`, `syntax_attribute`, `syntax_punctuation` | `syntax.rs` / #142 token colors |

`ThemeTokens::contrast_pairs()` returns the named `(foreground, background, minimum_ratio)` list
checked by unit/E2E gates: `text`, `text_secondary`, `header_text`, `header_text_secondary`,
`accent`, `secondary_accent`, `syntax_*` and `ci_*` against their surfaces (≥4.5, or ≥5.5 in High
Contrast); `text_on_accent` on `accent_bg` (≥4.51 / 4.8 / 5.5); `focus_ring` against surfaces
(≥3.0 / ≥5.5); each `*_text` on its diff background and each semantic/risk foreground on its
`*_bg` (≥4.5). Named alpha tints replace inline `.alpha(..)` multipliers so High Contrast can
substitute opaque colors without touching view code.

#### Representative token values

| Token | Yaru Light | Yaru Dark | Yaru Mixed | Yaru High Contrast (light) |
|---|---|---|---|---|
| `bg` | `#FAFAFA` | `#303030` | `#FAFAFA` | `#FFFFFF` |
| `header_bg` | `#F2F2F2` | `#262626` | `#2C001E` | `#000000` |
| `sidebar_bg` | `#F2F2F2` | `#282828` | `#2C001E` | `#FFFFFF` |
| `card` | `#FFFFFF` | `#383838` | `#FFFFFF` | `#FFFFFF` |
| `text` | `#333333` | `#FAFAFA` | `#333333` | `#000000` |
| `header_text` | `#333333` | `#FAFAFA` | `#FAFAFA` | `#FFFFFF` |
| `text_secondary` | `#666666` | `#BDBDBD` | `#666666` | `#222222` |
| `border` / `card_border` | `#C9C9C9` / `#D9D9D9` | `#5A5A5A` / `#4D4D4D` | `#2C001E` / `#D9D9D9` | `#000000` / `#000000` |
| `accent` (Ubuntu Orange) | `#C8481C` | `#EE7D56` | `#C8481C` | `#B64219` |
| `accent_bg` / `text_on_accent` | `#C44A1C` / `#FFFFFF` | `#C44A1C` / `#FFFFFF` | `#C44A1C` / `#FFFFFF` | `#9C3410` / `#FFFFFF` |
| `secondary_accent` | `#77216F` | `#C58BC0` | `#77216F` | `#5E2750` |
| `focus_ring` | `#E95420` | `#EE7D56` | `#E95420` | `#000000` |
| `diff_add_bg` / `diff_add_text` | `#E6F4EA` / `#1B5E20` | `#1E3A24` / `#A8E6B8` | `#E6F4EA` / `#1B5E20` | `#D6F5DD` / `#003B12` |
| `diff_remove_bg` / `diff_remove_text` | `#FCE8E6` / `#A50E0E` | `#452022` / `#F5B7B1` | `#FCE8E6` / `#A50E0E` | `#FFDCD9` / `#6E0000` |
| `scrim` | `#00000073` | `#00000099` | `#00000073` | `#000000B3` |
| `shadow` / `shadow_soft` | `#00000014` / `#0000000A` | `#00000066` / `#00000040` | `#00000014` / `#0000000A` | `transparent` / `transparent` |

Mixed shares all content tokens with Light and overrides only `header_bg`, `sidebar_bg`,
`header_text`, `header_text_secondary` (`#D9C5D6`), `header_accent` (`#E95420`) and `border`.

### Mapping from Rune tokens and hardcoded colors

`ThemeManager` constructs `ThemeTokens` for the active `ThemeMode` + `Accent`, and each view
receives `&ThemeTokens` (or reads it from `State`) instead of calling `tok::theme(bool)` /
`tok::accent(n, bool)`. The concrete mapping used by the migration:

| Current call / literal | `ThemeTokens` field(s) | Semantic use |
|---|---|---|
| `tok::theme(true).bg` | `bg` | Window/main content background |
| `tok::theme(true).card` | `card` | Panels, rows, dialogs, lane/card surfaces |
| `tok::theme(true).card_border` | `card_border` | Buttons, inputs, cards, dialogs |
| `tok::theme(true).text` | `text` | Primary labels and body text |
| `tok::theme(true).text_secondary` | `text_secondary` | Muted labels, captions, hints, status |
| `tok::theme(true).separator` | `separator` | Hairline dividers, inactive nav borders |
| `tok::theme(true).control_off` | `control` | Flat button / pill background |
| `tok::theme(true).control_track`, `knob`, `indicator`, `hover`, `press`, `edge`, `knob_shadow`, `shadow`, `shadow_soft` | `control`, `control_hover`, `control_press`, `accent_selection_border`, `shadow`, `shadow_soft` | Remaining Rune theme fields, mapped once in `theme.rs` |
| `tok::accent(2, true)` | `accent`, `accent_bg`, `header_accent` | Primary accent: active nav, focus ring, selection, chords |
| `tok::accent(0, true)` | `danger`, `diff_remove_text`, `risk_high` / `risk_critical` | Key conflicts, deleted/conflicted files, destructive actions, dirty/conflict rows |
| `tok::accent(3, true)` | `success`, `diff_add_text`, `ci_success`, `review_approved` | Added files, verified/passed checks, reviewed marks |
| `tok::accent(4, true)` | `warning`, `risk_medium`, `ci_pending` | Untracked/renamed badges, notices, pending state |
| `tok::accent(5, true)` | `secondary_accent`, `syntax_keyword` | Aubergine secondary highlights, history author accents |
| `tok::accent(1, true).alpha(0.8)` | `syntax_comment` | Comment spans |
| `tok::accent(6, true)` | `syntax_type` | Type-name spans |
| `Color::srgb_u8(148, 163, 184)` (`syntax.rs`) | `syntax_punctuation` | Punctuation spans |
| `Color::BLACK.alpha(0.45)` (`shell.rs`, `reorder.rs`) | `scrim` | Modal scrim |
| `Color::TRANSPARENT` (inactive rows/tabs) | `Color::TRANSPARENT` (structural, not a palette color) | Unfilled inactive surfaces |
| `accent.alpha(0.12 / 0.14 / 0.18 / 0.20 / 0.24)`, `accent.alpha(0.5 / 0.65 / 0.7)` | `accent_subtle`, `accent_selection_bg`, `accent_selection_border`, `diff_add_word_bg`, `diff_remove_word_bg` | Selection fills, active borders, word-diff highlights |
| `tok::accent(3, true).alpha(0.35)` (`history.rs`) | `accent_selection_bg` | Selected commit row |
| `focus_ring(2.0, 2.0, accent)` (`shell.rs`) | `focus_ring`, `focus_ring_width`, `focus_ring_offset` | Single shared focus-ring helper |
| `tok::radius::{SM, MD, LG}`, `tok::space::{S1, S2, S3, S6}`, `tok::type_::{BODY, LABEL, SECTION, TITLE, MONO_CAPTION}` | `radius_sm`, `radius_md`, `radius_lg`; `font_sans`, `font_mono`, `font_size_*`, `font_line_height` | Radii, typography (spacing keeps `tok::space`, which is metric, not color) |

Module inventory (all 14 source files with color calls in `crates/hallmark-app/src/`):
`shell.rs` (header, sidebar/nav buttons, view header, status bar, keymap, command palette,
scrim), `changes.rs` (section pills, file-status badges, notices), `diff_view.rs` (mode toggle,
hunk rows, add/remove line fills, word highlights), `pre_push.rs` (review header, decision badge,
risk/verify rows), `history.rs` (filter input, selected commit row, author accent),
`huge_diff.rs` (control pills, add/remove rows), `reorder.rs` (target branch, confirmation
overlay, scrim), `worktree_dashboard.rs` (search, dirty/conflict rows, action pills),
`jj_view.rs` (working-copy badge, file-status badges, notices), `agent_review.rs` (findings,
checkpoint/permission rows, verification colors), `syntax.rs` (`SyntaxTheme::default` → derived
from active `ThemeTokens` syntax fields), `word_diff.rs` (currently range-only; consumes
`diff_add_word_bg` / `diff_remove_word_bg` in #142). `command.rs`, `lib.rs` and `main.rs` have no
palette calls.

A CI source test in #138 asserts that no `hallmark-app` view module outside `theme.rs` references
`tok::theme` or `tok::accent`, and that all `ThemeTokens` fields are referenced by at least one
render path (token coverage).

### Licensing boundaries

[ubuntu/yaru](https://github.com/ubuntu/yaru) has **mixed licensing**: Yaru icon assets
(all source `.svg` and rendered `.png` under `icons/`) are **CC-BY-SA 4.0**, included scripts are
**GPL-3.0**, and some Sass/helper files are LGPL-2.1+ or Expat. CC-BY-SA 4.0 imposes attribution
and ShareAlike obligations on adaptations; GPL-3.0 is copyleft and incompatible with distributing
adapted GPL scripts inside an Apache-2.0 product under Hallmark's own terms. Color hex values and
design principles are facts/ideas, not copyrightable expression.

Therefore:

- Hallmark **borrows only the palette, contrast methodology and flat visual language**, documented
  with attribution to Yaru in this ADR and in user/packaging docs.
- Hallmark ships **original, Apache-2.0 Yaru-inspired assets** (custom SVG/PNG icons, rendered
  bitmaps, icon-generation scripts) under `LICENSE`; **no verbatim Yaru SVGs, PNGs, sound files,
  CSS/SCSS or scripts are copied** into the repository or any package (#141).
- The Oklab-lightness contrast optimizer is an original Rust implementation of the public WCAG
  2.x relative-luminance formula, not a translation of Yaru's GPL/LGPL Sass files.
- `packaging/THIRD_PARTY_NOTICES.md` is updated **only when third-party assets are actually
  bundled**. No Yaru attribution or ShareAlike notice is required for Hallmark's original assets;
  if a future change bundles any CC-BY-SA 4.0 Yaru asset (or any other third-party asset), the
  exact attribution, modification notice, licence text/URI and ShareAlike compliance must be added
  to `packaging/THIRD_PARTY_NOTICES.md` and the packaging scripts before merge (#141). The existing
  Rune MIT and Inter / IBM Plex Mono OFL-1.1 notices stay as documented in ADR 0001.

## Migration plan

| Issue | Scope | Key `ThemeTokens` / API surface | Verification |
|---|---|---|---|
| [#137](https://github.com/HuntedRaven7/Hallmark/issues/137) | `ThemeManager` / `ThemeState`, `ThemeMode`, `Accent`, `ThemeOverride`, `.hallmark/theme.json` global + per-repo override, OS preference + live `Waker` repaint, theme commands and picker | `HallmarkTheme`, `ThemeOverride`, `ThemeMode`, `Accent`, `resolve`, `with_accent` | Unit (round-trip, invalid file recovery, contrast validation) + E2E theme switch |
| [#138](https://github.com/HuntedRaven7/Hallmark/issues/138) | Apply Yaru Light / Dark across all `hallmark-app` modules, remove `tok::theme` / `tok::accent`, flat buttons/headerbar, focus ring, radii, fonts | All surface/text/border/accent/diff/semantic fields, `focus_ring*`, `radius_*`, `font_*` | Unit (no direct Rune palette usage, token coverage) + 3-OS light/dark PNG snapshots |
| [#139](https://github.com/HuntedRaven7/Hallmark/issues/139) | Headerbar chrome, Mixed variant, Linux GTK/gsettings and portal integration, macOS/Windows native chrome, desktop/metainfo branding | `header_bg`, `header_text`, `header_text_secondary`, `header_accent`, `sidebar_bg`, `bg` | Unit + 3-OS E2E + packaging smoke |
| [#140](https://github.com/HuntedRaven7/Hallmark/issues/140) | Yaru High Contrast, non-color indicators (signs, icons, labels, hatching), automated contrast gate | `HighContrast`, `border_strong`, `focus_ring*`, `risk_*`, `ci_*`, `diff_*`, `shadow` | Unit contrast assertions over every variant + HC snapshots |
| [#141](https://github.com/HuntedRaven7/Hallmark/issues/141) | Original Apache-2.0 Yaru-inspired icon set, recoloring from tokens, packaging icons, notices audit | Semantic/risk/CI/accent tokens for symbolic recoloring | Asset checks + 3-OS/Flatpak packaging smoke |
| [#142](https://github.com/HuntedRaven7/Hallmark/issues/142) | `SyntaxTheme` variants and word-diff highlights derived from active tokens, live palette switching without rebuilding diffs | `syntax_*`, `diff_add_word_bg`, `diff_remove_word_bg`, `diff_hunk_header_*` | Unit (coverage + contrast) + E2E snapshots per variant |
| [#143](https://github.com/HuntedRaven7/Hallmark/issues/143) | E2E PNG/tree baselines for all modes and accents, CI contrast gate, user/packaging/keyboard docs, docs check | `ThemeTokens::contrast_pairs()`, `HallmarkTheme` | 3-OS E2E + `python3 scripts/check_docs.py` |

Ordering: #137 lands the model and manager first; #138 and #139 consume it; #140 tightens the
contrast gate and non-color cues; #141 and #142 align assets and syntax/word-diff; #143 locks
everything with snapshots and documentation. Views never read `rune::tok::theme` / `tok::accent`
during the transition — on day one of #137 the manager supplies Yaru Light as the default so
#138 migrates modules incrementally against stable field names.

## Testing

- Unit tests in `theme.rs`: serde round-trip of `HallmarkTheme` and `ThemeOverride`, rejection of
  unknown fields and invalid hex, missing/corrupt config fallback to `HallmarkTheme::yaru_light()`,
  `optimize_accent()` monotonicity and target ratios for all 12 accents × 4 variants, and
  `contrast_violations()` empty for every built-in variant.
- Contrast gate over `ThemeTokens::contrast_pairs()` asserting WCAG AA ≥4.5 normal / ≥3 large
  and UI boundaries, Yaru's 4.51 light / 4.8 dark accent targets, and ≥5.5 in High Contrast.
- Source lint test asserting no `tok::theme` / `tok::accent` in view modules outside `theme.rs`
  and full `ThemeTokens` field coverage (#138).
- Headless E2E PNG + element-tree snapshots for Light, Dark, Mixed, High Contrast and accent
  switches on Linux, macOS and Windows (#143), plus `python3 scripts/check_docs.py` in CI.

## Consequences

- Positive: one serde-safe, contrast-checked token vocabulary shared across every UI surface;
  light/dark/mixed/high-contrast and 12 accents become data rather than scattered color literals;
  Yaru's Ubuntu identity is achieved with original Apache-2.0 assets and no copyleft contamination;
  downstream issues #137–#143 share exact field names and can land independently.
- Negative: migrating 14 UI modules is a broad mechanical change; token values must be tuned per
  variant so every contrast pair passes CI (notably tinted diff/selection surfaces and Aubergine
  on dark backgrounds); keeping `font_sans` / `font_mono` honest across OSes requires relying on
  host Ubuntu fonts with Rune's embedded Inter / IBM Plex Mono fallback until fonts are bundled.

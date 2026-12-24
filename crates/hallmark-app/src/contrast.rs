//! Automated contrast gate and non-color indicators for Yaru High Contrast (#140).
//!
//! ADR 0007 requires one contrast-checked token vocabulary and forbids conveying diff, risk,
//! CI or approval state by color alone. This module owns:
//!
//! - [`ContrastGate`] / [`contrast_gate`]: WCAG AA checks (≥4.5 normal text, ≥3 large text and
//!   UI boundaries, ≥5.5 for every Yaru High Contrast pair) over every [`ThemeTokens`] pair,
//!   every variant × accent, and the standalone syntax and word-diff palettes.
//! - Non-color indicator helpers ([`diff_cue`], [`diff_gutter`], [`word_highlight`],
//!   [`risk_cue`], [`ci_cue`], [`approval_cue`], [`focus_ring_cue`]) shared by views so signs,
//!   hatching, icons, shapes and labels accompany every semantic color.
//!
//! The unit tests here run under `cargo test` and are additionally invoked by
//! `.github/workflows/contrast.yml` together with headless High Contrast PNG/tree snapshots.

use std::ops::Range;

use hallmark_review::risk::Severity;
use rune::TextHighlight;

use crate::syntax::{SyntaxTheme, SyntaxVariant, ThemeSyntaxTokens};
use crate::theme::{Accent, ContrastPair, HallmarkTheme, ThemeColor, ThemeMode, ThemeTokens};
use crate::word_diff::WordDiffPalette;

pub use crate::theme::{
    ContrastViolation, HIGH_CONTRAST_AA as HIGH_CONTRAST_TARGET, WCAG_AA as WCAG_NORMAL_TARGET,
    WCAG_UI as WCAG_UI_TARGET,
};

/// Bridges [`ThemeTokens`] to [`SyntaxTheme::from_tokens_for_variant`] without duplicating a
/// palette: every syntax/diff color is forwarded at paint time through [`ThemeColor::to_rune`].
impl ThemeSyntaxTokens for ThemeTokens {
    fn bg(&self) -> rune::Color {
        self.bg.to_rune()
    }
    fn card(&self) -> rune::Color {
        self.card.to_rune()
    }
    fn syntax_keyword(&self) -> rune::Color {
        self.syntax_keyword.to_rune()
    }
    fn syntax_string(&self) -> rune::Color {
        self.syntax_string.to_rune()
    }
    fn syntax_comment(&self) -> rune::Color {
        self.syntax_comment.to_rune()
    }
    fn syntax_number(&self) -> rune::Color {
        self.syntax_number.to_rune()
    }
    fn syntax_type(&self) -> rune::Color {
        self.syntax_type.to_rune()
    }
    fn syntax_function(&self) -> rune::Color {
        self.syntax_function.to_rune()
    }
    fn syntax_attribute(&self) -> rune::Color {
        self.syntax_attribute.to_rune()
    }
    fn syntax_punctuation(&self) -> rune::Color {
        self.syntax_punctuation.to_rune()
    }
    fn diff_add_bg(&self) -> rune::Color {
        self.diff_add_bg.to_rune()
    }
    fn diff_add_text(&self) -> rune::Color {
        self.diff_add_text.to_rune()
    }
    fn diff_add_word_bg(&self) -> rune::Color {
        self.diff_add_word_bg.to_rune()
    }
    fn diff_remove_bg(&self) -> rune::Color {
        self.diff_remove_bg.to_rune()
    }
    fn diff_remove_text(&self) -> rune::Color {
        self.diff_remove_text.to_rune()
    }
    fn diff_remove_word_bg(&self) -> rune::Color {
        self.diff_remove_word_bg.to_rune()
    }
    fn diff_context_bg(&self) -> rune::Color {
        self.diff_context_bg.to_rune()
    }
    fn diff_context_text(&self) -> rune::Color {
        self.diff_context_text.to_rune()
    }
    fn diff_hunk_header_bg(&self) -> rune::Color {
        self.diff_hunk_header_bg.to_rune()
    }
    fn diff_hunk_header_text(&self) -> rune::Color {
        self.diff_hunk_header_text.to_rune()
    }
}

/// Derives the semantic word-diff palette directly from the active [`ThemeTokens`].
impl From<&ThemeTokens> for WordDiffPalette {
    fn from(tokens: &ThemeTokens) -> Self {
        Self {
            diff_add_bg: tokens.diff_add_bg.to_rune(),
            diff_add_text: tokens.diff_add_text.to_rune(),
            diff_add_word_bg: tokens.diff_add_word_bg.to_rune(),
            diff_remove_bg: tokens.diff_remove_bg.to_rune(),
            diff_remove_text: tokens.diff_remove_text.to_rune(),
            diff_remove_word_bg: tokens.diff_remove_word_bg.to_rune(),
            diff_context_bg: tokens.diff_context_bg.to_rune(),
            diff_context_text: tokens.diff_context_text.to_rune(),
            diff_hunk_header_bg: tokens.diff_hunk_header_bg.to_rune(),
            diff_hunk_header_text: tokens.diff_hunk_header_text.to_rune(),
        }
    }
}

/// Derives the paint-time [`SyntaxTheme`] from the active theme state so syntax colors follow
/// runtime mode and accent switches without rebuilding cached diff rows.
#[must_use]
pub fn syntax_theme_for_state(theme: &crate::theme::ThemeState) -> SyntaxTheme {
    let variant = match theme.effective_mode() {
        ThemeMode::Light | ThemeMode::System => SyntaxVariant::YaruLight,
        ThemeMode::Dark => SyntaxVariant::YaruDark,
        ThemeMode::Mixed => SyntaxVariant::YaruMixed,
        ThemeMode::HighContrast => SyntaxVariant::YaruHighContrast,
    };
    SyntaxTheme::from_tokens_for_variant(&theme.tokens(), variant)
}

/// One evaluated contrast pair in the automated gate.
#[derive(Clone, Debug, PartialEq)]
pub struct ContrastCheck {
    /// Theme/palette the pair came from, e.g. `high_contrast/ubuntu_orange/dark`.
    pub scope: String,
    /// Named pair from [`ThemeTokens::contrast_pairs`] or a syntax/word-diff palette.
    pub pair: &'static str,
    pub foreground: ThemeColor,
    pub background: ThemeColor,
    pub ratio: f32,
    pub minimum_ratio: f32,
}

impl ContrastCheck {
    /// Whether this pair meets its minimum ratio.
    #[must_use]
    pub fn passes(&self) -> bool {
        self.ratio >= self.minimum_ratio
    }
}

/// Converts a named [`ContrastPair`] into an evaluated [`ContrastCheck`].
#[must_use]
pub fn check_pair(scope: impl Into<String>, pair: ContrastPair) -> ContrastCheck {
    ContrastCheck {
        scope: scope.into(),
        pair: pair.name,
        foreground: pair.foreground,
        background: pair.background,
        ratio: pair.ratio(),
        minimum_ratio: pair.minimum_ratio,
    }
}

/// Every contrast check for one resolved [`HallmarkTheme`].
#[must_use]
pub fn theme_checks(theme: &HallmarkTheme, scope: impl Into<String>) -> Vec<ContrastCheck> {
    let scope = scope.into();
    theme
        .tokens
        .contrast_pairs()
        .into_iter()
        .map(|pair| check_pair(scope.clone(), pair))
        .collect()
}

fn color_check(
    scope: &str,
    pair: &'static str,
    foreground: rune::Color,
    background: rune::Color,
    minimum_ratio: f32,
) -> ContrastCheck {
    let fg = ThemeColor::from_rune(foreground);
    let bg = ThemeColor::from_rune(background);
    ContrastCheck {
        scope: scope.to_owned(),
        pair,
        foreground: fg,
        background: bg,
        ratio: fg.contrast_ratio(bg),
        minimum_ratio,
    }
}

/// Checks the eight syntax foregrounds against both content surfaces and the six semantic
/// word-diff / hunk-header pairs for one [`SyntaxVariant`].
#[must_use]
pub fn syntax_palette_checks(variant: SyntaxVariant) -> Vec<ContrastCheck> {
    let theme = SyntaxTheme::for_variant(variant);
    let scope = format!("syntax/{variant:?}");
    let mut checks = Vec::new();
    for (name, color) in theme.syntax_tokens() {
        for (surface_name, surface) in [("bg", theme.surface_bg), ("card", theme.surface_card)] {
            let pair: &'static str = match (name, surface_name) {
                ("syntax_keyword", "bg") => "syntax_keyword/bg",
                ("syntax_keyword", "card") => "syntax_keyword/card",
                ("syntax_string", "bg") => "syntax_string/bg",
                ("syntax_string", "card") => "syntax_string/card",
                ("syntax_comment", "bg") => "syntax_comment/bg",
                ("syntax_comment", "card") => "syntax_comment/card",
                ("syntax_number", "bg") => "syntax_number/bg",
                ("syntax_number", "card") => "syntax_number/card",
                ("syntax_type", "bg") => "syntax_type/bg",
                ("syntax_type", "card") => "syntax_type/card",
                ("syntax_function", "bg") => "syntax_function/bg",
                ("syntax_function", "card") => "syntax_function/card",
                ("syntax_attribute", "bg") => "syntax_attribute/bg",
                ("syntax_attribute", "card") => "syntax_attribute/card",
                ("syntax_punctuation", "bg") => "syntax_punctuation/bg",
                ("syntax_punctuation", "card") => "syntax_punctuation/card",
                _ => unreachable!(),
            };
            checks.push(color_check(
                &scope,
                pair,
                color,
                surface,
                theme.min_contrast,
            ));
        }
    }
    let wd = theme.word_diff;
    for (pair, fg, bg) in [
        (
            "diff_add_text/diff_add_bg",
            wd.diff_add_text,
            wd.diff_add_bg,
        ),
        (
            "diff_add_text/diff_add_word_bg",
            wd.diff_add_text,
            wd.diff_add_word_bg,
        ),
        (
            "diff_remove_text/diff_remove_bg",
            wd.diff_remove_text,
            wd.diff_remove_bg,
        ),
        (
            "diff_remove_text/diff_remove_word_bg",
            wd.diff_remove_text,
            wd.diff_remove_word_bg,
        ),
        (
            "diff_context_text/diff_context_bg",
            wd.diff_context_text,
            wd.diff_context_bg,
        ),
        (
            "diff_hunk_header_text/diff_hunk_header_bg",
            wd.diff_hunk_header_text,
            wd.diff_hunk_header_bg,
        ),
    ] {
        checks.push(color_check(&scope, pair, fg, bg, theme.min_contrast));
    }
    checks
}

/// Full automated contrast gate over every built-in mode × accent × OS preference and every
/// syntax / word-diff palette.
#[derive(Clone, Debug, Default)]
pub struct ContrastGate {
    pub checks: Vec<ContrastCheck>,
}

impl ContrastGate {
    /// Builds the complete gate report.
    #[must_use]
    pub fn all() -> Self {
        let mut checks = Vec::new();
        for mode in [
            ThemeMode::Light,
            ThemeMode::Dark,
            ThemeMode::Mixed,
            ThemeMode::HighContrast,
            ThemeMode::System,
        ] {
            for accent in Accent::ALL {
                for system_dark in [false, true] {
                    let theme = HallmarkTheme::resolve(mode, accent, system_dark);
                    let scope = format!("{mode:?}/{accent:?}/system_dark={system_dark}");
                    checks.extend(theme_checks(&theme, scope));
                }
            }
        }
        for variant in [
            SyntaxVariant::YaruLight,
            SyntaxVariant::YaruDark,
            SyntaxVariant::YaruMixed,
            SyntaxVariant::YaruHighContrast,
        ] {
            checks.extend(syntax_palette_checks(variant));
        }
        // Verify that syntax/word-diff palettes derived from the active ThemeTokens agree with
        // the token contrast targets in every variant.
        for (mode, variant) in [
            (ThemeMode::Light, SyntaxVariant::YaruLight),
            (ThemeMode::Dark, SyntaxVariant::YaruDark),
            (ThemeMode::Mixed, SyntaxVariant::YaruMixed),
            (ThemeMode::HighContrast, SyntaxVariant::YaruHighContrast),
        ] {
            for system_dark in [false, true] {
                let theme = HallmarkTheme::resolve(mode, Accent::UbuntuOrange, system_dark);
                let derived = SyntaxTheme::from_tokens_for_variant(&theme.tokens, variant);
                assert_eq!(derived.word_diff, WordDiffPalette::from(&theme.tokens));
                let scope = format!("derived/{variant:?}/system_dark={system_dark}");
                for violation in derived.contrast_violations() {
                    checks.push(ContrastCheck {
                        scope: scope.clone(),
                        pair: violation,
                        foreground: ThemeColor::BLACK,
                        background: ThemeColor::WHITE,
                        ratio: 0.0,
                        minimum_ratio: derived.min_contrast,
                    });
                }
                let wd = derived.word_diff;
                checks.push(color_check(
                    &scope,
                    "word_fill_step/add",
                    wd.diff_add_word_bg,
                    wd.diff_add_bg,
                    1.3,
                ));
                checks.push(color_check(
                    &scope,
                    "word_fill_step/remove",
                    wd.diff_remove_word_bg,
                    wd.diff_remove_bg,
                    1.3,
                ));
            }
        }
        Self { checks }
    }

    /// All failing checks.
    #[must_use]
    pub fn violations(&self) -> Vec<&ContrastCheck> {
        self.checks.iter().filter(|check| !check.passes()).collect()
    }

    /// Panics with a readable summary if any pair fails its minimum ratio.
    pub fn assert_passes(&self) {
        let violations = self.violations();
        assert!(
            violations.is_empty(),
            "{} contrast violation(s) across {} checked pairs; first 10:\n{}",
            violations.len(),
            self.checks.len(),
            violations
                .iter()
                .take(10)
                .map(|v| {
                    format!(
                        "  {}: {} {} on {} = {:.2}:1 (min {:.2}:1)",
                        v.scope, v.pair, v.foreground, v.background, v.ratio, v.minimum_ratio
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
}

/// Evaluates the complete contrast gate.
#[must_use]
pub fn contrast_gate() -> ContrastGate {
    ContrastGate::all()
}

/// Convenience accessor returning only the failing checks of [`contrast_gate`].
#[must_use]
pub fn contrast_gate_violations() -> Vec<ContrastCheck> {
    contrast_gate().violations().into_iter().cloned().collect()
}

/// Non-color cue for a diff line (`+` added, `-` removed, ` ` context).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiffCue {
    /// Unified-diff sign character.
    pub sign: char,
    /// Always-visible gutter symbol (context uses `·`, never a blank).
    pub symbol: &'static str,
    /// Diagonal hatching used to reinforce the row in High Contrast mode.
    pub hatching: &'static str,
    /// Accessible semantic label.
    pub label: &'static str,
    /// Whether the sign/gutter is rendered as a bold marker.
    pub bold: bool,
}

/// Returns the non-color cue for a unified/side-by-side diff line sign.
#[must_use]
pub const fn diff_cue(sign: char) -> DiffCue {
    match sign {
        '+' => DiffCue {
            sign,
            symbol: "+",
            hatching: "///",
            label: "added",
            bold: true,
        },
        '-' => DiffCue {
            sign,
            symbol: "-",
            hatching: "\\\\\\",
            label: "removed",
            bold: true,
        },
        _ => DiffCue {
            sign: ' ',
            symbol: "·",
            hatching: "   ",
            label: "context",
            bold: false,
        },
    }
}

/// Formats a diff gutter containing line numbers, an always-visible sign symbol, the optional
/// annotation marker and High Contrast background-hatching cue.
#[must_use]
pub fn diff_gutter(
    sign: char,
    old_line: Option<u64>,
    new_line: Option<u64>,
    annotation: Option<&str>,
    high_contrast: bool,
) -> String {
    let cue = diff_cue(sign);
    let old = old_line.map_or(String::new(), |n| n.to_string());
    let new = new_line.map_or(String::new(), |n| n.to_string());
    let hatch = if high_contrast && cue.bold {
        format!(" {}", cue.hatching)
    } else {
        String::new()
    };
    format!(
        "{:>4} {:>4} {} {}{hatch}",
        old,
        new,
        cue.symbol,
        annotation.unwrap_or(" ")
    )
    .trim_end()
    .to_owned()
}

/// Non-color cue for a word-level highlight.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WordCue {
    /// Outline width (points) drawn inside the opaque word fill.
    pub ring_width: f32,
    /// Accessible label for the changed span.
    pub label: &'static str,
}

/// Returns the word-highlight cue for a diff line sign.
#[must_use]
pub const fn word_cue(sign: char) -> WordCue {
    match sign {
        '+' => WordCue {
            ring_width: 1.0,
            label: "added words",
        },
        '-' => WordCue {
            ring_width: 1.0,
            label: "removed words",
        },
        _ => WordCue {
            ring_width: 0.0,
            label: "unchanged words",
        },
    }
}

/// Builds a cue-aware [`TextHighlight`] for one changed byte range using the active
/// [`ThemeTokens`]: opaque word fill, semantic foreground and an outline ring so word changes
/// never depend on hue alone.
#[must_use]
pub fn word_highlight(
    tokens: &ThemeTokens,
    range: Range<usize>,
    sign: char,
) -> Option<TextHighlight> {
    let cue = word_cue(sign);
    if cue.ring_width <= 0.0 {
        return None;
    }
    let palette = WordDiffPalette::from(tokens);
    let (text, fill, ring) = match sign {
        '+' => (
            palette.diff_add_text,
            palette.diff_add_word_bg,
            palette.diff_add_text,
        ),
        '-' => (
            palette.diff_remove_text,
            palette.diff_remove_word_bg,
            palette.diff_remove_text,
        ),
        _ => return None,
    };
    Some(
        TextHighlight::new(range, fill)
            .color(text)
            .ring(ring, cue.ring_width),
    )
}

/// Risk flag severity levels (superset of `hallmark_review::risk::Severity`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RiskLevel {
    Low,
    Medium,
    High,
    Critical,
}

/// Icon, shape, and label for a semantic state, never color alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndicatorCue {
    /// Compact icon/glyph drawn in a badge.
    pub icon: &'static str,
    /// Bracketed shape surrounding the icon (distinct per state).
    pub shape: &'static str,
    /// Accessible word label.
    pub label: &'static str,
}

impl IndicatorCue {
    /// Badge text combining shape and icon, e.g. `[!]`.
    #[must_use]
    pub const fn badge(&self) -> &'static str {
        self.shape
    }

    /// Full text cue combining icon, shape and label, e.g. `[!] MEDIUM`.
    #[must_use]
    pub fn text(&self) -> String {
        format!("{} {}", self.shape, self.label)
    }
}

/// Non-color cue for a risk flag severity.
#[must_use]
pub const fn risk_cue(level: RiskLevel) -> IndicatorCue {
    match level {
        RiskLevel::Low => IndicatorCue {
            icon: "i",
            shape: "[i]",
            label: "LOW RISK",
        },
        RiskLevel::Medium => IndicatorCue {
            icon: "!",
            shape: "[!]",
            label: "MEDIUM RISK",
        },
        RiskLevel::High => IndicatorCue {
            icon: "!!",
            shape: "[!!]",
            label: "HIGH RISK",
        },
        RiskLevel::Critical => IndicatorCue {
            icon: "X",
            shape: "[X]",
            label: "CRITICAL RISK",
        },
    }
}

/// Maps Hallmark's risk engine [`Severity`] to a [`RiskLevel`] cue.
#[must_use]
pub const fn risk_cue_for_severity(severity: Severity) -> IndicatorCue {
    match severity {
        Severity::Info => risk_cue(RiskLevel::Low),
        Severity::Warning => risk_cue(RiskLevel::Medium),
        Severity::High => risk_cue(RiskLevel::High),
    }
}

/// CI check-run states.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CiState {
    Success,
    Failure,
    Running,
    Pending,
    Cancelled,
    Neutral,
}

/// Non-color cue for a CI check-run state.
#[must_use]
pub const fn ci_cue(state: CiState) -> IndicatorCue {
    match state {
        CiState::Success => IndicatorCue {
            icon: "+",
            shape: "[+]",
            label: "CI PASSED",
        },
        CiState::Failure => IndicatorCue {
            icon: "X",
            shape: "[X]",
            label: "CI FAILED",
        },
        CiState::Running => IndicatorCue {
            icon: ">",
            shape: "[>]",
            label: "CI RUNNING",
        },
        CiState::Pending => IndicatorCue {
            icon: "...",
            shape: "[...]",
            label: "CI PENDING",
        },
        CiState::Cancelled => IndicatorCue {
            icon: "-",
            shape: "[-]",
            label: "CI CANCELLED",
        },
        CiState::Neutral => IndicatorCue {
            icon: "i",
            shape: "[i]",
            label: "CI NEUTRAL",
        },
    }
}

/// Review decision and agent approval states.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ApprovalState {
    Approved,
    ChangesRequested,
    Commented,
    Draft,
    Pending,
    Granted,
    Denied,
}

/// Non-color cue for a review decision or approval state.
#[must_use]
pub const fn approval_cue(state: ApprovalState) -> IndicatorCue {
    match state {
        ApprovalState::Approved => IndicatorCue {
            icon: "+",
            shape: "[+]",
            label: "APPROVED",
        },
        ApprovalState::ChangesRequested => IndicatorCue {
            icon: "!",
            shape: "[!]",
            label: "CHANGES REQUESTED",
        },
        ApprovalState::Commented => IndicatorCue {
            icon: "i",
            shape: "[i]",
            label: "COMMENTED",
        },
        ApprovalState::Draft => IndicatorCue {
            icon: "~",
            shape: "[~]",
            label: "DRAFT",
        },
        ApprovalState::Pending => IndicatorCue {
            icon: "?",
            shape: "[?]",
            label: "PENDING",
        },
        ApprovalState::Granted => IndicatorCue {
            icon: "+",
            shape: "[+]",
            label: "GRANTED",
        },
        ApprovalState::Denied => IndicatorCue {
            icon: "X",
            shape: "[X]",
            label: "DENIED",
        },
    }
}

/// Always-visible keyboard focus ring parameters for a theme.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FocusRingCue {
    pub color: ThemeColor,
    pub width: f32,
    pub offset: f32,
}

/// Returns the focus-ring cue for a theme (always visible, ≥2 px in every variant).
#[must_use]
pub const fn focus_ring_cue(tokens: &ThemeTokens) -> FocusRingCue {
    FocusRingCue {
        color: tokens.focus_ring,
        width: tokens.focus_ring_width,
        offset: tokens.focus_ring_offset,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{HIGH_CONTRAST_AA, WCAG_AA, WCAG_UI};
    use crate::{State, headless_runtime};
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn contrast_gate_covers_wcag_aa_boundaries_and_high_contrast() {
        let gate = contrast_gate();
        gate.assert_passes();
        assert!(gate.checks.len() > 5_000, "gate checked too few pairs");

        let mut normal_text = 0;
        let mut boundaries = 0;
        let mut high_contrast = 0;
        for check in &gate.checks {
            if check.pair.starts_with("word_fill_step/") {
                assert!(
                    check.minimum_ratio >= 1.3,
                    "{} {} fill step below 1.30:1",
                    check.scope,
                    check.pair
                );
                continue;
            }
            let is_boundary = check.pair.starts_with("focus_ring/")
                || check.pair.starts_with("border_strong/")
                || check.pair.contains("_border/");
            let floor = if is_boundary { WCAG_UI } else { WCAG_AA };
            assert!(
                check.minimum_ratio >= floor,
                "{} {} minimum {:.2} below {:.2}",
                check.scope,
                check.pair,
                check.minimum_ratio,
                floor
            );
            if check.scope.contains("HighContrast") || check.scope.contains("YaruHighContrast") {
                high_contrast += 1;
                assert!(
                    check.minimum_ratio >= HIGH_CONTRAST_AA,
                    "HC pair {} {} minimum {:.2} below 5.5",
                    check.scope,
                    check.pair,
                    check.minimum_ratio
                );
            }
            if is_boundary {
                boundaries += 1;
            } else {
                normal_text += 1;
            }
        }
        assert!(normal_text > 1_000);
        assert!(boundaries > 100);
        assert!(high_contrast > 1_000);
        assert!(contrast_gate_violations().is_empty());
    }

    #[test]
    fn yaru_high_contrast_satisfies_5_5_on_both_polarities_and_all_accents() {
        for dark in [false, true] {
            let theme = HallmarkTheme::yaru_high_contrast(dark);
            let tokens = &theme.tokens;
            assert_eq!(tokens.contrast_target(), HIGH_CONTRAST_AA);
            assert!(tokens.is_high_contrast());
            assert!(tokens.shadow.is_transparent() && tokens.shadow_soft.is_transparent());
            assert_eq!(tokens.elevation_offset, 0.0);
            assert_eq!(tokens.elevation_blur, 0.0);
            assert!(theme.contrast_violations().is_empty());
            for pair in tokens.contrast_pairs() {
                assert!(
                    pair.ratio() >= HIGH_CONTRAST_AA,
                    "HC pair {} = {:.2}:1",
                    pair.name,
                    pair.ratio()
                );
            }
            let ring = focus_ring_cue(tokens);
            assert_eq!(ring.color, tokens.text);
            assert!(ring.width >= 2.0 && ring.offset >= 2.0);
        }
        for accent in Accent::ALL {
            for dark in [false, true] {
                let theme = HallmarkTheme::resolve(ThemeMode::HighContrast, accent, dark);
                assert!(
                    theme.contrast_violations().is_empty(),
                    "{accent:?} dark={dark}: {:?}",
                    theme.contrast_violations()
                );
                assert!(
                    theme.tokens.accent.contrast_ratio(if dark {
                        theme.tokens.bg
                    } else {
                        theme.tokens.card
                    }) >= 5.5
                );
                assert!(
                    theme
                        .tokens
                        .text_on_accent
                        .contrast_ratio(theme.tokens.accent_bg)
                        >= 5.5
                );
            }
        }
    }

    #[test]
    fn diff_syntax_and_word_highlight_palettes_pass_the_gate() {
        for variant in [
            SyntaxVariant::YaruLight,
            SyntaxVariant::YaruDark,
            SyntaxVariant::YaruMixed,
            SyntaxVariant::YaruHighContrast,
        ] {
            let checks = syntax_palette_checks(variant);
            let failures: Vec<_> = checks.iter().filter(|c| !c.passes()).collect();
            assert!(failures.is_empty(), "{variant:?}: {failures:?}");
            let palette = WordDiffPalette::for_variant(variant);
            for (sign, fill, row) in [
                ('+', palette.diff_add_word_bg, palette.diff_add_bg),
                ('-', palette.diff_remove_word_bg, palette.diff_remove_bg),
            ] {
                assert_eq!(fill.a, 1.0, "{variant:?} opaque word fill");
                assert!(
                    crate::syntax::contrast_ratio(fill, row) >= 1.3,
                    "{variant:?} word fill differs from row bg"
                );
                let range = 2..5;
                let cues = palette.word_highlights_cued(std::slice::from_ref(&range), sign);
                assert_eq!(cues.len(), 1);
                assert!(cues[0].ring.is_some(), "word highlight has an outline ring");
            }
        }
        let tokens = HallmarkTheme::yaru_high_contrast(false).tokens;
        let add = word_highlight(&tokens, 0..4, '+').expect("added word cue");
        let remove = word_highlight(&tokens, 0..4, '-').expect("removed word cue");
        assert!(add.ring.is_some() && remove.ring.is_some());
        assert_ne!(add.bg, remove.bg);
        assert!(word_highlight(&tokens, 0..4, ' ').is_none());
    }

    #[test]
    fn non_color_cues_distinguish_every_diff_risk_ci_and_approval_state() {
        let added = diff_cue('+');
        let removed = diff_cue('-');
        let context = diff_cue(' ');
        assert_ne!(added.symbol, removed.symbol);
        assert_ne!(added.symbol, context.symbol);
        assert_ne!(added.hatching, removed.hatching);
        assert!(added.bold && removed.bold && !context.bold);
        assert_eq!(
            diff_gutter('+', Some(4), Some(6), Some("!"), true),
            "   4    6 + ! ///"
        );
        assert_eq!(
            diff_gutter('-', Some(4), None, None, true),
            "   4      -   \\\\\\"
        );
        assert_eq!(
            diff_gutter(' ', Some(4), Some(4), None, false),
            "   4    4 ·"
        );
        assert_ne!(word_cue('+'), word_cue('-'));

        let risk_cues: Vec<_> = [
            RiskLevel::Low,
            RiskLevel::Medium,
            RiskLevel::High,
            RiskLevel::Critical,
        ]
        .into_iter()
        .map(risk_cue)
        .collect();
        assert_distinct_cues(&risk_cues);
        assert_eq!(
            risk_cue_for_severity(Severity::Info),
            risk_cue(RiskLevel::Low)
        );
        assert_eq!(
            risk_cue_for_severity(Severity::Warning),
            risk_cue(RiskLevel::Medium)
        );
        assert_eq!(
            risk_cue_for_severity(Severity::High),
            risk_cue(RiskLevel::High)
        );

        let ci_cues: Vec<_> = [
            CiState::Success,
            CiState::Failure,
            CiState::Running,
            CiState::Pending,
            CiState::Cancelled,
            CiState::Neutral,
        ]
        .into_iter()
        .map(ci_cue)
        .collect();
        assert_distinct_cues(&ci_cues);

        let approval_cues: Vec<_> = [
            ApprovalState::Approved,
            ApprovalState::ChangesRequested,
            ApprovalState::Commented,
            ApprovalState::Draft,
            ApprovalState::Pending,
            ApprovalState::Granted,
            ApprovalState::Denied,
        ]
        .into_iter()
        .map(approval_cue)
        .collect();
        assert_distinct_cues(&approval_cues);
        assert!(ci_cue(CiState::Success).text().contains("CI PASSED"));
        assert!(
            approval_cue(ApprovalState::ChangesRequested)
                .text()
                .contains("[!]")
        );
    }

    fn assert_distinct_cues(cues: &[IndicatorCue]) {
        for (i, cue) in cues.iter().enumerate() {
            assert!(!cue.icon.is_empty() && !cue.label.is_empty());
            assert!(cue.badge().starts_with('[') && cue.badge().ends_with(']'));
            assert_eq!(cue.text(), format!("{} {}", cue.shape, cue.label));
            for other in &cues[i + 1..] {
                assert_ne!(
                    (cue.icon, cue.shape, cue.label),
                    (other.icon, other.shape, other.label),
                    "duplicate non-color cue for {} and {}",
                    cue.label,
                    other.label
                );
            }
        }
    }

    fn headless_high_contrast_state(dark: bool) -> State {
        let dir = std::env::temp_dir().join(format!(
            "hallmark-contrast-snapshot-{}-{}",
            std::process::id(),
            dark
        ));
        let _ = fs::create_dir_all(&dir);
        let config: PathBuf = dir.join("theme.json");
        fs::write(
            &config,
            r#"{"version":1,"mode":"high_contrast","accent":"ubuntu_orange"}"#,
        )
        .expect("write HC theme config");
        let mut state = State::new(500);
        state.theme = crate::theme::ThemeState::from_paths(config, None);
        state.theme.set_system_dark(dark);
        assert_eq!(
            state.theme.tokens(),
            HallmarkTheme::yaru_high_contrast(dark).tokens
        );
        state
    }

    #[test]
    fn high_contrast_headless_snapshot_exposes_non_color_cues() {
        for dark in [false, true] {
            let mut rt = headless_runtime(headless_high_contrast_state(dark));
            for _ in 0..4 {
                rt.frame(1.0 / 60.0);
            }
            let tree = rt.accessibility_json().to_string();
            assert!(tree.contains("hallmark-window"), "HC tree: {tree}");
            assert!(tree.contains("diff-viewport"), "HC tree: {tree}");
            assert!(tree.contains("shell-status"), "HC tree: {tree}");
            let elements = rt.elements();
            let gutters: Vec<_> = elements
                .iter()
                .filter(|e| {
                    e.key
                        .as_deref()
                        .is_some_and(|k| k.starts_with("diff-gutter-"))
                })
                .collect();
            assert!(!gutters.is_empty(), "no diff gutters mounted in HC");
            let has_sign = gutters.iter().any(|e| {
                e.text
                    .as_deref()
                    .is_some_and(|t| t.contains('+') || t.contains('-') || t.contains('·'))
            });
            assert!(has_sign, "diff gutter must expose sign glyphs in HC");
            assert!(
                rt.state.theme.tokens().is_high_contrast(),
                "headless state must use HC tokens"
            );
        }
    }
}

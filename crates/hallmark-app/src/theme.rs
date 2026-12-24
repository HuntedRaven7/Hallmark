//! Yaru-inspired theming engine: tokens, resolution, persistence and live switching (#137).
//!
//! ADR 0007 defines the single serde-safe vocabulary ([`HallmarkTheme`], [`ThemeTokens`],
//! [`ThemeOverride`]) shared by every M7 view. This module also owns runtime selection
//! ([`ThemeState`] / [`ThemeManager`]), `.hallmark/theme.json` persistence (global plus optional
//! per-repo override), OS light/dark detection with a live repaint hook, custom TOML/JSON theme
//! files and the `theme.*` commands.
//!
//! Downstream milestones should consume [`ThemeState`] through `State::theme`:
//!
//! - `state.theme.tokens()` / `state.theme.theme()` — active [`ThemeTokens`] / [`HallmarkTheme`]
//!   (re-resolves automatically when the OS preference changes).
//! - `state.theme.mode()`, `state.theme.accent()`, `state.theme.generation()` — selection and a
//!   monotonic change counter for caches/repaint.
//! - `state.theme.set_mode(..)`, `.cycle_mode()`, `.set_accent(..)`, `.select_accent(..)`,
//!   `.next_accent()`, `.reset()`, `.set_repo_root(..)`, `.set_system_dark(..)` — runtime edits
//!   that persist and wake the renderer.
//!
//! All colors in config and snapshots are [`ThemeColor`] hex strings; `rune::Color` is produced
//! only at paint time by [`ThemeColor::to_rune`].

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rune::{Chord, ChordKey, ChordMod, Color, El, Tx, Waker};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::State;
use crate::command::{Command, CommandRegistry, KeymapError};
use crate::desktop;

/// Current schema version of `theme.json` and custom theme files.
pub const THEME_VERSION: u32 = 1;

/// Yaru light accent target (ADR 0007: 4.51:1); a small margin absorbs 8-bit rounding.
pub const LIGHT_ACCENT_TARGET: f32 = 4.55;
/// Yaru dark accent target (ADR 0007: 4.8:1).
pub const DARK_ACCENT_TARGET: f32 = 4.84;
/// Yaru High Contrast target (ADR 0007: ≥5.5:1).
pub const HIGH_CONTRAST_TARGET: f32 = 5.55;
/// Mixed Aubergine header accent target (ADR 0007: ≥5.11:1).
pub const MIXED_HEADER_TARGET: f32 = 5.15;

/// Normal-text WCAG AA contrast floor.
pub const WCAG_AA: f32 = 4.5;
/// High Contrast contrast floor for every text, accent, focus and badge pair.
pub const HIGH_CONTRAST_AA: f32 = 5.5;
/// Non-text UI boundary contrast floor.
pub const WCAG_UI: f32 = 3.0;

/// The five theme modes offered by Hallmark.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    /// Follow the OS light/dark preference (and High Contrast when the OS requests it).
    System,
    /// Yaru Light (default safe fallback).
    #[default]
    Light,
    /// Yaru Dark.
    Dark,
    /// Dark Aubergine chrome with light content.
    Mixed,
    /// Yaru High Contrast (light or symmetric dark).
    #[serde(alias = "high-contrast")]
    HighContrast,
}

impl ThemeMode {
    /// All modes in cycle order.
    pub const ALL: [Self; 5] = [
        Self::Light,
        Self::Dark,
        Self::Mixed,
        Self::HighContrast,
        Self::System,
    ];

    /// Human-readable label used in status messages and settings UI.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Yaru Light",
            Self::Dark => "Yaru Dark",
            Self::Mixed => "Yaru Mixed",
            Self::HighContrast => "Yaru High Contrast",
        }
    }

    /// Next mode in [`Self::ALL`].
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Light => Self::Dark,
            Self::Dark => Self::Mixed,
            Self::Mixed => Self::HighContrast,
            Self::HighContrast => Self::System,
            Self::System => Self::Light,
        }
    }
}

impl fmt::Display for ThemeMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Yaru's 12 accent choices (Ubuntu Orange + the 11 selectable Yaru hues).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Accent {
    /// Ubuntu Orange `#E95420` (default brand accent).
    #[default]
    #[serde(alias = "ubuntu-orange")]
    UbuntuOrange,
    Bark,
    Sage,
    Olive,
    Viridian,
    #[serde(alias = "prussian-green")]
    PrussianGreen,
    Blue,
    Purple,
    Magenta,
    Red,
    Yellow,
    #[serde(alias = "warty-brown")]
    WartyBrown,
}

impl Accent {
    /// All accent variants in picker order.
    pub const ALL: [Self; 12] = [
        Self::UbuntuOrange,
        Self::Bark,
        Self::Sage,
        Self::Olive,
        Self::Viridian,
        Self::PrussianGreen,
        Self::Blue,
        Self::Purple,
        Self::Magenta,
        Self::Red,
        Self::Yellow,
        Self::WartyBrown,
    ];

    /// Display name for the settings UI.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::UbuntuOrange => "Ubuntu Orange",
            Self::Bark => "Bark",
            Self::Sage => "Sage",
            Self::Olive => "Olive",
            Self::Viridian => "Viridian",
            Self::PrussianGreen => "Prussian Green",
            Self::Blue => "Blue",
            Self::Purple => "Purple",
            Self::Magenta => "Magenta",
            Self::Red => "Red",
            Self::Yellow => "Yellow",
            Self::WartyBrown => "Warty Brown",
        }
    }

    /// Raw Yaru base hue (never painted directly into [`ThemeTokens`]).
    #[must_use]
    pub const fn base_color(self) -> ThemeColor {
        match self {
            Self::UbuntuOrange => ThemeColor::from_rgb(0xE9, 0x54, 0x20),
            Self::Bark => ThemeColor::from_rgb(0x78, 0x78, 0x59),
            Self::Sage => ThemeColor::from_rgb(0x65, 0x7B, 0x69),
            Self::Olive => ThemeColor::from_rgb(0x4B, 0x85, 0x01),
            Self::Viridian => ThemeColor::from_rgb(0x03, 0x87, 0x5B),
            Self::PrussianGreen => ThemeColor::from_rgb(0x30, 0x82, 0x80),
            Self::Blue => ThemeColor::from_rgb(0x00, 0x73, 0xE5),
            Self::Purple => ThemeColor::from_rgb(0x77, 0x64, 0xD8),
            Self::Magenta => ThemeColor::from_rgb(0xB3, 0x4C, 0xB3),
            Self::Red => ThemeColor::from_rgb(0xDA, 0x34, 0x50),
            Self::Yellow => ThemeColor::from_rgb(0xC8, 0x88, 0x00),
            Self::WartyBrown => ThemeColor::from_rgb(0xB3, 0x91, 0x69),
        }
    }

    /// Next accent in [`Self::ALL`].
    #[must_use]
    pub const fn next(self) -> Self {
        let index = self as usize;
        Self::ALL[(index + 1) % Self::ALL.len()]
    }
}

impl fmt::Display for Accent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Serde-safe 8-bit sRGB color serialized as a `#RRGGBB` / `#RRGGBBAA` hex string.
///
/// Malformed hex produces a descriptive deserialization error rather than silently falling
/// back to a different color. `rune::Color` is produced only by [`Self::to_rune`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ThemeColor {
    r: u8,
    g: u8,
    b: u8,
    a: u8,
}

impl ThemeColor {
    /// Convenience constructor from opaque sRGB bytes.
    #[must_use]
    pub const fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self::from_rgba(r, g, b, 0xFF)
    }

    /// Convenience constructor from sRGB bytes with an alpha byte.
    #[must_use]
    pub const fn from_rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Opaque white.
    pub const WHITE: Self = Self::from_rgb(0xFF, 0xFF, 0xFF);
    /// Opaque black.
    pub const BLACK: Self = Self::from_rgb(0x00, 0x00, 0x00);
    /// Fully transparent black (used for High Contrast shadows).
    pub const TRANSPARENT: Self = Self::from_rgba(0x00, 0x00, 0x00, 0x00);

    /// sRGB channels.
    #[must_use]
    pub const fn rgb(self) -> (u8, u8, u8) {
        (self.r, self.g, self.b)
    }

    /// Alpha byte (`255` = opaque).
    #[must_use]
    pub const fn alpha(self) -> u8 {
        self.a
    }

    /// Whether the color has zero alpha.
    #[must_use]
    pub const fn is_transparent(self) -> bool {
        self.a == 0
    }

    /// Returns a copy with `alpha` substituted.
    #[must_use]
    pub const fn with_alpha(self, alpha: u8) -> Self {
        Self { a: alpha, ..self }
    }

    /// Converts to a Rune `Color` at paint time (linear sRGB, straight alpha).
    #[must_use]
    pub fn to_rune(self) -> Color {
        Color::srgba_u8(self.r, self.g, self.b, self.a)
    }

    /// Converts from a Rune `Color`, rounding back to 8-bit sRGB.
    #[must_use]
    pub fn from_rune(color: Color) -> Self {
        color.hex().parse::<Self>().unwrap_or(Self::TRANSPARENT)
    }

    /// WCAG 2.x contrast ratio against `background`, compositing alpha as needed.
    #[must_use]
    pub fn contrast_ratio(self, background: Self) -> f32 {
        let bg = if background.a == 0xFF {
            background
        } else {
            composite_opaque(ThemeColor::WHITE, background)
        };
        let fg = composite_opaque(bg, self);
        let l1 = relative_luminance(fg);
        let l2 = relative_luminance(bg);
        (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05)
    }
}

impl fmt::Display for ThemeColor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.a == 0xFF {
            write!(f, "#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
        } else {
            write!(
                f,
                "#{:02X}{:02X}{:02X}{:02X}",
                self.r, self.g, self.b, self.a
            )
        }
    }
}

impl FromStr for ThemeColor {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let hex = value
            .strip_prefix('#')
            .ok_or_else(|| format!("invalid color {value:?}: expected #RRGGBB or #RRGGBBAA hex"))?;
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "invalid color {value:?}: hex contains non-hexadecimal characters"
            ));
        }
        let channel = |start: usize| u8::from_str_radix(&hex[start..start + 2], 16);
        let parse =
            |start: usize| channel(start).map_err(|e| format!("invalid color {value:?}: {e}"));
        match hex.len() {
            6 => Ok(Self::from_rgb(parse(0)?, parse(2)?, parse(4)?)),
            8 => Ok(Self::from_rgba(parse(0)?, parse(2)?, parse(4)?, parse(6)?)),
            _ => Err(format!(
                "invalid color {value:?}: expected 6 (RRGGBB) or 8 (RRGGBBAA) hex digits, got {}",
                hex.len()
            )),
        }
    }
}

impl Serialize for ThemeColor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ThemeColor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse::<Self>().map_err(de::Error::custom)
    }
}

fn srgb_decode(channel: u8) -> f32 {
    let c = f32::from(channel) / 255.0;
    if c <= 0.040_45 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn relative_luminance(color: ThemeColor) -> f32 {
    let (r, g, b) = color.rgb();
    0.2126 * srgb_decode(r) + 0.7152 * srgb_decode(g) + 0.0722 * srgb_decode(b)
}

/// Source-over composite of `top` (with alpha) onto an opaque `bottom`.
fn composite_opaque(bottom: ThemeColor, top: ThemeColor) -> ThemeColor {
    let a = f32::from(top.a) / 255.0;
    let mix = |fg: u8, bg: u8| {
        (f32::from(fg) * a + f32::from(bg) * (1.0 - a))
            .round()
            .clamp(0.0, 255.0) as u8
    };
    ThemeColor::from_rgb(
        mix(top.r, bottom.r),
        mix(top.g, bottom.g),
        mix(top.b, bottom.b),
    )
}

/// Hue-preserving Oklab-lightness accent optimizer (original implementation of WCAG 2.x
/// relative luminance + binary search, inspired by Yaru's `optimize-contrast()`; no Yaru
/// Sass/SCSS source is copied).
///
/// Darkens along the Oklab lightness axis on light backgrounds and lightens on dark ones until
/// `contrast_ratio(candidate, background) >= target`.
#[must_use]
pub fn optimize_accent_color(
    base: ThemeColor,
    background: ThemeColor,
    target: f32,
    lighten: bool,
) -> ThemeColor {
    if base.contrast_ratio(background) >= target {
        return base;
    }
    let [lightness, a, b, _] = base.to_rune().to_oklab();
    let (mut lo, mut hi) = if lighten {
        (lightness, 1.0)
    } else {
        (0.0, lightness)
    };
    let mut best = base;
    for _ in 0..32 {
        let mid = (lo + hi) * 0.5;
        let candidate = ThemeColor::from_rune(Color::from_oklab_mapped([mid, a, b, 1.0]));
        if candidate.contrast_ratio(background) >= target {
            best = candidate;
            if lighten {
                hi = mid;
            } else {
                lo = mid;
            }
        } else if lighten {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    best
}

/// Font stack stored as data (Ubuntu first, with Rune's embedded Inter / IBM Plex Mono fallback).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FontStack {
    pub primary: String,
    pub fallbacks: Vec<String>,
}

impl Default for FontStack {
    fn default() -> Self {
        Self {
            primary: "Ubuntu".to_owned(),
            fallbacks: vec![
                "Inter".to_owned(),
                "Noto Sans".to_owned(),
                "Segoe UI".to_owned(),
                "Helvetica Neue".to_owned(),
                "DejaVu Sans".to_owned(),
                "sans-serif".to_owned(),
            ],
        }
    }
}

impl FontStack {
    /// Mono stack led by `Ubuntu Mono` with Rune's bundled `IBM Plex Mono` fallback.
    #[must_use]
    pub fn mono() -> Self {
        Self {
            primary: "Ubuntu Mono".to_owned(),
            fallbacks: vec![
                "IBM Plex Mono".to_owned(),
                "SF Mono".to_owned(),
                "Cascadia Mono".to_owned(),
                "Consolas".to_owned(),
                "DejaVu Sans Mono".to_owned(),
                "monospace".to_owned(),
            ],
        }
    }

    /// Renders the stack as a CSS font-family list for `AppSpec::families`.
    #[must_use]
    pub fn css(&self) -> String {
        let quote = |name: &str| {
            if name.contains(char::is_whitespace) {
                format!("\"{name}\"")
            } else {
                name.to_owned()
            }
        };
        std::iter::once(&self.primary)
            .chain(&self.fallbacks)
            .map(|name| quote(name))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Static CSS family lists matching [`FontStack::default`] and [`FontStack::mono`], used by
/// `AppSpec::families` (which requires `&'static str`).
pub const FONT_SANS_CSS: &str =
    "Ubuntu, Inter, \"Noto Sans\", \"Segoe UI\", \"Helvetica Neue\", \"DejaVu Sans\", sans-serif";
pub const FONT_MONO_CSS: &str = "\"Ubuntu Mono\", \"IBM Plex Mono\", \"SF Mono\", \"Cascadia Mono\", Consolas, \"DejaVu Sans Mono\", monospace";

/// Conversion from a serde-safe token value to its paint-time Rune value.
trait PaintValue {
    type Output;

    fn paint_value(&self) -> Self::Output;
}

impl PaintValue for ThemeColor {
    type Output = Color;

    fn paint_value(&self) -> Color {
        self.to_rune()
    }
}

impl PaintValue for f32 {
    type Output = f32;

    fn paint_value(&self) -> f32 {
        *self
    }
}

impl PaintValue for FontStack {
    type Output = FontStack;

    fn paint_value(&self) -> FontStack {
        self.clone()
    }
}

/// Conversion from a paint-time value back to its serde-safe token value (used by coverage tests).
trait ToTokenValue {
    type Output;

    fn to_token_value(&self) -> Self::Output;
}

impl ToTokenValue for Color {
    type Output = ThemeColor;

    fn to_token_value(&self) -> ThemeColor {
        ThemeColor::from_rune(*self)
    }
}

impl ToTokenValue for f32 {
    type Output = f32;

    fn to_token_value(&self) -> f32 {
        *self
    }
}

impl ToTokenValue for FontStack {
    type Output = FontStack;

    fn to_token_value(&self) -> FontStack {
        self.clone()
    }
}

/// Generates the flat [`ThemeTokens`] struct, its all-optional [`ThemeTokensOverride`]
/// counterpart, the matching paint-time [`PaintTokens`] view, override application, and the
/// field-name list used by lint/token coverage.
macro_rules! theme_tokens {
    ($(($field:ident, $ty:ty, $paint_ty:ty)),* $(,)?) => {
        /// Flat, serde-safe token vocabulary for every Hallmark UI surface (ADR 0007).
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        pub struct ThemeTokens {
            $(pub $field: $ty,)*
        }

        /// Partial token override used by user theme files; `None` means "inherit".
        #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        pub struct ThemeTokensOverride {
            $(pub $field: Option<$ty>,)*
        }

        /// Paint-time view of [`ThemeTokens`] with identical field names, where every
        /// [`ThemeColor`] has been converted to a `rune::Color` via [`ThemeColor::to_rune`].
        ///
        /// UI modules read from this bridge (obtained from `state.theme.paint()`), so a runtime
        /// theme switch repaints every surface without calling `rune::tok` directly.
        #[derive(Clone, Debug, PartialEq)]
        pub struct PaintTokens {
            $(pub $field: $paint_ty,)*
        }

        impl ThemeTokens {
            /// Converts every token into its paint-time value.
            #[must_use]
            pub fn paint(&self) -> PaintTokens {
                PaintTokens {
                    $($field: PaintValue::paint_value(&self.$field),)*
                }
            }

            /// Applies a partial override over these tokens.
            #[must_use]
            pub fn apply_override(&self, override_: &ThemeTokensOverride) -> Self {
                Self {
                    $($field: override_.$field.clone().unwrap_or_else(|| self.$field.clone()),)*
                }
            }

            /// Every `ThemeTokens` field name (snake_case).
            #[must_use]
            pub const fn field_names() -> &'static [&'static str] {
                &[$(stringify!($field)),*]
            }
        }

        impl PaintTokens {
            /// Recovers the serde-safe token values (used by coverage tests).
            #[must_use]
            pub fn to_theme_tokens(&self) -> ThemeTokens {
                ThemeTokens {
                    $($field: ToTokenValue::to_token_value(&self.$field),)*
                }
            }

            /// Every `PaintTokens` field name (identical to [`ThemeTokens::field_names`]).
            #[must_use]
            pub const fn field_names() -> &'static [&'static str] {
                &[$(stringify!($field)),*]
            }
        }
    };
}

theme_tokens![
    // Surfaces
    (bg, ThemeColor, Color),
    (header_bg, ThemeColor, Color),
    (sidebar_bg, ThemeColor, Color),
    (card, ThemeColor, Color),
    (card_hover, ThemeColor, Color),
    (card_active, ThemeColor, Color),
    (control, ThemeColor, Color),
    (control_hover, ThemeColor, Color),
    (control_press, ThemeColor, Color),
    (input_bg, ThemeColor, Color),
    (overlay_bg, ThemeColor, Color),
    (scrim, ThemeColor, Color),
    // Text
    (text, ThemeColor, Color),
    (text_secondary, ThemeColor, Color),
    (text_disabled, ThemeColor, Color),
    (text_on_accent, ThemeColor, Color),
    (text_selected, ThemeColor, Color),
    (header_text, ThemeColor, Color),
    (header_text_secondary, ThemeColor, Color),
    // Borders
    (border, ThemeColor, Color),
    (card_border, ThemeColor, Color),
    (separator, ThemeColor, Color),
    (border_strong, ThemeColor, Color),
    // Accents
    (accent, ThemeColor, Color),
    (accent_bg, ThemeColor, Color),
    (accent_hover, ThemeColor, Color),
    (accent_subtle, ThemeColor, Color),
    (accent_selection_bg, ThemeColor, Color),
    (accent_selection_border, ThemeColor, Color),
    (header_accent, ThemeColor, Color),
    (secondary_accent, ThemeColor, Color),
    (secondary_accent_bg, ThemeColor, Color),
    // Semantic review
    (success, ThemeColor, Color),
    (success_bg, ThemeColor, Color),
    (warning, ThemeColor, Color),
    (warning_bg, ThemeColor, Color),
    (danger, ThemeColor, Color),
    (danger_bg, ThemeColor, Color),
    (info, ThemeColor, Color),
    (info_bg, ThemeColor, Color),
    // Diff
    (diff_add_bg, ThemeColor, Color),
    (diff_add_text, ThemeColor, Color),
    (diff_add_word_bg, ThemeColor, Color),
    (diff_remove_bg, ThemeColor, Color),
    (diff_remove_text, ThemeColor, Color),
    (diff_remove_word_bg, ThemeColor, Color),
    (diff_context_bg, ThemeColor, Color),
    (diff_context_text, ThemeColor, Color),
    (diff_hunk_header_bg, ThemeColor, Color),
    (diff_hunk_header_text, ThemeColor, Color),
    // Risk severity
    (risk_low, ThemeColor, Color),
    (risk_low_bg, ThemeColor, Color),
    (risk_medium, ThemeColor, Color),
    (risk_medium_bg, ThemeColor, Color),
    (risk_high, ThemeColor, Color),
    (risk_high_bg, ThemeColor, Color),
    (risk_critical, ThemeColor, Color),
    (risk_critical_bg, ThemeColor, Color),
    // CI states
    (ci_success, ThemeColor, Color),
    (ci_failure, ThemeColor, Color),
    (ci_running, ThemeColor, Color),
    (ci_pending, ThemeColor, Color),
    (ci_cancelled, ThemeColor, Color),
    (ci_neutral, ThemeColor, Color),
    // Review states
    (review_approved, ThemeColor, Color),
    (review_changes_requested, ThemeColor, Color),
    (review_commented, ThemeColor, Color),
    (review_draft, ThemeColor, Color),
    // Focus ring
    (focus_ring, ThemeColor, Color),
    (focus_ring_width, f32, f32),
    (focus_ring_offset, f32, f32),
    // Radii
    (radius_sm, f32, f32),
    (radius_md, f32, f32),
    (radius_lg, f32, f32),
    // Elevation
    (shadow, ThemeColor, Color),
    (shadow_soft, ThemeColor, Color),
    (elevation_offset, f32, f32),
    (elevation_blur, f32, f32),
    // Typography
    (font_sans, FontStack, FontStack),
    (font_mono, FontStack, FontStack),
    (font_size_body, f32, f32),
    (font_size_label, f32, f32),
    (font_size_caption, f32, f32),
    (font_size_title, f32, f32),
    (font_line_height, f32, f32),
    // Syntax
    (syntax_keyword, ThemeColor, Color),
    (syntax_string, ThemeColor, Color),
    (syntax_comment, ThemeColor, Color),
    (syntax_number, ThemeColor, Color),
    (syntax_type, ThemeColor, Color),
    (syntax_function, ThemeColor, Color),
    (syntax_attribute, ThemeColor, Color),
    (syntax_punctuation, ThemeColor, Color),
];

/// Applies the single Yaru-style focus border ring from the active tokens (always visible).
#[must_use]
pub fn focus_ring(el: El, tokens: &PaintTokens) -> El {
    el.focusable(true)
        .focus_ring(
            tokens.focus_ring_width,
            tokens.focus_ring_offset,
            tokens.focus_ring,
        )
        .focus_ring_always()
}

/// One named foreground/background minimum-ratio check.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContrastPair {
    pub name: &'static str,
    pub foreground: ThemeColor,
    pub background: ThemeColor,
    pub minimum_ratio: f32,
}

/// A contrast pair that failed its minimum ratio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContrastViolation {
    pub pair: &'static str,
    pub foreground: ThemeColor,
    pub background: ThemeColor,
    pub ratio: f32,
    pub minimum_ratio: f32,
}

impl fmt::Display for ContrastViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {} on {} is {:.2}:1 (minimum {:.2}:1)",
            self.pair, self.foreground, self.background, self.ratio, self.minimum_ratio
        )
    }
}

impl ContrastPair {
    /// Actual WCAG contrast ratio of this foreground/background pair.
    #[must_use]
    pub fn ratio(&self) -> f32 {
        self.foreground.contrast_ratio(self.background)
    }

    /// Whether this pair meets its minimum ratio.
    #[must_use]
    pub fn passes(&self) -> bool {
        self.ratio() >= self.minimum_ratio
    }
}

impl ThemeTokens {
    /// Detects High Contrast tokens from their opaque strong borders and absent shadows.
    #[must_use]
    pub fn is_high_contrast(&self) -> bool {
        self.shadow.is_transparent()
            && self.shadow_soft.is_transparent()
            && self.border_strong == self.text
            && self.focus_ring == self.text
    }

    /// Minimum contrast ratio every registered pair must meet in this variant
    /// (Yaru High Contrast ≥5.5, WCAG AA ≥4.5 otherwise).
    #[must_use]
    pub fn contrast_target(&self) -> f32 {
        if self.is_high_contrast() {
            HIGH_CONTRAST_AA
        } else {
            WCAG_AA
        }
    }

    /// Named `(foreground, background, minimum_ratio)` list checked by unit/E2E contrast gates.
    #[must_use]
    pub fn contrast_pairs(&self) -> Vec<ContrastPair> {
        let hc = self.is_high_contrast();
        let normal = if hc { HIGH_CONTRAST_AA } else { WCAG_AA };
        let focus_min = if hc { HIGH_CONTRAST_AA } else { WCAG_UI };
        let mut pairs = Vec::new();
        let mut push = |name: &'static str, fg: ThemeColor, bg: ThemeColor, min: f32| {
            pairs.push(ContrastPair {
                name,
                foreground: fg,
                background: bg,
                minimum_ratio: min,
            });
        };

        for fg_name in ["text", "text_secondary", "text_disabled"] {
            let fg = self.color_by_name(fg_name);
            for bg_name in ["bg", "card", "input_bg", "control", "overlay_bg"] {
                let min = if hc && fg_name != "text_disabled" {
                    HIGH_CONTRAST_AA
                } else {
                    normal
                };
                // Feature names are static so ContrastPair keeps its &'static str name.
                let label: &'static str = match (fg_name, bg_name) {
                    ("text", "bg") => "text/bg",
                    ("text", "card") => "text/card",
                    ("text", "input_bg") => "text/input_bg",
                    ("text", "control") => "text/control",
                    ("text", "overlay_bg") => "text/overlay_bg",
                    ("text_secondary", "bg") => "text_secondary/bg",
                    ("text_secondary", "card") => "text_secondary/card",
                    ("text_secondary", "input_bg") => "text_secondary/input_bg",
                    ("text_secondary", "control") => "text_secondary/control",
                    ("text_secondary", "overlay_bg") => "text_secondary/overlay_bg",
                    ("text_disabled", "bg") => "text_disabled/bg",
                    ("text_disabled", "card") => "text_disabled/card",
                    ("text_disabled", "input_bg") => "text_disabled/input_bg",
                    ("text_disabled", "control") => "text_disabled/control",
                    ("text_disabled", "overlay_bg") => "text_disabled/overlay_bg",
                    _ => unreachable!(),
                };
                push(label, fg, self.color_by_name(bg_name), min);
            }
        }

        let accent_target = if hc {
            HIGH_CONTRAST_AA
        } else if self.bg == ThemeColor::from_rgb(0x30, 0x30, 0x30) {
            4.8
        } else {
            4.51
        };
        push(
            "text_on_accent/accent_bg",
            self.text_on_accent,
            self.accent_bg,
            accent_target,
        );
        push(
            "text_selected/accent_selection_bg",
            self.text_selected,
            self.accent_selection_bg,
            normal,
        );
        push(
            "header_text/header_bg",
            self.header_text,
            self.header_bg,
            normal,
        );
        push(
            "header_text_secondary/header_bg",
            self.header_text_secondary,
            self.header_bg,
            normal,
        );
        let header_min = if self.header_bg == ThemeColor::from_rgb(0x2C, 0x00, 0x1E) {
            5.11
        } else {
            normal
        };
        push(
            "header_accent/header_bg",
            self.header_accent,
            self.header_bg,
            header_min,
        );
        push("border_strong/bg", self.border_strong, self.bg, focus_min);
        push("focus_ring/bg", self.focus_ring, self.bg, focus_min);
        push("focus_ring/card", self.focus_ring, self.card, focus_min);
        push(
            "focus_ring/header_bg",
            self.focus_ring,
            self.header_bg,
            focus_min,
        );

        // In Yaru Mixed the Aubergine header uses `header_accent`, not the light-content
        // accent/secondary_accent tokens, so those two pairs are checked for light headers only.
        let header_is_dark = relative_luminance(self.header_bg) < 0.18;
        for (fg, bg) in [
            ("accent", "bg"),
            ("accent", "card"),
            ("accent", "header_bg"),
            ("secondary_accent", "bg"),
            ("secondary_accent", "card"),
            ("secondary_accent", "header_bg"),
        ] {
            if bg == "header_bg" && header_is_dark {
                continue;
            }
            let label: &'static str = match (fg, bg) {
                ("accent", "bg") => "accent/bg",
                ("accent", "card") => "accent/card",
                ("accent", "header_bg") => "accent/header_bg",
                ("secondary_accent", "bg") => "secondary_accent/bg",
                ("secondary_accent", "card") => "secondary_accent/card",
                ("secondary_accent", "header_bg") => "secondary_accent/header_bg",
                _ => unreachable!(),
            };
            push(
                label,
                self.color_by_name(fg),
                self.color_by_name(bg),
                normal,
            );
        }

        for (fg, bg) in [
            ("success", "success_bg"),
            ("warning", "warning_bg"),
            ("danger", "danger_bg"),
            ("info", "info_bg"),
            ("risk_low", "risk_low_bg"),
            ("risk_medium", "risk_medium_bg"),
            ("risk_high", "risk_high_bg"),
            ("risk_critical", "risk_critical_bg"),
            ("diff_add_text", "diff_add_bg"),
            ("diff_add_text", "diff_add_word_bg"),
            ("diff_remove_text", "diff_remove_bg"),
            ("diff_remove_text", "diff_remove_word_bg"),
            ("diff_context_text", "diff_context_bg"),
            ("diff_hunk_header_text", "diff_hunk_header_bg"),
        ] {
            let label: &'static str = match (fg, bg) {
                ("success", "success_bg") => "success/success_bg",
                ("warning", "warning_bg") => "warning/warning_bg",
                ("danger", "danger_bg") => "danger/danger_bg",
                ("info", "info_bg") => "info/info_bg",
                ("risk_low", "risk_low_bg") => "risk_low/risk_low_bg",
                ("risk_medium", "risk_medium_bg") => "risk_medium/risk_medium_bg",
                ("risk_high", "risk_high_bg") => "risk_high/risk_high_bg",
                ("risk_critical", "risk_critical_bg") => "risk_critical/risk_critical_bg",
                ("diff_add_text", "diff_add_bg") => "diff_add_text/diff_add_bg",
                ("diff_add_text", "diff_add_word_bg") => "diff_add_text/diff_add_word_bg",
                ("diff_remove_text", "diff_remove_bg") => "diff_remove_text/diff_remove_bg",
                ("diff_remove_text", "diff_remove_word_bg") => {
                    "diff_remove_text/diff_remove_word_bg"
                }
                ("diff_context_text", "diff_context_bg") => "diff_context_text/diff_context_bg",
                ("diff_hunk_header_text", "diff_hunk_header_bg") => {
                    "diff_hunk_header_text/diff_hunk_header_bg"
                }
                _ => unreachable!(),
            };
            push(
                label,
                self.color_by_name(fg),
                self.color_by_name(bg),
                normal,
            );
        }

        for name in [
            "ci_success",
            "ci_failure",
            "ci_running",
            "ci_pending",
            "ci_cancelled",
            "ci_neutral",
            "review_approved",
            "review_changes_requested",
            "review_commented",
            "review_draft",
            "syntax_keyword",
            "syntax_string",
            "syntax_comment",
            "syntax_number",
            "syntax_type",
            "syntax_function",
            "syntax_attribute",
            "syntax_punctuation",
        ] {
            let label: &'static str = match name {
                "ci_success" => "ci_success/card",
                "ci_failure" => "ci_failure/card",
                "ci_running" => "ci_running/card",
                "ci_pending" => "ci_pending/card",
                "ci_cancelled" => "ci_cancelled/card",
                "ci_neutral" => "ci_neutral/card",
                "review_approved" => "review_approved/card",
                "review_changes_requested" => "review_changes_requested/card",
                "review_commented" => "review_commented/card",
                "review_draft" => "review_draft/card",
                "syntax_keyword" => "syntax_keyword/card",
                "syntax_string" => "syntax_string/card",
                "syntax_comment" => "syntax_comment/card",
                "syntax_number" => "syntax_number/card",
                "syntax_type" => "syntax_type/card",
                "syntax_function" => "syntax_function/card",
                "syntax_attribute" => "syntax_attribute/card",
                "syntax_punctuation" => "syntax_punctuation/card",
                _ => unreachable!(),
            };
            push(label, self.color_by_name(name), self.card, normal);
        }

        // ADR 0007: decorative separators are exempt in normal variants, but High Contrast
        // replaces subtle elevation/shadows with strong opaque borders on every surface.
        if hc {
            for (label, fg, bg) in [
                ("border/bg", self.border, self.bg),
                ("card_border/card", self.card_border, self.card),
                ("separator/bg", self.separator, self.bg),
                ("separator/header_bg", self.separator, self.header_bg),
                (
                    "accent_selection_border/card",
                    self.accent_selection_border,
                    self.card,
                ),
                ("focus_ring/sidebar_bg", self.focus_ring, self.sidebar_bg),
                ("focus_ring/input_bg", self.focus_ring, self.input_bg),
            ] {
                push(label, fg, bg, focus_min);
            }
        }
        pairs
    }

    /// Looks up one of the named `ThemeColor` fields; panics for non-color names.
    fn color_by_name(&self, name: &str) -> ThemeColor {
        match name {
            "bg" => self.bg,
            "header_bg" => self.header_bg,
            "sidebar_bg" => self.sidebar_bg,
            "card" => self.card,
            "card_hover" => self.card_hover,
            "card_active" => self.card_active,
            "control" => self.control,
            "control_hover" => self.control_hover,
            "control_press" => self.control_press,
            "input_bg" => self.input_bg,
            "overlay_bg" => self.overlay_bg,
            "scrim" => self.scrim,
            "text" => self.text,
            "text_secondary" => self.text_secondary,
            "text_disabled" => self.text_disabled,
            "text_on_accent" => self.text_on_accent,
            "text_selected" => self.text_selected,
            "header_text" => self.header_text,
            "header_text_secondary" => self.header_text_secondary,
            "border" => self.border,
            "card_border" => self.card_border,
            "separator" => self.separator,
            "border_strong" => self.border_strong,
            "accent" => self.accent,
            "accent_bg" => self.accent_bg,
            "accent_hover" => self.accent_hover,
            "accent_subtle" => self.accent_subtle,
            "accent_selection_bg" => self.accent_selection_bg,
            "accent_selection_border" => self.accent_selection_border,
            "header_accent" => self.header_accent,
            "secondary_accent" => self.secondary_accent,
            "secondary_accent_bg" => self.secondary_accent_bg,
            "success" => self.success,
            "success_bg" => self.success_bg,
            "warning" => self.warning,
            "warning_bg" => self.warning_bg,
            "danger" => self.danger,
            "danger_bg" => self.danger_bg,
            "info" => self.info,
            "info_bg" => self.info_bg,
            "diff_add_bg" => self.diff_add_bg,
            "diff_add_text" => self.diff_add_text,
            "diff_add_word_bg" => self.diff_add_word_bg,
            "diff_remove_bg" => self.diff_remove_bg,
            "diff_remove_text" => self.diff_remove_text,
            "diff_remove_word_bg" => self.diff_remove_word_bg,
            "diff_context_bg" => self.diff_context_bg,
            "diff_context_text" => self.diff_context_text,
            "diff_hunk_header_bg" => self.diff_hunk_header_bg,
            "diff_hunk_header_text" => self.diff_hunk_header_text,
            "risk_low" => self.risk_low,
            "risk_low_bg" => self.risk_low_bg,
            "risk_medium" => self.risk_medium,
            "risk_medium_bg" => self.risk_medium_bg,
            "risk_high" => self.risk_high,
            "risk_high_bg" => self.risk_high_bg,
            "risk_critical" => self.risk_critical,
            "risk_critical_bg" => self.risk_critical_bg,
            "ci_success" => self.ci_success,
            "ci_failure" => self.ci_failure,
            "ci_running" => self.ci_running,
            "ci_pending" => self.ci_pending,
            "ci_cancelled" => self.ci_cancelled,
            "ci_neutral" => self.ci_neutral,
            "review_approved" => self.review_approved,
            "review_changes_requested" => self.review_changes_requested,
            "review_commented" => self.review_commented,
            "review_draft" => self.review_draft,
            "focus_ring" => self.focus_ring,
            "shadow" => self.shadow,
            "shadow_soft" => self.shadow_soft,
            "syntax_keyword" => self.syntax_keyword,
            "syntax_string" => self.syntax_string,
            "syntax_comment" => self.syntax_comment,
            "syntax_number" => self.syntax_number,
            "syntax_type" => self.syntax_type,
            "syntax_function" => self.syntax_function,
            "syntax_attribute" => self.syntax_attribute,
            "syntax_punctuation" => self.syntax_punctuation,
            _ => panic!("not a ThemeColor field: {name}"),
        }
    }

    /// Returns every contrast violation of this token set.
    #[must_use]
    pub fn contrast_violations(&self) -> Vec<ContrastViolation> {
        self.contrast_pairs()
            .into_iter()
            .filter_map(|pair| {
                let ratio = pair.foreground.contrast_ratio(pair.background);
                (ratio < pair.minimum_ratio).then_some(ContrastViolation {
                    pair: pair.name,
                    foreground: pair.foreground,
                    background: pair.background,
                    ratio,
                    minimum_ratio: pair.minimum_ratio,
                })
            })
            .collect()
    }
}

const fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'A'..=b'F' => b - b'A' + 10,
        b'a'..=b'f' => b - b'a' + 10,
        _ => panic!("invalid const hex color"),
    }
}

const fn hex_byte(bytes: &[u8], index: usize) -> u8 {
    hex_nibble(bytes[index]) * 16 + hex_nibble(bytes[index + 1])
}

const fn c(hex: &str) -> ThemeColor {
    let bytes = hex.as_bytes();
    if bytes.len() == 7 {
        ThemeColor::from_rgb(hex_byte(bytes, 1), hex_byte(bytes, 3), hex_byte(bytes, 5))
    } else if bytes.len() == 9 {
        ThemeColor::from_rgba(
            hex_byte(bytes, 1),
            hex_byte(bytes, 3),
            hex_byte(bytes, 5),
            hex_byte(bytes, 7),
        )
    } else {
        panic!("expected #RRGGBB or #RRGGBBAA");
    }
}

/// Base token values shared by Yaru Light and Yaru Mixed content surfaces.
fn light_base_tokens() -> ThemeTokens {
    ThemeTokens {
        bg: c("#FAFAFA"),
        header_bg: c("#F2F2F2"),
        sidebar_bg: c("#F2F2F2"),
        card: c("#FFFFFF"),
        card_hover: c("#F5F5F5"),
        card_active: c("#EDEDED"),
        control: c("#F2F2F2"),
        control_hover: c("#E6E6E6"),
        control_press: c("#D9D9D9"),
        input_bg: c("#FFFFFF"),
        overlay_bg: c("#FFFFFF"),
        scrim: c("#00000073"),
        text: c("#333333"),
        text_secondary: c("#666666"),
        text_disabled: c("#6E6E6E"),
        text_on_accent: c("#FFFFFF"),
        text_selected: c("#333333"),
        header_text: c("#333333"),
        header_text_secondary: c("#5C5C5C"),
        border: c("#C9C9C9"),
        card_border: c("#D9D9D9"),
        separator: c("#D9D9D9"),
        border_strong: c("#595959"),
        accent: c("#C8481C"),
        accent_bg: c("#C44A1C"),
        accent_hover: c("#B03F15"),
        accent_subtle: c("#FDECE5"),
        accent_selection_bg: c("#FDECE5"),
        accent_selection_border: c("#E95420"),
        header_accent: c("#C8481C"),
        secondary_accent: c("#77216F"),
        secondary_accent_bg: c("#F3EAF2"),
        success: c("#1B5E20"),
        success_bg: c("#E6F4EA"),
        warning: c("#7A4B00"),
        warning_bg: c("#FFF4D6"),
        danger: c("#A50E0E"),
        danger_bg: c("#FCE8E6"),
        info: c("#1A56A8"),
        info_bg: c("#E8F1FC"),
        diff_add_bg: c("#E6F4EA"),
        diff_add_text: c("#1B5E20"),
        diff_add_word_bg: c("#A8D8B9"),
        diff_remove_bg: c("#FCE8E6"),
        diff_remove_text: c("#A50E0E"),
        diff_remove_word_bg: c("#F4B8B2"),
        diff_context_bg: c("#FAFAFA"),
        diff_context_text: c("#333333"),
        diff_hunk_header_bg: c("#EAEFF7"),
        diff_hunk_header_text: c("#29457A"),
        risk_low: c("#1B5E20"),
        risk_low_bg: c("#E6F4EA"),
        risk_medium: c("#7A4B00"),
        risk_medium_bg: c("#FFF4D6"),
        risk_high: c("#A50E0E"),
        risk_high_bg: c("#FCE8E6"),
        risk_critical: c("#6E0000"),
        risk_critical_bg: c("#F6CFCC"),
        ci_success: c("#1B5E20"),
        ci_failure: c("#A50E0E"),
        ci_running: c("#1A56A8"),
        ci_pending: c("#7A4B00"),
        ci_cancelled: c("#555555"),
        ci_neutral: c("#444444"),
        review_approved: c("#1B5E20"),
        review_changes_requested: c("#A50E0E"),
        review_commented: c("#29457A"),
        review_draft: c("#555555"),
        focus_ring: c("#C8481C"),
        focus_ring_width: 2.0,
        focus_ring_offset: 2.0,
        radius_sm: 4.0,
        radius_md: 6.0,
        radius_lg: 10.0,
        shadow: c("#00000014"),
        shadow_soft: c("#0000000A"),
        elevation_offset: 4.0,
        elevation_blur: 12.0,
        font_sans: FontStack::default(),
        font_mono: FontStack::mono(),
        font_size_body: 13.0,
        font_size_label: 11.0,
        font_size_caption: 10.0,
        font_size_title: 16.0,
        font_line_height: 1.45,
        syntax_keyword: c("#77216F"),
        syntax_string: c("#1B5E20"),
        syntax_comment: c("#5C5C5C"),
        syntax_number: c("#1A56A8"),
        syntax_type: c("#29457A"),
        syntax_function: c("#C8481C"),
        syntax_attribute: c("#7A4B00"),
        syntax_punctuation: c("#555555"),
    }
}

/// Base token values for Yaru Dark.
fn dark_base_tokens() -> ThemeTokens {
    ThemeTokens {
        bg: c("#303030"),
        header_bg: c("#262626"),
        sidebar_bg: c("#282828"),
        card: c("#383838"),
        card_hover: c("#434343"),
        card_active: c("#4B4B4B"),
        control: c("#3A3A3A"),
        control_hover: c("#484848"),
        control_press: c("#555555"),
        input_bg: c("#262626"),
        overlay_bg: c("#383838"),
        scrim: c("#00000099"),
        text: c("#FAFAFA"),
        text_secondary: c("#BDBDBD"),
        text_disabled: c("#AAAAAA"),
        text_on_accent: c("#FFFFFF"),
        text_selected: c("#FAFAFA"),
        header_text: c("#FAFAFA"),
        header_text_secondary: c("#BDBDBD"),
        border: c("#5A5A5A"),
        card_border: c("#4D4D4D"),
        separator: c("#4D4D4D"),
        border_strong: c("#AAAAAA"),
        accent: c("#EE7D56"),
        accent_bg: c("#C44A1C"),
        accent_hover: c("#EE7D56"),
        accent_subtle: c("#4A2E24"),
        accent_selection_bg: c("#4A2E24"),
        accent_selection_border: c("#EE7D56"),
        header_accent: c("#EE7D56"),
        secondary_accent: c("#D3A3CE"),
        secondary_accent_bg: c("#3D2B3B"),
        success: c("#A8E6B8"),
        success_bg: c("#1E3A24"),
        warning: c("#FFD28A"),
        warning_bg: c("#40331A"),
        danger: c("#F5B7B1"),
        danger_bg: c("#452022"),
        info: c("#A9D0FF"),
        info_bg: c("#1E3047"),
        diff_add_bg: c("#1E3A24"),
        diff_add_text: c("#A8E6B8"),
        diff_add_word_bg: c("#2F5C3A"),
        diff_remove_bg: c("#452022"),
        diff_remove_text: c("#F5B7B1"),
        diff_remove_word_bg: c("#6B3437"),
        diff_context_bg: c("#303030"),
        diff_context_text: c("#FAFAFA"),
        diff_hunk_header_bg: c("#26334A"),
        diff_hunk_header_text: c("#BCD0FF"),
        risk_low: c("#A8E6B8"),
        risk_low_bg: c("#1E3A24"),
        risk_medium: c("#FFD28A"),
        risk_medium_bg: c("#40331A"),
        risk_high: c("#F5B7B1"),
        risk_high_bg: c("#452022"),
        risk_critical: c("#FF9B93"),
        risk_critical_bg: c("#5A2224"),
        ci_success: c("#A8E6B8"),
        ci_failure: c("#F5B7B1"),
        ci_running: c("#A9D0FF"),
        ci_pending: c("#FFD28A"),
        ci_cancelled: c("#BDBDBD"),
        ci_neutral: c("#D0D0D0"),
        review_approved: c("#A8E6B8"),
        review_changes_requested: c("#F5B7B1"),
        review_commented: c("#BCD0FF"),
        review_draft: c("#BDBDBD"),
        focus_ring: c("#EE7D56"),
        focus_ring_width: 2.0,
        focus_ring_offset: 2.0,
        radius_sm: 4.0,
        radius_md: 6.0,
        radius_lg: 10.0,
        shadow: c("#00000066"),
        shadow_soft: c("#00000040"),
        elevation_offset: 4.0,
        elevation_blur: 12.0,
        font_sans: FontStack::default(),
        font_mono: FontStack::mono(),
        font_size_body: 13.0,
        font_size_label: 11.0,
        font_size_caption: 10.0,
        font_size_title: 16.0,
        font_line_height: 1.45,
        syntax_keyword: c("#D3A3CE"),
        syntax_string: c("#A8E6B8"),
        syntax_comment: c("#A8A8A8"),
        syntax_number: c("#A9D0FF"),
        syntax_type: c("#BCD0FF"),
        syntax_function: c("#EE7D56"),
        syntax_attribute: c("#FFD28A"),
        syntax_punctuation: c("#BDBDBD"),
    }
}

/// Base token values for Yaru High Contrast (light, or symmetric dark).
fn high_contrast_base_tokens(dark: bool) -> ThemeTokens {
    let tokens = if dark {
        ThemeTokens {
            bg: c("#000000"),
            header_bg: c("#000000"),
            sidebar_bg: c("#000000"),
            card: c("#000000"),
            card_hover: c("#1A1A1A"),
            card_active: c("#2A2A2A"),
            control: c("#000000"),
            control_hover: c("#1F1F1F"),
            control_press: c("#3A3A3A"),
            input_bg: c("#000000"),
            overlay_bg: c("#000000"),
            scrim: c("#000000B3"),
            text: c("#FFFFFF"),
            text_secondary: c("#E0E0E0"),
            text_disabled: c("#C0C0C0"),
            text_on_accent: c("#FFFFFF"),
            text_selected: c("#FFFFFF"),
            header_text: c("#FFFFFF"),
            header_text_secondary: c("#E0E0E0"),
            border: c("#FFFFFF"),
            card_border: c("#FFFFFF"),
            separator: c("#FFFFFF"),
            border_strong: c("#FFFFFF"),
            accent: c("#E95420"),
            accent_bg: c("#B64219"),
            accent_hover: c("#EE7D56"),
            accent_subtle: c("#331B12"),
            accent_selection_bg: c("#331B12"),
            accent_selection_border: c("#FFFFFF"),
            header_accent: c("#EE7D56"),
            secondary_accent: c("#D9A6D4"),
            secondary_accent_bg: c("#2C001E"),
            success: c("#B8FFC9"),
            success_bg: c("#003B12"),
            warning: c("#FFE0A3"),
            warning_bg: c("#4A2B00"),
            danger: c("#FFC2BC"),
            danger_bg: c("#6E0000"),
            info: c("#B8DAFF"),
            info_bg: c("#003A70"),
            diff_add_bg: c("#003B12"),
            diff_add_text: c("#B8FFC9"),
            diff_add_word_bg: c("#1B6B30"),
            diff_remove_bg: c("#6E0000"),
            diff_remove_text: c("#FFC2BC"),
            diff_remove_word_bg: c("#8A2B22"),
            diff_context_bg: c("#000000"),
            diff_context_text: c("#FFFFFF"),
            diff_hunk_header_bg: c("#003A70"),
            diff_hunk_header_text: c("#B8DAFF"),
            risk_low: c("#B8FFC9"),
            risk_low_bg: c("#003B12"),
            risk_medium: c("#FFE0A3"),
            risk_medium_bg: c("#4A2B00"),
            risk_high: c("#FFC2BC"),
            risk_high_bg: c("#6E0000"),
            risk_critical: c("#FFD0CA"),
            risk_critical_bg: c("#8C100C"),
            ci_success: c("#B8FFC9"),
            ci_failure: c("#FFC2BC"),
            ci_running: c("#B8DAFF"),
            ci_pending: c("#FFE0A3"),
            ci_cancelled: c("#E0E0E0"),
            ci_neutral: c("#E0E0E0"),
            review_approved: c("#B8FFC9"),
            review_changes_requested: c("#FFC2BC"),
            review_commented: c("#B8DAFF"),
            review_draft: c("#E0E0E0"),
            focus_ring: c("#FFFFFF"),
            focus_ring_width: 2.0,
            focus_ring_offset: 2.0,
            radius_sm: 4.0,
            radius_md: 6.0,
            radius_lg: 10.0,
            shadow: ThemeColor::TRANSPARENT,
            shadow_soft: ThemeColor::TRANSPARENT,
            elevation_offset: 0.0,
            elevation_blur: 0.0,
            font_sans: FontStack::default(),
            font_mono: FontStack::mono(),
            font_size_body: 13.0,
            font_size_label: 11.0,
            font_size_caption: 10.0,
            font_size_title: 16.0,
            font_line_height: 1.45,
            syntax_keyword: c("#D9A6D4"),
            syntax_string: c("#B8FFC9"),
            syntax_comment: c("#E0E0E0"),
            syntax_number: c("#B8DAFF"),
            syntax_type: c("#B8DAFF"),
            syntax_function: c("#EE7D56"),
            syntax_attribute: c("#FFE0A3"),
            syntax_punctuation: c("#FFFFFF"),
        }
    } else {
        ThemeTokens {
            bg: c("#FFFFFF"),
            header_bg: c("#FFFFFF"),
            sidebar_bg: c("#FFFFFF"),
            card: c("#FFFFFF"),
            card_hover: c("#F0F0F0"),
            card_active: c("#E0E0E0"),
            control: c("#FFFFFF"),
            control_hover: c("#EAEAEA"),
            control_press: c("#D0D0D0"),
            input_bg: c("#FFFFFF"),
            overlay_bg: c("#FFFFFF"),
            scrim: c("#000000B3"),
            text: c("#000000"),
            text_secondary: c("#222222"),
            text_disabled: c("#333333"),
            text_on_accent: c("#FFFFFF"),
            text_selected: c("#000000"),
            header_text: c("#000000"),
            header_text_secondary: c("#222222"),
            border: c("#000000"),
            card_border: c("#000000"),
            separator: c("#000000"),
            border_strong: c("#000000"),
            accent: c("#B64219"),
            accent_bg: c("#9C3410"),
            accent_hover: c("#7C280C"),
            accent_subtle: c("#F5E5DE"),
            accent_selection_bg: c("#F5E5DE"),
            accent_selection_border: c("#000000"),
            header_accent: c("#B64219"),
            secondary_accent: c("#5E2750"),
            secondary_accent_bg: c("#EDE2EC"),
            success: c("#003B12"),
            success_bg: c("#D6F5DD"),
            warning: c("#4A2B00"),
            warning_bg: c("#FFE9BD"),
            danger: c("#6E0000"),
            danger_bg: c("#FFDCD9"),
            info: c("#003A70"),
            info_bg: c("#D9EAFF"),
            diff_add_bg: c("#D6F5DD"),
            diff_add_text: c("#003B12"),
            diff_add_word_bg: c("#9EE0AE"),
            diff_remove_bg: c("#FFDCD9"),
            diff_remove_text: c("#6E0000"),
            diff_remove_word_bg: c("#F2A29B"),
            diff_context_bg: c("#FFFFFF"),
            diff_context_text: c("#000000"),
            diff_hunk_header_bg: c("#D9EAFF"),
            diff_hunk_header_text: c("#003A70"),
            risk_low: c("#003B12"),
            risk_low_bg: c("#D6F5DD"),
            risk_medium: c("#4A2B00"),
            risk_medium_bg: c("#FFE9BD"),
            risk_high: c("#6E0000"),
            risk_high_bg: c("#FFDCD9"),
            risk_critical: c("#5C0000"),
            risk_critical_bg: c("#F5B7B1"),
            ci_success: c("#003B12"),
            ci_failure: c("#6E0000"),
            ci_running: c("#003A70"),
            ci_pending: c("#4A2B00"),
            ci_cancelled: c("#000000"),
            ci_neutral: c("#000000"),
            review_approved: c("#003B12"),
            review_changes_requested: c("#6E0000"),
            review_commented: c("#003A70"),
            review_draft: c("#000000"),
            focus_ring: c("#000000"),
            focus_ring_width: 2.0,
            focus_ring_offset: 2.0,
            radius_sm: 4.0,
            radius_md: 6.0,
            radius_lg: 10.0,
            shadow: ThemeColor::TRANSPARENT,
            shadow_soft: ThemeColor::TRANSPARENT,
            elevation_offset: 0.0,
            elevation_blur: 0.0,
            font_sans: FontStack::default(),
            font_mono: FontStack::mono(),
            font_size_body: 13.0,
            font_size_label: 11.0,
            font_size_caption: 10.0,
            font_size_title: 16.0,
            font_line_height: 1.45,
            syntax_keyword: c("#5E2750"),
            syntax_string: c("#003B12"),
            syntax_comment: c("#222222"),
            syntax_number: c("#003A70"),
            syntax_type: c("#003A70"),
            syntax_function: c("#B64219"),
            syntax_attribute: c("#4A2B00"),
            syntax_punctuation: c("#000000"),
        }
    };
    tokens.is_high_contrast_checked();
    tokens
}

impl ThemeTokens {
    /// Debug assertion helper (unused in release paint paths).
    fn is_high_contrast_checked(&self) {
        debug_assert!(self.is_high_contrast());
    }

    /// Builds the fully resolved token set for a concrete variant and accent.
    #[must_use]
    pub fn resolve(variant: ThemeMode, accent: Accent, system_dark: bool) -> Self {
        let (mut tokens, background, target, lighten) = match variant {
            ThemeMode::Light | ThemeMode::System => (
                light_base_tokens(),
                c("#F2F2F2"),
                LIGHT_ACCENT_TARGET,
                false,
            ),
            ThemeMode::Mixed => (
                mixed_base_tokens(),
                c("#F2F2F2"),
                LIGHT_ACCENT_TARGET,
                false,
            ),
            ThemeMode::Dark => (dark_base_tokens(), c("#383838"), DARK_ACCENT_TARGET, true),
            ThemeMode::HighContrast if system_dark => (
                high_contrast_base_tokens(true),
                c("#000000"),
                HIGH_CONTRAST_TARGET,
                true,
            ),
            ThemeMode::HighContrast => (
                high_contrast_base_tokens(false),
                c("#FFFFFF"),
                HIGH_CONTRAST_TARGET,
                false,
            ),
        };
        let base = accent.base_color();
        let optimized = optimize_accent_color(base, background, target, lighten);
        let accent_bg_bg = ThemeColor::WHITE;
        let accent_bg = optimize_accent_color(
            base,
            accent_bg_bg,
            if variant == ThemeMode::HighContrast {
                HIGH_CONTRAST_TARGET
            } else if variant == ThemeMode::Dark {
                DARK_ACCENT_TARGET
            } else {
                LIGHT_ACCENT_TARGET
            },
            false,
        );
        tokens.accent = optimized;
        tokens.accent_bg = accent_bg;
        tokens.accent_hover = if lighten {
            optimize_accent_color(base, background, target + 0.4, true)
        } else {
            optimize_accent_color(base, background, target + 0.4, false)
        };
        tokens.syntax_function = optimized;
        tokens.header_accent = match variant {
            ThemeMode::Mixed => {
                optimize_accent_color(base, c("#2C001E"), MIXED_HEADER_TARGET, true)
            }
            ThemeMode::HighContrast if system_dark => {
                optimize_accent_color(base, c("#000000"), HIGH_CONTRAST_TARGET, true)
            }
            _ => optimized,
        };
        if variant != ThemeMode::HighContrast && variant != ThemeMode::Mixed {
            tokens.focus_ring = optimized;
        }
        tokens
    }
}

/// Mixed shares Light's content tokens and overrides only Aubergine chrome.
fn mixed_base_tokens() -> ThemeTokens {
    let mut tokens = light_base_tokens();
    tokens.header_bg = c("#2C001E");
    tokens.sidebar_bg = c("#2C001E");
    tokens.header_text = c("#FAFAFA");
    tokens.header_text_secondary = c("#D9C5D6");
    tokens.border = c("#2C001E");
    tokens.focus_ring = c("#E95420");
    tokens.header_accent = c("#E95420");
    tokens
}

impl Default for ThemeTokens {
    fn default() -> Self {
        Self::resolve(ThemeMode::Light, Accent::UbuntuOrange, false)
    }
}

/// A fully resolved, serde-safe theme snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HallmarkTheme {
    pub version: u32,
    pub mode: ThemeMode,
    pub accent: Accent,
    pub tokens: ThemeTokens,
}

impl Default for HallmarkTheme {
    fn default() -> Self {
        Self::yaru_light()
    }
}

impl HallmarkTheme {
    /// Yaru Light with the Ubuntu Orange accent.
    #[must_use]
    pub fn yaru_light() -> Self {
        Self::resolve(ThemeMode::Light, Accent::UbuntuOrange, false)
    }

    /// Yaru Dark with the Ubuntu Orange accent.
    #[must_use]
    pub fn yaru_dark() -> Self {
        Self::resolve(ThemeMode::Dark, Accent::UbuntuOrange, true)
    }

    /// Yaru Mixed (Aubergine header/sidebar, light content) with Ubuntu Orange.
    #[must_use]
    pub fn yaru_mixed() -> Self {
        Self::resolve(ThemeMode::Mixed, Accent::UbuntuOrange, false)
    }

    /// Yaru High Contrast (light, or symmetric dark when `dark`).
    #[must_use]
    pub fn yaru_high_contrast(dark: bool) -> Self {
        Self::resolve(ThemeMode::HighContrast, Accent::UbuntuOrange, dark)
    }

    /// Resolves a concrete theme for `mode`, `accent` and the OS `system_dark` preference.
    #[must_use]
    pub fn resolve(mode: ThemeMode, accent: Accent, system_dark: bool) -> Self {
        let variant = match mode {
            ThemeMode::System => {
                if system_dark {
                    ThemeMode::Dark
                } else {
                    ThemeMode::Light
                }
            }
            other => other,
        };
        Self {
            version: THEME_VERSION,
            mode,
            accent,
            tokens: ThemeTokens::resolve(variant, accent, system_dark),
        }
    }

    /// Re-runs `optimize_accent()` for `accent`, keeping the current variant and metrics.
    #[must_use]
    pub fn with_accent(mut self, accent: Accent) -> Self {
        self.accent = accent;
        let system_dark = self.tokens.bg == ThemeColor::BLACK;
        self.tokens = ThemeTokens::resolve(self.mode, accent, system_dark);
        self
    }

    /// Named contrast violations for every registered token pair (empty for all built-ins).
    #[must_use]
    pub fn contrast_violations(&self) -> Vec<ContrastViolation> {
        self.tokens.contrast_violations()
    }
}

/// User theme override: a handful of fields set in a custom TOML/JSON theme file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeOverride {
    pub mode: Option<ThemeMode>,
    pub accent: Option<Accent>,
    pub tokens: ThemeTokensOverride,
}

impl ThemeOverride {
    /// Applies this override over a resolved `base` theme, re-resolving first when the override
    /// changes `mode` or `accent` so the contrast optimizer stays consistent.
    #[must_use]
    pub fn apply(&self, system_dark: bool, base: HallmarkTheme) -> HallmarkTheme {
        let mut theme = if self.mode.is_some() || self.accent.is_some() {
            HallmarkTheme::resolve(
                self.mode.unwrap_or(base.mode),
                self.accent.unwrap_or(base.accent),
                system_dark,
            )
        } else {
            base
        };
        theme.tokens = theme.tokens.apply_override(&self.tokens);
        theme
    }
}

/// Errors from reading, parsing, validating or writing theme config.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThemeError {
    Io { path: PathBuf, message: String },
    Parse { path: PathBuf, message: String },
    Validation { path: PathBuf, message: String },
}

impl fmt::Display for ThemeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, message } => {
                write!(f, "theme config {}: {message}", path.display())
            }
            Self::Parse { path, message } => {
                write!(f, "invalid theme config {}: {message}", path.display())
            }
            Self::Validation { path, message } => {
                write!(f, "invalid theme config {}: {message}", path.display())
            }
        }
    }
}

impl std::error::Error for ThemeError {}

fn io_err(path: &Path, err: impl fmt::Display) -> ThemeError {
    ThemeError::Io {
        path: path.to_path_buf(),
        message: err.to_string(),
    }
}

/// Rejects credential-like fields in JSON/TOML config so no secrets are stored in theme files.
fn ensure_no_secrets(text: &str, path: &Path) -> Result<(), ThemeError> {
    let lowered = text.to_ascii_lowercase();
    for forbidden in [
        "password",
        "passwd",
        "secret",
        "api_key",
        "apikey",
        "access_token",
        "auth_token",
        "authorization",
        "private_key",
    ] {
        if lowered.contains(forbidden) {
            return Err(ThemeError::Validation {
                path: path.to_path_buf(),
                message: format!("theme config must not contain credentials ({forbidden})"),
            });
        }
    }
    Ok(())
}

/// Per-repo theme selection stored in `<repo>/.hallmark/theme.json` (or in the global `repos` map).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeSelection {
    pub version: u32,
    pub mode: Option<ThemeMode>,
    pub accent: Option<Accent>,
    pub custom_theme: Option<String>,
}

impl Default for ThemeSelection {
    fn default() -> Self {
        Self {
            version: THEME_VERSION,
            mode: None,
            accent: None,
            custom_theme: None,
        }
    }
}

/// Global theme configuration stored in `~/.hallmark/theme.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeConfig {
    pub version: u32,
    pub mode: ThemeMode,
    pub accent: Accent,
    pub custom_theme: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub repos: BTreeMap<String, ThemeSelection>,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            version: THEME_VERSION,
            mode: ThemeMode::Light,
            accent: Accent::UbuntuOrange,
            custom_theme: None,
            repos: BTreeMap::new(),
        }
    }
}

impl ThemeConfig {
    /// Converts to a selection suitable for global resolution.
    #[must_use]
    pub fn to_selection(&self) -> ThemeSelection {
        ThemeSelection {
            version: self.version,
            mode: Some(self.mode),
            accent: Some(self.accent),
            custom_theme: self.custom_theme.clone(),
        }
    }

    /// Creates a global config from a selection, keeping any existing per-repo entries.
    #[must_use]
    pub fn from_selection(
        selection: &ThemeSelection,
        repos: BTreeMap<String, ThemeSelection>,
    ) -> Self {
        Self {
            version: THEME_VERSION,
            mode: selection.mode.unwrap_or_default(),
            accent: selection.accent.unwrap_or_default(),
            custom_theme: selection.custom_theme.clone(),
            repos,
        }
    }
}

/// Parses a custom theme file in JSON or a practical TOML subset into a [`ThemeOverride`].
///
/// Both nested (`[tokens]` / `"tokens": { ... }`) and flat token keys are accepted, so a user
/// can write only the handful of tokens they want to change. Unknown fields, invalid hex and
/// malformed syntax return descriptive errors that include the file path (and TOML line number).
pub fn parse_custom_theme(text: &str, path: &Path) -> Result<ThemeOverride, ThemeError> {
    ensure_no_secrets(text, path)?;
    let is_json = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        || text.trim_start().starts_with('{');
    let value: serde_json::Value = if is_json {
        serde_json::from_str(text).map_err(|e| ThemeError::Parse {
            path: path.to_path_buf(),
            message: format!("JSON: {e}"),
        })?
    } else {
        parse_toml_subset(text, path)?
    };
    let normalized = normalize_override_value(value);
    serde_json::from_value(normalized).map_err(|e| ThemeError::Validation {
        path: path.to_path_buf(),
        message: format!("{e} (expected ThemeOverride fields: mode, accent, tokens)"),
    })
}

/// Moves flat token keys under `tokens` when the file omits an explicit `tokens` table.
fn normalize_override_value(value: serde_json::Value) -> serde_json::Value {
    let serde_json::Value::Object(mut map) = value else {
        return value;
    };
    let flat: Vec<(String, serde_json::Value)> = map
        .iter()
        .filter(|(key, _)| {
            !matches!(key.as_str(), "mode" | "accent" | "tokens" | "version")
                && ThemeTokens::field_names().contains(&key.as_str())
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if !flat.is_empty() {
        let mut tokens_map = match map.remove("tokens") {
            Some(serde_json::Value::Object(existing)) => existing,
            _ => serde_json::Map::new(),
        };
        for (key, val) in &flat {
            map.remove(key);
            tokens_map.insert(key.clone(), val.clone());
        }
        map.insert("tokens".to_owned(), serde_json::Value::Object(tokens_map));
    }
    serde_json::Value::Object(map)
}

/// Minimal TOML reader for theme overrides: `#` comments, `[section]` headers, dotted keys,
/// strings, numbers, booleans, arrays and inline tables. Produces JSON for serde validation.
fn parse_toml_subset(text: &str, path: &Path) -> Result<serde_json::Value, ThemeError> {
    let mut root = serde_json::Map::new();
    let mut current: Vec<String> = Vec::new();
    for (index, raw_line) in text.lines().enumerate() {
        let line_no = index + 1;
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        let fail = |message: String| ThemeError::Parse {
            path: path.to_path_buf(),
            message: format!("TOML line {line_no}: {message}"),
        };
        if let Some(header) = line.strip_prefix('[')
            && let Some(section) = header.strip_suffix(']')
        {
            let section = section.trim().trim_matches('"').trim_matches('\'');
            if section.is_empty() {
                return Err(fail("empty section header".to_owned()));
            }
            current = section.split('.').map(str::to_owned).collect();
            ensure_table(&mut root, &current).map_err(fail)?;
            continue;
        }
        let Some((key, value_expr)) = line.split_once('=') else {
            return Err(fail("expected `key = value`".to_owned()));
        };
        let key_path: Vec<String> = key
            .trim()
            .split('.')
            .map(|part| part.trim().trim_matches('"').trim_matches('\'').to_owned())
            .collect();
        if key_path.iter().any(String::is_empty) {
            return Err(fail("empty key segment".to_owned()));
        }
        let value = parse_toml_value(value_expr.trim(), path, line_no)?;
        let mut full_path = current.clone();
        full_path.extend(key_path);
        if let Some(leaf) = full_path.last()
            && is_color_field(leaf)
            && let serde_json::Value::String(text) = &value
            && text.starts_with('#')
            && let Err(err) = text.parse::<ThemeColor>()
        {
            return Err(fail(format!("invalid color {text:?}: {err}")));
        }
        insert_path(&mut root, &full_path, value).map_err(fail)?;
    }
    Ok(serde_json::Value::Object(root))
}

const NON_COLOR_TOKEN_FIELDS: &[&str] = &[
    "focus_ring_width",
    "focus_ring_offset",
    "radius_sm",
    "radius_md",
    "radius_lg",
    "elevation_offset",
    "elevation_blur",
    "font_sans",
    "font_mono",
    "font_size_body",
    "font_size_label",
    "font_size_caption",
    "font_size_title",
    "font_line_height",
];

fn is_color_field(name: &str) -> bool {
    ThemeTokens::field_names().contains(&name) && !NON_COLOR_TOKEN_FIELDS.contains(&name)
}

fn strip_toml_comment(line: &str) -> &str {
    let mut quote = '\0';
    let mut escaped = false;
    for (index, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && quote == '"' {
            escaped = true;
        } else if quote != '\0' {
            if ch == quote {
                quote = '\0';
            }
        } else if ch == '"' || ch == '\'' {
            quote = ch;
        } else if ch == '#' {
            return &line[..index];
        }
    }
    line
}

fn ensure_table(
    root: &mut serde_json::Map<String, serde_json::Value>,
    path: &[String],
) -> Result<(), String> {
    let mut cursor = root;
    for part in path {
        let entry = cursor
            .entry(part.clone())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        let serde_json::Value::Object(next) = entry else {
            return Err(format!("{part:?} is already a value, not a table"));
        };
        cursor = next;
    }
    Ok(())
}

fn insert_path(
    root: &mut serde_json::Map<String, serde_json::Value>,
    path: &[String],
    value: serde_json::Value,
) -> Result<(), String> {
    let Some((last, parents)) = path.split_last() else {
        return Err("missing key".to_owned());
    };
    ensure_table(root, parents)?;
    let mut cursor = root;
    for part in parents {
        let serde_json::Value::Object(next) = cursor.get_mut(part).expect("table ensured") else {
            return Err(format!("{part:?} is not a table"));
        };
        cursor = next;
    }
    cursor.insert(last.clone(), value);
    Ok(())
}

fn parse_toml_value(
    expr: &str,
    path: &Path,
    line_no: usize,
) -> Result<serde_json::Value, ThemeError> {
    let fail = |message: String| ThemeError::Parse {
        path: path.to_path_buf(),
        message: format!("TOML line {line_no}: {message}"),
    };
    if expr.is_empty() {
        return Err(fail("missing value after `=`".to_owned()));
    }
    if let Some(rest) = expr.strip_prefix('"')
        && let Some((inner, tail)) = split_quoted(rest, '"')
    {
        if !tail.trim().is_empty() {
            return Err(fail("unexpected text after string value".to_owned()));
        }
        return Ok(serde_json::Value::String(unescape_toml(inner)));
    }
    if let Some(rest) = expr.strip_prefix('\'')
        && let Some((inner, tail)) = split_quoted(rest, '\'')
    {
        if !tail.trim().is_empty() {
            return Err(fail("unexpected text after literal string".to_owned()));
        }
        return Ok(serde_json::Value::String(inner.to_owned()));
    }
    if let Some(rest) = expr.strip_prefix('[')
        && let Some(inner) = rest.strip_suffix(']')
    {
        let mut items = Vec::new();
        for part in split_top_level(inner, ',') {
            let part = part.trim();
            if !part.is_empty() {
                items.push(parse_toml_value(part, path, line_no)?);
            }
        }
        return Ok(serde_json::Value::Array(items));
    }
    if let Some(rest) = expr.strip_prefix('{')
        && let Some(inner) = rest.strip_suffix('}')
    {
        let mut table = serde_json::Map::new();
        for part in split_top_level(inner, ',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let Some((key, value)) = part.split_once('=') else {
                return Err(fail("inline table entry needs `key = value`".to_owned()));
            };
            table.insert(
                key.trim().trim_matches('"').trim_matches('\'').to_owned(),
                parse_toml_value(value.trim(), path, line_no)?,
            );
        }
        return Ok(serde_json::Value::Object(table));
    }
    match expr {
        "true" => Ok(serde_json::Value::Bool(true)),
        "false" => Ok(serde_json::Value::Bool(false)),
        _ => expr
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(serde_json::Value::Number)
            .ok_or_else(|| fail(format!("unsupported TOML value {expr:?}"))),
    }
}

fn split_quoted(text: &str, quote: char) -> Option<(&str, &str)> {
    let mut escaped = false;
    for (index, ch) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && quote == '"' {
            escaped = true;
        } else if ch == quote {
            return Some((&text[..index], &text[index + ch.len_utf8()..]));
        }
    }
    None
}

fn unescape_toml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn split_top_level(text: &str, delimiter: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut quote = '\0';
    let mut escaped = false;
    for (index, ch) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && quote == '"' {
            escaped = true;
        } else if quote != '\0' {
            if ch == quote {
                quote = '\0';
            }
        } else if ch == '"' || ch == '\'' {
            quote = ch;
        } else if matches!(ch, '[' | '{') {
            depth += 1;
        } else if matches!(ch, ']' | '}') {
            depth = depth.saturating_sub(1);
        } else if ch == delimiter && depth == 0 {
            parts.push(&text[start..index]);
            start = index + ch.len_utf8();
        }
    }
    parts.push(&text[start..]);
    parts
}

/// Result of reading a config file: parsed value plus a recovery error if the file was bad.
struct LoadedConfig<T> {
    value: Option<T>,
    error: Option<String>,
}

fn load_json<T: serde::de::DeserializeOwned>(path: &Path) -> LoadedConfig<T> {
    match fs::read_to_string(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => LoadedConfig {
            value: None,
            error: None,
        },
        Err(err) => LoadedConfig {
            value: None,
            error: Some(io_err(path, err).to_string()),
        },
        Ok(text) => match ensure_no_secrets(&text, path).and_then(|()| {
            serde_json::from_str::<T>(&text).map_err(|e| ThemeError::Parse {
                path: path.to_path_buf(),
                message: format!("JSON: {e}"),
            })
        }) {
            Ok(value) => LoadedConfig {
                value: Some(value),
                error: None,
            },
            Err(err) => LoadedConfig {
                value: None,
                error: Some(err.to_string()),
            },
        },
    }
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), ThemeError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| io_err(parent, e))?;
    }
    let text = serde_json::to_string_pretty(value).map_err(|e| ThemeError::Parse {
        path: path.to_path_buf(),
        message: format!("serialize: {e}"),
    })?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, text).map_err(|e| io_err(&tmp, e))?;
    if fs::rename(&tmp, path).is_err() {
        // Windows cannot rename over an existing destination.
        let _ = fs::remove_file(path);
        fs::rename(&tmp, path).map_err(|e| io_err(path, e))?;
    }
    Ok(())
}

/// Portable OS light/dark detection from environment variables (used on all platforms and as a
/// deterministic override for tests and headless captures).
#[must_use]
pub fn system_dark_from_env(lookup: impl Fn(&str) -> Option<String>) -> Option<bool> {
    if let Some(raw) = lookup("HALLMARK_SYSTEM_DARK") {
        let value = raw.trim().to_ascii_lowercase();
        if matches!(value.as_str(), "1" | "true" | "yes" | "dark") {
            return Some(true);
        }
        if matches!(value.as_str(), "0" | "false" | "no" | "light") {
            return Some(false);
        }
    }
    for key in ["HALLMARK_COLOR_SCHEME", "COLOR_SCHEME"] {
        if let Some(value) = lookup(key) {
            let value = value.trim().to_ascii_lowercase();
            if value == "dark" {
                return Some(true);
            }
            if value == "light" {
                return Some(false);
            }
        }
    }
    let fg_bg = lookup("COLORFGBG")?;
    // xterm's `COLORFGBG` is `foreground;background` (e.g. "15;0" = light on dark).
    fg_bg
        .rsplit(';')
        .next()?
        .trim()
        .parse::<i32>()
        .ok()
        .map(|bg| bg < 8)
}

/// Detects the OS light/dark preference.
///
/// On Linux, queries `gsettings org.gnome.desktop.interface color-scheme` and `gtk-theme`, falling
/// back to `GTK_THEME` / `COLORFGBG` and finally light. On macOS/Windows reads the native setting
/// when available; `HALLMARK_SYSTEM_DARK` / `HALLMARK_COLOR_SCHEME` always take precedence.
#[must_use]
pub fn detect_system_dark() -> bool {
    let env_lookup = |key: &str| std::env::var(key).ok();
    if let Some(dark) = system_dark_from_env(env_lookup) {
        return dark;
    }
    if cfg!(target_os = "linux") {
        let scheme = ProcessCommand::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", "color-scheme"])
            .output();
        if let Ok(output) = scheme
            && output.status.success()
        {
            let text = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
            if text.contains("prefer-dark") {
                return true;
            }
            if text.contains("prefer-light") || text.contains("default") {
                return false;
            }
        }
        let gtk_theme = ProcessCommand::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", "gtk-theme"])
            .output();
        if let Ok(output) = gtk_theme
            && output.status.success()
        {
            let text = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
            if text.contains("highcontrast") {
                return false;
            }
            if text.contains("dark") {
                return true;
            }
        }
        if let Some(theme) = env_lookup("GTK_THEME")
            && theme.to_ascii_lowercase().contains("dark")
        {
            return true;
        }
    } else if cfg!(target_os = "macos") {
        if let Ok(output) = ProcessCommand::new("defaults")
            .args(["read", "-g", "AppleInterfaceStyle"])
            .output()
            && output.status.success()
            && output.stdout.trim_ascii().eq_ignore_ascii_case(b"Dark")
        {
            return true;
        }
    } else if cfg!(target_os = "windows")
        && let Ok(output) = ProcessCommand::new("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
                "/v",
                "AppsUseLightTheme",
            ])
            .output()
        && output.status.success()
        && String::from_utf8_lossy(&output.stdout).contains("0x0")
    {
        return true;
    }
    false
}

/// Resolved cache shared with the OS watcher thread (interior mutability for `&self` reads).
#[derive(Clone, Debug)]
struct Resolved {
    system_dark: bool,
    generation: u64,
    theme: HallmarkTheme,
}

/// Runtime theme state stored on `State::theme`.
///
/// Cloning shares the live OS preference and resolved cache, so views can read `tokens()` cheaply
/// while a background watcher updates the preference and calls `State::waker` to trigger a repaint.
#[derive(Clone)]
pub struct ThemeState {
    /// Global selection loaded from `~/.hallmark/theme.json`.
    pub global: ThemeSelection,
    /// Per-repo selection loaded from `<repo>/.hallmark/theme.json` (or the global `repos` map).
    pub repo: Option<ThemeSelection>,
    /// Path of the global `theme.json` file.
    pub global_path: PathBuf,
    /// Root of the open repository, when one is open.
    pub repo_root: Option<PathBuf>,
    /// Global per-repo override entries from `theme.json`.
    pub repos: BTreeMap<String, ThemeSelection>,
    /// Validated custom theme override, when configured and valid.
    pub custom_override: Option<ThemeOverride>,
    /// Error from the last custom theme file load (safe fallback to the built-in palette).
    pub custom_error: Option<String>,
    /// Error from the last `theme.json` read/write.
    pub config_error: Option<String>,
    /// Last detected OS dark preference.
    pub system_dark: bool,
    /// GTK/gsettings accent mapped to a Yaru accent when `System` mode is active (#139).
    pub system_accent: Option<Accent>,
    /// GTK/gsettings High Contrast request when `System` mode is active (#139).
    pub system_high_contrast: bool,
    /// Whether no explicit accent was configured, so `System` mode follows the GTK accent.
    pub follow_system_accent: bool,
    /// In-memory `HALLMARK_THEME` override (not persisted).
    pub override_mode: Option<ThemeMode>,
    /// In-memory `HALLMARK_THEME` accent override (not persisted).
    pub override_accent: Option<Accent>,
    os_pref: Arc<AtomicBool>,
    os_extra: Arc<Mutex<(Option<Accent>, bool)>>,
    watcher_started: Arc<AtomicBool>,
    waker: Option<Waker>,
    resolved: Arc<Mutex<Resolved>>,
}

impl fmt::Debug for ThemeState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThemeState")
            .field("global", &self.global)
            .field("repo", &self.repo)
            .field("global_path", &self.global_path)
            .field("repo_root", &self.repo_root)
            .field("repos", &self.repos)
            .field("custom_override", &self.custom_override)
            .field("custom_error", &self.custom_error)
            .field("config_error", &self.config_error)
            .field("system_dark", &self.system_dark)
            .field("system_accent", &self.system_accent)
            .field("system_high_contrast", &self.system_high_contrast)
            .field("follow_system_accent", &self.follow_system_accent)
            .field("override_mode", &self.override_mode)
            .field("override_accent", &self.override_accent)
            .field("generation", &self.generation())
            .finish_non_exhaustive()
    }
}

impl Default for ThemeState {
    fn default() -> Self {
        Self::new()
    }
}

impl ThemeState {
    /// Loads the global config from the default user location and detects the OS preference.
    #[must_use]
    pub fn new() -> Self {
        Self::from_paths(default_global_path(), None)
    }

    /// Loads config from explicit paths (preferred for deterministic unit tests).
    #[must_use]
    pub fn from_paths(global_path: PathBuf, repo_root: Option<PathBuf>) -> Self {
        let global_file = load_json::<ThemeConfig>(&global_path);
        let repos = global_file
            .value
            .as_ref()
            .map(|config| config.repos.clone())
            .unwrap_or_default();
        let global = global_file
            .value
            .as_ref()
            .map(ThemeConfig::to_selection)
            .unwrap_or_default();
        let config_error = global_file.error;
        let (system_dark, system_accent, system_high_contrast) =
            desktop::detect_os_theme_preference();
        let explicit_accent = config_declares_accent(&global_path)
            || repo_root
                .as_deref()
                .is_some_and(|root| config_declares_accent(&repo_config_path(root)));
        let mut state = Self {
            global,
            repo: None,
            global_path,
            repo_root: None,
            repos,
            custom_override: None,
            custom_error: None,
            config_error,
            system_dark,
            system_accent,
            system_high_contrast,
            follow_system_accent: !explicit_accent,
            override_mode: None,
            override_accent: None,
            os_pref: Arc::new(AtomicBool::new(system_dark)),
            os_extra: Arc::new(Mutex::new((system_accent, system_high_contrast))),
            watcher_started: Arc::new(AtomicBool::new(false)),
            waker: None,
            resolved: Arc::new(Mutex::new(Resolved {
                system_dark,
                generation: 0,
                theme: HallmarkTheme::yaru_light(),
            })),
        };
        if let Some(root) = repo_root {
            state.load_repo(&root);
        }
        if let Ok(value) = std::env::var("HALLMARK_THEME") {
            state.apply_env_override(&value);
        }
        state.load_custom_theme();
        state.refresh();
        state
    }

    /// Active selected mode (may be [`ThemeMode::System`]).
    #[must_use]
    pub fn mode(&self) -> ThemeMode {
        self.override_mode
            .or_else(|| self.repo.as_ref().and_then(|r| r.mode))
            .or(self.global.mode)
            .unwrap_or_default()
    }

    /// Active accent selection (GTK/gsettings accent when `System` mode has no explicit choice).
    #[must_use]
    pub fn accent(&self) -> Accent {
        self.override_accent
            .or_else(|| self.repo.as_ref().and_then(|r| r.accent))
            .or_else(|| {
                (self.mode() == ThemeMode::System && self.follow_system_accent)
                    .then_some(self.system_accent)
                    .flatten()
            })
            .or(self.global.accent)
            .unwrap_or_default()
    }

    /// Concrete mode after [`ThemeMode::System`] resolution.
    #[must_use]
    pub fn effective_mode(&self) -> ThemeMode {
        let mode = self.mode();
        if mode == ThemeMode::System {
            if self.system_high_contrast {
                ThemeMode::HighContrast
            } else if self.system_dark {
                ThemeMode::Dark
            } else {
                ThemeMode::Light
            }
        } else {
            mode
        }
    }

    /// Active resolved theme (including custom token overrides).
    #[must_use]
    pub fn theme(&self) -> HallmarkTheme {
        self.sync_resolved();
        self.resolved
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .theme
            .clone()
    }

    /// Active token set — the primary API consumed by views (#138–#143).
    #[must_use]
    pub fn tokens(&self) -> ThemeTokens {
        self.theme().tokens
    }

    /// Active paint-time tokens for the current frame (colors as `rune::Color`).
    #[must_use]
    pub fn paint(&self) -> PaintTokens {
        self.tokens().paint()
    }

    /// Monotonic generation counter incremented whenever the resolved theme changes.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.sync_resolved();
        self.resolved
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    /// Short status line for commands and the status bar.
    #[must_use]
    pub fn status_message(&self) -> String {
        let mut message = format!(
            "Theme: {} · {}",
            self.effective_mode().label(),
            self.accent().name()
        );
        if self.custom_error.is_some() {
            // Keep the status bar short; the full diagnostic stays in `ThemeState::custom_error`.
            message.push_str(" (custom theme ignored)");
        }
        message
    }

    /// Applies an in-memory `HALLMARK_THEME` override (e.g. `dark` or `dark:blue`) without
    /// writing config.
    pub fn apply_env_override(&mut self, value: &str) {
        let (mode, accent) = match value.split_once(':') {
            Some((mode, accent)) => (parse_mode(mode), parse_accent(accent)),
            None => match parse_mode(value) {
                Some(mode) => (Some(mode), None),
                None => (None, parse_accent(value)),
            },
        };
        self.override_mode = mode.or(self.override_mode);
        self.override_accent = accent.or(self.override_accent);
        self.refresh();
    }

    /// Switches to a different open repository and loads its `.hallmark/theme.json` if present.
    pub fn set_repo_root(&mut self, root: Option<&Path>) {
        self.repo_root = root.map(Path::to_path_buf);
        match root {
            Some(root) => self.load_repo(root),
            None => self.repo = None,
        }
        self.load_custom_theme();
        self.refresh();
    }

    fn load_repo(&mut self, root: &Path) {
        let path = repo_config_path(root);
        let loaded = load_json::<ThemeSelection>(&path);
        self.config_error = loaded.error;
        self.repo = loaded.value.or_else(|| {
            self.repos
                .get(&root.to_string_lossy().into_owned())
                .cloned()
        });
    }

    /// Loads and validates the configured custom TOML/JSON theme file, falling back safely.
    pub fn load_custom_theme(&mut self) {
        self.custom_override = None;
        self.custom_error = None;
        let Some(relative) = self
            .repo
            .as_ref()
            .and_then(|r| r.custom_theme.clone())
            .or_else(|| self.global.custom_theme.clone())
        else {
            return;
        };
        let base = if self.repo.as_ref().is_some_and(|r| r.custom_theme.is_some()) {
            self.repo_root
                .as_deref()
                .map(|root| root.join(".hallmark"))
                .unwrap_or_else(|| {
                    self.global_path
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .to_path_buf()
                })
        } else {
            self.global_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf()
        };
        let path = Path::new(&relative);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            base.join(path)
        };
        match fs::read_to_string(&path) {
            Err(err) => {
                self.custom_error = Some(io_err(&path, err).to_string());
            }
            Ok(text) => match parse_custom_theme(&text, &path) {
                Ok(override_) => self.custom_override = Some(override_),
                Err(err) => self.custom_error = Some(err.to_string()),
            },
        }
        self.refresh();
    }

    /// Sets the active mode and persists it (to the repo override when a repo is open).
    pub fn set_mode(&mut self, mode: ThemeMode) {
        self.override_mode = None;
        if self.repo_root.is_some() {
            let mut selection = self.repo.clone().unwrap_or_default();
            selection.mode = Some(mode);
            self.repo = Some(selection.clone());
            self.persist_repo(&selection);
        } else {
            self.global.mode = Some(mode);
            let config = ThemeConfig::from_selection(&self.global, self.repos.clone());
            self.persist_global(&config);
        }
        self.refresh();
    }

    /// Sets the active accent and persists it (to the repo override when a repo is open).
    pub fn set_accent(&mut self, accent: Accent) {
        self.override_accent = None;
        self.follow_system_accent = false;
        if self.repo_root.is_some() {
            let mut selection = self.repo.clone().unwrap_or_default();
            selection.accent = Some(accent);
            self.repo = Some(selection.clone());
            self.persist_repo(&selection);
        } else {
            self.global.accent = Some(accent);
            let config = ThemeConfig::from_selection(&self.global, self.repos.clone());
            self.persist_global(&config);
        }
        self.refresh();
    }

    /// Configures an optional custom theme file (TOML or JSON), relative to the config directory
    /// or absolute. Passing `None` disables the custom override.
    pub fn set_custom_theme(&mut self, path: Option<&Path>) {
        let value = path.map(|p| p.to_string_lossy().into_owned());
        if self.repo_root.is_some() {
            let mut selection = self.repo.clone().unwrap_or_default();
            selection.custom_theme = value;
            self.repo = Some(selection.clone());
            self.persist_repo(&selection);
        } else {
            self.global.custom_theme = value;
            let config = ThemeConfig::from_selection(&self.global, self.repos.clone());
            self.persist_global(&config);
        }
        self.load_custom_theme();
        self.refresh();
    }

    /// Advances through `Light → Dark → Mixed → HighContrast → System`, persisting the choice.
    #[must_use]
    pub fn cycle_mode(&mut self) -> ThemeMode {
        let next = self.mode().next();
        self.set_mode(next);
        next
    }

    /// Selects a Yaru accent explicitly.
    pub fn select_accent(&mut self, accent: Accent) {
        self.set_accent(accent);
    }

    /// Advances to the next Yaru accent.
    #[must_use]
    pub fn next_accent(&mut self) -> Accent {
        let next = self.accent().next();
        self.set_accent(next);
        next
    }

    /// Resets theme selection to Yaru Light / Ubuntu Orange.
    ///
    /// With a repository open, deletes its `.hallmark/theme.json` override so the global
    /// selection applies again; otherwise resets the global config to defaults.
    pub fn reset(&mut self) {
        self.override_mode = None;
        self.override_accent = None;
        self.follow_system_accent = true;
        if let Some(root) = self.repo_root.clone() {
            let path = repo_config_path(&root);
            if path.is_file()
                && let Err(err) = fs::remove_file(&path)
            {
                self.config_error = Some(io_err(&path, err).to_string());
            }
            if self
                .repos
                .remove(&root.to_string_lossy().into_owned())
                .is_some()
            {
                let config = ThemeConfig::from_selection(&self.global, self.repos.clone());
                self.persist_global(&config);
            }
            self.repo = None;
        } else {
            self.global = ThemeSelection::default();
            self.repos.clear();
            let config = ThemeConfig::default();
            self.persist_global(&config);
        }
        self.load_custom_theme();
        self.refresh();
    }

    /// Sets the mode in memory without writing `theme.json` (used by headless E2E commands).
    pub fn set_mode_ephemeral(&mut self, mode: ThemeMode) {
        self.override_mode = Some(mode);
        self.refresh();
    }

    /// Re-reads GTK/gsettings accent, color-scheme and High Contrast preferences on Linux.
    pub fn sync_desktop_preferences(&mut self) {
        let (dark, accent, high_contrast) = desktop::detect_os_theme_preference();
        self.system_dark = dark;
        self.system_accent = accent;
        self.system_high_contrast = high_contrast;
        self.os_pref.store(dark, Ordering::Relaxed);
        *self.os_extra.lock().unwrap_or_else(|e| e.into_inner()) = (accent, high_contrast);
        self.refresh();
    }

    /// Updates the OS dark preference (e.g. from a system settings notification) and re-resolves.
    pub fn set_system_dark(&mut self, dark: bool) {
        self.system_dark = dark;
        self.os_pref.store(dark, Ordering::Relaxed);
        self.refresh();
        self.wake();
    }

    /// Polls the shared OS preference atomic; returns `true` when it changed.
    pub fn refresh_system_preference(&mut self) -> bool {
        let dark = self.os_pref.load(Ordering::Relaxed);
        let extra = *self.os_extra.lock().unwrap_or_else(|e| e.into_inner());
        let changed =
            dark != self.system_dark || extra != (self.system_accent, self.system_high_contrast);
        self.system_dark = dark;
        self.system_accent = extra.0;
        self.system_high_contrast = extra.1;
        if changed {
            self.refresh();
        }
        changed
    }

    /// Installs a repaint waker and spawns a single background OS preference watcher.
    pub fn install_os_watcher(&mut self, waker: Waker) {
        self.waker = Some(Arc::clone(&waker));
        if self.watcher_started.swap(true, Ordering::Relaxed) {
            return;
        }
        let pref = Arc::clone(&self.os_pref);
        let extra = Arc::clone(&self.os_extra);
        let _ = std::thread::Builder::new()
            .name("hallmark-theme-watch".to_owned())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(2));
                    let (detected, accent, high_contrast) = desktop::detect_os_theme_preference();
                    let previous_extra = *extra.lock().unwrap_or_else(|e| e.into_inner());
                    let next_extra = (accent, high_contrast);
                    *extra.lock().unwrap_or_else(|e| e.into_inner()) = next_extra;
                    if pref.swap(detected, Ordering::Relaxed) != detected
                        || previous_extra != next_extra
                    {
                        waker();
                    }
                }
            });
    }

    /// Wakes the renderer after a theme change.
    pub fn wake(&self) {
        if let Some(waker) = &self.waker {
            waker();
        }
    }

    fn persist_global(&mut self, config: &ThemeConfig) {
        let mut value = serde_json::to_value(config).unwrap_or(serde_json::Value::Null);
        // Keep System mode following the GTK accent across restarts by omitting the explicit
        // accent key when the person has not chosen one.
        if self.follow_system_accent
            && self.mode() == ThemeMode::System
            && let Some(object) = value.as_object_mut()
        {
            object.remove("accent");
        }
        if let Err(err) = write_json(&self.global_path, &value) {
            self.config_error = Some(err.to_string());
        } else {
            self.config_error = None;
        }
    }

    fn persist_repo(&mut self, selection: &ThemeSelection) {
        let Some(root) = &self.repo_root else {
            return;
        };
        let path = repo_config_path(root);
        if let Err(err) = write_json(&path, selection) {
            self.config_error = Some(err.to_string());
        } else {
            self.config_error = None;
        }
    }

    fn build_theme(&self, system_dark: bool) -> HallmarkTheme {
        self.build_theme_with(system_dark, self.system_accent, self.system_high_contrast)
    }

    fn build_theme_with(
        &self,
        system_dark: bool,
        system_accent: Option<Accent>,
        system_high_contrast: bool,
    ) -> HallmarkTheme {
        let selected = self.mode();
        let mode = if selected == ThemeMode::System && system_high_contrast {
            ThemeMode::HighContrast
        } else {
            selected
        };
        let accent = self
            .override_accent
            .or_else(|| self.repo.as_ref().and_then(|r| r.accent))
            .or_else(|| {
                (selected == ThemeMode::System && self.follow_system_accent)
                    .then_some(system_accent)
                    .flatten()
            })
            .or(self.global.accent)
            .unwrap_or_default();
        let theme = HallmarkTheme::resolve(mode, accent, system_dark);
        match &self.custom_override {
            Some(override_) => override_.apply(system_dark, theme),
            None => theme,
        }
    }

    fn refresh(&mut self) {
        // Adopt the latest OS preference observed by the background watcher before resolving.
        self.system_dark = self.os_pref.load(Ordering::Relaxed);
        let extra = *self.os_extra.lock().unwrap_or_else(|e| e.into_inner());
        self.system_accent = extra.0;
        self.system_high_contrast = extra.1;
        let mut resolved = self.resolved.lock().unwrap_or_else(|e| e.into_inner());
        let theme = self.build_theme(self.system_dark);
        if resolved.theme != theme {
            resolved.generation = resolved.generation.saturating_add(1);
        }
        resolved.system_dark = self.system_dark;
        resolved.theme = theme;
        drop(resolved);
        self.wake();
    }

    fn sync_resolved(&self) {
        let dark = self.os_pref.load(Ordering::Relaxed);
        let extra = *self.os_extra.lock().unwrap_or_else(|e| e.into_inner());
        if dark == self.system_dark && extra == (self.system_accent, self.system_high_contrast) {
            return;
        }
        let mut resolved = self.resolved.lock().unwrap_or_else(|e| e.into_inner());
        let theme = self.build_theme_with(dark, extra.0, extra.1);
        if resolved.system_dark != dark || resolved.theme != theme {
            if resolved.theme != theme {
                resolved.generation = resolved.generation.saturating_add(1);
            }
            resolved.theme = theme;
            resolved.system_dark = dark;
        }
    }
}

/// A manager handle around [`ThemeState`] for startup wiring and settings UI (#139).
#[derive(Clone, Debug)]
pub struct ThemeManager {
    pub state: ThemeState,
}

impl Default for ThemeManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ThemeManager {
    /// Loads the global theme and detects the OS preference.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: ThemeState::new(),
        }
    }

    /// Loads from explicit global/repo paths.
    #[must_use]
    pub fn with_paths(global_path: PathBuf, repo_root: Option<PathBuf>) -> Self {
        Self {
            state: ThemeState::from_paths(global_path, repo_root),
        }
    }

    /// Installs the live repaint hook for OS preference changes.
    pub fn install_waker(&mut self, waker: Waker) {
        self.state.install_os_watcher(waker);
    }
}

impl std::ops::Deref for ThemeManager {
    type Target = ThemeState;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl std::ops::DerefMut for ThemeManager {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

/// Default global config path: `HALLMARK_CONFIG_DIR/.hallmark/theme.json`, or
/// `~/.hallmark/theme.json` (with XDG / platform config fallbacks).
#[must_use]
pub fn default_global_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("HALLMARK_CONFIG_DIR") {
        return PathBuf::from(dir).join(".hallmark").join("theme.json");
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let path = PathBuf::from(xdg).join("hallmark").join("theme.json");
        if path.is_file() {
            return path;
        }
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    if cfg!(target_os = "macos") {
        let support = home.join("Library/Application Support/hallmark/theme.json");
        if support.is_file() {
            return support;
        }
    } else if cfg!(target_os = "windows")
        && let Some(appdata) = std::env::var_os("APPDATA")
    {
        let path = PathBuf::from(appdata).join("hallmark").join("theme.json");
        if path.is_file() {
            return path;
        }
    }
    home.join(".hallmark").join("theme.json")
}

/// Per-repository theme override file path.
#[must_use]
pub fn repo_config_path(repo_root: &Path) -> PathBuf {
    repo_root.join(".hallmark").join("theme.json")
}

/// Whether a `theme.json` file explicitly declares an `accent` key.
fn config_declares_accent(path: &Path) -> bool {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| {
            value
                .as_object()
                .map(|object| object.contains_key("accent"))
        })
        .unwrap_or(false)
}

fn parse_mode(value: &str) -> Option<ThemeMode> {
    match value.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "system" => Some(ThemeMode::System),
        "light" | "yaru_light" => Some(ThemeMode::Light),
        "dark" | "yaru_dark" => Some(ThemeMode::Dark),
        "mixed" | "yaru_mixed" => Some(ThemeMode::Mixed),
        "high_contrast" | "highcontrast" => Some(ThemeMode::HighContrast),
        _ => None,
    }
}

fn parse_accent(value: &str) -> Option<Accent> {
    let normalized = value.trim().to_ascii_lowercase().replace('-', "_");
    Accent::ALL
        .into_iter()
        .find(|accent| accent.name().to_ascii_lowercase().replace(' ', "_") == normalized)
}

/// The three `theme.*` commands registered in [`CommandRegistry`].
#[must_use]
pub fn commands() -> Vec<Command> {
    vec![
        Command {
            id: "theme.cycle_mode",
            title: "Cycle theme mode",
            category: "Theme",
            chord: Chord::new(ChordKey::Char('t'))
                .with(ChordMod::Primary)
                .with(ChordMod::Shift),
            run: cycle_mode,
        },
        Command {
            id: "theme.select_accent",
            title: "Select next accent",
            category: "Theme",
            chord: Chord::new(ChordKey::Char('a'))
                .with(ChordMod::Alt)
                .with(ChordMod::Shift),
            run: select_accent,
        },
        Command {
            id: "theme.reset",
            title: "Reset theme to default",
            category: "Theme",
            chord: Chord::new(ChordKey::Char('r'))
                .with(ChordMod::Alt)
                .with(ChordMod::Shift),
            run: reset,
        },
    ]
}

/// Adds [`commands`] to an existing registry (called from `State::new`).
pub fn register_commands(registry: &mut CommandRegistry) -> Result<(), KeymapError> {
    for command in commands() {
        registry.register(command)?;
    }
    Ok(())
}

fn cycle_mode(s: &mut State, _tx: &mut Tx) {
    let _ = s.theme.cycle_mode();
    s.set_status(s.theme.status_message());
}

fn select_accent(s: &mut State, _tx: &mut Tx) {
    let _ = s.theme.next_accent();
    s.set_status(s.theme.status_message());
}

fn reset(s: &mut State, _tx: &mut Tx) {
    s.theme.reset();
    s.set_status(s.theme.status_message());
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::sync::atomic::AtomicUsize;

    fn hex_strategy() -> impl Strategy<Value = ThemeColor> {
        "[0-9a-fA-F]{6}".prop_map(|hex| format!("#{hex}").parse::<ThemeColor>().unwrap())
    }

    fn mode_strategy() -> impl Strategy<Value = ThemeMode> {
        prop_oneof![
            Just(ThemeMode::System),
            Just(ThemeMode::Light),
            Just(ThemeMode::Dark),
            Just(ThemeMode::Mixed),
            Just(ThemeMode::HighContrast),
        ]
    }

    fn accent_strategy() -> impl Strategy<Value = Accent> {
        prop_oneof![
            Just(Accent::UbuntuOrange),
            Just(Accent::Bark),
            Just(Accent::Sage),
            Just(Accent::Olive),
            Just(Accent::Viridian),
            Just(Accent::PrussianGreen),
            Just(Accent::Blue),
            Just(Accent::Purple),
            Just(Accent::Magenta),
            Just(Accent::Red),
            Just(Accent::Yellow),
            Just(Accent::WartyBrown),
        ]
    }

    fn token_override_strategy() -> impl Strategy<Value = ThemeTokensOverride> {
        (
            proptest::option::of(hex_strategy()),
            proptest::option::of(hex_strategy()),
            proptest::option::of(0.0f32..10.0),
            proptest::option::of("[a-zA-Z]{1,8}"),
        )
            .prop_map(|(bg, accent, radius_sm, font)| ThemeTokensOverride {
                bg,
                accent,
                radius_sm,
                font_sans: font.map(|primary| FontStack {
                    primary,
                    fallbacks: vec!["Inter".to_owned()],
                }),
                ..ThemeTokensOverride::default()
            })
    }

    fn override_strategy() -> impl Strategy<Value = ThemeOverride> {
        (
            proptest::option::of(mode_strategy()),
            proptest::option::of(accent_strategy()),
            token_override_strategy(),
        )
            .prop_map(|(mode, accent, tokens)| ThemeOverride {
                mode,
                accent,
                tokens,
            })
    }

    fn config_strategy() -> impl Strategy<Value = ThemeConfig> {
        (
            mode_strategy(),
            accent_strategy(),
            proptest::option::of("[a-zA-Z0-9_./-]{1,32}"),
            proptest::collection::btree_map(
                "[a-zA-Z0-9_./-]{1,24}",
                (
                    proptest::option::of(mode_strategy()),
                    proptest::option::of(accent_strategy()),
                ),
                0..4,
            ),
        )
            .prop_map(|(mode, accent, custom_theme, repos)| ThemeConfig {
                version: THEME_VERSION,
                mode,
                accent,
                custom_theme,
                repos: repos
                    .into_iter()
                    .map(|(key, (mode, accent))| {
                        (
                            key,
                            ThemeSelection {
                                version: THEME_VERSION,
                                mode,
                                accent,
                                custom_theme: None,
                            },
                        )
                    })
                    .collect(),
            })
    }

    #[test]
    fn every_builtin_mode_accent_and_system_preference_passes_contrast() {
        for mode in [
            ThemeMode::Light,
            ThemeMode::Dark,
            ThemeMode::Mixed,
            ThemeMode::HighContrast,
        ] {
            for accent in Accent::ALL {
                for system_dark in [false, true] {
                    let theme = HallmarkTheme::resolve(mode, accent, system_dark);
                    let violations = theme.contrast_violations();
                    assert!(
                        violations.is_empty(),
                        "{mode:?} / {accent:?} / system_dark={system_dark}: {violations:?}"
                    );
                }
            }
        }
        for system_dark in [false, true] {
            for accent in Accent::ALL {
                let theme = HallmarkTheme::resolve(ThemeMode::System, accent, system_dark);
                assert!(theme.contrast_violations().is_empty());
                assert_eq!(
                    theme.tokens.bg,
                    if system_dark {
                        c("#303030")
                    } else {
                        c("#FAFAFA")
                    }
                );
            }
        }
    }

    #[test]
    fn optimized_accents_meet_yaru_targets_for_all_twelve_hues() {
        for accent in Accent::ALL {
            let light = HallmarkTheme::resolve(ThemeMode::Light, accent, false);
            assert!(
                light.tokens.accent.contrast_ratio(light.tokens.bg) >= 4.51,
                "light {} accent too dim",
                accent.name()
            );
            assert!(
                light
                    .tokens
                    .text_on_accent
                    .contrast_ratio(light.tokens.accent_bg)
                    >= 4.51,
                "light {} button label too dim",
                accent.name()
            );

            let dark = HallmarkTheme::resolve(ThemeMode::Dark, accent, true);
            assert!(
                dark.tokens.accent.contrast_ratio(dark.tokens.card) >= 4.8,
                "dark {} accent too dim",
                accent.name()
            );
            assert!(
                dark.tokens
                    .text_on_accent
                    .contrast_ratio(dark.tokens.accent_bg)
                    >= 4.8,
                "dark {} button label too dim",
                accent.name()
            );

            let mixed = HallmarkTheme::resolve(ThemeMode::Mixed, accent, false);
            assert!(
                mixed
                    .tokens
                    .header_accent
                    .contrast_ratio(mixed.tokens.header_bg)
                    >= 5.11,
                "mixed {} header accent too dim",
                accent.name()
            );

            for system_dark in [false, true] {
                let hc = HallmarkTheme::resolve(ThemeMode::HighContrast, accent, system_dark);
                assert!(
                    hc.tokens.accent.contrast_ratio(hc.tokens.bg) >= 5.5,
                    "HC {} accent too dim",
                    accent.name()
                );
                assert!(hc.tokens.shadow.is_transparent());
                assert_eq!(hc.tokens.elevation_blur, 0.0);
            }
        }
    }

    #[test]
    fn accent_optimization_is_monotonic_on_light_and_dark_surfaces() {
        let base = Accent::UbuntuOrange.base_color();
        let light = [
            optimize_accent_color(base, c("#FAFAFA"), 3.0, false),
            optimize_accent_color(base, c("#FAFAFA"), 4.5, false),
            optimize_accent_color(base, c("#FAFAFA"), 6.0, false),
        ];
        assert!(light[0].contrast_ratio(c("#FAFAFA")) < light[1].contrast_ratio(c("#FAFAFA")));
        assert!(light[1].contrast_ratio(c("#FAFAFA")) < light[2].contrast_ratio(c("#FAFAFA")));
        let dark = [
            optimize_accent_color(base, c("#303030"), 3.0, true),
            optimize_accent_color(base, c("#303030"), 4.8, true),
            optimize_accent_color(base, c("#303030"), 6.0, true),
        ];
        assert!(dark[0].contrast_ratio(c("#303030")) < dark[1].contrast_ratio(c("#303030")));
        assert!(dark[1].contrast_ratio(c("#303030")) < dark[2].contrast_ratio(c("#303030")));
    }

    #[test]
    fn with_accent_preserves_variant_and_keeps_contrast_valid() {
        for mode in [
            ThemeMode::Light,
            ThemeMode::Dark,
            ThemeMode::Mixed,
            ThemeMode::HighContrast,
        ] {
            let theme = HallmarkTheme::resolve(mode, Accent::UbuntuOrange, true)
                .with_accent(Accent::Viridian);
            assert_eq!(theme.accent, Accent::Viridian);
            assert_eq!(theme.mode, mode);
            assert!(theme.contrast_violations().is_empty(), "{mode:?}");
        }
    }

    #[test]
    fn theme_color_parses_and_rejects_malformed_hex_with_clear_errors() {
        assert_eq!(
            "#E95420".parse::<ThemeColor>().unwrap(),
            ThemeColor::from_rgb(0xE9, 0x54, 0x20)
        );
        assert_eq!(
            ThemeColor::from_rgb(0xE9, 0x54, 0x20).to_string(),
            "#E95420"
        );
        assert_eq!(
            "#00000073".parse::<ThemeColor>().unwrap(),
            ThemeColor::from_rgba(0, 0, 0, 0x73)
        );
        assert_eq!(
            ThemeColor::from_rgba(0, 0, 0, 0x73).to_string(),
            "#00000073"
        );
        assert!(
            "E95420"
                .parse::<ThemeColor>()
                .unwrap_err()
                .contains("expected #RRGGBB")
        );
        assert!(
            "#ZZZZZZ"
                .parse::<ThemeColor>()
                .unwrap_err()
                .contains("non-hexadecimal")
        );
        assert!(
            "#FFF"
                .parse::<ThemeColor>()
                .unwrap_err()
                .contains("6 (RRGGBB)")
        );
        assert_eq!(
            ThemeColor::from_rune(ThemeColor::from_rgb(0xE9, 0x54, 0x20).to_rune()),
            ThemeColor::from_rgb(0xE9, 0x54, 0x20)
        );
    }

    #[test]
    fn detects_contrast_violations_in_custom_tokens() {
        let mut theme = HallmarkTheme::yaru_light();
        theme.tokens.text = theme.tokens.bg;
        let violations = theme.contrast_violations();
        assert!(!violations.is_empty());
        assert!(violations.iter().any(|v| v.pair == "text/bg"));
        assert!(violations[0].to_string().contains("minimum"));
    }

    #[test]
    fn serde_round_trips_themes_and_rejects_unknown_fields_and_bad_colors() {
        for theme in [
            HallmarkTheme::yaru_light(),
            HallmarkTheme::yaru_dark(),
            HallmarkTheme::yaru_mixed(),
            HallmarkTheme::yaru_high_contrast(false),
            HallmarkTheme::yaru_high_contrast(true),
        ] {
            let json = serde_json::to_string(&theme).unwrap();
            assert_eq!(serde_json::from_str::<HallmarkTheme>(&json).unwrap(), theme);
        }
        let override_ = ThemeOverride {
            mode: Some(ThemeMode::Dark),
            accent: Some(Accent::Blue),
            tokens: ThemeTokensOverride {
                bg: Some(c("#101010")),
                radius_md: Some(8.0),
                ..ThemeTokensOverride::default()
            },
        };
        let json = serde_json::to_string(&override_).unwrap();
        assert_eq!(
            serde_json::from_str::<ThemeOverride>(&json).unwrap(),
            override_
        );

        let unknown = r#"{"version":1,"mode":"dark","bogus":true}"#;
        assert!(
            serde_json::from_str::<HallmarkTheme>(unknown)
                .unwrap_err()
                .to_string()
                .contains("unknown field")
        );
        let bad_hex = r##"{"bg":"#ZZZZZZ"}"##;
        assert!(
            serde_json::from_str::<ThemeTokensOverride>(bad_hex)
                .unwrap_err()
                .to_string()
                .contains("non-hexadecimal")
        );
    }

    proptest! {
        #[test]
        fn theme_config_json_round_trips(config in config_strategy()) {
            let json = serde_json::to_string(&config).unwrap();
            let decoded: ThemeConfig = serde_json::from_str(&json).unwrap();
            prop_assert_eq!(decoded, config);
        }

        #[test]
        fn theme_override_json_round_trips(override_ in override_strategy()) {
            let json = serde_json::to_string(&override_).unwrap();
            let decoded: ThemeOverride = serde_json::from_str(&json).unwrap();
            prop_assert_eq!(decoded, override_);
        }

        #[test]
        fn resolved_hallmark_theme_json_round_trips(
            mode in mode_strategy(),
            accent in accent_strategy(),
            system_dark in any::<bool>(),
        ) {
            let theme = HallmarkTheme::resolve(mode, accent, system_dark);
            let json = serde_json::to_string(&theme).unwrap();
            let decoded: HallmarkTheme = serde_json::from_str(&json).unwrap();
            prop_assert!(decoded.contrast_violations().is_empty());
            prop_assert_eq!(decoded, theme);
        }
    }

    fn unique_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "hallmark-theme-unit-{}-{}-{}",
            std::process::id(),
            label,
            n
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".hallmark")).unwrap();
        dir
    }

    #[test]
    fn missing_and_corrupt_configs_recover_to_yaru_light() {
        let dir = unique_dir("recover");
        let global = dir.join(".hallmark/theme.json");
        for content in [
            None,
            Some("{not json"),
            Some(r#"{"version":1,"mode":"dark","unknown_field":42}"#),
            Some(r#"{"version":1,"mode":"dark","api_key":"sk-secret"}"#),
            Some(r#"{"version":1,"mode":"nope"}"#),
        ] {
            match content {
                Some(text) => fs::write(&global, text).unwrap(),
                None => {
                    let _ = fs::remove_file(&global);
                }
            }
            let state = ThemeState::from_paths(global.clone(), None);
            assert_eq!(state.theme(), HallmarkTheme::yaru_light());
            assert_eq!(state.mode(), ThemeMode::Light);
            assert_eq!(state.accent(), Accent::UbuntuOrange);
            if text_present(content) {
                assert!(state.config_error.is_some(), "expected recovery error");
            } else {
                assert!(state.config_error.is_none());
            }
        }
        let _ = fs::remove_dir_all(dir);
    }

    fn text_present(value: Option<&str>) -> bool {
        value.is_some()
    }

    #[test]
    fn global_and_per_repo_selections_persist_and_reset() {
        let dir = unique_dir("persist");
        let global = dir.join(".hallmark/theme.json");
        let repo = dir.join("repo");
        let repo_file = repo_config_path(&repo);
        fs::create_dir_all(&repo).unwrap();

        let mut state = ThemeState::from_paths(global.clone(), None);
        state.set_mode(ThemeMode::Dark);
        state.set_accent(Accent::Blue);
        assert_eq!(
            serde_json::from_str::<ThemeConfig>(&fs::read_to_string(&global).unwrap()).unwrap(),
            ThemeConfig {
                version: THEME_VERSION,
                mode: ThemeMode::Dark,
                accent: Accent::Blue,
                custom_theme: None,
                repos: BTreeMap::new(),
            }
        );
        assert!(!fs::read_to_string(&global).unwrap().contains("E95420")); // no color tokens or secrets in config

        state.set_repo_root(Some(&repo));
        assert_eq!(state.mode(), ThemeMode::Dark);
        assert_eq!(state.accent(), Accent::Blue);
        state.set_mode(ThemeMode::Mixed);
        state.set_accent(Accent::Sage);
        assert!(repo_file.is_file());

        let reloaded = ThemeState::from_paths(global.clone(), Some(repo.clone()));
        assert_eq!(reloaded.mode(), ThemeMode::Mixed);
        assert_eq!(reloaded.accent(), Accent::Sage);
        assert_eq!(
            reloaded.theme(),
            HallmarkTheme::resolve(ThemeMode::Mixed, Accent::Sage, reloaded.system_dark)
        );

        state.reset();
        assert!(!repo_file.is_file());
        assert_eq!(state.mode(), ThemeMode::Dark);
        assert_eq!(state.accent(), Accent::Blue);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn custom_theme_files_are_validated_and_fall_back_safely() {
        let dir = unique_dir("custom");
        let global = dir.join(".hallmark/theme.json");
        let custom = dir.join(".hallmark/custom.toml");
        fs::create_dir_all(custom.parent().unwrap()).unwrap();
        fs::write(
            &custom,
            "# Yaru-inspired custom theme\nmode = \"dark\"\naccent = \"olive\"\nbg = \"#222222\"\n[tokens]\nradius_md = 8.0\nfont_sans = { primary = \"Ubuntu\", fallbacks = [\"Inter\", \"sans-serif\"] }\n",
        )
        .unwrap();
        let mut state = ThemeState::from_paths(global.clone(), None);
        state.set_custom_theme(Some(&custom));
        assert!(state.custom_error.is_none(), "{:?}", state.custom_error);
        assert_eq!(state.theme().mode, ThemeMode::Dark);
        assert_eq!(state.theme().accent, Accent::Olive);
        assert_eq!(state.tokens().bg, c("#222222"));
        assert_eq!(state.tokens().radius_md, 8.0);
        assert_eq!(state.tokens().font_sans.primary, "Ubuntu");
        assert!(state.theme().contrast_violations().is_empty());

        let custom_json = dir.join(".hallmark/custom.json");
        fs::write(
            &custom_json,
            r##"{"mode":"light","tokens":{"bg":"#FAFAFA","focus_ring_width":3.0}}"##,
        )
        .unwrap();
        state.set_custom_theme(Some(&custom_json));
        assert!(state.custom_error.is_none());
        assert_eq!(state.theme().mode, ThemeMode::Light);
        assert_eq!(state.tokens().focus_ring_width, 3.0);

        for bad in [
            "bg = \"not-hex\"\n",
            "[tokens]\nunknown_token = 1\n",
            "bg = \"#FAFAFA\" # missing equals on next line\npassword = \"secret\"\n",
            "this is not toml\n",
        ] {
            fs::write(&custom, bad).unwrap();
            state.set_custom_theme(Some(&custom));
            assert!(state.custom_error.is_some(), "should reject {bad:?}");
            assert_eq!(
                state.theme(),
                HallmarkTheme::resolve(ThemeMode::Light, Accent::UbuntuOrange, state.system_dark)
            );
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn custom_theme_parses_nested_and_flat_toml_and_json() {
        let path = Path::new("custom.toml");
        let override_ = parse_custom_theme(
            "mode = \"high_contrast\"\n[tokens]\ntext = \"#000000\"\nbg = \"#FFFFFF\"\n",
            path,
        )
        .unwrap();
        assert_eq!(override_.mode, Some(ThemeMode::HighContrast));
        assert_eq!(override_.tokens.text, Some(c("#000000")));
        assert_eq!(override_.tokens.bg, Some(c("#FFFFFF")));

        let err = parse_custom_theme("[tokens]\nbg = \"#12\"\n", path).unwrap_err();
        assert!(err.to_string().contains("line 2"), "{err}");
        let err = parse_custom_theme("{\"tokens\":{\"bad_field\":1}}", Path::new("custom.json"))
            .unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn system_preference_env_detection_has_expected_precedence() {
        let mut values: BTreeMap<String, String> = BTreeMap::new();
        let detect = |values: &BTreeMap<String, String>| {
            system_dark_from_env(|key| values.get(key).cloned())
        };
        assert_eq!(detect(&values), None);
        values.insert("COLORFGBG".into(), "15;0".into());
        assert_eq!(detect(&values), Some(true));
        values.insert("COLORFGBG".into(), "0;15".into());
        assert_eq!(detect(&values), Some(false));
        values.insert("HALLMARK_COLOR_SCHEME".into(), "dark".into());
        assert_eq!(detect(&values), Some(true));
        values.insert("HALLMARK_SYSTEM_DARK".into(), "false".into());
        assert_eq!(detect(&values), Some(false));
    }

    #[test]
    fn system_mode_follows_gtk_accent_and_high_contrast() {
        let dir = unique_dir("gtk-system");
        let global = dir.join(".hallmark/theme.json");
        // No explicit accent: System mode should follow the desktop accent.
        fs::write(&global, r#"{"version":1,"mode":"system"}"#).unwrap();
        let mut state = ThemeState::from_paths(global, None);
        state.system_dark = false;
        state.os_pref.store(false, Ordering::Relaxed);
        *state.os_extra.lock().unwrap_or_else(|e| e.into_inner()) = (Some(Accent::Blue), false);
        state.refresh();
        assert_eq!(state.accent(), Accent::Blue);
        assert_eq!(state.effective_mode(), ThemeMode::Light);
        assert_eq!(
            state.tokens().accent,
            HallmarkTheme::resolve(ThemeMode::Light, Accent::Blue, false)
                .tokens
                .accent
        );

        // GTK High Contrast is followed live by the OS watcher.
        *state.os_extra.lock().unwrap_or_else(|e| e.into_inner()) = (Some(Accent::Purple), true);
        assert!(state.refresh_system_preference());
        assert_eq!(state.accent(), Accent::Purple);
        assert_eq!(state.effective_mode(), ThemeMode::HighContrast);
        assert!(state.tokens().is_high_contrast());

        // An explicit user accent keeps precedence over the GTK accent.
        state.set_accent(Accent::Sage);
        assert_eq!(state.accent(), Accent::Sage);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn system_mode_follows_os_preference_and_wakes_the_renderer() {
        let dir = unique_dir("waker");
        let global = dir.join(".hallmark/theme.json");
        fs::write(
            &global,
            r#"{"version":1,"mode":"system","accent":"ubuntu_orange"}"#,
        )
        .unwrap();
        let mut state = ThemeState::from_paths(global, None);
        assert_eq!(state.mode(), ThemeMode::System);
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        state.install_os_watcher(Arc::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        }));
        let before = state.generation();
        let original = state.system_dark;
        state.set_system_dark(!original);
        assert_eq!(
            state.effective_mode(),
            if !original {
                ThemeMode::Dark
            } else {
                ThemeMode::Light
            }
        );
        assert!(state.generation() > before);
        assert!(wakes.load(Ordering::Relaxed) >= 1);

        // Simulate the background watcher updating the shared atomic; &self readers see it live.
        state.os_pref.store(original, Ordering::Relaxed);
        assert_eq!(
            state.tokens().bg,
            if original { c("#303030") } else { c("#FAFAFA") }
        );
        assert!(state.refresh_system_preference());
        assert_eq!(state.system_dark, original);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn theme_commands_are_registered_without_chord_conflicts() {
        let mut registry = CommandRegistry::new(crate::shell::default_commands()).unwrap();
        register_commands(&mut registry).unwrap();
        for id in ["theme.cycle_mode", "theme.select_accent", "theme.reset"] {
            assert!(registry.get(id).is_some(), "missing command {id}");
        }
        for platform in [
            rune::KeyPlatform::Linux,
            rune::KeyPlatform::Mac,
            rune::KeyPlatform::Windows,
        ] {
            assert!(registry.conflicts(platform).is_empty(), "{platform:?}");
        }
        assert_eq!(
            registry.get("theme.cycle_mode").unwrap().chord.to_string(),
            "mod+shift+t"
        );
        assert_eq!(
            registry
                .get("theme.select_accent")
                .unwrap()
                .chord
                .to_string(),
            "alt+shift+a"
        );
        assert_eq!(
            registry.get("theme.reset").unwrap().chord.to_string(),
            "alt+shift+r"
        );
    }

    #[test]
    fn theme_manager_delegates_and_cycles_through_all_modes() {
        let dir = unique_dir("manager");
        let global = dir.join(".hallmark/theme.json");
        let mut manager = ThemeManager::with_paths(global, None);
        assert_eq!(manager.mode(), ThemeMode::Light);
        let mut seen = Vec::new();
        for _ in 0..ThemeMode::ALL.len() {
            seen.push(manager.cycle_mode());
        }
        assert_eq!(
            seen,
            vec![
                ThemeMode::Dark,
                ThemeMode::Mixed,
                ThemeMode::HighContrast,
                ThemeMode::System,
                ThemeMode::Light,
            ]
        );
        assert_eq!(manager.next_accent(), Accent::Bark);
        manager.reset();
        assert_eq!(manager.mode(), ThemeMode::Light);
        assert_eq!(manager.accent(), Accent::UbuntuOrange);
        let _ = fs::remove_dir_all(dir);
    }
}

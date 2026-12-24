//! Lightweight, allocation-bounded syntax highlighting for diff lines.
//!
//! Produces sorted, disjoint paint-only [`ColorSpan`]s over UTF-8 byte offsets, which Rune renders
//! with `.color_spans_shared(..)` on a `text` element. No file I/O or external lexer is involved,
//! so highlighting a virtualized window of diff rows stays cheap on every frame.

use std::rc::Rc;

use rune::{Color, ColorSpan};

use crate::word_diff::WordDiffPalette;

/// Yaru-inspired syntax and word-diff palettes defined in ADR 0007.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SyntaxVariant {
    YaruLight,
    YaruDark,
    YaruMixed,
    YaruHighContrast,
}

/// Paint-only `rune::Color` helper for ADR 0007 `#RRGGBB` hex token values.
pub(crate) fn hex_color(rgb: u32) -> Color {
    Color::srgb(rgb)
}

/// WCAG 2.x relative luminance of a Rune `Color` (linear sRGB with straight alpha).
pub fn relative_luminance(color: Color) -> f32 {
    let alpha = color.a.clamp(0.0, 1.0);
    let r = color.r * alpha;
    let g = color.g * alpha;
    let b = color.b * alpha;
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// WCAG 2.x contrast ratio between `foreground` (composited over `background`) and `background`.
pub fn contrast_ratio(foreground: Color, background: Color) -> f32 {
    let alpha = foreground.a.clamp(0.0, 1.0);
    let fg = relative_luminance(foreground) + (1.0 - alpha) * relative_luminance(background);
    let bg = relative_luminance(background);
    (fg.max(bg) + 0.05) / (fg.min(bg) + 0.05)
}

/// ADR 0007 `ThemeTokens` subset required to derive [`SyntaxTheme`] at paint time.
///
/// When `crate::theme::ThemeTokens` lands in #138, implement this trait for it by forwarding
/// each field's `ThemeColor::to_rune()`; [`SyntaxTheme::from_tokens`] and
/// [`SyntaxTheme::from_tokens_for_variant`] then require no palette duplication in the caller.
/// Field names match `ThemeTokens` exactly.
pub trait ThemeSyntaxTokens {
    fn bg(&self) -> Color;
    fn card(&self) -> Color;
    fn syntax_keyword(&self) -> Color;
    fn syntax_string(&self) -> Color;
    fn syntax_comment(&self) -> Color;
    fn syntax_number(&self) -> Color;
    fn syntax_type(&self) -> Color;
    fn syntax_function(&self) -> Color;
    fn syntax_attribute(&self) -> Color;
    fn syntax_punctuation(&self) -> Color;
    fn diff_add_bg(&self) -> Color;
    fn diff_add_text(&self) -> Color;
    fn diff_add_word_bg(&self) -> Color;
    fn diff_remove_bg(&self) -> Color;
    fn diff_remove_text(&self) -> Color;
    fn diff_remove_word_bg(&self) -> Color;
    fn diff_context_bg(&self) -> Color;
    fn diff_context_text(&self) -> Color;
    fn diff_hunk_header_bg(&self) -> Color;
    fn diff_hunk_header_text(&self) -> Color;
}

/// Palette used for syntax tokens and word-level diff highlights.
///
/// The original `keyword` / `string` / `comment` / `number` / `type_name` / `attribute` /
/// `punctuation` fields are preserved for backwards compatibility with `diff_view.rs` and
/// `huge_diff.rs`; `function` corresponds to `ThemeTokens::syntax_function`, and `word_diff`
/// carries the semantic `ThemeTokens::diff_*` colors for word highlights and hunk headers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SyntaxTheme {
    pub keyword: Color,
    pub string: Color,
    pub comment: Color,
    pub number: Color,
    pub type_name: Color,
    pub function: Color,
    pub attribute: Color,
    pub punctuation: Color,
    pub word_diff: WordDiffPalette,
    /// Content surfaces the syntax tokens are painted over (for contrast enforcement).
    pub surface_bg: Color,
    pub surface_card: Color,
    /// Minimum WCAG contrast ratio enforced for every token in this variant.
    pub min_contrast: f32,
}

impl SyntaxTheme {
    /// Yaru Light syntax and diff palette: ≥4.51:1 on `#FAFAFA` / `#FFFFFF`.
    pub fn yaru_light() -> Self {
        Self {
            keyword: hex_color(0x77216F),
            string: hex_color(0x1B5E20),
            comment: hex_color(0x5F5A66),
            number: hex_color(0xC8481C),
            type_name: hex_color(0x00695C),
            function: hex_color(0x0057B8),
            attribute: hex_color(0x8D4600),
            punctuation: hex_color(0x4B5563),
            word_diff: WordDiffPalette::yaru_light(),
            surface_bg: hex_color(0xFAFAFA),
            surface_card: hex_color(0xFFFFFF),
            min_contrast: 4.51,
        }
    }

    /// Yaru Dark syntax and diff palette: ≥4.8:1 on `#303030` (and ≥4.5 on `#383838`).
    pub fn yaru_dark() -> Self {
        Self {
            keyword: hex_color(0xD3A2CE),
            string: hex_color(0xA8E6B8),
            comment: hex_color(0xBDBDBD),
            number: hex_color(0xF3936F),
            type_name: hex_color(0x6FD3C7),
            function: hex_color(0x8DC4FF),
            attribute: hex_color(0xE8B86D),
            punctuation: hex_color(0xA9B7C6),
            word_diff: WordDiffPalette::yaru_dark(),
            surface_bg: hex_color(0x303030),
            surface_card: hex_color(0x383838),
            min_contrast: 4.8,
        }
    }

    /// Yaru Mixed syntax and diff palette: Light content tokens with an Aubergine hunk header.
    pub fn yaru_mixed() -> Self {
        Self {
            word_diff: WordDiffPalette::yaru_mixed(),
            ..Self::yaru_light()
        }
    }

    /// Yaru High Contrast syntax and diff palette: ≥5.5:1 opaque tokens on `#FFFFFF`.
    pub fn yaru_high_contrast() -> Self {
        Self {
            keyword: hex_color(0x5E2750),
            string: hex_color(0x0B4F1E),
            comment: hex_color(0x333333),
            number: hex_color(0xB64219),
            type_name: hex_color(0x00524C),
            function: hex_color(0x003E8A),
            attribute: hex_color(0x7A3B00),
            punctuation: hex_color(0x3C4654),
            word_diff: WordDiffPalette::yaru_high_contrast(),
            surface_bg: hex_color(0xFFFFFF),
            surface_card: hex_color(0xFFFFFF),
            min_contrast: 5.5,
        }
    }

    pub fn for_variant(variant: SyntaxVariant) -> Self {
        match variant {
            SyntaxVariant::YaruLight => Self::yaru_light(),
            SyntaxVariant::YaruDark => Self::yaru_dark(),
            SyntaxVariant::YaruMixed => Self::yaru_mixed(),
            SyntaxVariant::YaruHighContrast => Self::yaru_high_contrast(),
        }
    }

    /// Derives a `SyntaxTheme` (including word-diff and hunk-header colors) from `ThemeTokens`
    /// at paint time, with the WCAG AA minimum contrast target.
    pub fn from_tokens<T: ThemeSyntaxTokens + ?Sized>(tokens: &T) -> Self {
        Self::from_tokens_for_variant(tokens, SyntaxVariant::YaruLight)
    }

    /// Derives a `SyntaxTheme` from `ThemeTokens` with the contrast target of `variant`.
    pub fn from_tokens_for_variant<T: ThemeSyntaxTokens + ?Sized>(
        tokens: &T,
        variant: SyntaxVariant,
    ) -> Self {
        Self {
            keyword: tokens.syntax_keyword(),
            string: tokens.syntax_string(),
            comment: tokens.syntax_comment(),
            number: tokens.syntax_number(),
            type_name: tokens.syntax_type(),
            function: tokens.syntax_function(),
            attribute: tokens.syntax_attribute(),
            punctuation: tokens.syntax_punctuation(),
            word_diff: WordDiffPalette {
                diff_add_bg: tokens.diff_add_bg(),
                diff_add_text: tokens.diff_add_text(),
                diff_add_word_bg: tokens.diff_add_word_bg(),
                diff_remove_bg: tokens.diff_remove_bg(),
                diff_remove_text: tokens.diff_remove_text(),
                diff_remove_word_bg: tokens.diff_remove_word_bg(),
                diff_context_bg: tokens.diff_context_bg(),
                diff_context_text: tokens.diff_context_text(),
                diff_hunk_header_bg: tokens.diff_hunk_header_bg(),
                diff_hunk_header_text: tokens.diff_hunk_header_text(),
            },
            surface_bg: tokens.bg(),
            surface_card: tokens.card(),
            min_contrast: match variant {
                SyntaxVariant::YaruLight | SyntaxVariant::YaruMixed => 4.51,
                SyntaxVariant::YaruDark => 4.8,
                SyntaxVariant::YaruHighContrast => 5.5,
            },
        }
    }

    /// Maps a syntax color from `from` onto the corresponding field in `self`, preserving
    /// unknown colors unchanged. Used to repaint cached spans on a live theme switch.
    #[must_use]
    pub fn remap_color(&self, from: &Self, color: Color) -> Color {
        for ((_, old), (_, new)) in from.syntax_tokens().iter().zip(self.syntax_tokens()) {
            if *old == color {
                return *new;
            }
        }
        color
    }

    /// Every syntax color field together with its ADR `ThemeTokens` name.
    pub fn syntax_tokens(&self) -> [(&'static str, Color); 8] {
        [
            ("syntax_keyword", self.keyword),
            ("syntax_string", self.string),
            ("syntax_comment", self.comment),
            ("syntax_number", self.number),
            ("syntax_type", self.type_name),
            ("syntax_function", self.function),
            ("syntax_attribute", self.attribute),
            ("syntax_punctuation", self.punctuation),
        ]
    }

    /// Named contrast violations over every syntax token against both content surfaces and
    /// every word-diff / hunk-header pair.
    pub fn contrast_violations(&self) -> Vec<&'static str> {
        let mut violations = Vec::new();
        for (name, color) in self.syntax_tokens() {
            if contrast_ratio(color, self.surface_bg) < self.min_contrast
                || contrast_ratio(color, self.surface_card) < self.min_contrast
            {
                violations.push(name);
            }
        }
        violations.extend(self.word_diff.contrast_violations(self.min_contrast));
        violations
    }
}

impl Default for SyntaxTheme {
    fn default() -> Self {
        // Current shell/diff views still paint Rune's dark palette until #138 switches the
        // window surfaces to Yaru Light; default to the dark Yaru palette for legibility today.
        Self::yaru_dark()
    }
}

/// Maps a repo-relative path to a language tag used by [`highlight_line`].
pub fn language_for_path(path: &str) -> &'static str {
    let ext = path.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    match ext {
        "rs" => "rust",
        "py" => "python",
        "toml" => "toml",
        "json" => "json",
        "md" | "markdown" => "markdown",
        "js" | "mjs" | "cjs" | "ts" | "tsx" | "jsx" => "javascript",
        "sh" | "bash" | "zsh" => "shell",
        "yml" | "yaml" => "yaml",
        "c" | "h" | "cpp" | "hpp" | "go" | "java" | "cs" => "c",
        "sql" => "sql",
        "rb" => "ruby",
        _ => "plain",
    }
}

fn comment_marker(lang: &str) -> Option<&'static str> {
    match lang {
        "rust" | "javascript" | "c" | "go" | "java" | "cs" => Some("//"),
        "python" | "toml" | "shell" | "yaml" | "ruby" => Some("#"),
        "sql" => Some("--"),
        _ => None,
    }
}

fn is_keyword(lang: &str, word: &str) -> bool {
    const COMMON: &[&str] = &[
        "if", "else", "for", "while", "return", "break", "continue", "true", "false", "null",
        "None", "Some", "Ok", "Err", "self", "Self", "in", "match", "switch", "case", "default",
    ];
    const RUST: &[&str] = &[
        "fn", "let", "mut", "pub", "struct", "enum", "impl", "trait", "use", "mod", "const",
        "static", "type", "where", "async", "await", "move", "ref", "dyn", "unsafe", "crate",
        "super", "as", "loop", "yield",
    ];
    const PYTHON: &[&str] = &[
        "def", "class", "import", "from", "as", "with", "try", "except", "finally", "raise",
        "pass", "lambda", "and", "or", "not", "is", "del", "global",
    ];
    const JS: &[&str] = &[
        "function",
        "const",
        "var",
        "class",
        "import",
        "export",
        "from",
        "new",
        "throw",
        "try",
        "catch",
        "finally",
        "extends",
        "interface",
        "typeof",
        "instanceof",
        "void",
        "delete",
    ];
    const SHELL: &[&str] = &[
        "if", "then", "fi", "for", "do", "done", "case", "esac", "function", "local", "export",
    ];

    COMMON.contains(&word)
        || match lang {
            "rust" => RUST.contains(&word),
            "python" => PYTHON.contains(&word),
            "javascript" => JS.contains(&word),
            "shell" => SHELL.contains(&word),
            _ => false,
        }
}

fn is_ident_start(ch: char) -> bool {
    ch == '_' || ch.is_ascii_alphabetic()
}

fn is_ident_continue(ch: char) -> bool {
    ch == '_' || ch.is_ascii_alphanumeric()
}

/// Highlights one line of `lang` into paint-only colour spans over UTF-8 byte ranges.
/// Repaints cached [`ColorSpan`]s from one [`SyntaxTheme`] to another without rebuilding rows.
#[must_use]
pub fn remap_spans(
    spans: &Rc<[ColorSpan]>,
    from: &SyntaxTheme,
    to: &SyntaxTheme,
) -> Rc<[ColorSpan]> {
    if from == to || spans.is_empty() {
        return Rc::clone(spans);
    }
    Rc::from(
        spans
            .iter()
            .map(|span| {
                ColorSpan::new(span.start, span.end, to.remap_color(from, span.color))
            })
            .collect::<Vec<_>>(),
    )
}

pub fn highlight_line(line: &str, lang: &str, theme: &SyntaxTheme) -> Rc<[ColorSpan]> {
    if lang == "plain" || line.is_empty() {
        return Rc::from([]);
    }
    let bytes = line.as_bytes();
    let mut spans: Vec<ColorSpan> = Vec::new();
    let mut i = 0;
    let marker = comment_marker(lang);
    while i < bytes.len() {
        let ch = line[i..].chars().next().unwrap_or('\0');
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        let start = i;
        let color = if let Some(m) = marker
            && bytes[i..].starts_with(m.as_bytes())
        {
            i = bytes.len();
            Some(theme.comment)
        } else if lang == "rust" && ch == '#' && bytes.get(i + 1) == Some(&b'[') {
            i += 1;
            while i < bytes.len() && bytes[i] != b']' {
                i += 1;
            }
            i = (i + 1).min(bytes.len());
            Some(theme.attribute)
        } else if matches!(ch, '"' | '\'' | '`') {
            let quote = ch as u8;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == quote {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            Some(theme.string)
        } else if ch.is_ascii_digit() {
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            Some(theme.number)
        } else if is_ident_start(ch) {
            while i < bytes.len() && is_ident_continue(bytes[i] as char) {
                i += 1;
            }
            let word = &line[start..i];
            if is_keyword(lang, word) {
                Some(theme.keyword)
            } else if word.starts_with(|c: char| c.is_ascii_uppercase()) {
                Some(theme.type_name)
            } else if bytes[i..]
                .iter()
                .find(|b| !b.is_ascii_whitespace())
                .is_some_and(|b| *b == b'(')
            {
                Some(theme.function)
            } else {
                None
            }
        } else {
            i += ch.len_utf8();
            Some(theme.punctuation)
        };
        if let Some(color) = color
            && i > start
        {
            spans.push(ColorSpan::new(
                start.min(u32::MAX as usize) as u32,
                i.min(u32::MAX as usize) as u32,
                color,
            ));
        }
    }
    Rc::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_extensions_to_languages() {
        assert_eq!(language_for_path("src/repo.rs"), "rust");
        assert_eq!(language_for_path("Cargo.toml"), "toml");
        assert_eq!(language_for_path("README.md"), "markdown");
        assert_eq!(language_for_path("LICENSE"), "plain");
    }

    #[test]
    fn produces_sorted_disjoint_utf8_spans() {
        let theme = SyntaxTheme::default();
        let line = "    pub fn café() -> Result<(), Error> { // ok \"text\"\n";
        let spans = highlight_line(line, "rust", &theme);
        assert!(!spans.is_empty());
        for w in spans.windows(2) {
            assert!(w[0].end <= w[1].start, "spans must be sorted and disjoint");
        }
        for span in spans.iter() {
            let (a, b) = (span.start as usize, span.end as usize);
            assert!(line.is_char_boundary(a) && line.is_char_boundary(b));
        }
        assert!(
            spans
                .iter()
                .any(|s| &line[s.start as usize..s.end as usize] == "pub")
        );
        assert!(
            spans
                .iter()
                .any(|s| &line[s.start as usize..s.end as usize] == "Result")
        );
    }

    #[test]
    fn every_syntax_token_is_defined_and_meets_contrast_targets() {
        let cases = [
            (SyntaxVariant::YaruLight, 4.51_f32),
            (SyntaxVariant::YaruDark, 4.8),
            (SyntaxVariant::YaruMixed, 4.51),
            (SyntaxVariant::YaruHighContrast, 5.5),
        ];
        for (variant, target) in cases {
            let theme = SyntaxTheme::for_variant(variant);
            let tokens = theme.syntax_tokens();
            assert_eq!(tokens.len(), 8, "all ADR syntax_* fields must be defined");
            for (name, color) in tokens {
                assert_eq!(color.a, 1.0, "{variant:?} {name} must be opaque");
                assert_ne!(
                    color,
                    Color::TRANSPARENT,
                    "{variant:?} {name} must be defined"
                );
                assert!(
                    contrast_ratio(color, theme.surface_bg) >= target,
                    "{variant:?} {name} vs bg: {:.2} < {target}",
                    contrast_ratio(color, theme.surface_bg)
                );
                assert!(
                    contrast_ratio(color, theme.surface_card) >= target,
                    "{variant:?} {name} vs card: {:.2} < {target}",
                    contrast_ratio(color, theme.surface_card)
                );
            }
            // Distinct hues/colors for semantic categories keep tokens recognizable.
            for (i, (a_name, a)) in tokens.iter().enumerate() {
                for (b_name, b) in tokens[i + 1..].iter() {
                    assert_ne!(
                        a, b,
                        "{variant:?} {a_name} and {b_name} should have distinct colors"
                    );
                }
            }
            assert!(
                theme.contrast_violations().is_empty(),
                "{variant:?} violations: {:?}",
                theme.contrast_violations()
            );
        }
    }

    #[test]
    fn default_theme_is_a_contrast_checked_yaru_variant() {
        let theme = SyntaxTheme::default();
        assert!(theme.contrast_violations().is_empty());
    }

    #[test]
    fn highlight_line_emits_function_and_all_token_colors() {
        let theme = SyntaxTheme::yaru_light();
        let line = r#"// note
#[cfg(test)]
fn render(value: u32) -> String { let s = "hi"; 42 }
"#;
        let mut painted: Vec<(&str, Color)> = Vec::new();
        for line in line.lines() {
            let spans = highlight_line(line, "rust", &theme);
            painted.extend(
                spans
                    .iter()
                    .map(|s| (&line[s.start as usize..s.end as usize], s.color)),
            );
        }
        for (name, color) in theme.syntax_tokens() {
            assert!(
                painted.iter().any(|&(_, c)| c == color),
                "{name} should be used by highlight_line"
            );
        }
        assert!(painted.contains(&("render", theme.function)));
        assert!(painted.contains(&("String", theme.type_name)));
    }

    /// Mirrors how `crate::theme::ThemeTokens` (ADR 0007) will implement [`ThemeSyntaxTokens`]
    /// in #138 by forwarding each `ThemeColor::to_rune()` field.
    struct TokenView(SyntaxTheme);

    impl ThemeSyntaxTokens for TokenView {
        fn bg(&self) -> Color {
            self.0.surface_bg
        }
        fn card(&self) -> Color {
            self.0.surface_card
        }
        fn syntax_keyword(&self) -> Color {
            self.0.keyword
        }
        fn syntax_string(&self) -> Color {
            self.0.string
        }
        fn syntax_comment(&self) -> Color {
            self.0.comment
        }
        fn syntax_number(&self) -> Color {
            self.0.number
        }
        fn syntax_type(&self) -> Color {
            self.0.type_name
        }
        fn syntax_function(&self) -> Color {
            self.0.function
        }
        fn syntax_attribute(&self) -> Color {
            self.0.attribute
        }
        fn syntax_punctuation(&self) -> Color {
            self.0.punctuation
        }
        fn diff_add_bg(&self) -> Color {
            self.0.word_diff.diff_add_bg
        }
        fn diff_add_text(&self) -> Color {
            self.0.word_diff.diff_add_text
        }
        fn diff_add_word_bg(&self) -> Color {
            self.0.word_diff.diff_add_word_bg
        }
        fn diff_remove_bg(&self) -> Color {
            self.0.word_diff.diff_remove_bg
        }
        fn diff_remove_text(&self) -> Color {
            self.0.word_diff.diff_remove_text
        }
        fn diff_remove_word_bg(&self) -> Color {
            self.0.word_diff.diff_remove_word_bg
        }
        fn diff_context_bg(&self) -> Color {
            self.0.word_diff.diff_context_bg
        }
        fn diff_context_text(&self) -> Color {
            self.0.word_diff.diff_context_text
        }
        fn diff_hunk_header_bg(&self) -> Color {
            self.0.word_diff.diff_hunk_header_bg
        }
        fn diff_hunk_header_text(&self) -> Color {
            self.0.word_diff.diff_hunk_header_text
        }
    }

    #[test]
    fn derives_theme_from_theme_tokens() {
        for variant in [
            SyntaxVariant::YaruLight,
            SyntaxVariant::YaruDark,
            SyntaxVariant::YaruMixed,
            SyntaxVariant::YaruHighContrast,
        ] {
            let expected = SyntaxTheme::for_variant(variant);
            let derived = SyntaxTheme::from_tokens_for_variant(&TokenView(expected), variant);
            assert_eq!(derived, expected, "{variant:?} round-trip");
            assert!(derived.contrast_violations().is_empty());
            assert_eq!(
                SyntaxTheme::from_tokens(&TokenView(expected)).min_contrast,
                4.51
            );
        }
    }
}

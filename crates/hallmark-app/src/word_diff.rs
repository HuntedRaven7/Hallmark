//! Word-level diff of two lines, returning UTF-8 byte ranges for highlighted changes.
//!
//! Tokens are words (alphanumeric/underscore), whitespace runs, or punctuation. An LCS over
//! token strings finds unchanged spans; everything else is highlighted on the respective side.
//! Inputs longer than [`MAX_TOKENS`] are trimmed by common prefix/suffix and the remainder is
//! marked changed, so rendering a huge line stays bounded.

use std::ops::Range;

use rune::{Color, TextHighlight};

use crate::syntax::{SyntaxVariant, contrast_ratio, hex_color};

const MAX_TOKENS: usize = 400;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenKind {
    Word,
    Space,
    Punct,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Token<'a> {
    text: &'a str,
    range: Range<usize>,
    kind: TokenKind,
}

fn tokenize(line: &str) -> Vec<Token<'_>> {
    let mut tokens = Vec::new();
    let mut iter = line.char_indices().peekable();
    while let Some((start, ch)) = iter.next() {
        let kind = if ch.is_alphanumeric() || ch == '_' {
            TokenKind::Word
        } else if ch.is_whitespace() {
            TokenKind::Space
        } else {
            TokenKind::Punct
        };
        let mut end = start + ch.len_utf8();
        while let Some(&(next_start, next)) = iter.peek() {
            let next_kind = if next.is_alphanumeric() || next == '_' {
                TokenKind::Word
            } else if next.is_whitespace() {
                TokenKind::Space
            } else {
                TokenKind::Punct
            };
            if next_kind != kind {
                break;
            }
            end = next_start + next.len_utf8();
            iter.next();
        }
        tokens.push(Token {
            text: &line[start..end],
            range: start..end,
            kind,
        });
    }
    tokens
}

fn merge_ranges(ranges: &mut Vec<Range<usize>>) {
    ranges.sort_by_key(|r| (r.start, r.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges.drain(..) {
        if range.is_empty() {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    *ranges = merged;
}

/// Returns changed byte ranges on the old and new side of a line pair.
///
/// `ignore_whitespace` suppresses ranges consisting solely of whitespace tokens (used when the
/// diff viewer's whitespace toggle is off).
pub fn word_changes(
    old: &str,
    new: &str,
    ignore_whitespace: bool,
) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let old_tokens = tokenize(old);
    let new_tokens = tokenize(new);
    let mut old_changed = Vec::new();
    let mut new_changed = Vec::new();

    if old_tokens.len() > MAX_TOKENS || new_tokens.len() > MAX_TOKENS {
        // Bound the DP: common prefix/suffix, mark the middle on both sides.
        let mut prefix = 0;
        while prefix < old_tokens.len()
            && prefix < new_tokens.len()
            && old_tokens[prefix].text == new_tokens[prefix].text
        {
            prefix += 1;
        }
        let mut old_suffix = old_tokens.len();
        let mut new_suffix = new_tokens.len();
        while old_suffix > prefix
            && new_suffix > prefix
            && old_tokens[old_suffix - 1].text == new_tokens[new_suffix - 1].text
        {
            old_suffix -= 1;
            new_suffix -= 1;
        }
        for token in &old_tokens[prefix..old_suffix] {
            old_changed.push(token.range.clone());
        }
        for token in &new_tokens[prefix..new_suffix] {
            new_changed.push(token.range.clone());
        }
    } else {
        let (_len, ops) = lcs_ops(&old_tokens, &new_tokens);
        for op in ops {
            match op {
                Op::Equal => {}
                Op::Delete(i) => old_changed.push(old_tokens[i].range.clone()),
                Op::Insert(j) => new_changed.push(new_tokens[j].range.clone()),
            }
        }
    }

    if ignore_whitespace {
        let strip_ws = |ranges: Vec<Range<usize>>, tokens: &[Token<'_>]| -> Vec<Range<usize>> {
            ranges
                .into_iter()
                .filter(|range| {
                    tokens.iter().any(|t| {
                        t.kind != TokenKind::Space
                            && t.range.start >= range.start
                            && t.range.end <= range.end
                    })
                })
                .collect()
        };
        old_changed = strip_ws(old_changed, &old_tokens);
        new_changed = strip_ws(new_changed, &new_tokens);
    }

    merge_ranges(&mut old_changed);
    merge_ranges(&mut new_changed);
    (old_changed, new_changed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Equal,
    Delete(usize),
    Insert(usize),
}

fn lcs_ops(old: &[Token<'_>], new: &[Token<'_>]) -> (usize, Vec<Op>) {
    let n = old.len();
    let m = new.len();
    let mut dp = vec![0_u32; (n + 1) * (m + 1)];
    let idx = |i: usize, j: usize| i * (m + 1) + j;
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[idx(i, j)] = if old[i].text == new[j].text {
                dp[idx(i + 1, j + 1)] + 1
            } else {
                dp[idx(i + 1, j)].max(dp[idx(i, j + 1)])
            };
        }
    }
    let mut ops = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if old[i].text == new[j].text {
            ops.push(Op::Equal);
            i += 1;
            j += 1;
        } else if dp[idx(i + 1, j)] >= dp[idx(i, j + 1)] {
            ops.push(Op::Delete(i));
            i += 1;
        } else {
            ops.push(Op::Insert(j));
            j += 1;
        }
    }
    while i < n {
        ops.push(Op::Delete(i));
        i += 1;
    }
    while j < m {
        ops.push(Op::Insert(j));
        j += 1;
    }
    (dp[0] as usize, ops)
}

/// Semantic word-diff and hunk-header palette derived from ADR 0007 `ThemeTokens::diff_*`.
///
/// Word highlights are opaque, contrast-checked fills paired with explicit semantic text colors
/// (via [`TextHighlight::color`]) so added and removed spans stay distinguishable without relying
/// on hue alone: the row sign (`+` / `-`), the side of the diff, and a distinct fill step from the
/// row background remain in every variant, including High Contrast and colorblind-safe modes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WordDiffPalette {
    pub diff_add_bg: Color,
    pub diff_add_text: Color,
    pub diff_add_word_bg: Color,
    pub diff_remove_bg: Color,
    pub diff_remove_text: Color,
    pub diff_remove_word_bg: Color,
    pub diff_context_bg: Color,
    pub diff_context_text: Color,
    pub diff_hunk_header_bg: Color,
    pub diff_hunk_header_text: Color,
}

impl WordDiffPalette {
    /// Yaru Light diff tokens (ADR 0007 representative values plus contrast-checked word fills).
    pub fn yaru_light() -> Self {
        Self {
            diff_add_bg: hex_color(0xE6F4EA),
            diff_add_text: hex_color(0x1B5E20),
            diff_add_word_bg: hex_color(0xA8DDB5),
            diff_remove_bg: hex_color(0xFCE8E6),
            diff_remove_text: hex_color(0xA50E0E),
            diff_remove_word_bg: hex_color(0xF3B8B4),
            diff_context_bg: hex_color(0xFAFAFA),
            diff_context_text: hex_color(0x333333),
            diff_hunk_header_bg: hex_color(0xF3E8F1),
            diff_hunk_header_text: hex_color(0x5E2750),
        }
    }

    /// Yaru Dark diff tokens.
    pub fn yaru_dark() -> Self {
        Self {
            diff_add_bg: hex_color(0x1E3A24),
            diff_add_text: hex_color(0xA8E6B8),
            diff_add_word_bg: hex_color(0x275A34),
            diff_remove_bg: hex_color(0x452022),
            diff_remove_text: hex_color(0xF5B7B1),
            diff_remove_word_bg: hex_color(0x7A3438),
            diff_context_bg: hex_color(0x303030),
            diff_context_text: hex_color(0xFAFAFA),
            diff_hunk_header_bg: hex_color(0x3E243A),
            diff_hunk_header_text: hex_color(0xE8C7E3),
        }
    }

    /// Yaru Mixed diff tokens: light content tokens with an Aubergine hunk header echoing the
    /// `#2C001E` Mixed headerbar.
    pub fn yaru_mixed() -> Self {
        Self {
            diff_hunk_header_bg: hex_color(0x2C001E),
            diff_hunk_header_text: hex_color(0xFAFAFA),
            ..Self::yaru_light()
        }
    }

    /// Yaru High Contrast diff tokens: opaque fills, strong foregrounds, no alpha tints.
    pub fn yaru_high_contrast() -> Self {
        Self {
            diff_add_bg: hex_color(0xD6F5DD),
            diff_add_text: hex_color(0x003B12),
            diff_add_word_bg: hex_color(0x8ADBA1),
            diff_remove_bg: hex_color(0xFFDCD9),
            diff_remove_text: hex_color(0x6E0000),
            diff_remove_word_bg: hex_color(0xFF9F96),
            diff_context_bg: hex_color(0xFFFFFF),
            diff_context_text: hex_color(0x000000),
            diff_hunk_header_bg: hex_color(0x000000),
            diff_hunk_header_text: hex_color(0xFFFFFF),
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

    /// Semantic `(foreground, background)` pair for a diff line row.
    pub fn line_colors(&self, sign: char) -> (Color, Color) {
        match sign {
            '+' => (self.diff_add_text, self.diff_add_bg),
            '-' => (self.diff_remove_text, self.diff_remove_bg),
            _ => (self.diff_context_text, self.diff_context_bg),
        }
    }

    /// Opaque word-diff highlight fill for a diff line sign, or transparent for context lines.
    pub fn word_highlight_color(&self, sign: char) -> Color {
        match sign {
            '+' => self.diff_add_word_bg,
            '-' => self.diff_remove_word_bg,
            _ => Color::TRANSPARENT,
        }
    }

    /// Semantic `(foreground, background)` pair for hunk headers.
    pub fn hunk_header_colors(&self) -> (Color, Color) {
        (self.diff_hunk_header_text, self.diff_hunk_header_bg)
    }

    /// Builds semantic `TextHighlight`s for changed byte ranges on an added or removed line.
    ///
    /// Context lines produce no highlight: [`word_changes`] already reports only changed ranges.
    pub fn word_highlights(&self, ranges: &[Range<usize>], sign: char) -> Vec<TextHighlight> {
        let (text, word_bg) = match sign {
            '+' => (self.diff_add_text, self.diff_add_word_bg),
            '-' => (self.diff_remove_text, self.diff_remove_word_bg),
            _ => return Vec::new(),
        };
        ranges
            .iter()
            .map(|range| TextHighlight::new(range.clone(), word_bg).color(text))
            .collect()
    }

    /// Word highlights with a non-color outline ring in addition to the opaque fill step and
    /// semantic foreground, so added/removed spans remain distinguishable in High Contrast and
    /// colorblind modes even without hue perception (#140).
    pub fn word_highlights_cued(&self, ranges: &[Range<usize>], sign: char) -> Vec<TextHighlight> {
        let (text, ring_color) = match sign {
            '+' => (self.diff_add_text, self.diff_add_text),
            '-' => (self.diff_remove_text, self.diff_remove_text),
            _ => return Vec::new(),
        };
        ranges
            .iter()
            .map(|range| {
                TextHighlight::new(range.clone(), self.word_highlight_color(sign))
                    .color(text)
                    .ring(ring_color, 1.0)
            })
            .collect()
    }

    /// Named contrast violations for every foreground/background pair in this palette.
    pub fn contrast_violations(&self, min_ratio: f32) -> Vec<&'static str> {
        let mut violations = Vec::new();
        let mut check = |name: &'static str, fg: Color, bg: Color| {
            if contrast_ratio(fg, bg) < min_ratio {
                violations.push(name);
            }
        };
        check("diff_add_text", self.diff_add_text, self.diff_add_bg);
        check(
            "diff_add_text_on_word_bg",
            self.diff_add_text,
            self.diff_add_word_bg,
        );
        check(
            "diff_remove_text",
            self.diff_remove_text,
            self.diff_remove_bg,
        );
        check(
            "diff_remove_text_on_word_bg",
            self.diff_remove_text,
            self.diff_remove_word_bg,
        );
        check(
            "diff_context_text",
            self.diff_context_text,
            self.diff_context_bg,
        );
        check(
            "diff_hunk_header_text",
            self.diff_hunk_header_text,
            self.diff_hunk_header_bg,
        );
        violations
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlights_only_changed_words() {
        let (old, new) = word_changes("let value = 1;", "let value = 2;", false);
        assert_eq!(old, vec![12..13]);
        assert_eq!(new, vec![12..13]);
    }

    #[test]
    fn whitespace_only_changes_are_optional() {
        let (old, new) = word_changes("let  x = 1;", "let x = 1;", false);
        assert!(!old.is_empty() || !new.is_empty());
        let (old, new) = word_changes("let  x = 1;", "let x = 1;", true);
        assert!(old.is_empty() && new.is_empty());
    }

    #[test]
    fn handles_utf8_and_long_lines() {
        let (old, new) = word_changes("café 🍎", "café 🍏", false);
        assert!(
            old.iter()
                .all(|r| "café 🍎".is_char_boundary(r.start) && "café 🍎".is_char_boundary(r.end))
        );
        assert!(
            new.iter()
                .all(|r| "café 🍏".is_char_boundary(r.start) && "café 🍏".is_char_boundary(r.end))
        );
        let long_old = "word ".repeat(500);
        let long_new = format!("{long_old}changed");
        let (_, new_ranges) = word_changes(&long_old, &long_new, false);
        assert_eq!(new_ranges, vec![long_old.len()..long_new.len()]);
    }

    #[test]
    fn word_diff_palettes_meet_contrast_targets_in_every_variant() {
        for (variant, min_ratio) in [
            (SyntaxVariant::YaruLight, 4.5_f32),
            (SyntaxVariant::YaruDark, 4.8),
            (SyntaxVariant::YaruMixed, 4.5),
            (SyntaxVariant::YaruHighContrast, 5.5),
        ] {
            let palette = WordDiffPalette::for_variant(variant);
            assert!(
                palette.contrast_violations(min_ratio).is_empty(),
                "{variant:?} word-diff contrast violations: {:?}",
                palette.contrast_violations(min_ratio)
            );
            // Word fills are opaque and visibly distinct from their row background even in
            // greyscale / colorblind perception (non-color cue in addition to `+` / `-` signs).
            for (sign, word_bg, row_bg) in [
                ('+', palette.diff_add_word_bg, palette.diff_add_bg),
                ('-', palette.diff_remove_word_bg, palette.diff_remove_bg),
            ] {
                assert_eq!(word_bg.a, 1.0, "{variant:?} word fill must be opaque");
                assert!(
                    contrast_ratio(word_bg, row_bg) >= 1.3,
                    "{variant:?} word fill must differ from row background ({sign})"
                );
            }
            assert_ne!(
                palette.diff_add_word_bg, palette.diff_remove_word_bg,
                "{variant:?} added/removed word fills must differ"
            );
            assert_ne!(
                palette.line_colors('+'),
                palette.line_colors('-'),
                "{variant:?} added/removed row colors must differ"
            );
            assert_ne!(
                palette.diff_hunk_header_bg, palette.diff_context_bg,
                "{variant:?} hunk header must be distinguishable from context rows"
            );
        }
    }

    #[test]
    fn word_highlights_use_semantic_token_colors() {
        let palette = WordDiffPalette::yaru_dark();
        let ranges = [12..13, 20..21];
        let add = palette.word_highlights(&ranges, '+');
        assert_eq!(add.len(), 2);
        assert_eq!(palette.word_highlight_color('+'), palette.diff_add_word_bg);
        let remove = palette.word_highlights(&ranges, '-');
        assert_eq!(remove.len(), 2);
        assert_eq!(
            palette.word_highlight_color('-'),
            palette.diff_remove_word_bg
        );
        assert!(palette.word_highlights(&ranges, ' ').is_empty());
        assert_eq!(palette.word_highlight_color(' '), Color::TRANSPARENT);
        assert_eq!(
            palette.hunk_header_colors(),
            (palette.diff_hunk_header_text, palette.diff_hunk_header_bg)
        );
    }
}

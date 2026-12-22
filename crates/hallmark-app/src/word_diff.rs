//! Word-level diff of two lines, returning UTF-8 byte ranges for highlighted changes.
//!
//! Tokens are words (alphanumeric/underscore), whitespace runs, or punctuation. An LCS over
//! token strings finds unchanged spans; everything else is highlighted on the respective side.
//! Inputs longer than [`MAX_TOKENS`] are trimmed by common prefix/suffix and the remainder is
//! marked changed, so rendering a huge line stays bounded.

use std::ops::Range;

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
}

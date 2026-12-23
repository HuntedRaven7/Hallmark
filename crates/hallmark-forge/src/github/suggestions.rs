//! GitHub suggested changes: authoring ```` ```suggestion ```` blocks from selected lines
//! and applying others' suggestions locally (#46).
//!
//! Application is pure string manipulation over LF-separated lines with exact CRLF and
//! trailing-newline preservation, so the resulting file content can be shown in the shared
//! Changes view and committed locally via `VcsBackend::commit`. No repository or network
//! I/O happens here; the caller decides when to write and commit the resulting file.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use hallmark_core::{Comment, CoreError, DiffSide, NewComment, Result};

use super::review::LineAnchor;

/// Parse the first ```` ```suggestion ```` fence from a comment body.
///
/// Handles fences of three or more backticks and ignores `suggestion diff` blocks
/// (multi-file suggestion diffs are not supported). Returns `None` when no complete
/// fenced block is present.
pub fn parse_suggestion_block(body: &str) -> Option<String> {
    parse_suggestion_blocks(body).into_iter().next()
}

/// Parse every ```` ```suggestion ```` fence from a comment body in order.
pub fn parse_suggestion_blocks(body: &str) -> Vec<String> {
    let lines: Vec<&str> = body.lines().collect();
    let mut blocks = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let trimmed = lines[index].trim();
        let Some((fence_ticks, info)) = fence_opening(trimmed) else {
            index += 1;
            continue;
        };
        if info != "suggestion" && !info.starts_with("suggestion ") {
            index += 1;
            continue;
        }
        if info == "suggestion diff" || info.starts_with("suggestion diff ") {
            index += 1;
            continue;
        }
        let mut content = Vec::new();
        let mut closed = false;
        for next in lines.iter().skip(index + 1) {
            if closing_fence(next.trim(), fence_ticks) {
                closed = true;
                break;
            }
            content.push(*next);
        }
        if closed {
            blocks.push(content.join("\n"));
            break;
        }
        index += 1;
    }
    blocks
}

/// Render a comment body with an attached suggestion fence.
///
/// Uses a longer backtick fence when the replacement itself contains backticks so the
/// block cannot terminate early.
pub fn render_suggestion_comment(body: &str, suggestion: Option<&str>) -> String {
    let Some(suggestion) = suggestion else {
        return body.to_owned();
    };
    let mut fence_len = 3_usize;
    for line in suggestion.lines() {
        let run = line
            .bytes()
            .fold(0_usize, |acc, byte| if byte == b'`' { acc + 1 } else { 0 });
        fence_len = fence_len.max(run + 1);
    }
    let fence = "`".repeat(fence_len);
    let mut out = body.trim_end().to_owned();
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(&fence);
    out.push_str("suggestion\n");
    for line in split_suggestion_lines(suggestion) {
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str(&fence);
    out
}

fn fence_opening(trimmed: &str) -> Option<(usize, &str)> {
    let ticks = trimmed.bytes().take_while(|b| *b == b'`').count();
    if ticks < 3 {
        return None;
    }
    let rest = trimmed[ticks..].trim();
    // A closing fence has no info string; an opening fence starts with `suggestion`.
    (!rest.is_empty()).then_some((ticks, rest))
}

fn closing_fence(trimmed: &str, min_ticks: usize) -> bool {
    let ticks = trimmed.bytes().take_while(|b| *b == b'`').count();
    ticks >= min_ticks && trimmed[ticks..].trim().is_empty()
}

/// A suggestion extracted from an inline [`Comment`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suggestion {
    /// Repo-relative `/`-separated path.
    pub path: String,
    /// 1-based inclusive first line replaced by the suggestion.
    pub start_line: u64,
    /// 1-based inclusive last line replaced by the suggestion.
    pub end_line: u64,
    /// Replacement text (contents of the fenced suggestion block, LF-separated).
    pub replacement: String,
    /// Originating comment ID, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment_id: Option<String>,
}

impl Suggestion {
    /// Extract a single-line suggestion from an inline review comment.
    ///
    /// The replaced range defaults to the commented line; use [`Self::with_range`] for
    /// multi-line suggestions anchored to a diff range.
    pub fn from_comment(comment: &Comment) -> Option<Self> {
        let path = comment.path.as_ref()?;
        let line = comment.line?;
        let replacement = comment.suggestion.as_ref()?;
        Some(Self {
            path: path.clone(),
            start_line: line,
            end_line: line,
            replacement: replacement.clone(),
            comment_id: (!comment.id.is_empty()).then(|| comment.id.clone()),
        })
    }

    /// Extract all suggestions from a list of inline comments.
    pub fn from_comments(comments: &[Comment]) -> Vec<Self> {
        comments.iter().filter_map(Self::from_comment).collect()
    }

    /// Override the inclusive line range replaced by this suggestion.
    pub fn with_range(mut self, start_line: u64, end_line: u64) -> Result<Self> {
        if start_line == 0 || end_line < start_line {
            return Err(CoreError::InvalidDiff(format!(
                "invalid suggestion range {start_line}..={end_line} for {}",
                self.path
            )));
        }
        self.start_line = start_line;
        self.end_line = end_line;
        Ok(self)
    }

    pub fn validate(&self) -> Result<()> {
        if self.path.trim().is_empty() {
            return Err(CoreError::InvalidDiff(
                "suggestion path must not be empty".to_owned(),
            ));
        }
        if self.start_line == 0 || self.end_line < self.start_line {
            return Err(CoreError::InvalidDiff(format!(
                "invalid suggestion range {}..={} for {}",
                self.start_line, self.end_line, self.path
            )));
        }
        Ok(())
    }
}

/// Selected lines in a file, used to author a suggestion block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    pub path: String,
    pub side: DiffSide,
    pub start_line: u64,
    pub end_line: u64,
    /// Exact line texts currently shown for `start_line..=end_line`.
    pub lines: Vec<String>,
}

impl Selection {
    pub fn new(
        path: impl Into<String>,
        side: DiffSide,
        start_line: u64,
        end_line: u64,
        lines: Vec<String>,
    ) -> Result<Self> {
        let selection = Self {
            path: path.into(),
            side,
            start_line,
            end_line,
            lines,
        };
        selection.validate()?;
        Ok(selection)
    }

    pub fn validate(&self) -> Result<()> {
        if self.path.trim().is_empty() || self.start_line == 0 || self.end_line < self.start_line {
            return Err(CoreError::InvalidDiff(format!(
                "invalid selection {} lines {}..={}",
                self.path, self.start_line, self.end_line
            )));
        }
        let expected = (self.end_line - self.start_line + 1) as usize;
        if self.lines.len() != expected {
            return Err(CoreError::InvalidDiff(format!(
                "selection has {} lines but range {}..={} covers {expected}",
                self.lines.len(),
                self.start_line,
                self.end_line
            )));
        }
        Ok(())
    }

    pub fn anchor(&self) -> LineAnchor {
        LineAnchor {
            path: self.path.clone(),
            side: self.side,
            line: self.end_line,
            start_line: (self.start_line != self.end_line).then_some(self.start_line),
            hunk_index: 0,
            line_index: 0,
        }
    }
}

/// A suggestion authored from a selection, ready to stage in a [`super::review::DraftReview`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthoredSuggestion {
    pub anchor: LineAnchor,
    pub comment: NewComment,
    /// Full markdown body including the fenced suggestion block.
    pub markdown: String,
}

/// Author a suggestion replacing `selection.lines` with `replacement`.
pub fn author_suggestion(
    selection: &Selection,
    replacement: &str,
    note: Option<&str>,
) -> Result<AuthoredSuggestion> {
    selection.validate()?;
    let replacement = normalize_replacement(replacement);
    let body = note.unwrap_or("");
    let markdown = render_suggestion_comment(body, Some(&replacement));
    let anchor = selection.anchor();
    Ok(AuthoredSuggestion {
        comment: anchor.to_new_comment(body, Some(replacement)),
        markdown,
        anchor,
    })
}

/// Author a suggestion by selecting `start_line..=end_line` from full file content.
///
/// Verifies that the range exists in `content` before building the suggestion.
pub fn author_suggestion_from_content(
    path: &str,
    side: DiffSide,
    content: &str,
    start_line: u64,
    end_line: u64,
    replacement: &str,
    note: Option<&str>,
) -> Result<AuthoredSuggestion> {
    let lines = split_file_lines(content);
    let start = usize::try_from(start_line.saturating_sub(1))
        .map_err(|_| CoreError::InvalidDiff("suggestion line overflow".to_owned()))?;
    let end = usize::try_from(end_line)
        .map_err(|_| CoreError::InvalidDiff("suggestion line overflow".to_owned()))?;
    if end > lines.len() || start >= end {
        return Err(CoreError::InvalidDiff(format!(
            "selection {start_line}..={end_line} is outside {path} ({} lines)",
            lines.len()
        )));
    }
    let selection = Selection::new(path, side, start_line, end_line, lines[start..end].to_vec())?;
    author_suggestion(&selection, replacement, note)
}

/// The result of applying a suggestion to a file's current contents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuggestionPatch {
    pub path: String,
    pub start_line: u64,
    pub end_line: u64,
    /// Replacement text from the suggestion block.
    pub replacement: String,
    pub before: String,
    pub after: String,
}

impl SuggestionPatch {
    /// Unified diff text suitable for preview in the Changes view before committing.
    pub fn unified_diff(&self) -> String {
        let old = split_file_lines(&self.before);
        let start = usize::try_from(self.start_line.saturating_sub(1)).unwrap_or(0);
        let old_count = (self.end_line - self.start_line + 1) as usize;
        let replacement = split_suggestion_lines(&self.replacement);
        let mut out = format!(
            "--- a/{}\n+++ b/{}\n@@ -{},{} +{},{} @@\n",
            self.path,
            self.path,
            self.start_line,
            old_count,
            self.start_line,
            replacement.len(),
        );
        for line in old.iter().skip(start).take(old_count) {
            out.push('-');
            out.push_str(strip_cr(line));
            out.push('\n');
        }
        for line in &replacement {
            out.push('+');
            out.push_str(strip_cr(line));
            out.push('\n');
        }
        out
    }
}

/// Split LF-separated file content into lines, retaining a CR from CRLF endings.
///
/// A single trailing LF does not create an extra empty line.
pub fn split_file_lines(content: &str) -> Vec<String> {
    let mut lines: Vec<String> = if content.is_empty() {
        Vec::new()
    } else {
        content.split('\n').map(str::to_owned).collect()
    };
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

fn split_suggestion_lines(replacement: &str) -> Vec<String> {
    let normalized = normalize_replacement(replacement);
    if normalized.is_empty() {
        Vec::new()
    } else {
        normalized.split('\n').map(str::to_owned).collect()
    }
}

fn normalize_replacement(replacement: &str) -> String {
    let mut text = replacement.replace("\r\n", "\n");
    if text.ends_with('\n') {
        text.pop();
    }
    text
}

fn strip_cr(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

fn detect_line_ending(lines: &[String]) -> &'static str {
    if lines.iter().any(|line| line.ends_with('\r')) {
        "\r\n"
    } else {
        "\n"
    }
}

/// Rejoin lines split by [`split_file_lines`], which already retains any CR from CRLF.
fn join_file_lines(lines: &[String], trailing_newline: bool) -> String {
    let mut out = lines.join("\n");
    if trailing_newline && !lines.is_empty() {
        out.push('\n');
    }
    out
}

/// Apply one suggestion to `content`, preserving CRLF and trailing-newline conventions.
pub fn apply_suggestion(content: &str, suggestion: &Suggestion) -> Result<String> {
    suggestion.validate()?;
    let lines = split_file_lines(content);
    let mut applied = apply_suggestion_to_lines(&lines, suggestion)?;
    let trailing_newline = content.ends_with('\n');
    if !trailing_newline
        && let Some(last) = applied.last_mut()
        && last.ends_with('\r')
    {
        // A CR is only part of a line ending when the line is actually terminated.
        last.pop();
    }
    Ok(join_file_lines(&applied, trailing_newline))
}

/// Apply one suggestion to already split lines (CR retained as part of each line).
pub fn apply_suggestion_to_lines(lines: &[String], suggestion: &Suggestion) -> Result<Vec<String>> {
    suggestion.validate()?;
    let start = usize::try_from(suggestion.start_line.saturating_sub(1))
        .map_err(|_| CoreError::InvalidDiff("suggestion line overflow".to_owned()))?;
    let end = usize::try_from(suggestion.end_line)
        .map_err(|_| CoreError::InvalidDiff("suggestion line overflow".to_owned()))?;
    if end > lines.len() {
        return Err(CoreError::InvalidDiff(format!(
            "suggestion range {}..={} exceeds file length {}",
            suggestion.start_line,
            suggestion.end_line,
            lines.len()
        )));
    }
    let ending = detect_line_ending(lines);
    let mut replacement = split_suggestion_lines(&suggestion.replacement);
    if ending == "\r\n" {
        for line in &mut replacement {
            if !line.ends_with('\r') {
                line.push('\r');
            }
        }
    } else {
        for line in &mut replacement {
            if line.ends_with('\r') {
                line.pop();
            }
        }
    }
    let mut out = Vec::with_capacity(lines.len() - (end - start) + replacement.len());
    out.extend_from_slice(&lines[..start]);
    out.append(&mut replacement);
    out.extend_from_slice(&lines[end..]);
    Ok(out)
}

/// Apply several suggestions to the same file, rejecting overlapping ranges.
pub fn apply_suggestions(content: &str, suggestions: &[Suggestion]) -> Result<String> {
    let mut current = content.to_owned();
    let mut ordered: Vec<&Suggestion> = suggestions.iter().collect();
    ordered.sort_by(|a, b| {
        b.start_line
            .cmp(&a.start_line)
            .then_with(|| b.end_line.cmp(&a.end_line))
    });
    let mut last_start = u64::MAX;
    for suggestion in ordered {
        suggestion.validate()?;
        if suggestion.end_line >= last_start {
            return Err(CoreError::InvalidDiff(format!(
                "overlapping suggestions ending at line {} in {}",
                suggestion.end_line, suggestion.path
            )));
        }
        current = apply_suggestion(&current, suggestion)?;
        last_start = suggestion.start_line;
    }
    Ok(current)
}

/// Apply suggestions grouped by path to a set of local files.
pub fn apply_suggestions_to_files(
    files: &BTreeMap<String, String>,
    suggestions: &[Suggestion],
) -> Result<BTreeMap<String, String>> {
    let mut by_path: BTreeMap<&str, Vec<&Suggestion>> = BTreeMap::new();
    for suggestion in suggestions {
        suggestion.validate()?;
        by_path
            .entry(suggestion.path.as_str())
            .or_default()
            .push(suggestion);
    }
    let mut out = files.clone();
    for (path, group) in by_path {
        let content = files.get(path).ok_or_else(|| {
            CoreError::InvalidDiff(format!("suggestion target {path} is not a local file"))
        })?;
        let owned: Vec<Suggestion> = group.into_iter().cloned().collect();
        out.insert(path.to_owned(), apply_suggestions(content, &owned)?);
    }
    Ok(out)
}

/// Build a commit-ready patch for applying a suggestion to a local file.
pub fn suggestion_patch(content: &str, suggestion: &Suggestion) -> Result<SuggestionPatch> {
    let after = apply_suggestion(content, suggestion)?;
    Ok(SuggestionPatch {
        path: suggestion.path.clone(),
        start_line: suggestion.start_line,
        end_line: suggestion.end_line,
        replacement: normalize_replacement(&suggestion.replacement),
        before: content.to_owned(),
        after,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_core::Author;

    #[test]
    fn parse_suggestion_handles_fences_and_ignores_diff_blocks() {
        let body = "Try this:\n\n````suggestion\nlet x = 1;\n```\n````\n\n```suggestion diff\n--- a/x\n+++ b/x\n```";
        assert_eq!(
            parse_suggestion_block(body),
            Some("let x = 1;\n```".to_owned())
        );
        assert_eq!(parse_suggestion_blocks(body).len(), 1);
        assert_eq!(parse_suggestion_block("no block here"), None);
        assert_eq!(parse_suggestion_block("```suggestion\nunclosed"), None);
    }

    #[test]
    fn render_suggestion_escapes_backticks() {
        let rendered = render_suggestion_comment("Use a fence", Some("```rust\nfn f() {}\n```"));
        assert!(rendered.contains("````suggestion\n```rust\nfn f() {}\n```\n````"));
        assert_eq!(
            parse_suggestion_block(&rendered),
            Some("```rust\nfn f() {}\n```".to_owned())
        );
    }

    #[test]
    fn author_and_apply_suggestion_from_content() {
        let file = "fn main() {\n    let x = 1;\n    println!(\"{x}\");\n}\n";
        let authored = author_suggestion_from_content(
            "src/main.rs",
            DiffSide::New,
            file,
            2,
            2,
            "    let x = 2;\n",
            Some("Use two"),
        )
        .unwrap();
        assert_eq!(authored.anchor.line, 2);
        assert!(
            authored
                .markdown
                .contains("```suggestion\n    let x = 2;\n```")
        );
        assert_eq!(
            authored.comment.suggestion.as_deref(),
            Some("    let x = 2;")
        );
        let comment = Comment {
            id: "42".to_owned(),
            author: Author::default(),
            body: authored.markdown.clone(),
            created_at: 0,
            thread_id: None,
            path: Some("src/main.rs".to_owned()),
            line: Some(2),
            side: Some(DiffSide::New),
            suggestion: authored.comment.suggestion.clone(),
            resolved: None,
        };
        let suggestion = Suggestion::from_comment(&comment).unwrap();
        assert_eq!(
            apply_suggestion(file, &suggestion).unwrap(),
            "fn main() {\n    let x = 2;\n    println!(\"{x}\");\n}\n"
        );
    }

    #[test]
    fn apply_suggestion_preserves_crlf_and_trailing_newline() {
        let file = "a\r\nb\r\nc\r\n";
        let suggestion = Suggestion {
            path: "a.txt".to_owned(),
            start_line: 2,
            end_line: 2,
            replacement: "B1\nB2".to_owned(),
            comment_id: None,
        };
        assert_eq!(
            apply_suggestion(file, &suggestion).unwrap(),
            "a\r\nB1\r\nB2\r\nc\r\n"
        );
        assert_eq!(
            apply_suggestion("a\r\nb", &suggestion).unwrap(),
            "a\r\nB1\r\nB2"
        );
    }

    #[test]
    fn apply_suggestions_rejects_overlaps_and_out_of_range() {
        let file = "a\nb\nc\n";
        let one = Suggestion {
            path: "a.txt".to_owned(),
            start_line: 1,
            end_line: 2,
            replacement: "x".to_owned(),
            comment_id: None,
        };
        let two = Suggestion {
            path: "a.txt".to_owned(),
            start_line: 2,
            end_line: 3,
            replacement: "y".to_owned(),
            comment_id: None,
        };
        assert!(apply_suggestions(file, &[one.clone(), two]).is_err());
        let too_long = Suggestion {
            start_line: 3,
            end_line: 4,
            ..one
        };
        assert!(apply_suggestion(file, &too_long).is_err());
    }

    #[test]
    fn suggestion_patch_has_readable_unified_diff() {
        let suggestion = Suggestion {
            path: "src/a.rs".to_owned(),
            start_line: 2,
            end_line: 2,
            replacement: "    let x = 2;".to_owned(),
            comment_id: None,
        };
        let patch = suggestion_patch("fn f() {\n    let x = 1;\n}\n", &suggestion).unwrap();
        let diff = patch.unified_diff();
        assert!(diff.contains("--- a/src/a.rs\n+++ b/src/a.rs\n@@ -2,1 +2,1 @@"));
        assert!(diff.contains("-    let x = 1;\n+    let x = 2;"));
    }
}

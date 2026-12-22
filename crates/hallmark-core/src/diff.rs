//! Structural diff model: `Diff` → `FileDiff` → `Hunk` → `DiffLine`.
//!
//! Paths are repo-relative, `/`-separated UTF-8 strings (portable across Linux,
//! macOS and Windows and directly serializable into fixtures and agent payloads).
//! Line `text` has its trailing LF removed; a CR from CRLF input is kept so line
//! endings round-trip losslessly.
//!
//! Invariants (checked by [`Hunk::validate`], [`FileDiff::validate`] and
//! [`Diff::validate`]):
//! - a hunk has at least one line, and `old_range.count` / `new_range.count`
//!   equal the number of lines present on the old / new side;
//! - side line numbers are contiguous starting at the corresponding range start;
//! - `Added` lines exist only on the new side, `Removed` lines only on the old
//!   side, `Context` lines on both;
//! - binary or metadata-only file diffs carry no hunks;
//! - file paths in a `Diff` are unique.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::{CoreError, Result};

/// Origin of a line within a hunk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineKind {
    /// Unchanged line present on both sides.
    #[default]
    Context,
    /// Line present only on the new side.
    Added,
    /// Line present only on the old side.
    Removed,
}

impl LineKind {
    /// Flip an addition into a deletion and vice versa; context is unchanged.
    pub fn flip(self) -> Self {
        match self {
            Self::Context => Self::Context,
            Self::Added => Self::Removed,
            Self::Removed => Self::Added,
        }
    }
}

/// Change classification for a file in a diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    /// File type changed (e.g. regular file → symlink).
    TypeChange,
    /// Present in the working tree but not yet tracked (Git).
    Untracked,
    /// File has unresolved merge conflicts.
    Conflicted,
}

/// File mode tracked by the backend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileMode {
    #[default]
    Regular,
    Executable,
    Symlink,
    Submodule,
    Directory,
}

/// 1-based, inclusive line range on one side of a diff. `count == 0` denotes an
/// empty side (e.g. an added or deleted file) and `start` is the insertion point.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LineRange {
    pub start: u64,
    pub count: u64,
}

impl LineRange {
    pub fn new(start: u64, count: u64) -> Self {
        Self { start, count }
    }

    /// 1-based line number of the last covered line, if `count > 0`.
    pub fn end(&self) -> Option<u64> {
        self.count
            .checked_add(self.start)
            .and_then(|n| n.checked_sub(1))
    }
}

/// One line of a unified diff. `old_line` and `new_line` are 1-based positions
/// on the respective sides; `None` when the line does not exist on that side.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: LineKind,
    pub text: String,
    pub old_line: Option<u64>,
    pub new_line: Option<u64>,
}

impl DiffLine {
    /// Construct a line without side line numbers (call [`Hunk::from_parts`] to
    /// assign them automatically).
    pub fn new(kind: LineKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            old_line: None,
            new_line: None,
        }
    }
}

/// A contiguous unified diff hunk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hunk {
    pub old_range: LineRange,
    pub new_range: LineRange,
    /// Original unified diff header, e.g. `@@ -1,4 +1,5 @@ fn main()`, if available.
    pub header: Option<String>,
    pub lines: Vec<DiffLine>,
}

impl Hunk {
    /// Build a hunk from `(kind, text)` pairs, assigning contiguous 1-based line
    /// numbers on both sides.
    pub fn from_parts(
        old_start: u64,
        new_start: u64,
        header: Option<String>,
        raw: &[(LineKind, &str)],
    ) -> Self {
        let mut old = old_start;
        let mut new = new_start;
        let mut lines = Vec::with_capacity(raw.len());
        for &(kind, text) in raw {
            let (old_line, new_line) = match kind {
                LineKind::Context => {
                    let pair = (Some(old), Some(new));
                    old += 1;
                    new += 1;
                    pair
                }
                LineKind::Added => {
                    let pair = (None, Some(new));
                    new += 1;
                    pair
                }
                LineKind::Removed => {
                    let pair = (Some(old), None);
                    old += 1;
                    pair
                }
            };
            lines.push(DiffLine {
                kind,
                text: text.to_owned(),
                old_line,
                new_line,
            });
        }
        Self {
            old_range: LineRange::new(old_start, old - old_start),
            new_range: LineRange::new(new_start, new - new_start),
            header,
            lines,
        }
    }

    /// Number of added lines.
    pub fn additions(&self) -> u64 {
        self.lines
            .iter()
            .filter(|line| line.kind == LineKind::Added)
            .count() as u64
    }

    /// Number of removed lines.
    pub fn deletions(&self) -> u64 {
        self.lines
            .iter()
            .filter(|line| line.kind == LineKind::Removed)
            .count() as u64
    }

    /// Text lines on the old side (`Context` and `Removed`), in order.
    pub fn old_lines(&self) -> Vec<&str> {
        self.lines
            .iter()
            .filter(|line| line.old_line.is_some())
            .map(|line| line.text.as_str())
            .collect()
    }

    /// Text lines on the new side (`Context` and `Added`), in order.
    pub fn new_lines(&self) -> Vec<&str> {
        self.lines
            .iter()
            .filter(|line| line.new_line.is_some())
            .map(|line| line.text.as_str())
            .collect()
    }

    /// Produce the inverse hunk: additions and deletions swap sides, and old/new
    /// ranges and line numbers swap. Applying a hunk then its reverse restores
    /// the original text. The original unified `header` is dropped because its
    /// range counts describe the forward direction.
    pub fn reversed(&self) -> Self {
        Self {
            old_range: self.new_range,
            new_range: self.old_range,
            header: None,
            lines: self
                .lines
                .iter()
                .map(|line| DiffLine {
                    kind: line.kind.flip(),
                    text: line.text.clone(),
                    old_line: line.new_line,
                    new_line: line.old_line,
                })
                .collect(),
        }
    }

    /// Check the structural invariants documented at the module level.
    pub fn validate(&self) -> Result<()> {
        let invalid = |msg: String| CoreError::InvalidDiff(msg);
        if self.lines.is_empty() {
            return Err(invalid("hunk has no lines".to_owned()));
        }
        let mut expected_old = self.old_range.start;
        let mut expected_new = self.new_range.start;
        let mut old_count = 0_u64;
        let mut new_count = 0_u64;

        for (index, line) in self.lines.iter().enumerate() {
            let valid_sides = match line.kind {
                LineKind::Context => line.old_line.is_some() && line.new_line.is_some(),
                LineKind::Added => line.old_line.is_none() && line.new_line.is_some(),
                LineKind::Removed => line.old_line.is_some() && line.new_line.is_none(),
            };
            if !valid_sides {
                return Err(invalid(format!(
                    "hunk line {index} has {:?} sides for {:?}",
                    (line.old_line, line.new_line),
                    line.kind
                )));
            }
            if let Some(n) = line.old_line {
                if n != expected_old {
                    return Err(invalid(format!(
                        "hunk line {index}: expected old line {expected_old}, got {n}"
                    )));
                }
                expected_old += 1;
                old_count += 1;
            }
            if let Some(n) = line.new_line {
                if n != expected_new {
                    return Err(invalid(format!(
                        "hunk line {index}: expected new line {expected_new}, got {n}"
                    )));
                }
                expected_new += 1;
                new_count += 1;
            }
        }
        if old_count != self.old_range.count || new_count != self.new_range.count {
            return Err(invalid(format!(
                "hunk ranges {}/{} do not match line counts {old_count}/{new_count}",
                self.old_range.count, self.new_range.count
            )));
        }
        Ok(())
    }

    /// Apply this hunk to LF-separated lines (CR characters in `text` are
    /// preserved, so CRLF text round-trips).
    pub fn apply_to_lines(&self, lines: &[String]) -> Result<Vec<String>> {
        self.validate()?;
        let start = usize::try_from(self.old_range.start.saturating_sub(1))
            .map_err(|_| CoreError::InvalidDiff("hunk range overflow".to_owned()))?;
        let old_count = usize::try_from(self.old_range.count)
            .map_err(|_| CoreError::InvalidDiff("hunk range overflow".to_owned()))?;
        let new_count = usize::try_from(self.new_range.count)
            .map_err(|_| CoreError::InvalidDiff("hunk range overflow".to_owned()))?;
        let end = start
            .checked_add(old_count)
            .ok_or_else(|| CoreError::InvalidDiff("hunk range overflow".to_owned()))?;
        if end > lines.len() {
            return Err(CoreError::InvalidDiff(format!(
                "hunk old range {start}..{end} exceeds input length {}",
                lines.len()
            )));
        }
        let old_lines = self.old_lines();
        if old_lines.len() != old_count
            || lines[start..end]
                .iter()
                .zip(old_lines.iter().copied())
                .any(|(actual, expected)| actual != expected)
        {
            return Err(CoreError::InvalidDiff(
                "hunk context does not match input".to_owned(),
            ));
        }

        let mut result = Vec::with_capacity(lines.len() - old_lines.len() + new_count);
        result.extend_from_slice(&lines[..start]);
        result.extend(self.new_lines().into_iter().map(str::to_owned));
        result.extend_from_slice(&lines[end..]);
        Ok(result)
    }

    /// Apply this hunk to LF-joined text with no trailing LF. An empty string
    /// represents zero lines; callers working with raw file contents (including
    /// trailing-newline and blank-line details) should split lines themselves
    /// and call [`Self::apply_to_lines`].
    pub fn apply_to_text(&self, text: &str) -> Result<String> {
        let lines: Vec<String> = if text.is_empty() {
            Vec::new()
        } else {
            text.split('\n').map(str::to_owned).collect()
        };
        Ok(self.apply_to_lines(&lines)?.join("\n"))
    }
}

/// Details of a binary file diff. Hallmark stores sizes and a flag, never blob
/// bytes, so fixtures stay small and no secrets leak into serialized diffs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryDiff {
    pub old_size: Option<u64>,
    pub new_size: Option<u64>,
    /// True when the backend reported that binary contents differ.
    pub content_differs: bool,
}

/// Rename or copy metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rename {
    /// Source path (pre-rename).
    pub from: String,
    /// Destination path (post-rename), matching [`FileDiff::path`].
    pub to: String,
    /// Similarity score in 0..=100, if the backend reports one.
    pub similarity: Option<u8>,
}

/// One file's contribution to a [`Diff`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiff {
    /// Repo-relative `/`-separated UTF-8 path (destination path for renames).
    pub path: String,
    pub status: FileStatus,
    pub old_mode: Option<FileMode>,
    pub new_mode: Option<FileMode>,
    pub rename: Option<Rename>,
    /// Set for binary files; `hunks` must be empty.
    pub binary: Option<BinaryDiff>,
    pub hunks: Vec<Hunk>,
    /// True when only mode/type/rename metadata changed (content identical).
    pub mode_change_only: bool,
}

impl FileDiff {
    /// Check file-level invariants and all hunks.
    pub fn validate(&self) -> Result<()> {
        if (self.binary.is_some() || self.mode_change_only) && !self.hunks.is_empty() {
            return Err(CoreError::InvalidDiff(format!(
                "binary or metadata-only file {} must not have hunks",
                self.path
            )));
        }
        if let Some(rename) = &self.rename {
            if !matches!(self.status, FileStatus::Renamed | FileStatus::Copied) {
                return Err(CoreError::InvalidDiff(format!(
                    "file {} has rename metadata but status {:?}",
                    self.path, self.status
                )));
            }
            if rename.to != self.path {
                return Err(CoreError::InvalidDiff(format!(
                    "rename destination {} != file path {}",
                    rename.to, self.path
                )));
            }
            if rename.similarity.is_some_and(|s| s > 100) {
                return Err(CoreError::InvalidDiff(format!(
                    "rename similarity out of range for {}",
                    self.path
                )));
            }
        }
        for hunk in &self.hunks {
            hunk.validate()?;
        }
        Ok(())
    }
}

/// Aggregate line/file counts for a [`Diff`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DiffStats {
    pub additions: u64,
    pub deletions: u64,
    pub files_changed: u64,
    pub binary_files: u64,
}

/// A complete diff for a change, PR or working copy.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diff {
    pub files: Vec<FileDiff>,
    /// True when the diff was truncated for display or size limits.
    pub truncated: bool,
}

impl Diff {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Look up a file diff by path.
    pub fn file(&self, path: &str) -> Option<&FileDiff> {
        self.files.iter().find(|file| file.path == path)
    }

    /// Compute line and file statistics.
    pub fn stats(&self) -> DiffStats {
        let mut stats = DiffStats {
            files_changed: self.files.len() as u64,
            ..DiffStats::default()
        };
        for file in &self.files {
            if file.binary.is_some() {
                stats.binary_files += 1;
            }
            for hunk in &file.hunks {
                stats.additions += hunk.additions();
                stats.deletions += hunk.deletions();
            }
        }
        stats
    }

    /// Check all structural invariants, including unique file paths.
    pub fn validate(&self) -> Result<()> {
        let mut seen = HashSet::with_capacity(self.files.len());
        for file in &self.files {
            if !seen.insert(file.path.as_str()) {
                return Err(CoreError::InvalidDiff(format!(
                    "duplicate path in diff: {}",
                    file.path
                )));
            }
            file.validate()?;
        }
        Ok(())
    }
}

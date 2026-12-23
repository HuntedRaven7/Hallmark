//! Convert `jj diff --git` output into the shared `hallmark-core::Diff` model.
//!
//! `jj diff --git` emits standard Git unified diffs (including rename, mode and
//! binary markers), enriched here with jj's `TreeDiffEntry` template metadata.
//! All structural invariants are checked with [`Diff::validate`].

use hallmark_core::{
    BinaryDiff, CoreError, Diff, DiffLine, FileDiff, FileMode, FileStatus, Hunk, LineKind,
    LineRange, Rename, Result,
};
use serde::Deserialize;

/// One row of [`crate::template::DIFF_ENTRY`].
#[derive(Clone, Debug, Deserialize)]
pub struct DiffEntry {
    pub path: String,
    pub status: String,
    #[serde(default)]
    pub source_type: String,
    #[serde(default)]
    pub target_type: String,
    #[serde(default)]
    pub source_executable: bool,
    #[serde(default)]
    pub target_executable: bool,
    #[serde(default)]
    pub source_conflict: bool,
    #[serde(default)]
    pub target_conflict: bool,
}

struct FileBuilder {
    file: FileDiff,
    hunk: Option<Hunk>,
    from_path: Option<String>,
    similarity: Option<u8>,
    binary: bool,
    saw_mode_change: bool,
}

impl FileBuilder {
    fn new(path: String) -> Self {
        Self {
            file: FileDiff {
                path,
                status: FileStatus::Modified,
                old_mode: None,
                new_mode: None,
                rename: None,
                binary: None,
                hunks: Vec::new(),
                mode_change_only: false,
            },
            hunk: None,
            from_path: None,
            similarity: None,
            binary: false,
            saw_mode_change: false,
        }
    }

    fn flush_hunk(&mut self) {
        if let Some(hunk) = self.hunk.take()
            && !hunk.lines.is_empty()
        {
            self.file.hunks.push(hunk);
        }
    }

    fn finish(mut self, entries: &[DiffEntry]) -> Result<FileDiff> {
        self.flush_hunk();
        if let Some(entry) = entries.iter().find(|e| e.path == self.file.path) {
            if entry.target_conflict || entry.source_conflict {
                self.file.status = FileStatus::Conflicted;
            } else if matches!(self.file.status, FileStatus::Modified) {
                self.file.status = map_status(&entry.status);
            }
            if self.file.old_mode.is_none() {
                self.file.old_mode = mode_from_entry(
                    &entry.source_type,
                    entry.source_executable,
                    self.file.status == FileStatus::Added,
                );
            }
            if self.file.new_mode.is_none() {
                self.file.new_mode = mode_from_entry(
                    &entry.target_type,
                    entry.target_executable,
                    self.file.status == FileStatus::Deleted,
                );
            }
        }
        if self.binary {
            self.file.binary = Some(BinaryDiff {
                old_size: None,
                new_size: None,
                content_differs: true,
            });
            self.file.hunks.clear();
        }
        if matches!(self.file.status, FileStatus::Renamed | FileStatus::Copied)
            && let Some(from) = self.from_path
        {
            self.file.rename = Some(Rename {
                from,
                to: self.file.path.clone(),
                similarity: self.similarity,
            });
        }
        self.file.mode_change_only = self.file.hunks.is_empty()
            && self.file.binary.is_none()
            && (self.saw_mode_change
                || matches!(self.file.status, FileStatus::Renamed | FileStatus::Copied))
            && (self.file.old_mode != self.file.new_mode
                || matches!(self.file.status, FileStatus::Renamed | FileStatus::Copied));
        self.file.validate()?;
        Ok(self.file)
    }
}

/// Parse `jj diff --git` text and matching template entries into a validated [`Diff`].
pub fn parse_git_diff(text: &str, entries: &[DiffEntry]) -> Result<Diff> {
    let mut files: Vec<FileDiff> = Vec::new();
    let mut current: Option<FileBuilder> = None;

    // Split on '\n' only; trailing '\r' from CRLF lines is intentionally retained.
    for line in split_lines(text) {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(builder) = current.take() {
                files.push(builder.finish(entries)?);
            }
            current = Some(FileBuilder::new(parse_diff_git_path(rest)));
            continue;
        }
        let Some(builder) = current.as_mut() else {
            continue;
        };
        if let Some(rest) = line.strip_prefix("--- ") {
            if rest != "/dev/null" {
                if builder.file.path.is_empty() {
                    builder.file.path = parse_header_path(rest, "a/");
                }
                builder.from_path = Some(parse_header_path(rest, "a/"));
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            if rest != "/dev/null"
                && (builder.file.path.is_empty()
                    || matches!(
                        builder.file.status,
                        FileStatus::Renamed | FileStatus::Copied
                    ))
            {
                builder.file.path = parse_header_path(rest, "b/");
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("new file mode ") {
            builder.file.status = FileStatus::Added;
            builder.file.new_mode = Some(parse_mode(rest));
            builder.saw_mode_change = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("deleted file mode ") {
            builder.file.status = FileStatus::Deleted;
            builder.file.old_mode = Some(parse_mode(rest));
            builder.saw_mode_change = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("old mode ") {
            builder.file.old_mode = Some(parse_mode(rest));
            builder.saw_mode_change = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("new mode ") {
            builder.file.new_mode = Some(parse_mode(rest));
            builder.saw_mode_change = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename from ") {
            builder.from_path = Some(unquote_git_path(rest));
            builder.file.status = FileStatus::Renamed;
            builder.saw_mode_change = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename to ") {
            builder.file.path = unquote_git_path(rest);
            builder.file.status = FileStatus::Renamed;
            builder.saw_mode_change = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("copy from ") {
            builder.from_path = Some(unquote_git_path(rest));
            builder.file.status = FileStatus::Copied;
            builder.saw_mode_change = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("copy to ") {
            builder.file.path = unquote_git_path(rest);
            builder.file.status = FileStatus::Copied;
            builder.saw_mode_change = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("similarity index ") {
            builder.similarity = rest
                .trim_end_matches('%')
                .parse::<u8>()
                .ok()
                .filter(|&s| s <= 100);
            continue;
        }
        if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            builder.binary = true;
            continue;
        }
        if line.starts_with("index ") || line.starts_with("dissimilarity ") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("@@ ") {
            builder.flush_hunk();
            builder.hunk = Some(parse_hunk_header(rest, line)?);
            continue;
        }
        if line.starts_with('\\') {
            // "\ No newline at end of file" has no representation in DiffLine.
            continue;
        }
        if let Some(hunk) = builder.hunk.as_mut() {
            let (kind, content) = match line.as_bytes().first() {
                Some(b'+') => (LineKind::Added, &line[1..]),
                Some(b'-') => (LineKind::Removed, &line[1..]),
                Some(b' ') => (LineKind::Context, &line[1..]),
                // Empty line inside a hunk is a context line with empty text.
                None => (LineKind::Context, ""),
                _ => continue,
            };
            let old_no = if matches!(kind, LineKind::Context | LineKind::Removed) {
                Some(hunk.old_range.start + count_side(&hunk.lines, true))
            } else {
                None
            };
            let new_no = if matches!(kind, LineKind::Context | LineKind::Added) {
                Some(hunk.new_range.start + count_side(&hunk.lines, false))
            } else {
                None
            };
            hunk.lines.push(DiffLine {
                kind,
                text: content.to_owned(),
                old_line: old_no,
                new_line: new_no,
            });
        }
    }
    if let Some(builder) = current.take() {
        files.push(builder.finish(entries)?);
    }

    let diff = Diff {
        files,
        truncated: false,
    };
    diff.validate()?;
    Ok(diff)
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

fn count_side(lines: &[DiffLine], old: bool) -> u64 {
    lines
        .iter()
        .filter(|l| {
            if old {
                l.old_line.is_some()
            } else {
                l.new_line.is_some()
            }
        })
        .count() as u64
}

fn parse_hunk_header(rest: &str, raw: &str) -> Result<Hunk> {
    // Format: "-<old_start>[,<old_count>] +<new_start>[,<new_count>] @@ [function]"
    let mut parts = rest.splitn(3, ' ');
    let old = parts
        .next()
        .unwrap_or_default()
        .strip_prefix('-')
        .unwrap_or_default();
    let new = parts
        .next()
        .unwrap_or_default()
        .strip_prefix('+')
        .unwrap_or_default();
    if !parts
        .next()
        .is_some_and(|end| end == "@@" || end.starts_with("@@ "))
    {
        return Err(CoreError::InvalidDiff(format!(
            "malformed unified diff header: {raw}"
        )));
    }
    Ok(Hunk {
        old_range: parse_range(old)?,
        new_range: parse_range(new)?,
        header: Some(raw.to_owned()),
        lines: Vec::new(),
    })
}

fn parse_range(spec: &str) -> Result<LineRange> {
    let mut parts = spec.split(',');
    let start = parts
        .next()
        .unwrap_or_default()
        .parse::<u64>()
        .map_err(|_| CoreError::InvalidDiff(format!("invalid line range: {spec}")))?;
    let count = match parts.next() {
        Some(count) => count
            .parse::<u64>()
            .map_err(|_| CoreError::InvalidDiff(format!("invalid line range: {spec}")))?,
        None => 1,
    };
    if parts.next().is_some() {
        return Err(CoreError::InvalidDiff(format!(
            "invalid line range: {spec}"
        )));
    }
    Ok(LineRange::new(start, count))
}

fn parse_mode(raw: &str) -> FileMode {
    match raw.trim() {
        "120000" => FileMode::Symlink,
        "160000" => FileMode::Submodule,
        "100755" => FileMode::Executable,
        _ => FileMode::Regular,
    }
}

fn map_status(status: &str) -> FileStatus {
    match status {
        "added" => FileStatus::Added,
        "removed" => FileStatus::Deleted,
        "renamed" => FileStatus::Renamed,
        "copied" => FileStatus::Copied,
        _ => FileStatus::Modified,
    }
}

fn mode_from_entry(file_type: &str, executable: bool, absent: bool) -> Option<FileMode> {
    if absent || file_type.is_empty() {
        return None;
    }
    match file_type {
        "symlink" => Some(FileMode::Symlink),
        "git-submodule" => Some(FileMode::Submodule),
        "tree" => Some(FileMode::Directory),
        _ if executable => Some(FileMode::Executable),
        _ => Some(FileMode::Regular),
    }
}

fn parse_diff_git_path(rest: &str) -> String {
    // Simple case: "a/foo b/foo"; prefer `b/` side.
    if let Some(idx) = rest.find(" b/") {
        return unquote_git_path(&rest[idx + 3..]);
    }
    if let Some(first) = rest.split_whitespace().next() {
        return parse_header_path(first, "a/");
    }
    String::new()
}

fn parse_header_path(rest: &str, prefix: &str) -> String {
    let trimmed = rest.trim();
    if trimmed.starts_with('"') {
        return unquote_git_path(trimmed);
    }
    trimmed.strip_prefix(prefix).unwrap_or(trimmed).to_owned()
}

fn unquote_git_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return trimmed.to_owned();
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some(octal @ '0'..='7') => {
                let mut value = octal.to_digit(8).unwrap_or(0);
                for _ in 0..2 {
                    match chars.clone().next().and_then(|d| d.to_digit(8)) {
                        Some(d) => {
                            value = value * 8 + d;
                            chars.next();
                        }
                        None => break,
                    }
                }
                if let Some(byte) = u8::try_from(value).ok()
                    && let Ok(s) = std::str::from_utf8(&[byte])
                {
                    out.push_str(s);
                }
            }
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(paths: &[&str]) -> Vec<DiffEntry> {
        paths
            .iter()
            .map(|p| DiffEntry {
                path: (*p).to_owned(),
                status: "modified".to_owned(),
                source_type: "file".to_owned(),
                target_type: "file".to_owned(),
                source_executable: false,
                target_executable: false,
                source_conflict: false,
                target_conflict: false,
            })
            .collect()
    }

    #[test]
    fn parses_hunks_added_deleted_and_binary_files() {
        let text = concat!(
            "diff --git a/a.txt b/a.txt\n",
            "index 111..222 100644\n",
            "--- a/a.txt\n",
            "+++ b/a.txt\n",
            "@@ -1,3 +1,3 @@ line1\n",
            " line1\n",
            "-line2\n",
            "+changed\n",
            " line3\n",
            "diff --git a/bin.dat b/bin.dat\n",
            "new file mode 100644\n",
            "index 000..abc\n",
            "Binary files /dev/null and b/bin.dat differ\n",
        );
        let diff = parse_git_diff(text, &entries(&["a.txt", "bin.dat"])).unwrap();
        assert_eq!(diff.files.len(), 2);
        let a = diff.file("a.txt").unwrap();
        assert_eq!(a.status, FileStatus::Modified);
        assert_eq!(a.hunks.len(), 1);
        assert_eq!(a.hunks[0].old_range, LineRange::new(1, 3));
        assert_eq!(a.hunks[0].new_range, LineRange::new(1, 3));
        assert_eq!(a.hunks[0].lines.len(), 4);
        assert_eq!(a.hunks[0].lines[1].text, "line2");
        assert_eq!(a.hunks[0].lines[1].old_line, Some(2));
        assert_eq!(a.hunks[0].lines[2].kind, LineKind::Added);
        assert_eq!(a.hunks[0].lines[2].new_line, Some(2));
        let bin = diff.file("bin.dat").unwrap();
        assert_eq!(bin.status, FileStatus::Added);
        assert!(bin.binary.is_some());
        assert!(bin.hunks.is_empty());
        assert_eq!(diff.stats().additions, 1);
        assert_eq!(diff.stats().deletions, 1);
    }

    #[test]
    fn parses_rename_mode_change_and_crlf() {
        let text = concat!(
            "diff --git a/old.txt b/new.txt\n",
            "similarity index 100%\n",
            "rename from old.txt\n",
            "rename to new.txt\n",
            "diff --git a/run.sh b/run.sh\n",
            "old mode 100644\n",
            "new mode 100755\n",
            "diff --git a/crlf.txt b/crlf.txt\n",
            "--- a/crlf.txt\n",
            "+++ b/crlf.txt\n",
            "@@ -1,1 +1,1 @@\n",
            "-first\r\n",
            "+second\r\n",
        );
        let diff = parse_git_diff(text, &entries(&["new.txt", "run.sh", "crlf.txt"])).unwrap();
        let renamed = diff.file("new.txt").unwrap();
        assert_eq!(renamed.status, FileStatus::Renamed);
        assert_eq!(
            renamed.rename.as_ref().map(|r| r.from.as_str()),
            Some("old.txt")
        );
        assert_eq!(
            renamed.rename.as_ref().and_then(|r| r.similarity),
            Some(100)
        );
        assert!(renamed.mode_change_only);
        let mode = diff.file("run.sh").unwrap();
        assert_eq!(mode.old_mode, Some(FileMode::Regular));
        assert_eq!(mode.new_mode, Some(FileMode::Executable));
        assert!(mode.mode_change_only);
        let crlf = diff.file("crlf.txt").unwrap();
        assert_eq!(crlf.hunks[0].lines[1].text, "second\r");
    }

    #[test]
    fn binary_flag_does_not_leak_between_files() {
        let text = concat!(
            "diff --git a/bin.dat b/bin.dat\n",
            "new file mode 100644\n",
            "Binary files /dev/null and b/bin.dat differ\n",
            "diff --git a/plain.txt b/plain.txt\n",
            "--- a/plain.txt\n",
            "+++ b/plain.txt\n",
            "@@ -1,1 +1,1 @@\n",
            "-old\n",
            "+new\n",
        );
        let diff = parse_git_diff(text, &entries(&["bin.dat", "plain.txt"])).unwrap();
        assert!(diff.file("bin.dat").unwrap().binary.is_some());
        assert!(diff.file("plain.txt").unwrap().binary.is_none());
        assert_eq!(diff.file("plain.txt").unwrap().hunks.len(), 1);
    }
}

//! Shared helpers for `hallmark-review` integration tests.

use hallmark_core::{Diff, FileDiff, FileMode, FileStatus, Hunk, LineKind};

/// Parse `git diff --unified=...` output into Hallmark's structural [`Diff`].
///
/// Handles file headers, old/new file modes, binary markers and unified hunks.
/// Paths in fixtures are unquoted `/`-separated UTF-8 strings.
#[must_use]
pub fn parse_unified_diff(text: &str) -> Diff {
    let mut parser = Parser::default();
    for line in text.lines() {
        parser.consume(line);
    }
    parser.finish()
}

struct Parser {
    files: Vec<FileDiff>,
    path: Option<String>,
    status: FileStatus,
    old_mode: Option<FileMode>,
    new_mode: Option<FileMode>,
    hunks: Vec<Hunk>,
    raw: Vec<(LineKind, String)>,
    old_start: u64,
    new_start: u64,
}

impl Default for Parser {
    fn default() -> Self {
        Self {
            files: Vec::new(),
            path: None,
            status: FileStatus::Modified,
            old_mode: None,
            new_mode: None,
            hunks: Vec::new(),
            raw: Vec::new(),
            old_start: 1,
            new_start: 1,
        }
    }
}

impl Parser {
    fn consume(&mut self, line: &str) {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            self.flush_file();
            self.status = FileStatus::Modified;
            self.old_mode = None;
            self.new_mode = None;
            self.path = rest
                .split_once(" b/")
                .and_then(|(left, right)| left.strip_prefix("a/").map(|_| right.to_owned()));
            return;
        }
        if let Some(mode) = line.strip_prefix("old mode ") {
            self.old_mode = Some(parse_mode(mode));
            return;
        }
        if let Some(mode) = line.strip_prefix("new mode ") {
            self.new_mode = Some(parse_mode(mode));
            return;
        }
        if let Some(mode) = line.strip_prefix("new file mode ") {
            self.status = FileStatus::Added;
            self.new_mode = Some(parse_mode(mode));
            return;
        }
        if let Some(mode) = line.strip_prefix("deleted file mode ") {
            self.status = FileStatus::Deleted;
            self.old_mode = Some(parse_mode(mode));
            return;
        }
        if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            return;
        }
        if line.starts_with("index ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("rename ")
            || line.starts_with("similarity ")
            || line.starts_with("dissimilarity ")
            || line.starts_with("copy ")
            || line.starts_with('\\')
        {
            return;
        }
        if let Some(header) = line.strip_prefix("@@ ") {
            self.flush_hunk();
            let parse_range = |part: &str| -> u64 {
                let part = part.trim_start_matches(['-', '+']);
                part.split_once(',')
                    .and_then(|(start, _)| start.parse().ok())
                    .unwrap_or(1)
            };
            let mut parts = header.split_whitespace();
            if let Some(old) = parts.next() {
                self.old_start = parse_range(old);
            }
            if let Some(new) = parts.next() {
                self.new_start = parse_range(new);
            }
            return;
        }
        match line.chars().next() {
            Some('+') => self.raw.push((LineKind::Added, line[1..].to_owned())),
            Some('-') => self.raw.push((LineKind::Removed, line[1..].to_owned())),
            Some(' ') => self.raw.push((LineKind::Context, line[1..].to_owned())),
            _ => {}
        }
    }

    fn flush_hunk(&mut self) {
        if self.raw.is_empty() {
            return;
        }
        let refs: Vec<(LineKind, &str)> = self
            .raw
            .iter()
            .map(|(kind, text)| (*kind, text.as_str()))
            .collect();
        self.hunks.push(Hunk::from_parts(
            self.old_start,
            self.new_start,
            None,
            &refs,
        ));
        self.raw.clear();
    }

    fn flush_file(&mut self) {
        self.flush_hunk();
        let Some(path) = self.path.take() else {
            return;
        };
        self.files.push(FileDiff {
            path,
            status: self.status,
            old_mode: self.old_mode,
            new_mode: self.new_mode,
            rename: None,
            binary: None,
            hunks: std::mem::take(&mut self.hunks),
            mode_change_only: false,
        });
    }

    fn finish(mut self) -> Diff {
        self.flush_file();
        Diff {
            files: self.files,
            truncated: false,
        }
    }
}

fn parse_mode(mode: &str) -> FileMode {
    match mode.trim() {
        "100755" => FileMode::Executable,
        "120000" => FileMode::Symlink,
        "160000" => FileMode::Submodule,
        "040000" => FileMode::Directory,
        _ => FileMode::Regular,
    }
}

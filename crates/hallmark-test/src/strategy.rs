//! `proptest` strategies for git histories, file contents, diffs and unified diff text.
//!
//! Strategies are pure (they do not spawn `git`) so property tests can run thousands of cases
//! cheaply. When a test needs a real repository, [`HistorySpec::materialize`] applies a generated
//! history to a [`GitRepo`](crate::git::GitRepo) using the fixture builder.

use proptest::prelude::*;
use proptest::string::string_regex;

use crate::error::Result;
use crate::git::GitRepo;

/// Line ending style for generated text files and diffs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineEnding {
    /// Unix line endings (`\n`).
    Lf,
    /// Windows line endings (`\r\n`).
    Crlf,
}

impl LineEnding {
    /// Bytes of this line ending.
    #[must_use]
    pub fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::Lf => b"\n",
            Self::Crlf => b"\r\n",
        }
    }

    /// String form of this line ending.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::Crlf => "\r\n",
        }
    }
}

/// Kind of a line in a generated diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffLineKind {
    /// Unchanged context line.
    Context,
    /// Added line.
    Added,
    /// Removed line.
    Removed,
    /// Hunk header (`@@ ... @@`).
    HunkHeader,
}

impl DiffLineKind {
    /// Unified diff prefix character for this line kind.
    #[must_use]
    pub fn prefix(self) -> char {
        match self {
            Self::Context => ' ',
            Self::Added => '+',
            Self::Removed => '-',
            Self::HunkHeader => '@',
        }
    }
}

/// One line of a generated diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLineSpec {
    /// Line classification.
    pub kind: DiffLineKind,
    /// Payload text (never contains `\r` or `\n`).
    pub text: String,
}

/// A generated single-file diff, optionally CRLF, with or without a final newline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffSpec {
    /// Path of the pre-image file.
    pub old_path: String,
    /// Path of the post-image file.
    pub new_path: String,
    /// Lines of the diff body.
    pub lines: Vec<DiffLineSpec>,
    /// Line ending used when rendering the unified diff.
    pub line_ending: LineEnding,
    /// Whether the last line lacks a trailing line ending.
    pub no_newline_at_eof: bool,
    /// Renders as git's binary diff marker instead of line-based hunks.
    pub binary: bool,
}

impl DiffSpec {
    /// Renders this spec as a parseable unified diff with a single hunk.
    #[must_use]
    pub fn unified(&self) -> String {
        let eol = self.line_ending.as_str();
        if self.binary {
            return format!(
                "Binary files a/{} and b/{} differ{eol}",
                self.old_path, self.new_path
            );
        }
        let old_count = self
            .lines
            .iter()
            .filter(|l| matches!(l.kind, DiffLineKind::Context | DiffLineKind::Removed))
            .count();
        let new_count = self
            .lines
            .iter()
            .filter(|l| matches!(l.kind, DiffLineKind::Context | DiffLineKind::Added))
            .count();
        let mut out = format!("--- a/{}{eol}+++ b/{}{eol}", self.old_path, self.new_path);
        out.push_str(&format!("@@ -1,{old_count} +1,{new_count} @@{eol}"));
        for (i, line) in self.lines.iter().enumerate() {
            if line.kind == DiffLineKind::HunkHeader {
                out.push_str(&line.text);
            } else {
                out.push(line.kind.prefix());
                out.push_str(&line.text);
            }
            if !(self.no_newline_at_eof && i + 1 == self.lines.len()) {
                out.push_str(eol);
            }
        }
        out
    }
}

/// A file operation inside a generated commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileOp {
    /// Write raw bytes to a path (may be text, CRLF, no-newline-at-EOF or binary).
    Write { path: String, content: Vec<u8> },
    /// Append bytes to a path.
    Append { path: String, content: Vec<u8> },
    /// Delete a path.
    Delete { path: String },
    /// Rename `from` to `to`.
    Rename { from: String, to: String },
}

/// One generated commit in a history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitSpec {
    /// Commit message.
    pub message: String,
    /// File operations applied before committing.
    pub ops: Vec<FileOp>,
}

/// A complete generated history: initial files followed by commits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistorySpec {
    /// Files written before the initial commit.
    pub initial_files: Vec<(String, Vec<u8>)>,
    /// Subsequent commits applied on top of the initial commit.
    pub commits: Vec<CommitSpec>,
}

impl HistorySpec {
    /// Applies this spec to `repo`, returning one commit OID per commit (including the root).
    ///
    /// Operations are tolerant of missing sources so arbitrary generated histories always
    /// materialize into a valid git repository.
    pub fn materialize(&self, repo: &GitRepo) -> Result<Vec<String>> {
        for (path, content) in &self.initial_files {
            repo.write_file(path, content)?;
        }
        let mut oids = vec![repo.commit_all("initial fixture")?];
        for commit in &self.commits {
            for op in &commit.ops {
                match op {
                    FileOp::Write { path, content } => repo.write_file(path, content)?,
                    FileOp::Append { path, content } => repo.append_file(path, content)?,
                    FileOp::Delete { path } => {
                        if repo.path().join(path).exists() {
                            repo.delete_file(path)?;
                        }
                    }
                    FileOp::Rename { from, to } => {
                        if from == to {
                            continue;
                        }
                        let source = repo.path().join(from);
                        if !source.exists() {
                            repo.write_file(from, b"renamed fixture content\n")?;
                        }
                        repo.stage(from)?;
                        repo.rename(from, to)?;
                    }
                }
            }
            oids.push(repo.commit_all(&commit.message)?);
        }
        Ok(oids)
    }
}

/// A portable, git-safe relative path segment (`[a-z][a-z0-9_]{0,7}`).
pub fn safe_ident() -> impl Strategy<Value = String> {
    string_regex("[a-z][a-z0-9_]{0,7}").expect("valid ident regex")
}

/// A portable, git-safe relative path with 1..=`depth` `/`-separated segments.
pub fn safe_path(depth: usize) -> impl Strategy<Value = String> {
    prop::collection::vec(safe_ident(), 1..=depth.max(1)).prop_map(|parts| parts.join("/"))
}

/// Path strategy used by generated histories: root files or files under a dedicated `src/`
/// directory, so no generated file can collide with a generated directory.
fn history_path() -> impl Strategy<Value = String> {
    (any::<bool>(), safe_ident()).prop_map(|(nested, ident)| {
        if nested {
            format!("src/{ident}")
        } else {
            ident
        }
    })
}

/// A single ASCII line with no CR/LF or control characters.
pub fn text_line() -> impl Strategy<Value = String> {
    string_regex("[a-zA-Z0-9 _=.]{0,24}").expect("valid text line regex")
}

/// Strategy for `\n` vs `\r\n` line endings.
pub fn line_ending() -> impl Strategy<Value = LineEnding> {
    prop_oneof![
        3 => Just(LineEnding::Lf),
        1 => Just(LineEnding::Crlf),
    ]
}

/// Generated text bytes with random line endings and optional no-newline-at-EOF.
pub fn text_content() -> impl Strategy<Value = Vec<u8>> {
    (
        prop::collection::vec(text_line(), 0..=6),
        line_ending(),
        any::<bool>(),
    )
        .prop_map(|(lines, ending, no_eof)| {
            let sep = ending.as_bytes();
            let mut out = Vec::new();
            for (i, line) in lines.iter().enumerate() {
                if i > 0 {
                    out.extend_from_slice(sep);
                }
                out.extend_from_slice(line.as_bytes());
            }
            if !no_eof && !lines.is_empty() {
                out.extend_from_slice(sep);
            }
            out
        })
}

/// Generated arbitrary binary bytes (including NUL and non-UTF-8 sequences).
pub fn binary_content() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(any::<u8>(), 0..=64)
}

/// Generated file contents: mostly text (LF or CRLF), sometimes binary.
pub fn file_content() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        4 => text_content().boxed(),
        1 => binary_content().boxed(),
    ]
}

/// One file operation using a pool of path strings.
pub fn file_op(paths: Vec<String>) -> impl Strategy<Value = FileOp> {
    let path = prop::sample::select(paths);
    (
        path,
        file_content(),
        text_content(),
        history_path(),
        any::<u8>(),
    )
        .prop_map(|(path, content, append, target, op)| match op % 4 {
            0 => FileOp::Write { path, content },
            1 => FileOp::Append {
                path,
                content: append,
            },
            2 => FileOp::Delete { path },
            _ => FileOp::Rename {
                from: path,
                to: target,
            },
        })
}

/// One generated commit with 0..=4 file operations.
pub fn commit_spec(paths: Vec<String>) -> impl Strategy<Value = CommitSpec> {
    (
        string_regex("(initial|edit|fix|refactor|rename|merge) [a-z]{2,8}")
            .expect("valid message regex"),
        prop::collection::vec(file_op(paths), 0..=4),
    )
        .prop_map(|(message, ops)| CommitSpec { message, ops })
}

/// Generated sequence of 0..=`max_commits` commits over a shared path pool.
pub fn commit_history(max_commits: usize) -> impl Strategy<Value = Vec<CommitSpec>> {
    prop::collection::btree_set(history_path(), 1..=4).prop_flat_map(move |paths| {
        let paths: Vec<String> = paths.into_iter().collect();
        prop::collection::vec(commit_spec(paths), 0..=max_commits)
    })
}

/// Generated full history (initial files plus commits), ready for [`HistorySpec::materialize`].
pub fn history_spec(max_commits: usize) -> impl Strategy<Value = HistorySpec> {
    prop::collection::btree_set(history_path(), 1..=4).prop_flat_map(move |paths| {
        let path_list: Vec<String> = paths.iter().cloned().collect();
        let initial = prop::collection::vec(
            (prop::sample::select(path_list.clone()), file_content()),
            1..=3,
        )
        .prop_map(|entries| {
            // Deduplicate paths so the initial tree is unambiguous.
            let mut seen: Vec<String> = Vec::new();
            let mut files = Vec::new();
            for (path, content) in entries {
                if !seen.contains(&path) {
                    seen.push(path.clone());
                    files.push((path, content));
                }
            }
            files
        });
        let commits = prop::collection::vec(commit_spec(path_list), 0..=max_commits);
        (initial, commits).prop_map(|(initial_files, commits)| HistorySpec {
            initial_files,
            commits,
        })
    })
}

/// One generated diff line.
pub fn diff_line() -> impl Strategy<Value = DiffLineSpec> {
    (
        prop_oneof![
            4 => Just(DiffLineKind::Context),
            3 => Just(DiffLineKind::Added),
            3 => Just(DiffLineKind::Removed),
        ],
        text_line(),
    )
        .prop_map(|(kind, text)| DiffLineSpec { kind, text })
}

/// One generated single-file diff spec.
pub fn diff_spec() -> impl Strategy<Value = DiffSpec> {
    (
        safe_path(2),
        safe_path(2),
        prop::collection::vec(diff_line(), 0..=8),
        line_ending(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(old_path, new_path, lines, line_ending, no_newline_at_eof, binary)| DiffSpec {
                old_path,
                new_path,
                lines,
                line_ending,
                no_newline_at_eof,
                binary,
            },
        )
}

/// Generated unified diff text (single hunk or binary diff marker).
pub fn unified_diff() -> impl Strategy<Value = String> {
    diff_spec().prop_map(|spec| spec.unified())
}

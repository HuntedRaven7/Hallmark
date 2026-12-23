//! Hunk- and line-level index staging via synthesized unified patches.
//!
//! `HunkSelection { path, hunk_index, line_indices }` addresses lines of the
//! normalized [`Diff`] produced by [`diff_args`]: `hunk_index` is a 0-based index
//! into `FileDiff::hunks`, and `line_indices` (when `Some`) holds 0-based indices
//! into `Hunk::lines`. The backend computes the same diff with `git diff` (for
//! staging) or `git diff --cached` (for unstaging), synthesizes a smaller unified
//! patch from the selected lines, and applies it with `git apply --cached` (or
//! `git apply --cached -R`) through the bounded [`ProcessPool`].
//!
//! Synthesizing patches from the original `git diff` bytes (rather than
//! re-rendering UTF-8 text) preserves CRLF, `\ No newline at end of file`
//! markers and arbitrary byte payloads verbatim. For a selected subset of lines:
//!
//! - **staging** (`index → worktree` patch applied forward to the index):
//!   unselected `-` lines become context (kept in the index), unselected `+`
//!   lines are dropped (left in the worktree only);
//! - **unstaging** (`HEAD → index` diff, inverted patch applied with `-R`):
//!   unselected `+` lines become context (kept in the index), unselected `-`
//!   lines are dropped (deletion stays staged).
//!
//! These are the same transformations `git add -p` / `git reset -p` produce when
//! an edited hunk is applied. File-level metadata (mode changes, `new file mode`,
//! `deleted file mode`) is preserved or normalized so partial additions/deletions
//! and mode-only changes work as well.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hallmark_core::{
    BinaryDiff, Diff, DiffLine, FileDiff, FileMode, FileStatus, Hunk, HunkSelection, LineKind,
    LineRange, RepoId,
};

use crate::backend::GitBackend;
use crate::error::{GitError, Result};
use crate::paths::validate_rel_path;
use crate::process::{CommandSpec, ProcessPool};
use crate::staging::Staging;
use crate::status::{StageStatus, status_at};

/// Arguments for `git diff` used to compute normalized diffs and patches.
///
/// The Changes view can call [`PartialStaging::unstaged_diff`] /
/// [`PartialStaging::staged_diff`] (or invoke `git` with these arguments) so its
/// `HunkSelection` indices line up exactly with the patches synthesized here.
#[must_use]
pub fn diff_args(staged: bool) -> Vec<&'static str> {
    let mut args = vec![
        "-c",
        "core.quotepath=false",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-renames",
        "--binary",
    ];
    if staged {
        args.push("--cached");
    }
    args
}

/// Validate a commit-ish rev before passing it to `git diff` as an explicit argument.
fn validate_rev(rev: &str) -> Result<()> {
    if rev.is_empty()
        || rev.len() > 256
        || rev.starts_with('-')
        || rev.contains("..")
        || rev.contains(['\0', ' ', '\t', '\r', '\n', ';', '|', '&', '$', '`'])
        || !rev
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '^' | '~'))
    {
        return Err(GitError::backend(format!("invalid revision {rev:?}")));
    }
    Ok(())
}

/// Arguments passed to `git apply` when applying a synthesized index patch.
const APPLY_ARGS: &[&str] = &[
    "apply",
    "--cached",
    "--recount",
    "--unidiff-zero",
    "--whitespace=nowarn",
];

/// Hunk- and line-level index operations backed by a [`ProcessPool`].
#[derive(Clone, Debug)]
pub struct PartialStaging {
    pool: Arc<ProcessPool>,
}

impl PartialStaging {
    /// Construct partial staging sharing `pool` with all other Git writes.
    #[must_use]
    pub fn new(pool: Arc<ProcessPool>) -> Self {
        Self { pool }
    }

    /// Compute the normalized unstaged diff (index → working tree).
    ///
    /// Hunk and line indices in the returned [`Diff`] can be passed directly to
    /// [`Self::stage`]. Untracked files do not appear until marked intent-to-add
    /// (which [`Self::stage`] does automatically for selected paths).
    pub async fn unstaged_diff(&self, repo_root: &Path) -> Result<Diff> {
        let out = self
            .pool
            .submit(CommandSpec::git(diff_args(false), repo_root)?)?
            .await?;
        Ok(into_core_diff(parse_diff(&out.stdout)))
    }

    /// Compute the normalized staged diff (HEAD → index).
    ///
    /// Hunk and line indices in the returned [`Diff`] can be passed directly to
    /// [`Self::unstage`].
    pub async fn staged_diff(&self, repo_root: &Path) -> Result<Diff> {
        let out = self
            .pool
            .submit(CommandSpec::git(diff_args(true), repo_root)?)?
            .await?;
        Ok(into_core_diff(parse_diff(&out.stdout)))
    }

    /// Compute a normalized diff between two commit-ish revs (`from..to`) without
    /// touching the index or working tree.
    ///
    /// Used by the pre-push review view to render the combined diff of all outgoing
    /// commits. Neither rev may start with `-` or contain shell metacharacters; the
    /// range is passed as a single explicit argument to `git diff`.
    pub async fn diff_range(&self, repo_root: &Path, from: &str, to: &str) -> Result<Diff> {
        validate_rev(from)?;
        validate_rev(to)?;
        let mut args: Vec<String> = diff_args(false).into_iter().map(str::to_owned).collect();
        args.push(format!("{from}..{to}"));
        let out = self
            .pool
            .submit(CommandSpec::git(args, repo_root)?)?
            .await?;
        Ok(into_core_diff(parse_diff(&out.stdout)))
    }

    /// Apply a unified diff patch to the index only.
    ///
    /// With `reverse = false` the patch's old side must match the current index;
    /// with `reverse = true` its new side must match the current index.
    pub async fn apply_patch(&self, repo_root: &Path, patch: &[u8], reverse: bool) -> Result<()> {
        let mut args = APPLY_ARGS.to_vec();
        if reverse {
            args.push("-R");
        }
        args.push("-");
        let spec = CommandSpec::git(args, repo_root)?.with_stdin(patch.to_vec());
        self.pool.submit(spec)?.await?;
        Ok(())
    }

    /// Stage the selected hunks or individual lines from the working tree.
    pub async fn stage(&self, repo_root: &Path, selections: &[HunkSelection]) -> Result<()> {
        self.apply_selections(repo_root, selections, false).await
    }

    /// Unstage the selected hunks or individual lines from the index.
    pub async fn unstage(&self, repo_root: &Path, selections: &[HunkSelection]) -> Result<()> {
        self.apply_selections(repo_root, selections, true).await
    }

    async fn apply_selections(
        &self,
        repo_root: &Path,
        selections: &[HunkSelection],
        reverse: bool,
    ) -> Result<()> {
        if selections.is_empty() {
            return Ok(());
        }
        // Group selections by path and hunk so multiple selections in one call produce
        // one synthesized patch per file (applied atomically by `git apply`).
        let mut grouped: BTreeMap<String, BTreeMap<usize, Option<BTreeSet<usize>>>> =
            BTreeMap::new();
        for selection in selections {
            let path = validate_rel_path(&selection.path)?;
            let hunks = grouped.entry(path).or_default();
            let slot = hunks.entry(selection.hunk_index).or_insert(None);
            match slot {
                Some(set) => {
                    if let Some(indices) = &selection.line_indices {
                        set.extend(indices.iter().copied());
                    } else {
                        *slot = None;
                    }
                }
                None => {
                    *slot = selection
                        .line_indices
                        .as_ref()
                        .map(|indices| indices.iter().copied().collect());
                }
            }
        }

        // Untracked files have no `git diff` output; `git add -N` creates an
        // intent-to-add entry so `git diff` emits a `new file mode` patch.
        let mut intent_added: Vec<String> = Vec::new();
        if !reverse {
            let status = status_at(repo_root)?;
            for path in grouped.keys() {
                let untracked = status.entries.iter().any(|entry| {
                    entry.path == *path
                        && entry.staged == StageStatus::Unmodified
                        && entry.unstaged == StageStatus::Untracked
                });
                if untracked {
                    self.pool
                        .submit(CommandSpec::git(["add", "-N", "--", path], repo_root)?)?
                        .await?;
                    intent_added.push(path.clone());
                }
            }
        }

        let mut applied: BTreeSet<String> = BTreeSet::new();
        let result = self
            .build_and_apply(repo_root, &grouped, reverse, &mut applied)
            .await;

        // Undo intent-to-add entries for paths that produced no actual index change,
        // and roll all of them back on failure so the index stays unchanged.
        let staging = Staging::new(Arc::clone(&self.pool));
        for path in &intent_added {
            if result.is_err() || !applied.contains(path) {
                let _ = staging.unstage_file(repo_root, path).await;
            }
        }
        result
    }

    async fn build_and_apply(
        &self,
        repo_root: &Path,
        grouped: &BTreeMap<String, BTreeMap<usize, Option<BTreeSet<usize>>>>,
        reverse: bool,
        applied: &mut BTreeSet<String>,
    ) -> Result<()> {
        let out = self
            .pool
            .submit(CommandSpec::git(diff_args(reverse), repo_root)?)?
            .await?;
        let files = parse_diff(&out.stdout);
        let mut patches: Vec<Vec<u8>> = Vec::new();
        let mut whole_files: Vec<String> = Vec::new();

        for (path, hunks) in grouped {
            let Some(file) = files.iter().find(|file| file.path == *path) else {
                return Err(GitError::backend(format!(
                    "no {} changes for {path}",
                    if reverse { "staged" } else { "unstaged" }
                )));
            };
            if file.binary {
                if hunks.len() == 1 && hunks.get(&0).is_some_and(Option::is_none) {
                    whole_files.push(path.clone());
                    continue;
                }
                return Err(GitError::backend(format!(
                    "cannot select individual lines of binary file {path}"
                )));
            }
            let patch = if file.hunks.is_empty() {
                // Metadata-only change (mode change, empty new/deleted file).
                if hunks.len() != 1 || !hunks.contains_key(&0) {
                    return Err(GitError::backend(format!(
                        "hunk index out of range for {path}"
                    )));
                }
                let mut header = Vec::new();
                for line in &file.header {
                    header.extend_from_slice(line);
                }
                header
            } else {
                synthesize_patch(file, hunks, reverse)?
            };
            if !patch.is_empty() {
                patches.push(patch);
                applied.insert(path.clone());
            }
        }

        if !whole_files.is_empty() {
            let staging = Staging::new(Arc::clone(&self.pool));
            for path in &whole_files {
                if reverse {
                    staging.unstage_file(repo_root, path).await?;
                } else {
                    staging.stage_file(repo_root, path).await?;
                }
                applied.insert(path.clone());
            }
        }
        for patch in &patches {
            self.apply_patch(repo_root, patch, reverse).await?;
        }
        Ok(())
    }
}

impl GitBackend {
    fn partial_root(&self, repo: &RepoId) -> Result<PathBuf> {
        Ok(crate::backend_repo_paths(self, repo)?.0)
    }

    /// Partial staging operations sharing this backend's process pool.
    #[must_use]
    pub fn partial_staging(&self) -> PartialStaging {
        PartialStaging::new(Arc::clone(self.pool()))
    }

    /// Normalized unstaged diff (index → working tree) for a registered repository.
    ///
    /// Its hunk and line indices match [`hallmark_core::VcsBackend::stage_hunks`] selections.
    pub async fn unstaged_diff(&self, repo: &RepoId) -> Result<Diff> {
        let root = self.partial_root(repo)?;
        self.partial_staging().unstaged_diff(&root).await
    }

    /// Normalized staged diff (HEAD → index) for a registered repository.
    ///
    /// Its hunk and line indices match [`hallmark_core::VcsBackend::unstage_hunks`] selections.
    pub async fn staged_diff(&self, repo: &RepoId) -> Result<Diff> {
        let root = self.partial_root(repo)?;
        self.partial_staging().staged_diff(&root).await
    }

    /// Apply a unified diff patch to a registered repository's index.
    pub async fn apply_index_patch(
        &self,
        repo: &RepoId,
        patch: &[u8],
        reverse: bool,
    ) -> Result<()> {
        let root = self.partial_root(repo)?;
        self.partial_staging()
            .apply_patch(&root, patch, reverse)
            .await
    }
}

/// Entry points wired into `VcsBackend::stage_hunks` / `unstage_hunks` in `backend.rs`.
pub(crate) async fn stage_selections(
    repo_root: &Path,
    pool: &Arc<ProcessPool>,
    selections: &[HunkSelection],
) -> Result<()> {
    PartialStaging::new(Arc::clone(pool))
        .stage(repo_root, selections)
        .await
}

pub(crate) async fn unstage_selections(
    repo_root: &Path,
    pool: &Arc<ProcessPool>,
    selections: &[HunkSelection],
) -> Result<()> {
    PartialStaging::new(Arc::clone(pool))
        .unstage(repo_root, selections)
        .await
}

/// One raw line of a unified diff, preserving its exact bytes and line ending.
#[derive(Clone, Debug)]
struct RawLine {
    /// Payload after the diff prefix, without the trailing EOL. For CRLF lines
    /// this still ends with `\r`, matching [`hallmark_core::DiffLine::text`].
    payload: Vec<u8>,
    /// Prefix byte: `b' '`, `b'+'` or `b'-'`.
    prefix: u8,
    /// Line ending: `b"\n"`, `b"\r\n"` or empty for a final unterminated line.
    eol: Vec<u8>,
    /// Verbatim `\ No newline at end of file` marker following this line, if any.
    no_newline_marker: Option<Vec<u8>>,
}

/// One `@@ ... @@` hunk of a raw unified diff.
#[derive(Clone, Debug)]
struct RawHunk {
    /// Complete header line including its EOL.
    header: Vec<u8>,
    old_start: u64,
    new_start: u64,
    /// Zero-based index matches [`Hunk::lines`].
    lines: Vec<RawLine>,
}

impl RawHunk {
    fn to_core(&self) -> Hunk {
        let mut old_line = self.old_start;
        let mut new_line = self.new_start;
        let mut lines = Vec::with_capacity(self.lines.len());
        for line in &self.lines {
            let (kind, old, new) = match line.prefix {
                b' ' => (LineKind::Context, Some(old_line), Some(new_line)),
                b'+' => (LineKind::Added, None, Some(new_line)),
                b'-' => (LineKind::Removed, Some(old_line), None),
                _ => continue,
            };
            if old.is_some() {
                old_line += 1;
            }
            if new.is_some() {
                new_line += 1;
            }
            lines.push(DiffLine {
                kind,
                text: String::from_utf8_lossy(&line.payload).into_owned(),
                old_line: old,
                new_line: new,
            });
        }
        Hunk {
            old_range: LineRange::new(self.old_start, old_line - self.old_start),
            new_range: LineRange::new(self.new_start, new_line - self.new_start),
            header: Some(String::from_utf8_lossy(line_without_eol(&self.header)).into_owned()),
            lines,
        }
    }
}

/// One file section of a raw unified diff.
#[derive(Clone, Debug)]
struct RawFileDiff {
    path: String,
    /// All lines before the first `@@`, including `diff --git`, modes and `---`/`+++`.
    header: Vec<Vec<u8>>,
    hunks: Vec<RawHunk>,
    binary: bool,
}

impl RawFileDiff {
    fn to_core(&self) -> FileDiff {
        let mut old_mode = None;
        let mut new_mode = None;
        let mut is_new = false;
        let mut is_deleted = false;
        for line in &self.header {
            if let Some(rest) = line.strip_prefix(b"new file mode ") {
                is_new = true;
                new_mode = parse_mode(line_without_eol(rest));
            } else if let Some(rest) = line.strip_prefix(b"deleted file mode ") {
                is_deleted = true;
                old_mode = parse_mode(line_without_eol(rest));
            } else if let Some(rest) = line.strip_prefix(b"old mode ") {
                old_mode = parse_mode(line_without_eol(rest));
            } else if let Some(rest) = line.strip_prefix(b"new mode ") {
                new_mode = parse_mode(line_without_eol(rest));
            }
        }
        let status = if is_new {
            FileStatus::Added
        } else if is_deleted {
            FileStatus::Deleted
        } else {
            FileStatus::Modified
        };
        FileDiff {
            path: self.path.clone(),
            status,
            old_mode,
            new_mode,
            rename: None,
            binary: self.binary.then_some(BinaryDiff {
                old_size: None,
                new_size: None,
                content_differs: true,
            }),
            hunks: if self.binary {
                Vec::new()
            } else {
                self.hunks.iter().map(RawHunk::to_core).collect()
            },
            mode_change_only: !self.binary && self.hunks.is_empty(),
        }
    }
}

/// Split raw diff bytes into lines, keeping each line's exact EOL bytes.
fn split_raw_lines(data: &[u8]) -> Vec<Vec<u8>> {
    let mut lines = Vec::new();
    let mut start = 0;
    for index in 0..data.len() {
        if data[index] == b'\n' {
            lines.push(data[start..=index].to_vec());
            start = index + 1;
        }
    }
    if start < data.len() {
        lines.push(data[start..].to_vec());
    }
    lines
}

/// EOL of a diff body line. Only `\n` is stripped: a preceding `\r` belongs to
/// the file's CRLF content and must stay in the line payload.
fn eol_of(line: &[u8]) -> &[u8] {
    if line.ends_with(b"\n") { b"\n" } else { b"" }
}

/// Strip the line terminator from diff header lines, hunk headers and paths.
fn line_without_eol(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r\n")
        .or_else(|| line.strip_suffix(b"\n"))
        .unwrap_or(line)
}

fn parse_diff(data: &[u8]) -> Vec<RawFileDiff> {
    let mut files: Vec<RawFileDiff> = Vec::new();
    let mut current_file: Option<usize> = None;
    let mut current_hunk: Option<usize> = None;
    for raw in split_raw_lines(data) {
        if raw.starts_with(b"diff --git ") {
            current_file = Some(files.len());
            current_hunk = None;
            // Fallback path for header-only diffs (mode changes, empty new/deleted
            // files, binary patches) that have no `---` / `+++` lines.
            let path = std::str::from_utf8(line_without_eol(&raw))
                .ok()
                .and_then(|line| line.strip_prefix("diff --git a/"))
                .and_then(|rest| rest.rsplit_once(" b/"))
                .map_or(String::new(), |(_, dest)| dest.to_owned());
            files.push(RawFileDiff {
                path,
                header: vec![raw],
                hunks: Vec::new(),
                binary: false,
            });
            continue;
        }
        let Some(file_index) = current_file else {
            continue;
        };
        if raw.starts_with(b"@@ ") {
            current_hunk = parse_hunk_header(&raw).map(|(old_start, new_start)| {
                files[file_index].hunks.push(RawHunk {
                    header: raw,
                    old_start,
                    new_start,
                    lines: Vec::new(),
                });
                files[file_index].hunks.len() - 1
            });
            continue;
        }
        if let Some(hunk_index) = current_hunk {
            let eol = eol_of(&raw).to_vec();
            let Some(&prefix) = raw.first() else {
                continue;
            };
            let lines = &mut files[file_index].hunks[hunk_index].lines;
            if matches!(prefix, b' ' | b'+' | b'-') {
                let payload = raw[1..raw.len() - eol.len()].to_vec();
                lines.push(RawLine {
                    payload,
                    prefix,
                    eol,
                    no_newline_marker: None,
                });
            } else if prefix == b'\\'
                && let Some(last) = lines.last_mut()
            {
                last.no_newline_marker = Some(raw);
            }
            continue;
        }
        let file = &mut files[file_index];
        if raw.starts_with(b"--- ") || raw.starts_with(b"+++ ") {
            let body = line_without_eol(&raw);
            let path = body.get(4..).unwrap_or_default();
            if path != b"/dev/null" {
                let stripped = path
                    .strip_prefix(b"a/")
                    .or_else(|| path.strip_prefix(b"b/"))
                    .unwrap_or(path);
                file.path = String::from_utf8_lossy(stripped).into_owned();
            }
        } else if raw.starts_with(b"GIT binary patch") || raw.starts_with(b"Binary files ") {
            file.binary = true;
        }
        file.header.push(raw);
    }
    files.retain(|file| !file.path.is_empty());
    files
}

fn into_core_diff(files: Vec<RawFileDiff>) -> Diff {
    Diff {
        files: files.iter().map(RawFileDiff::to_core).collect(),
        truncated: false,
    }
}

fn parse_hunk_header(raw: &[u8]) -> Option<(u64, u64)> {
    let body = line_without_eol(raw);
    let mut parts = body
        .split(|&byte| byte.is_ascii_whitespace())
        .filter(|p| !p.is_empty());
    if parts.next()? != b"@@" {
        return None;
    }
    let old = parse_range(parts.next()?)?;
    let new = parse_range(parts.next()?)?;
    Some((old.0, new.0))
}

/// Parse a unified range token such as `-1,4` or `+12` into `(start, count)`.
fn parse_range(token: &[u8]) -> Option<(u64, u64)> {
    let text = std::str::from_utf8(token).ok()?;
    let digits = text.strip_prefix(['-', '+'])?;
    match digits.split_once(',') {
        Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
        None => Some((digits.parse().ok()?, 1)),
    }
}

fn parse_mode(octal: &[u8]) -> Option<FileMode> {
    match octal {
        b"100644" | b"100664" | b"100600" => Some(FileMode::Regular),
        b"100755" | b"100700" => Some(FileMode::Executable),
        b"120000" => Some(FileMode::Symlink),
        b"160000" => Some(FileMode::Submodule),
        b"040000" => Some(FileMode::Directory),
        _ => None,
    }
}

/// Transform one diff line when synthesizing a patch for a line subset.
///
/// Returns `(prefix, keep)`. See the module docs for the staging / unstaging rules.
fn transform(prefix: u8, chosen: bool, reverse: bool) -> (u8, bool) {
    if chosen {
        return (prefix, true);
    }
    if reverse {
        match prefix {
            b'+' => (b' ', true),
            b'-' => (b'-', false),
            _ => (prefix, true),
        }
    } else {
        match prefix {
            b'-' => (b' ', true),
            b'+' => (b'+', false),
            _ => (prefix, true),
        }
    }
}

/// Return the section heading after the second `@@` and the original header EOL.
fn section_and_eol(header: &[u8]) -> (&[u8], &[u8]) {
    let eol = eol_of(header);
    let body = line_without_eol(header);
    let section = body
        .windows(2)
        .enumerate()
        .find(|(pos, pair)| *pos >= 2 && *pair == b"@@")
        .map_or(&[][..], |(pos, _)| &body[pos + 2..]);
    (section, eol)
}

/// Replace `/dev/null` and `new/deleted file mode` headers with a normal
/// modification header once both sides of the synthesized patch have a file.
fn normal_headers(path: &str, header: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = header
        .iter()
        .filter(|line| {
            !line.starts_with(b"new file mode ")
                && !line.starts_with(b"deleted file mode ")
                && !line.starts_with(b"index ")
                && !line.starts_with(b"--- ")
                && !line.starts_with(b"+++ ")
        })
        .cloned()
        .collect();
    out.push(format!("--- a/{path}\n").into_bytes());
    out.push(format!("+++ b/{path}\n").into_bytes());
    out
}

/// Synthesize a unified patch from the selected hunks and lines of `file`.
fn synthesize_patch(
    file: &RawFileDiff,
    selections: &BTreeMap<usize, Option<BTreeSet<usize>>>,
    reverse: bool,
) -> Result<Vec<u8>> {
    struct OutLine<'a> {
        prefix: u8,
        payload: &'a [u8],
        eol: &'a [u8],
        marker: Option<&'a [u8]>,
    }

    struct OutHunk<'a> {
        old_start: u64,
        orig_old_count: u64,
        header: &'a [u8],
        old_count: usize,
        new_count: usize,
        lines: Vec<OutLine<'a>>,
    }

    let mut out_hunks = Vec::with_capacity(selections.len());
    for (&hunk_index, selected) in selections {
        let hunk = file.hunks.get(hunk_index).ok_or_else(|| {
            GitError::backend(format!(
                "hunk index {hunk_index} out of range for {}",
                file.path
            ))
        })?;
        if let Some(indices) = selected
            && let Some(&bad) = indices.iter().find(|&&i| i >= hunk.lines.len())
        {
            return Err(GitError::backend(format!(
                "line index {bad} out of range for hunk {hunk_index} of {}",
                file.path
            )));
        }
        let mut lines = Vec::with_capacity(hunk.lines.len());
        for (line_index, line) in hunk.lines.iter().enumerate() {
            let chosen = selected
                .as_ref()
                .is_none_or(|indices| indices.contains(&line_index));
            let (prefix, keep) = transform(line.prefix, chosen, reverse);
            if keep {
                lines.push(OutLine {
                    prefix,
                    payload: line.payload.as_slice(),
                    eol: line.eol.as_slice(),
                    marker: line.no_newline_marker.as_deref(),
                });
            }
        }
        let old_count = lines
            .iter()
            .filter(|line| line.prefix == b' ' || line.prefix == b'-')
            .count();
        let new_count = lines
            .iter()
            .filter(|line| line.prefix == b' ' || line.prefix == b'+')
            .count();
        let orig_old_count = hunk.lines.iter().filter(|l| l.prefix != b'+').count() as u64;
        out_hunks.push(OutHunk {
            old_start: hunk.old_start,
            orig_old_count,
            header: &hunk.header,
            old_count,
            new_count,
            lines,
        });
    }

    // A selection containing no changed lines produces an empty (no-op) patch.
    if out_hunks
        .iter()
        .all(|hunk| hunk.lines.iter().all(|line| line.prefix == b' '))
    {
        return Ok(Vec::new());
    }

    let total_old: usize = out_hunks.iter().map(|hunk| hunk.old_count).sum();
    let total_new: usize = out_hunks.iter().map(|hunk| hunk.new_count).sum();
    let header = if file.header.iter().any(|l| l.starts_with(b"new file mode ")) && total_old > 0
        || file
            .header
            .iter()
            .any(|l| l.starts_with(b"deleted file mode "))
            && total_new > 0
    {
        normal_headers(&file.path, &file.header)
    } else {
        file.header.clone()
    };

    let mut patch = Vec::new();
    for line in &header {
        patch.extend_from_slice(line);
    }
    let mut delta: i64 = 0;
    for hunk in &out_hunks {
        let mut new_start = i64::try_from(hunk.old_start)
            .unwrap_or(i64::MAX)
            .saturating_add(delta);
        if hunk.orig_old_count == 0 {
            // Pure insertion hunk (`@@ -0,0 +1,N @@`): insertion begins at line 1
            // of the new side (or one past the preceding old line).
            new_start += 1;
        }
        if hunk.new_count == 0 && hunk.old_count > 0 {
            new_start = 0;
        }
        let new_start = new_start.max(0) as u64;
        delta += hunk.new_count as i64 - hunk.old_count as i64;
        let (section, eol) = section_and_eol(hunk.header);
        patch.extend_from_slice(
            format!(
                "@@ -{},{old} +{new_start},{new} @@",
                hunk.old_start,
                old = hunk.old_count,
                new = hunk.new_count,
            )
            .as_bytes(),
        );
        patch.extend_from_slice(section);
        patch.extend_from_slice(if eol.is_empty() { b"\n" } else { eol });
        for line in &hunk.lines {
            patch.push(line.prefix);
            patch.extend_from_slice(line.payload);
            patch.extend_from_slice(line.eol);
            if let Some(marker) = line.marker {
                patch.extend_from_slice(marker);
            }
        }
    }
    Ok(patch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_diff() -> &'static [u8] {
        // `\x20` keeps the leading context space intact across `\`-continued lines.
        b"diff --git a/f.txt b/f.txt\n\
          index 1111111..2222222 100644\n\
          --- a/f.txt\n\
          +++ b/f.txt\n\
          @@ -1,3 +1,3 @@ fn main()\n\
          \x20a\n\
          -1\r\n\
          +A\r\n\
          \x20b\n\
          \\ No newline at end of file\n"
    }

    #[test]
    fn split_raw_lines_preserves_crlf_and_final_eol() {
        let lines = split_raw_lines(b"a\r\nb\nc");
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], b"a\r\n");
        assert_eq!(lines[1], b"b\n");
        assert_eq!(lines[2], b"c");
        assert_eq!(eol_of(&lines[0]), b"\n");
        assert_eq!(eol_of(&lines[1]), b"\n");
        assert_eq!(eol_of(&lines[2]), b"");
    }

    #[test]
    fn parse_diff_builds_valid_core_hunks_with_crlf_and_no_newline_marker() {
        let files = parse_diff(sample_diff());
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "f.txt");
        assert_eq!(files[0].hunks.len(), 1);
        assert_eq!(files[0].hunks[0].lines.len(), 4);
        assert_eq!(
            files[0].hunks[0].lines[3].no_newline_marker.as_deref(),
            Some(b"\\ No newline at end of file\n".as_slice())
        );
        let diff = into_core_diff(files);
        diff.validate().expect("valid diff");
        let hunk = &diff.files[0].hunks[0];
        assert_eq!(hunk.old_range, LineRange::new(1, 3));
        assert_eq!(hunk.new_range, LineRange::new(1, 3));
        assert_eq!(hunk.lines[1].text, "1\r");
        assert_eq!(hunk.lines[2].text, "A\r");
        assert_eq!(hunk.lines[3].text, "b");
        assert_eq!(hunk.header.as_deref(), Some("@@ -1,3 +1,3 @@ fn main()"));
    }

    #[test]
    fn parse_diff_detects_modes_and_binary() {
        let files = parse_diff(
            b"diff --git a/script.sh b/script.sh\n\
              old mode 100644\n\
              new mode 100755\n\
              diff --git a/blob.bin b/blob.bin\n\
              index 000..111 100644\n\
              GIT binary patch\n\
              literal 2\n",
        );
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].to_core().old_mode, Some(FileMode::Regular));
        assert_eq!(files[0].to_core().new_mode, Some(FileMode::Executable));
        assert!(files[0].to_core().mode_change_only);
        assert!(files[1].to_core().binary.is_some());
        assert_eq!(files[1].to_core().status, FileStatus::Modified);
    }

    #[test]
    fn range_and_mode_parsers() {
        assert_eq!(parse_range(b"-1,4"), Some((1, 4)));
        assert_eq!(parse_range(b"+0,0"), Some((0, 0)));
        assert_eq!(parse_range(b"-12"), Some((12, 1)));
        assert_eq!(parse_range(b" bad"), None);
        assert_eq!(parse_mode(b"100755"), Some(FileMode::Executable));
        assert_eq!(parse_mode(b"120000"), Some(FileMode::Symlink));
        assert_eq!(parse_mode(b"999999"), None);
    }

    #[test]
    fn transform_rules_match_add_p_edit_semantics() {
        assert_eq!(transform(b'+', true, false), (b'+', true));
        assert_eq!(transform(b'+', false, false), (b'+', false));
        assert_eq!(transform(b'-', true, false), (b'-', true));
        assert_eq!(transform(b'-', false, false), (b' ', true));
        assert_eq!(transform(b' ', false, false), (b' ', true));

        assert_eq!(transform(b'+', true, true), (b'+', true));
        assert_eq!(transform(b'+', false, true), (b' ', true));
        assert_eq!(transform(b'-', true, true), (b'-', true));
        assert_eq!(transform(b'-', false, true), (b'-', false));
        assert_eq!(transform(b' ', false, true), (b' ', true));
    }

    #[test]
    fn synthesize_patch_selects_lines_and_preserves_crlf_and_marker() {
        let file = &parse_diff(sample_diff())[0];
        let mut selections = BTreeMap::new();
        selections.insert(0, Some(BTreeSet::from([2])));
        let patch = synthesize_patch(file, &selections, false).expect("patch");
        let text = String::from_utf8(patch).expect("utf8");
        assert!(text.contains("@@ -1,3 +1,4 @@ fn main()\n"), "{text}");
        assert!(text.contains(" 1\r\n"), "{text}");
        assert!(text.contains("+A\r\n"), "{text}");
        assert!(
            text.contains(" b\n\\ No newline at end of file\n"),
            "{text}"
        );
        assert!(!text.contains("-1\r\n"), "{text}");
    }

    #[test]
    fn synthesize_patch_returns_empty_for_empty_selection() {
        let file = &parse_diff(sample_diff())[0];
        let mut selections = BTreeMap::new();
        selections.insert(0, Some(BTreeSet::new()));
        assert!(
            synthesize_patch(file, &selections, false)
                .expect("patch")
                .is_empty()
        );
    }

    #[test]
    fn synthesize_patch_rejects_out_of_range_line_and_hunk() {
        let file = &parse_diff(sample_diff())[0];
        let mut selections = BTreeMap::new();
        selections.insert(0, Some(BTreeSet::from([99])));
        assert!(synthesize_patch(file, &selections, false).is_err());
        selections.clear();
        selections.insert(3, None);
        assert!(synthesize_patch(file, &selections, false).is_err());
    }

    #[test]
    fn synthesize_patch_handles_single_empty_added_line() {
        let raw = b"diff --git a/new.txt b/new.txt\n\
                    new file mode 100644\n\
                    index 0000000..8b13789\n\
                    --- /dev/null\n\
                    +++ b/new.txt\n\
                    @@ -0,0 +1 @@\n\
                    +\n";
        let file = &parse_diff(raw)[0];
        assert_eq!(file.path, "new.txt");
        assert_eq!(file.hunks.len(), 1);
        assert_eq!(file.hunks[0].lines.len(), 1);
        let patch = synthesize_patch(file, &BTreeMap::from([(0, None)]), false).expect("patch");
        assert!(
            String::from_utf8(patch)
                .expect("utf8")
                .contains("@@ -0,0 +1,1 @@\n+\n")
        );
    }

    #[test]
    fn validate_rev_rejects_unsafe_revisions() {
        assert!(validate_rev("HEAD").is_ok());
        assert!(validate_rev("origin/main").is_ok());
        assert!(validate_rev("HEAD~3").is_ok());
        assert!(validate_rev("abc1234").is_ok());
        assert!(validate_rev("").is_err());
        assert!(validate_rev("--help").is_err());
        assert!(validate_rev("main..HEAD").is_err());
        assert!(validate_rev("HEAD;rm").is_err());
    }

    #[test]
    fn diff_args_are_stable_for_ui_consumers() {
        assert_eq!(
            diff_args(false),
            vec![
                "-c",
                "core.quotepath=false",
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--no-renames",
                "--binary",
            ]
        );
        assert_eq!(diff_args(true).last(), Some(&"--cached"));
    }
}

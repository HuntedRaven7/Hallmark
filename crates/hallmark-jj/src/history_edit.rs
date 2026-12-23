//! History editing backed by jj: split (by file, hunk or line), squash into a
//! parent and absorb into ancestor changes.
//!
//! File-level split uses `jj split` directly with filesets, so jj keeps
//! conflicts and binary files first-class. Hunk- and line-level split compute
//! the exact selected tree content from [`hallmark_core::Diff`] (built on
//! `jj diff --git`) and apply it to the mutable working-copy change, then place
//! the remaining changes in a new child change. No external diff editor or TUI
//! is required, so this works in a headless desktop UI and on all platforms.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use hallmark_core::{
    Change, ChangeId, CoreError, FileStatus, Hunk, HunkSelection, LineKind, LineRange, RepoId,
    Result, VcsBackend, VcsCapability, require_vcs,
};

use crate::JjBackend;
use crate::conflict::safe_relative_path;

/// Which part of a change should be placed in the first (selected) change of a
/// split.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SplitSelection {
    /// Select whole files (passed as jj filesets to `jj split`).
    Files(Vec<String>),
    /// Select whole hunks, identified by `(path, hunk_index)`.
    Hunks(Vec<HunkSelection>),
    /// Select individual lines, identified by `(path, hunk_index, line_indices)`.
    Lines(Vec<HunkSelection>),
}

impl Default for SplitSelection {
    fn default() -> Self {
        Self::Files(Vec::new())
    }
}

impl SplitSelection {
    /// Whether this selection works on text hunks (as opposed to jj filesets).
    #[must_use]
    pub fn is_hunk_based(&self) -> bool {
        matches!(self, Self::Hunks(_) | Self::Lines(_))
    }

    /// The `HunkSelection` entries, if this is a hunk- or line-based selection.
    #[must_use]
    pub fn hunks(&self) -> &[HunkSelection] {
        match self {
            Self::Hunks(list) | Self::Lines(list) => list,
            Self::Files(_) => &[],
        }
    }
}

/// Parameters for [`JjBackend::split`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitRequest {
    /// Revision to split (defaults to the working-copy change `@`).
    pub rev: Option<String>,
    pub selection: SplitSelection,
    /// Description for the selected (first) change.
    pub selected_message: Option<String>,
    /// Description for the remaining (second) change.
    pub remaining_message: Option<String>,
}

/// Outcome of [`JjBackend::split`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitResult {
    /// The change containing the selected files/hunks/lines.
    pub first: Change,
    /// The new child change containing everything that was not selected (now `@`).
    pub second: Change,
}

/// Parameters for [`JjBackend::squash`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SquashRequest {
    /// Source revision (defaults to `@`).
    pub from: Option<String>,
    /// Destination revision (defaults to the source's parent).
    pub into: Option<String>,
    /// Move only changes to these paths.
    pub paths: Vec<String>,
    /// Description for the destination; when `None`, jj uses the destination's
    /// existing description (avoiding an interactive editor prompt).
    pub message: Option<String>,
    /// Keep the source change even if it becomes empty.
    pub keep_emptied: bool,
}

/// Parameters for [`JjBackend::absorb`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbsorbRequest {
    /// Source revision (defaults to `@`).
    pub from: Option<String>,
    /// Destination ancestors (defaults to `mutable()`).
    pub into: Vec<String>,
    /// Absorb only changes to these paths.
    pub paths: Vec<String>,
    /// Hand off to jj's interactive diff editor (`jj absorb --interactive`).
    pub interactive: bool,
}

/// Turn LF-separated text into lines (without the trailing empty element),
/// keeping CR from CRLF intact, and report whether the text ended with an LF.
fn split_lines(text: &str) -> (Vec<String>, bool) {
    let trailing = text.ends_with('\n');
    let body = if trailing {
        &text[..text.len() - 1]
    } else {
        text
    };
    let lines = if body.is_empty() {
        Vec::new()
    } else {
        body.split('\n').map(str::to_owned).collect()
    };
    (lines, trailing)
}

/// Join LF-separated lines, preserving whether the text ended with an LF.
fn join_lines(lines: &[String], trailing_lf: bool) -> String {
    if lines.is_empty() {
        String::new()
    } else {
        let mut text = lines.join("\n");
        if trailing_lf {
            text.push('\n');
        }
        text
    }
}

/// Build the hunk that applies the selected edits of `hunk` to its *old* side.
///
/// `selected` is `None` to select all `Added`/`Removed` lines in the hunk, or
/// 0-based indices into [`Hunk::lines`]. Unselected `Added` lines are dropped
/// and unselected `Removed` lines are kept as context, so applying the result
/// to the old text produces exactly the selected content.
pub fn selected_hunk(hunk: &Hunk, selected: Option<&[usize]>) -> Result<Option<Hunk>> {
    hunk.validate()?;
    let mut lines = Vec::with_capacity(hunk.lines.len());
    let mut next_new = hunk.new_range.start;
    let mut has_edit = false;

    for (index, line) in hunk.lines.iter().enumerate() {
        let is_selected = match selected {
            None => line.kind != LineKind::Context,
            Some(indices) => indices.contains(&index) && line.kind != LineKind::Context,
        };
        let (kind, new_line) = match line.kind {
            LineKind::Context => (LineKind::Context, Some(next_new)),
            LineKind::Added if is_selected => {
                has_edit = true;
                (LineKind::Added, Some(next_new))
            }
            LineKind::Removed if is_selected => {
                has_edit = true;
                (LineKind::Removed, None)
            }
            LineKind::Added => continue,
            LineKind::Removed => (LineKind::Context, Some(next_new)),
        };
        if new_line.is_some() {
            next_new += 1;
        }
        lines.push(hallmark_core::DiffLine {
            kind,
            text: line.text.clone(),
            old_line: line.old_line,
            new_line,
        });
    }

    if !has_edit {
        return Ok(None);
    }
    let result = Hunk {
        old_range: hunk.old_range,
        new_range: LineRange::new(hunk.new_range.start, next_new - hunk.new_range.start),
        header: None,
        lines,
    };
    result.validate()?;
    Ok(Some(result))
}

/// Apply the selected hunks/lines of `hunks` to `old_text`, returning the file
/// content for the first (selected) change.
///
/// `selections` holds one optional line-index selection per hunk index; `None`
/// selects the whole hunk. Hunks without an entry have all their edits reverted.
pub fn apply_selected_hunks(
    old_text: &str,
    hunks: &[Hunk],
    selections: &[Option<Vec<usize>>],
) -> Result<String> {
    let trailing = old_text.ends_with('\n');
    apply_selected_hunks_with_trailing_lf(old_text, hunks, selections, trailing)
}

/// Same as [`apply_selected_hunks`], but with an explicit trailing-LF policy
/// derived from the change's full file content (needed when adding lines to an
/// initially empty file).
pub fn apply_selected_hunks_with_trailing_lf(
    old_text: &str,
    hunks: &[Hunk],
    selections: &[Option<Vec<usize>>],
    trailing_lf: bool,
) -> Result<String> {
    let (mut lines, old_trailing) = split_lines(old_text);
    let mut trailing = trailing_lf || old_trailing;
    for (index, hunk) in hunks.iter().enumerate() {
        let selection = selections.get(index).and_then(Option::as_deref);
        if let Some(reduced) = selected_hunk(hunk, selection)? {
            lines = reduced.apply_to_lines(&lines)?;
        }
    }
    // Context-only hunks at the end of a file can carry the trailing-newline
    // marker ("\ No newline at end of file"); retain the input's convention.
    if lines.is_empty() {
        trailing = false;
    }
    Ok(join_lines(&lines, trailing))
}

fn selections_for_path(
    path: &str,
    file: &hallmark_core::FileDiff,
    selection: &SplitSelection,
) -> Result<Vec<Option<Vec<usize>>>> {
    // `None` selects the whole hunk; `Some(indices)` selects specific lines
    // (an empty vector selects none). Unselected hunks therefore start with
    // `Some(Vec::new())`.
    let mut per_hunk = vec![Some(Vec::new()); file.hunks.len()];
    if !selection.is_hunk_based() {
        return Ok(per_hunk);
    }
    for entry in selection.hunks() {
        if entry.path != path {
            continue;
        }
        let hunk = file.hunks.get(entry.hunk_index).ok_or_else(|| {
            CoreError::Backend(format!(
                "hunk index {} out of range for {path}",
                entry.hunk_index
            ))
        })?;
        if let Some(indices) = &entry.line_indices {
            if let Some(&bad) = indices.iter().find(|&&i| i >= hunk.lines.len()) {
                return Err(CoreError::Backend(format!(
                    "line index {bad} out of range in hunk {} of {path}",
                    entry.hunk_index
                )));
            }
            per_hunk[entry.hunk_index] = Some(indices.clone());
        } else {
            per_hunk[entry.hunk_index] = None;
        }
    }
    Ok(per_hunk)
}

fn safe_paths(paths: &[String]) -> Result<Vec<String>> {
    paths
        .iter()
        .map(|p| {
            let path = safe_relative_path(p)?;
            if path.is_empty() {
                return Err(CoreError::Backend("empty path in history edit".to_owned()));
            }
            Ok(path.to_owned())
        })
        .collect()
}

impl JjBackend {
    fn require_history_edit(&self, cap: VcsCapability) -> Result<()> {
        require_vcs(self.name(), self.capabilities(), &[cap])
    }

    /// Split a change into a selected first change and a remaining child change.
    ///
    /// For `SplitSelection::Files`, `jj split` is used directly (preserving
    /// binary files and first-class conflicts). For hunk/line selections, the
    /// selected text is computed from the normalized diff and applied to the
    /// mutable working-copy change; conflicted changes cannot be split by hunk
    /// or line because that would require materializing conflict markers.
    pub async fn split(&self, repo: &RepoId, request: SplitRequest) -> Result<SplitResult> {
        self.require_version()?;
        self.require_history_edit(VcsCapability::Split)?;
        let root = self.root_of(repo)?;
        let rev = request.rev.as_deref().unwrap_or("@");
        let rev = Self::check_rev(rev)?.to_owned();
        let row = self
            .log_rows(&root, Some(&rev), Some(1))?
            .into_iter()
            .next()
            .ok_or_else(|| CoreError::NotFound {
                kind: "change",
                id: rev.clone(),
            })?;
        let change_id = row.change_id.clone();

        match &request.selection {
            SplitSelection::Files(files) => {
                let safe = safe_paths(files)?;
                if safe.is_empty() {
                    return Err(CoreError::Backend(
                        "split by file requires at least one path".to_owned(),
                    ));
                }
                // `jj edit` makes the target change `@` so the remaining change
                // reliably becomes the new working-copy change.
                self.cli.write(&root, &["edit", &change_id])?;
                let mut args = vec!["split", "-r", "@"];
                let message;
                if let Some(msg) = &request.selected_message {
                    message = msg.clone();
                    args.push("-m");
                    args.push(&message);
                }
                args.push("--");
                let refs: Vec<&str> = safe.iter().map(String::as_str).collect();
                args.extend(refs);
                self.cli.write(&root, &args)?;
                if let Some(msg) = &request.remaining_message {
                    self.cli.write(&root, &["describe", "-r", "@", "-m", msg])?;
                }
            }
            SplitSelection::Hunks(_) | SplitSelection::Lines(_) => {
                if row.conflict {
                    return Err(CoreError::Backend(
                        "conflicted changes must be resolved or split by file, not by hunk or line"
                            .to_owned(),
                    ));
                }
                if row.parents.len() != 1 {
                    return Err(CoreError::Backend(
                        "hunk/line split requires a change with exactly one parent".to_owned(),
                    ));
                }
                if request.selection.hunks().is_empty() {
                    return Err(CoreError::Backend(
                        "split by hunk or line requires a selection".to_owned(),
                    ));
                }
                let diff = self.diff(repo, &ChangeId::new(&change_id)).await?;
                diff.validate()?;
                for file in &diff.files {
                    if file.binary.is_some() || file.mode_change_only {
                        return Err(CoreError::Backend(format!(
                            "cannot split {} by hunk or line (binary or mode-only change)",
                            file.path
                        )));
                    }
                }
                for selection in request.selection.hunks() {
                    let path = safe_relative_path(&selection.path)?.to_owned();
                    let file = diff.file(&path).ok_or_else(|| {
                        CoreError::Backend(format!(
                            "{path} has no diff hunks in change {change_id}"
                        ))
                    })?;
                    let _ = selections_for_path(&path, file, &request.selection)?;
                }

                self.cli.write(&root, &["edit", &change_id])?;
                // Capture the original file contents of every changed path
                // before rewriting the working copy for the selected change.
                let mut originals: Vec<(String, Option<Vec<u8>>)> = Vec::new();
                let mut selected_states: Vec<(String, Option<String>)> = Vec::new();
                let parent_rev = format!("{change_id}-");
                for file in &diff.files {
                    let path = &file.path;
                    let full = root.join(path);
                    let current = if full.is_file() {
                        let bytes = fs::read(&full).map_err(|e| {
                            CoreError::Backend(format!("cannot read {}: {e}", full.display()))
                        })?;
                        Some(bytes)
                    } else {
                        None
                    };
                    let current_trailing = current
                        .as_deref()
                        .is_some_and(|bytes| bytes.ends_with(b"\n"));
                    originals.push((path.clone(), current));

                    let parent_exists = self.path_in_rev(&root, &parent_rev, path)?;
                    let old_text = if parent_exists {
                        self.cli
                            .output(&root, &["file", "show", "-r", &parent_rev, "--", path])?
                    } else {
                        String::new()
                    };
                    let per_hunk = selections_for_path(path, file, &request.selection)?;
                    let selected_text = apply_selected_hunks_with_trailing_lf(
                        &old_text,
                        &file.hunks,
                        &per_hunk,
                        current_trailing,
                    )?;
                    let deleted = selected_text.is_empty()
                        && (!parent_exists || file.status == FileStatus::Deleted);
                    let desired = if deleted { None } else { Some(selected_text) };
                    selected_states.push((path.clone(), desired));
                }

                for (path, desired) in &selected_states {
                    Self::write_working_file(&root, path, desired.as_deref().map(str::as_bytes))?;
                }
                if let Some(msg) = &request.selected_message {
                    self.cli
                        .write(&root, &["describe", "-r", &change_id, "-m", msg])?;
                }
                // `jj new` snapshots the selected content into the first change
                // and opens a new child change for the remaining content.
                match &request.remaining_message {
                    Some(msg) => self.cli.write(&root, &["new", "-m", msg])?,
                    None => self.cli.write(&root, &["new"])?,
                };
                for (path, original) in &originals {
                    Self::write_working_file(&root, path, original.as_deref())?;
                }
                // Trigger a working-copy snapshot so the remaining change has
                // the full original content.
                self.cli.output(&root, &["status"])?;
            }
        }

        let first = self.change(repo, &ChangeId::new(&change_id)).await?;
        let second = self.change(repo, &ChangeId::new("@")).await?;
        Ok(SplitResult { first, second })
    }

    /// Open jj's built-in interactive diff editor for a change
    /// (`jj split --interactive`). Useful when the UI wants to hand off to the
    /// user's configured `ui.diff-editor`.
    pub async fn interactive_split(
        &self,
        repo: &RepoId,
        rev: Option<&str>,
        message: Option<&str>,
    ) -> Result<SplitResult> {
        self.require_version()?;
        self.require_history_edit(VcsCapability::Split)?;
        let root = self.root_of(repo)?;
        let rev = Self::check_rev(rev.unwrap_or("@"))?.to_owned();
        let row = self
            .log_rows(&root, Some(&rev), Some(1))?
            .into_iter()
            .next()
            .ok_or_else(|| CoreError::NotFound {
                kind: "change",
                id: rev.clone(),
            })?;
        let mut args = vec!["split", "-r", &row.change_id, "--interactive"];
        let msg;
        if let Some(message) = message {
            msg = message.to_owned();
            args.push("-m");
            args.push(&msg);
        }
        self.cli.write(&root, &args)?;
        Ok(SplitResult {
            first: self.change(repo, &ChangeId::new(&row.change_id)).await?,
            second: self.change(repo, &ChangeId::new("@")).await?,
        })
    }

    /// Squash changes from `from` into `into` (default: `@` into `@-`).
    /// Returns the destination change.
    pub async fn squash(&self, repo: &RepoId, request: SquashRequest) -> Result<Change> {
        self.require_version()?;
        self.require_history_edit(VcsCapability::Squash)?;
        let root = self.root_of(repo)?;
        let from = request.from.as_deref().unwrap_or("@");
        let from = Self::check_rev(from)?.to_owned();
        let from_row = self
            .log_rows(&root, Some(&from), Some(1))?
            .into_iter()
            .next()
            .ok_or_else(|| CoreError::NotFound {
                kind: "change",
                id: from.clone(),
            })?;
        let dest_rev = match &request.into {
            Some(into) => Self::check_rev(into)?.to_owned(),
            None => format!("{}-", from_row.change_id),
        };
        let dest_row = self
            .log_rows(&root, Some(&dest_rev), Some(1))?
            .into_iter()
            .next()
            .ok_or_else(|| CoreError::NotFound {
                kind: "change",
                id: dest_rev.clone(),
            })?;

        let mut args = vec!["squash"];
        match &request.into {
            Some(_) => {
                args.push("-f");
                args.push(&from);
                args.push("-t");
                args.push(&dest_rev);
            }
            None => {
                args.push("-r");
                args.push(&from);
            }
        }
        match &request.message {
            Some(msg) => {
                args.push("-m");
                args.push(msg);
            }
            None => args.push("-u"),
        }
        if request.keep_emptied {
            args.push("-k");
        }
        let paths = safe_paths(&request.paths)?;
        if !paths.is_empty() {
            args.push("--");
            let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
            args.extend(refs);
        }
        self.cli.write(&root, &args)?;
        self.change(repo, &ChangeId::new(&dest_row.change_id)).await
    }

    /// Absorb changes from `from` into the closest mutable ancestors where the
    /// corresponding lines were last modified. Returns the resulting mutable
    /// stack (newest first).
    pub async fn absorb(&self, repo: &RepoId, request: AbsorbRequest) -> Result<Vec<Change>> {
        self.require_version()?;
        self.require_history_edit(VcsCapability::Absorb)?;
        let root = self.root_of(repo)?;
        let mut args = vec!["absorb"];
        let from;
        if let Some(rev) = &request.from {
            from = Self::check_rev(rev)?.to_owned();
            args.push("-f");
            args.push(&from);
        }
        let into: Vec<String> = request
            .into
            .iter()
            .map(|rev| Ok(Self::check_rev(rev)?.to_owned()))
            .collect::<Result<_>>()?;
        for rev in &into {
            args.push("-t");
            args.push(rev);
        }
        if request.interactive {
            args.push("--interactive");
        }
        let paths = safe_paths(&request.paths)?;
        if !paths.is_empty() {
            args.push("--");
            let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
            args.extend(refs);
        }
        self.cli.write(&root, &args)?;

        let rows = self.log_rows(&root, Some("::@"), Some(8))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(self.change(repo, &ChangeId::new(row.change_id)).await?);
        }
        Ok(out)
    }

    fn path_in_rev(&self, root: &Path, rev: &str, path: &str) -> Result<bool> {
        let stdout = self
            .cli
            .output(root, &["file", "list", "-r", rev, "--", path])?;
        Ok(stdout.lines().any(|line| line.trim() == path))
    }

    fn write_working_file(root: &Path, path: &str, content: Option<&[u8]>) -> Result<()> {
        let full = root.join(path);
        match content {
            Some(text) => {
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        CoreError::Backend(format!("cannot create {}: {e}", parent.display()))
                    })?;
                }
                fs::write(&full, text).map_err(|e| {
                    CoreError::Backend(format!("cannot write {}: {e}", full.display()))
                })?;
            }
            None => {
                if full.exists() {
                    fs::remove_file(&full).map_err(|e| {
                        CoreError::Backend(format!("cannot remove {}: {e}", full.display()))
                    })?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    use crate::diff::{DiffEntry, parse_git_diff};

    fn text_from_lines(lines: &[String]) -> String {
        if lines.is_empty() {
            String::new()
        } else {
            format!("{}\n", lines.join("\n"))
        }
    }

    /// Single-hunk unified diff between two line vectors (common prefix and
    /// suffix are context; the middle is Removed followed by Added).
    fn one_hunk_diff(old: &[String], new: &[String]) -> Hunk {
        let prefix = old
            .iter()
            .zip(new.iter())
            .take_while(|(a, b)| a == b)
            .count();
        let suffix = old[prefix..]
            .iter()
            .rev()
            .zip(new[prefix..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let mut raw: Vec<(LineKind, &str)> = Vec::new();
        for line in &old[..prefix] {
            raw.push((LineKind::Context, line.as_str()));
        }
        for line in &old[prefix..old.len() - suffix] {
            raw.push((LineKind::Removed, line.as_str()));
        }
        for line in &new[prefix..new.len() - suffix] {
            raw.push((LineKind::Added, line.as_str()));
        }
        for line in &new[new.len() - suffix..] {
            raw.push((LineKind::Context, line.as_str()));
        }
        Hunk::from_parts(1, 1, None, &raw)
    }

    #[test]
    fn split_by_selected_line_composes_with_remaining_lines() {
        let old = "a\nb\nc\nd\ne\n";
        let new = "a\nB1\nB2\nc\nd\nE\n";
        // Interleaved unified-diff hunk, as emitted by `jj diff --git`.
        let hunk = Hunk::from_parts(
            1,
            1,
            None,
            &[
                (LineKind::Context, "a"),
                (LineKind::Removed, "b"),
                (LineKind::Added, "B1"),
                (LineKind::Added, "B2"),
                (LineKind::Context, "c"),
                (LineKind::Context, "d"),
                (LineKind::Removed, "e"),
                (LineKind::Added, "E"),
            ],
        );
        let line_index = hunk
            .lines
            .iter()
            .position(|line| line.text == "B1")
            .unwrap();
        let selected = apply_selected_hunks(
            old,
            std::slice::from_ref(&hunk),
            &[Some(vec![line_index])], // only Added("B1")
        )
        .unwrap();
        assert_eq!(selected, "a\nb\nB1\nc\nd\ne\n");
        let selected_lines: Vec<String> = selected.lines().map(str::to_owned).collect();
        let new_lines: Vec<String> = new.lines().map(str::to_owned).collect();
        let remaining = one_hunk_diff(&selected_lines, &new_lines);
        assert_eq!(
            apply_selected_hunks(&selected, std::slice::from_ref(&remaining), &[None]).unwrap(),
            new
        );
    }

    #[test]
    fn whole_hunk_and_empty_selections_are_valid() {
        let old = vec!["a".to_owned(), "b".to_owned()];
        let new = vec!["a".to_owned(), "B".to_owned()];
        let hunk = one_hunk_diff(&old, &new);
        assert_eq!(
            apply_selected_hunks(&text_from_lines(&old), std::slice::from_ref(&hunk), &[None])
                .unwrap(),
            text_from_lines(&new)
        );
        assert_eq!(
            apply_selected_hunks(&text_from_lines(&old), &[hunk], &[Some(vec![])]).unwrap(),
            text_from_lines(&old)
        );
    }

    #[test]
    fn selections_are_validated_against_hunks_and_paths() {
        let raw = "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,1 +1,1 @@\n-a\n+A\n";
        let entries = vec![DiffEntry {
            path: "f.txt".to_owned(),
            status: "M".to_owned(),
            source_type: "F".to_owned(),
            target_type: "F".to_owned(),
            source_executable: false,
            target_executable: false,
            source_conflict: false,
            target_conflict: false,
        }];
        let diff = parse_git_diff(raw, &entries).unwrap();
        let selection = SplitSelection::Hunks(vec![HunkSelection {
            path: "f.txt".to_owned(),
            hunk_index: 0,
            line_indices: Some(vec![9]),
        }]);
        assert!(selections_for_path("f.txt", diff.file("f.txt").unwrap(), &selection).is_err());

        let whole = SplitSelection::Hunks(vec![HunkSelection {
            path: "f.txt".to_owned(),
            hunk_index: 0,
            line_indices: None,
        }]);
        assert_eq!(
            selections_for_path("f.txt", diff.file("f.txt").unwrap(), &whole).unwrap(),
            vec![None]
        );
        let lines = SplitSelection::Lines(vec![HunkSelection {
            path: "f.txt".to_owned(),
            hunk_index: 0,
            line_indices: Some(vec![1]),
        }]);
        assert_eq!(
            selections_for_path("f.txt", diff.file("f.txt").unwrap(), &lines).unwrap(),
            vec![Some(vec![1])]
        );
    }

    fn line_strategy() -> impl Strategy<Value = String> {
        prop_oneof![
            Just("alpha".to_owned()),
            Just("beta".to_owned()),
            Just("gamma\r".to_owned()),
            "[a-z]{0,8}".prop_map(|s| format!("{s}\r")),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(96))]

        #[test]
        fn selected_plus_remaining_edits_reconstruct_original_diff(
            old in prop::collection::vec(line_strategy(), 0..8),
            new in prop::collection::vec(line_strategy(), 0..8),
            pick in prop::collection::vec(any::<bool>(), 0..24),
        ) {
            prop_assume!(old != new);
            let hunk = one_hunk_diff(&old, &new);
            let edit_indices: Vec<usize> = hunk.lines.iter().enumerate()
                .filter(|(_, l)| l.kind != LineKind::Context)
                .map(|(i, _)| i)
                .collect();
            let selected: Vec<usize> = edit_indices.iter().copied()
                .zip(pick.iter().copied().chain(std::iter::repeat(false)))
                .filter(|(_, chosen)| *chosen)
                .map(|(i, _)| i)
                .collect();
            let old_text = text_from_lines(&old);
            let new_text = text_from_lines(&new);
            let selected_text = apply_selected_hunks_with_trailing_lf(
                &old_text,
                std::slice::from_ref(&hunk),
                &[Some(selected.clone())],
                true,
            );
            prop_assert!(selected_text.is_ok(), "selected hunks: {selected_text:?}");
            let selected_text = selected_text.unwrap();
            let selected_lines: Vec<String> = if selected_text.is_empty() {
                Vec::new()
            } else {
                selected_text
                    .strip_suffix('\n')
                    .unwrap_or(&selected_text)
                    .split('\n')
                    .map(str::to_owned)
                    .collect()
            };
            let recomposed = if selected_text == new_text {
                new_text.clone()
            } else {
                let remaining = one_hunk_diff(&selected_lines, &new);
                let result = apply_selected_hunks_with_trailing_lf(
                    &selected_text,
                    &[remaining],
                    &[None],
                    true,
                );
                prop_assert!(result.is_ok(), "remaining hunks: {result:?}");
                result.unwrap()
            };
            prop_assert_eq!(recomposed, new_text);
        }

        #[test]
        fn selected_hunk_preserves_crlf_lines(
            old in prop::collection::vec("[a-z]{1,5}\r", 1..6),
            extra in prop::collection::vec("[a-z]{1,5}\r", 0..4),
        ) {
            let mut new = old.clone();
            new.extend(extra);
            let hunk = one_hunk_diff(&old, &new);
            let all_added: Vec<usize> = hunk.lines.iter().enumerate()
                .filter(|(_, l)| l.kind == LineKind::Added)
                .map(|(i, _)| i)
                .collect();
            let selected = apply_selected_hunks(
                &text_from_lines(&old),
                &[hunk],
                &[Some(all_added)],
            );
            prop_assert!(selected.is_ok(), "hunk: {selected:?}");
            prop_assert_eq!(selected.unwrap(), text_from_lines(&new));
        }
    }
}

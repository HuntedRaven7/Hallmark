//! Plain-language undo built from three sources: Git's HEAD reflog, Hallmark's
//! byte-exact discard snapshots, and automatic stash backups.
//!
//! [`UndoEntry`] is a UI-ready description such as `"Undo: rebased 3 commits onto main"`
//! or `"Undo: discarded 2 files in src/"`. [`UndoPlan`] explains what an undo will
//! restore and warns before any destructive step; [`UndoManager::undo`] restores
//! HEAD, index and working tree where safe and refuses with a clear warning when
//! uncommitted changes or an in-progress conflict would be lost.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hallmark_core::{
    Author, ChangeId, CommitId, Operation, OperationId, OperationKind, RepoId, VcsCapability,
};
use serde::{Deserialize, Serialize};

use crate::backend::GitBackend;
use crate::detect::require_git_capability;
use crate::error::{GitError, Result};
use crate::process::ProcessPool;
use crate::staging::{Staging, UndoKind, UndoSnapshot};
use crate::stash::{StashAction, StashManager};
use crate::status::{StageStatus, status_at};

/// File below `<git-dir>/hallmark-undo` recording operations already undone.
const CONSUMED_FILE: &str = "consumed-operations.json";

/// Where an undo entry came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UndoEntryKind {
    /// A commit, rebase, merge, checkout, reset or other HEAD reflog event.
    Reflog,
    /// A Hallmark discard snapshot (exact index + working-tree bytes).
    DiscardSnapshot,
    /// An automatic stash backup saved on a branch switch.
    StashBackup,
}

/// One entry in the plain-language undo list, newest first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoEntry {
    pub id: OperationId,
    pub kind: UndoEntryKind,
    /// Plain-language action to undo, e.g. `"Undo: rebased 3 commits onto main"`.
    pub description: String,
    /// Extra context (commit range, paths, stash label).
    pub detail: String,
    pub timestamp: i64,
    pub author: Option<Author>,
    pub operation_kind: OperationKind,
    /// HEAD to restore when undoing a reflog operation.
    pub target_head: Option<CommitId>,
    /// HEAD when the undo list was computed.
    pub current_head: Option<CommitId>,
    /// Exact snapshot to restore for a discarded file.
    pub snapshot: Option<UndoSnapshot>,
    /// Automatic stash token and branch to restore.
    pub stash_token: Option<String>,
    pub stash_branch: Option<String>,
    /// Normalized domain operation for history views.
    pub operation: Operation,
    /// Reflog index (`HEAD@{n}`) for reflog-backed entries.
    pub reflog_index: Option<usize>,
    /// Whether an automatic restore is safe in the current working-tree state.
    pub safe: bool,
    /// Warning shown to the user when the undo is not automatically safe.
    pub warning: Option<String>,
}

impl UndoEntry {
    /// Convert to a normalized [`Operation`].
    #[must_use]
    pub fn to_operation(&self) -> Operation {
        self.operation.clone()
    }
}

/// Preview of what an undo will do, with plain-language steps and warnings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoPlan {
    pub entry: UndoEntry,
    pub will_restore_head: bool,
    pub will_restore_worktree: bool,
    pub warnings: Vec<String>,
    pub steps: Vec<String>,
}

/// Result of performing an undo.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoOutcome {
    pub entry: UndoEntry,
    pub restored_head: Option<CommitId>,
    pub restored_worktree: bool,
    pub warnings: Vec<String>,
    /// Plain-language description of the steps that were performed.
    pub actions: Vec<String>,
}

/// One parsed `git reflog show HEAD` row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReflogRow {
    index: usize,
    oid: String,
    prev_oid: Option<String>,
    subject: String,
    timestamp: i64,
    author: Option<Author>,
}

/// Stable operation id for a reflog row (survives index shifts as new entries arrive).
fn reflog_id(row: &ReflogRow) -> OperationId {
    OperationId(format!(
        "reflog:{}:{}:{}",
        row.oid,
        row.timestamp,
        row.prev_oid.as_deref().unwrap_or("root")
    ))
}

/// Metadata recorded when an operation is undone, used to hide superseded entries.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ConsumedOperations {
    ids: Vec<String>,
    undo_resets: Vec<UndoReset>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct UndoReset {
    oid: String,
    timestamp: i64,
}

/// Plain-language description of a reflog subject, plus its domain operation kind.
#[must_use]
pub fn describe_reflog(
    subject: &str,
    commits: usize,
    target: Option<&str>,
) -> (OperationKind, String) {
    let trimmed = subject.trim();
    let suffix = trimmed
        .split_once(": ")
        .map(|(_, rest)| rest.trim())
        .unwrap_or("");
    if let Some(rest) = trimmed.strip_prefix("commit (initial): ") {
        return (
            OperationKind::Commit,
            format!("Made the initial commit: {}", rest.trim()),
        );
    }
    if let Some(rest) = trimmed.strip_prefix("commit (amend): ") {
        return (
            OperationKind::Amend,
            format!("Amended commit: {}", rest.trim()),
        );
    }
    if let Some(rest) = trimmed.strip_prefix("commit: ") {
        return (OperationKind::Commit, format!("Committed: {}", rest.trim()));
    }
    if trimmed.starts_with("merge ") {
        let branch = trimmed
            .strip_prefix("merge ")
            .and_then(|s| s.split_once(':'))
            .map(|(b, _)| b.trim())
            .unwrap_or("another branch");
        let conflict = if trimmed.to_ascii_lowercase().contains("conflict") {
            " (with conflicts)"
        } else {
            ""
        };
        return (OperationKind::Merge, format!("Merged {branch}{conflict}"));
    }
    if trimmed.starts_with("rebase ") {
        let onto = target.unwrap_or("another branch");
        return (
            OperationKind::Rebase,
            format!("Rebased {} onto {onto}", commit_phrase(commits)),
        );
    }
    if let Some(rest) = trimmed.strip_prefix("cherry-pick: ") {
        return (
            OperationKind::Restore,
            format!("Cherry-picked: {}", rest.trim()),
        );
    }
    if let Some(rest) = trimmed.strip_prefix("revert: ") {
        return (OperationKind::Restore, format!("Reverted: {}", rest.trim()));
    }
    if let Some(rest) = trimmed.strip_prefix("reset: moving to ") {
        return (
            OperationKind::Restore,
            format!("Reset HEAD to {}", rest.trim()),
        );
    }
    if let Some(rest) = trimmed.strip_prefix("checkout: moving from ") {
        let (from, to) = rest.split_once(" to ").unwrap_or((rest, "another ref"));
        return (
            OperationKind::Checkout,
            format!("Switched from {from} to {to}"),
        );
    }
    if trimmed.starts_with("pull ") {
        return (
            OperationKind::Pull,
            format!("Pulled {}", commit_phrase(commits)),
        );
    }
    if trimmed.starts_with("stash") {
        return (
            OperationKind::Stash,
            "Stashed or applied changes".to_owned(),
        );
    }
    if trimmed.starts_with("branch: Created") {
        return (OperationKind::BranchCreate, "Created a branch".to_owned());
    }
    (
        OperationKind::Restore,
        if suffix.is_empty() {
            trimmed.to_owned()
        } else {
            suffix.to_owned()
        },
    )
}

fn commit_phrase(count: usize) -> String {
    if count == 1 {
        "1 commit".to_owned()
    } else {
        format!("{count} commits")
    }
}

fn file_phrase(count: usize) -> String {
    if count == 1 {
        "1 file".to_owned()
    } else {
        format!("{count} files")
    }
}

/// Turn `"Rebased 3 commits onto main"` into `"Undo: rebased 3 commits onto main"`.
#[must_use]
pub fn undo_description(action: &str) -> String {
    let mut chars = action.chars();
    match chars.next() {
        Some(first) => format!("Undo: {}{}", first.to_lowercase(), chars.as_str()),
        None => "Undo: last operation".to_owned(),
    }
}

/// Plain-language description of a discard snapshot's affected paths.
#[must_use]
pub fn describe_discard(snapshot: &UndoSnapshot) -> String {
    let count = snapshot.affected.len();
    let common_dir = common_directory(&snapshot.affected);
    let where_text = match (count, common_dir.as_deref()) {
        (1, _) => snapshot.affected.first().cloned().unwrap_or_default(),
        (_, Some(dir)) if !dir.is_empty() => format!("{} in {dir}/", file_phrase(count)),
        _ => file_phrase(count),
    };
    format!("Discarded changes to {where_text}")
}

fn common_directory(paths: &[String]) -> Option<String> {
    let first = paths
        .first()?
        .rsplit_once('/')
        .map(|(dir, _)| dir.to_owned())?;
    if paths
        .iter()
        .all(|p| p.rsplit_once('/').is_some_and(|(dir, _)| dir == first))
    {
        Some(first)
    } else {
        None
    }
}

/// Parse `git reflog show HEAD --format=...` output into rows, newest first,
/// pairing each entry with the previous HEAD (`prev_oid`).
#[must_use]
pub fn parse_reflog(output: &str) -> Vec<ReflogRow> {
    let mut rows: Vec<ReflogRow> = Vec::new();
    for line in output.lines() {
        let fields: Vec<&str> = line.split('\0').collect();
        if fields.len() < 6 {
            continue;
        }
        let selector = fields[0].trim();
        let index = selector
            .strip_prefix("HEAD@{")
            .and_then(|s| s.strip_suffix('}'))
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(rows.len());
        let author = match (fields[4].trim(), fields[5].trim()) {
            (name, email) if !name.is_empty() || !email.is_empty() => Some(Author {
                name: name.to_owned(),
                email: email.to_owned(),
            }),
            _ => None,
        };
        rows.push(ReflogRow {
            index,
            oid: fields[1].trim().to_owned(),
            prev_oid: None,
            subject: fields[2].to_owned(),
            timestamp: fields[3].trim().parse::<i64>().unwrap_or(0),
            author,
        });
    }
    rows.sort_by_key(|r| r.index);
    for i in 0..rows.len() {
        rows[i].prev_oid = rows.get(i + 1).map(|r| r.oid.clone());
    }
    rows
}

/// One `git rebase` sequence in the reflog, from `rebase (start)` to `rebase (finish)`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RebaseGroup {
    /// `HEAD@{n}` of `rebase (start)` (larger index = older entry).
    start_index: usize,
    /// `HEAD@{n}` of `rebase (finish)` (smaller index = newer entry).
    finish_index: usize,
    onto: Option<String>,
    /// Commit checked out by `rebase (start)` (the new base).
    onto_oid: String,
    /// Original branch HEAD before the rebase started; the safe undo target.
    pre_rebase_oid: Option<String>,
    final_oid: String,
}

fn rebase_groups(rows: &[ReflogRow]) -> Vec<RebaseGroup> {
    let mut active: Option<RebaseGroup> = None;
    let mut groups = Vec::new();
    // Walk oldest first so `rebase (start)` opens the group and `rebase (finish)` closes it.
    for row in rows.iter().rev() {
        if row.subject.starts_with("rebase (start)") {
            let onto = row
                .subject
                .strip_prefix("rebase (start): checkout ")
                .map(|s| s.trim().trim_start_matches("refs/heads/").to_owned());
            active = Some(RebaseGroup {
                start_index: row.index,
                finish_index: row.index,
                onto,
                onto_oid: row.oid.clone(),
                pre_rebase_oid: row.prev_oid.clone(),
                final_oid: row.oid.clone(),
            });
        } else if let Some(mut group) = active.take() {
            if row.subject.starts_with("rebase (finish)")
                || row.subject.starts_with("rebase (abort)")
            {
                group.finish_index = row.index;
                group.final_oid = row.oid.clone();
                groups.push(group);
            } else if row.subject.starts_with("rebase ") {
                active = Some(group);
            } else {
                groups.push(group);
            }
        }
    }
    if let Some(group) = active {
        groups.push(group);
    }
    groups
}

/// Plain-language undo manager backed by the bounded `git` process pool.
#[derive(Clone, Debug)]
pub struct UndoManager {
    pool: Arc<ProcessPool>,
    staging: Staging,
}

impl UndoManager {
    #[must_use]
    pub fn new(pool: Arc<ProcessPool>) -> Self {
        Self {
            staging: Staging::new(Arc::clone(&pool)),
            pool,
        }
    }

    /// Build the merged undo list (reflog + discard snapshots + stash backups), newest first.
    pub async fn entries(
        &self,
        root: &Path,
        git_dir: &Path,
        repo: &RepoId,
        limit: usize,
    ) -> Result<Vec<UndoEntry>> {
        let current_head = self.head_oid(root).await;
        let status = status_at(root)?;
        let in_progress = has_in_progress_operation(git_dir);
        let dirty = dirty_tracked_paths(&status);
        let consumed = read_consumed(git_dir);
        let mut entries = Vec::new();

        for snapshot in self.staging.snapshots(git_dir) {
            if snapshot.consumed || consumed.ids.contains(&snapshot.id) {
                continue;
            }
            let description = match snapshot.kind {
                UndoKind::LaneApply | UndoKind::LaneUnapply => {
                    undo_description(&snapshot.description)
                }
                UndoKind::DiscardFile | UndoKind::DiscardAll => {
                    undo_description(&describe_discard(&snapshot))
                }
            };
            let detail = format!(
                "Exact index and working-tree backup of {} saved before {}",
                snapshot.affected.join(", "),
                snapshot.kind.label()
            );
            let operation = Operation {
                id: snapshot.operation_id(),
                kind: OperationKind::Restore,
                description: description.clone(),
                timestamp: snapshot.timestamp,
                author: None,
                affected: snapshot
                    .affected
                    .iter()
                    .map(|p| ChangeId(p.clone()))
                    .collect(),
                parents: Vec::new(),
            };
            entries.push(UndoEntry {
                id: snapshot.operation_id(),
                kind: UndoEntryKind::DiscardSnapshot,
                description,
                detail,
                timestamp: snapshot.timestamp,
                author: None,
                operation_kind: OperationKind::Restore,
                target_head: None,
                current_head: current_head.clone(),
                snapshot: Some(snapshot),
                stash_token: None,
                stash_branch: None,
                operation,
                reflog_index: None,
                safe: true,
                warning: None,
            });
        }

        let stash_manager = StashManager::new(Arc::clone(&self.pool));
        for backup in stash_manager.list_autostashes(git_dir) {
            let id = OperationId(format!("stash-backup:{}", backup.token));
            if consumed.ids.contains(&id.0) {
                continue;
            }
            let description =
                undo_description(&format!("Restored automatic stash for {}", backup.branch));
            let detail = format!("{} ({} saved paths)", backup.label, backup.paths.len());
            let operation = Operation {
                id: id.clone(),
                kind: OperationKind::Stash,
                description: description.clone(),
                timestamp: backup.created_at,
                author: None,
                affected: Vec::new(),
                parents: Vec::new(),
            };
            entries.push(UndoEntry {
                id,
                kind: UndoEntryKind::StashBackup,
                description,
                detail,
                timestamp: backup.created_at,
                author: None,
                operation_kind: OperationKind::Stash,
                target_head: None,
                current_head: current_head.clone(),
                snapshot: None,
                stash_token: Some(backup.token.clone()),
                stash_branch: Some(backup.branch.clone()),
                operation,
                reflog_index: None,
                safe: true,
                warning: None,
            });
        }

        let rows = self.reflog_rows(root).await?;
        let groups = rebase_groups(&rows);
        for (i, row) in rows.iter().enumerate() {
            let group = groups
                .iter()
                .find(|g| g.finish_index <= row.index && row.index <= g.start_index);
            // Collapse a whole rebase sequence into its finish entry.
            if group.is_some_and(|g| g.start_index != g.finish_index && row.index != g.finish_index)
            {
                continue;
            }
            let id = reflog_id(row);
            if consumed.ids.contains(&id.0) || is_undo_reset(row, &consumed) {
                continue;
            }
            let (operation_kind, action, restore_oid, undo_index) = match group {
                Some(g) => {
                    let pre = g.pre_rebase_oid.as_deref().unwrap_or(&row.oid);
                    let commits = if g.pre_rebase_oid.is_some() {
                        // Commits on the branch that were replayed onto `onto`.
                        self.commit_count(root, &g.onto_oid, pre).await.unwrap_or(0)
                    } else {
                        0
                    };
                    (
                        OperationKind::Rebase,
                        describe_reflog(&row.subject, commits, g.onto.as_deref()).1,
                        pre.to_owned(),
                        g.start_index,
                    )
                }
                None => {
                    let Some(prev_oid) = row.prev_oid.as_deref() else {
                        continue;
                    };
                    let (kind, action) = if row.subject.starts_with("pull ") {
                        let commits = self
                            .commit_count(root, prev_oid, &row.oid)
                            .await
                            .unwrap_or(0);
                        describe_reflog(&row.subject, commits, None)
                    } else {
                        describe_reflog(&row.subject, 0, None)
                    };
                    (kind, action, prev_oid.to_owned(), row.index)
                }
            };
            let description = undo_description(&action);
            let detail = format!(
                "HEAD will move from {} back to {}",
                short_oid(&row.oid),
                short_oid(&restore_oid)
            );
            let operation = Operation {
                id: id.clone(),
                kind: operation_kind,
                description: description.clone(),
                timestamp: row.timestamp,
                author: row.author.clone(),
                affected: vec![ChangeId(row.oid.clone())],
                parents: rows
                    .get(i + 1)
                    .map(|prev| vec![reflog_id(prev)])
                    .unwrap_or_default(),
            };
            let warning = safety_warning(
                in_progress,
                &dirty,
                current_head.as_ref().map_or("", |c| c.0.as_str()),
                &restore_oid,
            );
            entries.push(UndoEntry {
                id,
                kind: UndoEntryKind::Reflog,
                description,
                detail,
                timestamp: row.timestamp,
                author: row.author.clone(),
                operation_kind,
                target_head: Some(CommitId(restore_oid)),
                current_head: current_head.clone(),
                snapshot: None,
                stash_token: None,
                stash_branch: None,
                operation,
                reflog_index: Some(undo_index),
                safe: warning.is_none(),
                warning,
            });
        }

        // Latest snapshots and stash backups win ties with same-second reflog entries.
        entries.sort_by(|a, b| {
            b.timestamp
                .cmp(&a.timestamp)
                .then_with(|| kind_priority(a.kind).cmp(&kind_priority(b.kind)))
                .then_with(|| b.id.0.cmp(&a.id.0))
        });
        if limit > 0 {
            entries.truncate(limit);
        }
        let _ = repo;
        Ok(entries)
    }

    /// Historical operations for `VcsBackend::operations`: includes consumed
    /// discard snapshots alongside reflog operations, newest first.
    pub async fn history(
        &self,
        root: &Path,
        git_dir: &Path,
        repo: &RepoId,
        limit: usize,
    ) -> Result<Vec<Operation>> {
        let mut ops: Vec<Operation> = self
            .staging
            .snapshots(git_dir)
            .into_iter()
            .map(|snapshot| snapshot.to_operation())
            .collect();
        let entries = self.entries(root, git_dir, repo, 0).await?;
        ops.extend(
            entries
                .into_iter()
                .filter(|entry| entry.kind == UndoEntryKind::Reflog)
                .map(|entry| entry.to_operation()),
        );
        ops.sort_by_key(|a| std::cmp::Reverse(a.timestamp));
        if limit > 0 {
            ops.truncate(limit);
        }
        Ok(ops)
    }

    /// Preview one undo entry: exact steps and any warnings before mutating state.
    pub async fn plan(
        &self,
        root: &Path,
        git_dir: &Path,
        repo: &RepoId,
        op: &OperationId,
    ) -> Result<UndoPlan> {
        let entry = self.find(root, git_dir, repo, Some(op)).await?;
        let (will_restore_head, will_restore_worktree, steps, mut warnings) = match entry.kind {
            UndoEntryKind::DiscardSnapshot => {
                let paths = entry
                    .snapshot
                    .as_ref()
                    .map(|s| s.affected.join(", "))
                    .unwrap_or_default();
                (
                    false,
                    true,
                    vec![
                        "Restore the saved index exactly as it was before the discard".to_owned(),
                        format!("Restore the saved working-tree content for {paths}"),
                    ],
                    vec![
                        "Current changes to these files will be replaced by the snapshot"
                            .to_owned(),
                    ],
                )
            }
            UndoEntryKind::StashBackup => (
                false,
                true,
                vec![format!(
                    "Re-apply automatic stash for {} with --index",
                    entry.stash_branch.as_deref().unwrap_or("the branch")
                )],
                Vec::new(),
            ),
            UndoEntryKind::Reflog => {
                let target = entry
                    .target_head
                    .as_ref()
                    .map(|c| c.0.as_str())
                    .unwrap_or_default();
                let warning = safety_warning(
                    has_in_progress_operation(git_dir),
                    &dirty_tracked_paths(&status_at(root)?),
                    entry.current_head.as_ref().map_or("", |c| c.0.as_str()),
                    target,
                );
                (
                    true,
                    true,
                    vec![
                        format!("Move HEAD back to {}", short_oid(target)),
                        "Restore the index and tracked working-tree files to that commit"
                            .to_owned(),
                        "Leave untracked files untouched".to_owned(),
                    ],
                    warning.into_iter().collect(),
                )
            }
        };
        if let Some(warning) = &entry.warning
            && !warnings.contains(warning)
        {
            warnings.push(warning.clone());
        }
        Ok(UndoPlan {
            entry,
            will_restore_head,
            will_restore_worktree,
            warnings,
            steps,
        })
    }

    /// Perform the undo. Returns a clear error without mutating anything when a
    /// reflog undo would discard uncommitted work or hit an in-progress conflict.
    pub async fn undo(
        &self,
        root: &Path,
        git_dir: &Path,
        repo: &RepoId,
        op: Option<&OperationId>,
    ) -> Result<UndoOutcome> {
        let entry = self.find(root, git_dir, repo, op).await?;
        let mut warnings = Vec::new();
        let mut actions = Vec::new();
        let mut restored_head = None;
        let restored_worktree;

        match entry.kind {
            UndoEntryKind::DiscardSnapshot => {
                let snapshot = self.staging.undo(root, git_dir, Some(&entry.id)).await?;
                actions.push(format!(
                    "Restored {} saved before discarding",
                    snapshot.affected.join(", ")
                ));
                restored_worktree = true;
            }
            UndoEntryKind::StashBackup => {
                let branch = entry.stash_branch.as_deref().unwrap_or("");
                let action = StashManager::new(Arc::clone(&self.pool))
                    .restore_branch_stash(root, git_dir, branch)
                    .await?;
                match action {
                    StashAction::Restored(_) => {
                        actions.push(format!("Restored the automatic stash for {branch}"));
                        restored_worktree = true;
                    }
                    StashAction::RestoreConflict {
                        conflicted_paths, ..
                    } => {
                        return Err(GitError::backend(format!(
                            "restoring the stash for {branch} conflicted on {}; resolve the conflicts before undoing",
                            conflicted_paths.join(", ")
                        )));
                    }
                    StashAction::RestoreFailed { reason, .. } => {
                        return Err(GitError::backend(format!(
                            "could not restore the stash for {branch}: {reason}"
                        )));
                    }
                    StashAction::None
                    | StashAction::Stashed(_)
                    | StashAction::StashedAndRestored { .. } => {
                        return Err(GitError::backend(format!(
                            "automatic stash for {branch} is no longer pending"
                        )));
                    }
                }
            }
            UndoEntryKind::Reflog => {
                let target = entry
                    .target_head
                    .as_ref()
                    .ok_or_else(|| {
                        GitError::backend("this operation has no prior HEAD to restore")
                    })?
                    .0
                    .clone();
                let in_progress = has_in_progress_operation(git_dir);
                let dirty = dirty_tracked_paths(&status_at(root)?);
                let current_head = self.head_oid(root).await;
                let warning = safety_warning(
                    in_progress,
                    &dirty,
                    current_head.as_ref().map_or("", |c| c.0.as_str()),
                    &target,
                );
                if let Some(warning) = warning {
                    return Err(GitError::backend(format!("cannot undo safely: {warning}")));
                }
                self.pool
                    .git(["cat-file", "-e", &format!("{target}^{{commit}}")], root)
                    .await
                    .map_err(|_| {
                        GitError::backend(format!(
                            "cannot undo: target commit {target} is no longer in the repository"
                        ))
                    })?;
                let before = self.head_oid(root).await;
                let superseded: Vec<String> = self
                    .reflog_rows(root)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|row| row.index <= entry.reflog_index.unwrap_or(usize::MAX))
                    .map(|row| reflog_id(&row).0)
                    .collect();
                let out = self
                    .pool
                    .submit(
                        crate::process::CommandSpec::git(["reset", "-q", "--hard", &target], root)?
                            .with_env("GIT_COMMITTER_DATE", now_unix().to_string()),
                    )?
                    .await?;
                let after = self.head_oid(root).await;
                if after.as_ref().map(|c| c.0.as_str()) != Some(target.as_str()) {
                    return Err(GitError::backend(format!(
                        "git reset completed but HEAD is not at {target} (output: {})",
                        out.stdout_trimmed()
                    )));
                }
                restored_head = Some(CommitId(target.clone()));
                restored_worktree = true;
                actions.push(format!(
                    "Restored HEAD and working tree to {} (undoing {})",
                    short_oid(&target),
                    entry.operation_kind_label()
                ));
                if let Some(before) = before
                    && before.0 != target
                {
                    self.mark_consumed(git_dir, &entry, &superseded)?;
                }
                let untracked = untracked_paths(&status_at(root)?);
                if !untracked.is_empty() {
                    warnings.push(format!(
                        "Untracked files were left untouched: {}",
                        untracked.join(", ")
                    ));
                }
            }
        }

        Ok(UndoOutcome {
            entry,
            restored_head,
            restored_worktree,
            warnings,
            actions,
        })
    }

    async fn find(
        &self,
        root: &Path,
        git_dir: &Path,
        repo: &RepoId,
        op: Option<&OperationId>,
    ) -> Result<UndoEntry> {
        let entries = self.entries(root, git_dir, repo, 0).await?;
        match op {
            Some(id) => entries
                .into_iter()
                .find(|entry| &entry.id == id)
                .ok_or_else(|| GitError::SnapshotNotFound(id.0.clone())),
            None => entries
                .into_iter()
                .next()
                .ok_or_else(|| GitError::SnapshotNotFound("latest undoable operation".to_owned())),
        }
    }

    async fn reflog_rows(&self, root: &Path) -> Result<Vec<ReflogRow>> {
        match self
            .pool
            .git(
                [
                    "reflog",
                    "show",
                    "--format=%gd%x00%H%x00%gs%x00%ct%x00%an%x00%ae",
                    "HEAD",
                ],
                root,
            )
            .await
        {
            Ok(out) => Ok(parse_reflog(&out.stdout_utf8())),
            Err(GitError::CommandFailed {
                status: Some(128), ..
            }) => Ok(Vec::new()),
            Err(err) => Err(err),
        }
    }

    async fn commit_count(&self, root: &Path, from: &str, to: &str) -> Result<usize> {
        let out = self
            .pool
            .git(["rev-list", "--count", &format!("{from}..{to}")], root)
            .await?;
        Ok(out.stdout_trimmed().parse::<usize>().unwrap_or(0))
    }

    async fn head_oid(&self, root: &Path) -> Option<CommitId> {
        self.pool
            .git(["rev-parse", "HEAD"], root)
            .await
            .ok()
            .map(|out| out.stdout_trimmed())
            .filter(|s| !s.is_empty())
            .map(CommitId)
    }

    fn mark_consumed(
        &self,
        git_dir: &Path,
        entry: &UndoEntry,
        superseded: &[String],
    ) -> Result<()> {
        let mut consumed = read_consumed(git_dir);
        for id in std::iter::once(entry.id.0.as_str()).chain(superseded.iter().map(String::as_str))
        {
            if !consumed.ids.contains(&id.to_owned()) {
                consumed.ids.push(id.to_owned());
            }
        }
        if entry.reflog_index.is_some()
            && let Some(target) = &entry.target_head
        {
            consumed.undo_resets.push(UndoReset {
                oid: target.0.clone(),
                timestamp: now_unix().saturating_sub(2),
            });
        }
        write_consumed(git_dir, &consumed)
    }
}

impl UndoEntry {
    fn operation_kind_label(&self) -> &'static str {
        match self.operation_kind {
            OperationKind::Rebase => "rebase",
            OperationKind::Commit => "commit",
            OperationKind::Amend => "amend",
            OperationKind::Merge => "merge",
            OperationKind::Checkout => "checkout",
            OperationKind::Restore
                if self
                    .description
                    .to_ascii_lowercase()
                    .contains("cherry-picked") =>
            {
                "cherry-pick"
            }
            OperationKind::Stash => "stash",
            OperationKind::Pull => "pull",
            _ => "operation",
        }
    }
}

fn kind_priority(kind: UndoEntryKind) -> u8 {
    match kind {
        UndoEntryKind::DiscardSnapshot => 0,
        UndoEntryKind::StashBackup => 1,
        UndoEntryKind::Reflog => 2,
    }
}

fn short_oid(oid: &str) -> &str {
    &oid[..oid.len().min(8)]
}

fn is_undo_reset(row: &ReflogRow, consumed: &ConsumedOperations) -> bool {
    let Some(target) = row.subject.strip_prefix("reset: moving to ") else {
        return false;
    };
    let target = target.trim();
    consumed.undo_resets.iter().any(|reset| {
        reset.oid == row.oid
            && row.timestamp >= reset.timestamp
            && target.contains(short_oid(&reset.oid))
    })
}

fn dirty_tracked_paths(status: &crate::status::Status) -> Vec<String> {
    status
        .entries
        .iter()
        .filter(|e| {
            e.staged != StageStatus::Unmodified
                || !matches!(
                    e.unstaged,
                    StageStatus::Unmodified | StageStatus::Untracked | StageStatus::Ignored
                )
        })
        .map(|e| e.path.clone())
        .collect()
}

fn untracked_paths(status: &crate::status::Status) -> Vec<String> {
    status
        .entries
        .iter()
        .filter(|e| e.unstaged == StageStatus::Untracked)
        .map(|e| e.path.clone())
        .collect()
}

fn safety_warning(
    in_progress: bool,
    dirty: &[String],
    current_head: &str,
    target_head: &str,
) -> Option<String> {
    if in_progress {
        return Some(
            "a merge, rebase, cherry-pick or revert is in progress; finish or abort it before undoing"
                .to_owned(),
        );
    }
    if !dirty.is_empty() {
        let preview = dirty.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
        let more = if dirty.len() > 5 {
            format!(" (+{} more)", dirty.len() - 5)
        } else {
            String::new()
        };
        return Some(format!(
            "working tree has uncommitted changes to {preview}{more}; commit, stash or discard them first so undo cannot lose your work"
        ));
    }
    if current_head.is_empty() || target_head.is_empty() || current_head == target_head {
        return Some("there is no earlier HEAD state to restore".to_owned());
    }
    None
}

fn has_in_progress_operation(git_dir: &Path) -> bool {
    [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-merge",
        "rebase-apply",
    ]
    .iter()
    .any(|marker| git_dir.join(marker).exists())
}

fn consumed_path(git_dir: &Path) -> PathBuf {
    git_dir.join("hallmark-undo").join(CONSUMED_FILE)
}

fn read_consumed(git_dir: &Path) -> ConsumedOperations {
    fs::read_to_string(consumed_path(git_dir))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn write_consumed(git_dir: &Path, consumed: &ConsumedOperations) -> Result<()> {
    let path = consumed_path(git_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec_pretty(consumed)?)?;
    Ok(())
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

impl GitBackend {
    /// Plain-language undo list combining reflog, discard snapshots and stash backups,
    /// newest first.
    pub async fn undo_entries(
        &self,
        repo: &hallmark_core::RepoId,
        limit: usize,
    ) -> Result<Vec<UndoEntry>> {
        require_git_capability(VcsCapability::Undo)?;
        let (root, git_dir) = crate::backend_repo_paths(self, repo)?;
        UndoManager::new(Arc::clone(self.pool()))
            .entries(&root, &git_dir, repo, limit)
            .await
    }

    /// Preview one undo entry with plain-language steps and safety warnings.
    pub async fn undo_plan(
        &self,
        repo: &hallmark_core::RepoId,
        op: &OperationId,
    ) -> Result<UndoPlan> {
        require_git_capability(VcsCapability::Undo)?;
        let (root, git_dir) = crate::backend_repo_paths(self, repo)?;
        UndoManager::new(Arc::clone(self.pool()))
            .plan(&root, &git_dir, repo, op)
            .await
    }

    /// Undo the latest (or a specific) operation, restoring HEAD and the working tree
    /// where safe. Returns a clear warning instead of discarding uncommitted work.
    pub async fn undo_operation(
        &self,
        repo: &hallmark_core::RepoId,
        op: Option<&OperationId>,
    ) -> Result<UndoOutcome> {
        require_git_capability(VcsCapability::Undo)?;
        let (root, git_dir) = crate::backend_repo_paths(self, repo)?;
        UndoManager::new(Arc::clone(self.pool()))
            .undo(&root, &git_dir, repo, op)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_row(subject: &str, oid: &str, prev_oid: &str, index: usize) -> ReflogRow {
        ReflogRow {
            index,
            oid: oid.to_owned(),
            prev_oid: Some(prev_oid.to_owned()),
            subject: subject.to_owned(),
            timestamp: 1_700_000_000 + index as i64,
            author: None,
        }
    }

    #[test]
    fn reflog_parsing_pairs_previous_head() {
        let output = "HEAD@{0}\0aaaa\0rebase (finish): returning to refs/heads/feature\x001700000001\0A\0a@x\n\
                      HEAD@{1}\0bbbb\0rebase (start): checkout main\x001700000000\0A\0a@x\n";
        let rows = parse_reflog(output);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].oid, "aaaa");
        assert_eq!(rows[0].prev_oid.as_deref(), Some("bbbb"));
        assert_eq!(rows[1].prev_oid, None);
        assert_eq!(reflog_id(&rows[0]).0, "reflog:aaaa:1700000001:bbbb");
    }

    #[test]
    fn reflog_descriptions_read_like_plain_english() {
        let (kind, action) = describe_reflog(
            "rebase (finish): returning to refs/heads/feature",
            3,
            Some("main"),
        );
        assert_eq!(kind, OperationKind::Rebase);
        assert_eq!(
            undo_description(&action),
            "Undo: rebased 3 commits onto main"
        );
        let (_, action) = describe_reflog("commit: feat: add thing", 0, None);
        assert_eq!(
            undo_description(&action),
            "Undo: committed: feat: add thing"
        );
        let (_, action) =
            describe_reflog("merge other: Merge made by the 'ort' strategy.", 0, None);
        assert_eq!(undo_description(&action), "Undo: merged other");
    }

    #[test]
    fn discard_description_groups_files_by_directory() {
        let snapshot = UndoSnapshot {
            id: "s1".to_owned(),
            repo: RepoId("git:1".to_owned()),
            kind: crate::staging::UndoKind::DiscardFile,
            description: "Discard changes".to_owned(),
            timestamp: 1,
            affected: vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()],
            files: Vec::new(),
            had_index: true,
            consumed: false,
        };
        assert_eq!(
            undo_description(&describe_discard(&snapshot)),
            "Undo: discarded changes to 2 files in src/"
        );
    }

    #[test]
    fn rebase_sequences_are_grouped_into_one_undo() {
        let rows = vec![
            sample_row(
                "rebase (finish): returning to refs/heads/feature",
                "c",
                "b",
                0,
            ),
            sample_row("rebase (pick): second", "b", "main-oid", 1),
            sample_row("rebase (start): checkout main", "main-oid", "a", 2),
        ];
        let groups = rebase_groups(&rows);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].start_index, 2);
        assert_eq!(groups[0].finish_index, 0);
        assert_eq!(groups[0].onto.as_deref(), Some("main"));
        assert_eq!(groups[0].onto_oid, "main-oid");
        assert_eq!(groups[0].pre_rebase_oid.as_deref(), Some("a"));
        assert_eq!(groups[0].final_oid, "c");
    }

    #[test]
    fn safety_warnings_are_explicit() {
        assert!(
            safety_warning(true, &[], "a", "b")
                .unwrap()
                .contains("in progress")
        );
        assert!(
            safety_warning(false, &["a.txt".to_owned()], "a", "b")
                .unwrap()
                .contains("uncommitted changes")
        );
        assert!(
            safety_warning(false, &[], "a", "a")
                .unwrap()
                .contains("no earlier HEAD")
        );
        assert_eq!(safety_warning(false, &[], "a", "b"), None);
    }
}

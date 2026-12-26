//! Scripted history rewriting: drag-and-drop reorder/squash and ordered cherry-pick.
//!
//! All writes go through the bounded [`ProcessPool`]. Reorder and squash use
//! `git rebase --interactive` driven by `GIT_SEQUENCE_EDITOR` pointing at a prepared
//! todo file, so no interactive terminal is ever opened. Before any rewrite Hallmark
//! captures a plain-language undo record so the operation can be reversed with
//! [`undo_rewrite`]. Conflicts are surfaced as domain [`Conflict`] values for the
//! existing resolver; [`resolve_rewrite_conflicts`] applies resolutions and continues
//! the in-progress `git rebase` / `git cherry-pick`.
//!
//! Published commits (reachable from any remote-tracking ref or tag) are refused
//! unless [`PublishedApproval::Confirmed`] is supplied explicitly by the UI after a
//! preview. Rewrites and cherry-picks also refuse to touch a dirty working tree so
//! the main checkout is never silently modified.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use hallmark_core::{
    ChangeId, Conflict, ConflictResolution, ConflictStatus, CoreError, HunkSelection, VcsCapability,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::backend::GitBackend;
use crate::detect::{require_git_capability, safe_name};
use crate::error::GitError;
use crate::partial_stage::PartialStaging;
use crate::process::{CommandOutput, CommandSpec, ProcessPool};
use crate::stash::parse_conflict_markers;

/// Result alias for history rewriting operations.
pub type Result<T> = std::result::Result<T, HistoryRewriteError>;

/// Errors produced while planning or applying a history rewrite.
#[derive(Debug, Error)]
pub enum HistoryRewriteError {
    /// Rewriting published history requires explicit confirmation after a preview.
    #[error("refusing to rewrite published history without confirmation: {0}")]
    PublishedHistory(String),

    /// A rebase or cherry-pick is already stopped in the working tree.
    #[error("a rebase or cherry-pick is already in progress; resolve, continue or abort it first")]
    OperationInProgress,

    /// Uncommitted changes would be at risk.
    #[error("working tree has unsaved changes; commit or stash them before rewriting history")]
    DirtyWorkingTree,

    /// The requested commits are not a linear first-parent chain from `HEAD`.
    #[error("only a linear chain of commits on the current branch can be reordered or squashed")]
    NonLinearHistory,

    /// Invalid commit selection (bad oid, out-of-range drag index, non-adjacent squash).
    #[error("invalid history rewrite selection: {0}")]
    InvalidSelection(String),

    /// Undo is unavailable (nothing to undo, or the branch/checkout changed).
    #[error("cannot undo history rewrite: {0}")]
    UndoUnavailable(String),

    /// A `git` process failed.
    #[error(transparent)]
    Git(#[from] GitError),

    /// Capability guard failure.
    #[error(transparent)]
    Core(#[from] CoreError),

    /// Filesystem or serialization failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// Undo record JSON failure.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl From<HistoryRewriteError> for GitError {
    fn from(err: HistoryRewriteError) -> Self {
        match err {
            HistoryRewriteError::Git(git) => git,
            other => GitError::backend(other.to_string()),
        }
    }
}

/// One commit in the linear first-parent chain of `HEAD`, newest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitInfo {
    pub oid: String,
    pub short_id: String,
    pub subject: String,
    pub parents: Vec<String>,
    /// Refs pointing directly at this commit (`refs/heads/...`, `refs/remotes/...`, tags).
    pub refs: Vec<String>,
    /// True when this commit is reachable from a remote-tracking ref or a tag.
    pub published: bool,
}

/// What a drag-and-drop history gesture intends to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RewriteKind {
    /// Move the commit at `from` to position `to` in the linear chain (indices into newest-first).
    Reorder { from: usize, to: usize },
    /// Combine two adjacent commits; `source` is folded into `target`.
    Squash { source: String, target: String },
    /// A commit-card rubbing action (edit message, uncommit file, undo commit, split).
    CommitCard {
        action: String,
        /// Diff to leave uncommitted in the working tree after the rewrite finishes.
        detach: Option<DetachSpec>,
    },
    /// Fold one uncommitted selection into an existing commit and restack commits above (#120).
    Absorb(AbsorbSpec),
}

/// One uncommitted file/hunk/line selection to fold into an existing commit (#120).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbsorbSpec {
    /// OID of the commit receiving the diff.
    pub target: String,
    /// Repository-relative path of the selected change.
    pub path: String,
    /// Whether the selection is already staged in the index.
    pub staged: bool,
    /// Selected hunk index (`None` selects the whole file).
    pub hunk_index: Option<usize>,
    /// Selected line index inside [`Self::hunk_index`] (`None` selects the whole hunk).
    pub line_index: Option<usize>,
    /// Exact diff to absorb, shown in the confirmation preview and applied during rebase.
    pub diff: String,
}

/// Parameters of an absorb preview before any repository rewrite (#120).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbsorbRequest {
    /// OID or short id of the target commit.
    pub oid: String,
    /// Repository-relative path of the selected change.
    pub path: String,
    /// Whether the selection is already staged in the index.
    pub staged: bool,
    /// Selected hunk index (`None` selects the whole file).
    pub hunk_index: Option<usize>,
    /// Selected line index inside [`Self::hunk_index`].
    pub line_index: Option<usize>,
    /// Plain-language description of the selection (e.g. `src/a.rs hunk 1`).
    pub description: String,
}

/// Original diff to leave uncommitted in the working tree after a detach rewrite (#122).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetachSpec {
    /// Parent of `to` (`None` for a root commit).
    pub from: Option<String>,
    /// Original commit whose changes are being detached.
    pub to: String,
    /// Optional path filter for uncommitting a single file.
    pub path: Option<String>,
}

impl RewriteKind {
    /// Plain-language name of the operation.
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::Reorder { .. } => "Reorder commits",
            Self::Squash { .. } => "Squash commits",
            Self::CommitCard { action, .. } => action.as_str(),
            Self::Absorb(_) => "Absorb into commit",
        }
    }
}

/// Confirmation state for rewriting commits that have already been published.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PublishedApproval {
    /// Refuse any rewrite that touches published commits.
    #[default]
    Refuse,
    /// The user confirmed rewriting published history in the preview.
    Confirmed,
}

/// Preview of a reorder or squash, shown before any repository write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewritePreview {
    pub kind: RewriteKind,
    /// Plain-language summary of the planned rewrite.
    pub description: String,
    /// Exact `git rebase -i` todo lines (oldest commit first).
    pub todo: Vec<String>,
    /// Base revision for `git rebase -i` (`""` means `--root`).
    pub base: String,
    /// Published commits affected by the rewrite.
    pub published: Vec<String>,
    /// True when applying requires [`PublishedApproval::Confirmed`].
    pub requires_confirmation: bool,
    /// Human-readable explanation including the preview and undo guarantee.
    pub explanation: String,
    /// Exact diff folded into the target commit by an absorb (#120).
    pub absorb_diff: Option<String>,
    /// Commits above the absorb target that will be rewritten during restack (#120).
    pub rewritten: Vec<String>,
}

/// Result of applying a rewrite, resuming one, or aborting one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RewriteOutcome {
    /// The history rewrite finished cleanly.
    Applied {
        description: String,
        undo: UndoRecord,
    },
    /// Git stopped on conflicts; the operation remains in progress for the resolver.
    Conflict {
        description: String,
        conflicts: Vec<Conflict>,
        undo: UndoRecord,
    },
}

/// A recoverable snapshot of pre-rewrite `HEAD`, stored under `<git-dir>/hallmark-history-undo/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoRecord {
    pub id: String,
    pub kind: String,
    pub description: String,
    pub before_head: String,
    pub branch: Option<String>,
    /// `(target_ref, original_head)` recorded when a cherry-pick checks out another branch.
    #[serde(default)]
    pub onto_before: Option<(String, String)>,
    /// Uncommitted diff left in the working tree by an absorb, for safe undo (#120).
    #[serde(default)]
    pub absorb_remainder: Option<String>,
    /// Full pre-absorb tracked working-tree diff restored by one-click undo (#120).
    #[serde(default)]
    pub absorb_backup: Option<String>,
    pub timestamp: i64,
}

impl UndoRecord {
    /// Stable operation id compatible with `VcsBackend::operations` / `undo`.
    #[must_use]
    pub fn operation_id(&self) -> String {
        format!("hallmark-rewrite:{}", self.id)
    }
}

/// How `git cherry-pick` treats commits that become empty on the target.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EmptyCommitPolicy {
    /// Skip commits whose changes are already present on the target.
    #[default]
    Drop,
    /// Preserve empty commits.
    Keep,
}

/// Preview of an ordered multi-commit cherry-pick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CherryPickPreview {
    /// Ordered commit OIDs to apply.
    pub commits: Vec<String>,
    /// Short descriptions corresponding to [`Self::commits`].
    pub subjects: Vec<String>,
    /// Target branch or commit the commits will be applied onto.
    pub onto: String,
    pub empty_policy: EmptyCommitPolicy,
    /// Plain-language summary of the planned action.
    pub description: String,
}

/// Result of applying a cherry-pick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CherryPickOutcome {
    Applied {
        count: usize,
        description: String,
        undo: UndoRecord,
    },
    Conflict {
        description: String,
        conflicts: Vec<Conflict>,
        undo: UndoRecord,
    },
    Empty {
        description: String,
        undo: UndoRecord,
    },
}

const COMMIT_FORMAT: &str = "%H%x1f%h%x1f%P%x1f%s%x1f%D";
const UNDO_DIR: &str = "hallmark-history-undo";
const TODO_FILE: &str = "hallmark-rebase-todo";
const MESSAGE_FILE: &str = "hallmark-squash-message";
const ABSORB_PATCH_FILE: &str = "hallmark-absorb.patch";
const ABSORB_REMAINDER_FILE: &str = "hallmark-absorb-remainder.patch";

/// Load the linear first-parent commit chain of `HEAD` (newest first), with published flags.
pub async fn load_history(pool: &ProcessPool, root: &Path) -> Result<Vec<CommitInfo>> {
    let published = published_commits(pool, root).await?;
    let out = pool
        .git(
            [
                "log",
                "--first-parent",
                &format!("--format={COMMIT_FORMAT}"),
                "HEAD",
            ],
            root,
        )
        .await?;
    Ok(parse_commit_log(&out.stdout_utf8(), &published))
}

/// Parse `git log` output produced with [`COMMIT_FORMAT`].
#[must_use]
pub fn parse_commit_log(raw: &str, published: &HashSet<String>) -> Vec<CommitInfo> {
    raw.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\x1f').collect();
            if fields.len() < 4 {
                return None;
            }
            let oid = fields[0].trim().to_owned();
            let refs = fields
                .get(4)
                .map(|s| {
                    s.split(", ")
                        .map(str::trim)
                        .filter(|r| !r.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            Some(CommitInfo {
                short_id: fields[1].trim().to_owned(),
                subject: fields[3].trim().to_owned(),
                parents: fields[2].split_whitespace().map(str::to_owned).collect(),
                published: published.contains(&oid),
                oid,
                refs,
            })
        })
        .collect()
}

/// OIDs reachable from any remote-tracking ref or tag (commits already published).
pub async fn published_commits(pool: &ProcessPool, root: &Path) -> Result<HashSet<String>> {
    let refs = match pool
        .git(
            [
                "for-each-ref",
                "--format=%(objectname)",
                "refs/remotes",
                "refs/tags",
            ],
            root,
        )
        .await
    {
        Ok(out) => out.stdout_utf8(),
        Err(GitError::CommandFailed {
            status: Some(128), ..
        }) => return Ok(HashSet::new()),
        Err(err) => return Err(err.into()),
    };
    let tips: Vec<String> = refs
        .lines()
        .map(str::trim)
        .filter(|s| is_hex_oid(s))
        .map(str::to_owned)
        .collect();
    if tips.is_empty() {
        return Ok(HashSet::new());
    }
    let mut args = vec!["rev-list".to_owned()];
    args.extend(tips);
    let out = pool.git(args, root).await?;
    Ok(out
        .stdout_utf8()
        .lines()
        .map(str::trim)
        .filter(|s| is_hex_oid(s))
        .map(str::to_owned)
        .collect())
}

/// Build a reorder preview from indices into the newest-first commit chain.
pub fn plan_reorder(commits: &[CommitInfo], from: usize, to: usize) -> Result<RewritePreview> {
    if commits.is_empty() || from >= commits.len() || to >= commits.len() {
        return Err(HistoryRewriteError::InvalidSelection(format!(
            "commit positions {from} and {to} are outside 0..{}",
            commits.len()
        )));
    }
    if from == to {
        return Err(HistoryRewriteError::InvalidSelection(
            "drop the commit onto a different position to reorder".to_owned(),
        ));
    }
    let mut order = commits.to_vec();
    let moved = order.remove(from);
    order.insert(to, moved.clone());

    // Rebase todo is oldest-first; `order` is newest-first. The rebase base is the parent of
    // the *original* oldest commit in the chain — rearranging the tip does not change the base.
    let base = commits
        .last()
        .and_then(|c| c.parents.first().cloned())
        .unwrap_or_default();
    let todo: Vec<String> = order
        .iter()
        .rev()
        .map(|c| format!("pick {} {}", c.oid, sanitize_todo_subject(&c.subject)))
        .collect();

    let start = from.min(to);
    let end = from.max(to);
    let published: Vec<String> = commits[start..=end]
        .iter()
        .filter(|c| c.published)
        .map(|c| c.short_id.clone())
        .collect();
    let requires_confirmation = !published.is_empty();
    let description = format!(
        "Move {} {} → position {}",
        moved.short_id,
        moved.subject,
        to + 1
    );
    let explanation = preview_explanation(&description, &published, &todo);
    Ok(RewritePreview {
        kind: RewriteKind::Reorder { from, to },
        description,
        todo,
        base,
        published,
        requires_confirmation,
        explanation,
        absorb_diff: None,
        rewritten: Vec::new(),
    })
}

/// Build a squash preview for two adjacent commits (either drag direction).
///
/// The older commit stays as the base `pick` and the newer commit is folded in with
/// `squash`, so the resulting tree content is identical to the original tip tree.
pub fn plan_squash(
    commits: &[CommitInfo],
    source_oid: &str,
    target_oid: &str,
) -> Result<RewritePreview> {
    let source_pos = commits
        .iter()
        .position(|c| c.oid == source_oid)
        .ok_or_else(|| {
            HistoryRewriteError::InvalidSelection(format!("unknown commit {source_oid}"))
        })?;
    let target_pos = commits
        .iter()
        .position(|c| c.oid == target_oid)
        .ok_or_else(|| {
            HistoryRewriteError::InvalidSelection(format!("unknown commit {target_oid}"))
        })?;
    if source_pos == target_pos || source_pos.abs_diff(target_pos) != 1 {
        return Err(HistoryRewriteError::InvalidSelection(
            "squash requires two adjacent commits".to_owned(),
        ));
    }
    let newer_pos = source_pos.min(target_pos);
    let older_pos = source_pos.max(target_pos);
    let older = &commits[older_pos];
    let newer = &commits[newer_pos];
    let base = commits
        .last()
        .and_then(|c| c.parents.first().cloned())
        .unwrap_or_default();
    let todo: Vec<String> = commits
        .iter()
        .rev()
        .map(|c| {
            let verb = if c.oid == newer.oid { "squash" } else { "pick" };
            format!("{verb} {} {}", c.oid, sanitize_todo_subject(&c.subject))
        })
        .collect();
    let published: Vec<String> = [newer, older]
        .iter()
        .filter(|c| c.published)
        .map(|c| c.short_id.clone())
        .collect();
    let requires_confirmation = !published.is_empty();
    let description = format!("Squash {} into {}", newer.short_id, older.short_id);
    let explanation = preview_explanation(&description, &published, &todo);
    Ok(RewritePreview {
        kind: RewriteKind::Squash {
            source: source_oid.to_owned(),
            target: target_oid.to_owned(),
        },
        description,
        todo,
        base,
        published,
        requires_confirmation,
        explanation,
        absorb_diff: None,
        rewritten: Vec::new(),
    })
}

fn preview_explanation(description: &str, published: &[String], todo: &[String]) -> String {
    let mut lines = vec![
        format!("Preview — {description}"),
        format!("{} rebase step(s) will run:", todo.len()),
    ];
    lines.extend(todo.iter().map(|line| format!("  {line}")));
    if !published.is_empty() {
        lines.push(format!(
            "Warning: published commits ({}) will be rewritten; confirmation required.",
            published.join(", ")
        ));
    }
    lines.push("Conflicts use the resolver; every rewrite can be undone.".to_owned());
    lines.join("\n")
}

fn sanitize_todo_subject(subject: &str) -> String {
    subject.replace(['\r', '\n'], " ").replace('#', "\u{ff03}")
}

/// Stage the selected file/hunk/line in the index, capture the exact diff to absorb and the
/// uncommitted remainder, then restore the original index bytes so previews are read-only (#120).
async fn capture_absorb_patches(
    pool: &ProcessPool,
    root: &Path,
    git_dir: &Path,
    path: &str,
    staged: bool,
    hunk_index: Option<usize>,
    line_index: Option<usize>,
) -> Result<(String, String, String)> {
    validate_rel_path(path)?;
    let index_path = git_dir.join("index");
    let original_index = fs::read(&index_path).ok();
    let result: Result<(String, String, String)> = async {
        let backup = pool
            .git(["diff", "--binary", "HEAD"], root)
            .await?
            .stdout_utf8();
        if !staged {
            match hunk_index {
                Some(hunk) => {
                    let selection = HunkSelection {
                        path: path.to_owned(),
                        hunk_index: hunk,
                        line_indices: line_index.map(|line| vec![line]),
                    };
                    PartialStaging::new(Arc::new(pool.clone()))
                        .stage(root, &[selection])
                        .await?;
                }
                None => {
                    pool.git(["add", "--", path], root).await?;
                }
            }
        }
        let patch = pool
            .git(["diff", "--cached", "--binary", "--", path], root)
            .await?
            .stdout_utf8();
        let mut remainder = pool.git(["diff", "--binary"], root).await?.stdout_utf8();
        // Keep changes staged on other paths outside the absorbed diff as uncommitted work.
        let staged_paths: Vec<String> = pool
            .git(["diff", "--cached", "--name-only"], root)
            .await?
            .stdout_utf8()
            .lines()
            .map(str::trim)
            .filter(|p| !p.is_empty() && *p != path)
            .map(str::to_owned)
            .collect();
        if !staged_paths.is_empty() {
            let mut args = vec![
                "diff".to_owned(),
                "--cached".to_owned(),
                "--binary".to_owned(),
                "--".to_owned(),
            ];
            args.extend(staged_paths);
            let other = pool.git(args, root).await?.stdout_utf8();
            if !other.is_empty() {
                if !remainder.is_empty() && !remainder.ends_with('\n') {
                    remainder.push('\n');
                }
                remainder.push_str(&other);
            }
        }
        Ok((patch, remainder, backup))
    }
    .await;
    match original_index {
        Some(bytes) => {
            let _ = fs::write(&index_path, bytes);
        }
        None => {
            let _ = fs::remove_file(&index_path);
        }
    }
    result
}

/// Build an absorb preview showing the exact diff to fold into `request.oid` and the commits
/// above it that will be restacked (#120).
pub async fn plan_absorb(
    pool: &ProcessPool,
    root: &Path,
    commits: &[CommitInfo],
    request: &AbsorbRequest,
) -> Result<RewritePreview> {
    let git_dir = git_dir(pool, root).await?;
    let idx = commits
        .iter()
        .position(|c| c.oid == request.oid || c.short_id == request.oid)
        .ok_or_else(|| {
            HistoryRewriteError::InvalidSelection("absorb target commit not found".to_owned())
        })?;
    let (diff, _, _) = capture_absorb_patches(
        pool,
        root,
        &git_dir,
        &request.path,
        request.staged,
        request.hunk_index,
        request.line_index,
    )
    .await?;
    if diff.trim().is_empty() {
        return Err(HistoryRewriteError::InvalidSelection(format!(
            "no uncommitted diff to absorb for {}",
            request.path
        )));
    }
    let target = &commits[idx];
    let patch_path = git_dir.join(ABSORB_PATCH_FILE);
    let amend_step = format!(
        "exec git apply --3way \"{}\" && git commit --amend --no-edit",
        slash_path(&patch_path)
    );
    let base = commits
        .last()
        .and_then(|c| c.parents.first().cloned())
        .unwrap_or_default();
    let mut todo = Vec::with_capacity(commits.len() + 1);
    let mut rewritten = Vec::new();
    let mut published = Vec::new();
    if target.published {
        published.push(target.short_id.clone());
    }
    for (i, commit) in commits.iter().enumerate().rev() {
        todo.push(format!(
            "pick {} {}",
            commit.oid,
            sanitize_todo_subject(&commit.subject)
        ));
        if i == idx {
            todo.push(amend_step.clone());
        } else if i < idx {
            rewritten.push(format!("{} {}", commit.short_id, commit.subject));
            if commit.published {
                published.push(commit.short_id.clone());
            }
        }
    }
    let requires_confirmation = !published.is_empty();
    let description = format!(
        "Absorb confirmed into {} — {}",
        target.short_id, request.description
    );
    let mut lines = vec![
        format!(
            "Absorb {} into {} {} (confirm with mod+alt+shift+enter)",
            request.description, target.short_id, target.subject
        ),
        format!(
            "{} commit(s) will be rewritten (restacked above target):",
            rewritten.len()
        ),
    ];
    lines.extend(rewritten.iter().map(|line| format!("  {line}")));
    if !published.is_empty() {
        lines.push(format!(
            "Warning: published commits ({}) will be rewritten; confirmation required (alt+shift+c).",
            published.join(", ")
        ));
    }
    lines
        .push("Conflicts use the resolver; every rewrite can be undone with one click.".to_owned());
    Ok(RewritePreview {
        kind: RewriteKind::Absorb(AbsorbSpec {
            target: target.oid.clone(),
            path: request.path.clone(),
            staged: request.staged,
            hunk_index: request.hunk_index,
            line_index: request.line_index,
            diff: diff.clone(),
        }),
        description,
        todo,
        base,
        published,
        requires_confirmation,
        explanation: lines.join("\n"),
        absorb_diff: Some(diff),
        rewritten,
    })
}

/// Fold the selected diff into its target commit and replay the commits above it (#120).
async fn apply_absorb(
    pool: &ProcessPool,
    root: &Path,
    git_dir: &Path,
    preview: &RewritePreview,
    spec: &AbsorbSpec,
    undo: &UndoRecord,
) -> Result<RewriteOutcome> {
    let (patch, remainder, backup) = capture_absorb_patches(
        pool,
        root,
        git_dir,
        &spec.path,
        spec.staged,
        spec.hunk_index,
        spec.line_index,
    )
    .await?;
    if patch.trim().is_empty() {
        return Err(HistoryRewriteError::InvalidSelection(format!(
            "no uncommitted diff to absorb for {}",
            spec.path
        )));
    }
    fs::write(git_dir.join(ABSORB_PATCH_FILE), patch.as_bytes())?;
    if remainder.is_empty() {
        let _ = fs::remove_file(git_dir.join(ABSORB_REMAINDER_FILE));
    } else {
        fs::write(git_dir.join(ABSORB_REMAINDER_FILE), remainder.as_bytes())?;
    }
    fs::write(
        git_dir.join("hallmark-absorb-backup.patch"),
        backup.as_bytes(),
    )?;
    // The exact diff and remainder are now persisted; reset tracked files so `git rebase -i`
    // can replay the branch cleanly without stashing the absorbed change back onto the tip.
    pool.git(["reset", "-q", "--hard", "HEAD"], root).await?;
    let mut undo_with_remainder = undo.clone();
    undo_with_remainder.absorb_remainder = (!remainder.is_empty()).then_some(remainder.clone());
    undo_with_remainder.absorb_backup = Some(backup);
    write_undo_record(git_dir, &undo_with_remainder)?;

    let todo_path = git_dir.join(TODO_FILE);
    fs::write(&todo_path, format!("{}\n", preview.todo.join("\n")))?;
    let spec_cmd = CommandSpec::git(rebase_args(&preview.base, false), root)?
        .with_env(
            "GIT_SEQUENCE_EDITOR",
            format!("cp \"{}\"", slash_path(&todo_path)),
        )
        .with_env("GIT_EDITOR", "true");
    let out = run_with_output(pool, spec_cmd).await?;
    let outcome = finish_rewrite(
        pool,
        root,
        git_dir,
        &preview.description,
        &undo_with_remainder,
        out,
    )
    .await?;
    if let RewriteOutcome::Applied { .. } = &outcome
        && !remainder.is_empty()
    {
        let apply = CommandSpec::git(["apply", "--3way"], root)?.with_stdin(remainder.into_bytes());
        let applied = run_with_output(pool, apply).await?;
        if !applied.success() {
            let conflicts = working_tree_conflicts(pool, root).await?;
            if !conflicts.is_empty() {
                return Ok(RewriteOutcome::Conflict {
                    description: preview.description.clone(),
                    conflicts,
                    undo: undo_with_remainder,
                });
            }
            return Err(HistoryRewriteError::Git(GitError::backend(format!(
                "could not restore uncommitted remainder after absorb: {}",
                combine_output(&applied.stdout_utf8(), &applied.stderr_utf8())
            ))));
        }
        // `git apply --3way` stages its result; leave the remainder unstaged like ordinary work.
        let _ = pool.git(["reset", "-q"], root).await;
        let _ = fs::remove_file(git_dir.join(ABSORB_REMAINDER_FILE));
    }
    Ok(outcome)
}

/// Whether a rebase or cherry-pick is currently stopped in the repository.
#[must_use]
pub fn has_in_progress_rewrite(git_dir: &Path) -> bool {
    [
        "rebase-merge",
        "rebase-apply",
        "CHERRY_PICK_HEAD",
        "MERGE_HEAD",
    ]
    .iter()
    .any(|name| git_dir.join(name).exists())
}

/// Resolve the git directory of a working tree (`git rev-parse --absolute-git-dir`).
pub async fn git_dir(pool: &ProcessPool, root: &Path) -> Result<PathBuf> {
    let out = pool.git(["rev-parse", "--absolute-git-dir"], root).await?;
    Ok(PathBuf::from(out.stdout_trimmed()))
}

/// Apply a previously previewed reorder or squash through a scripted `git rebase -i`.
pub async fn apply_rewrite(
    pool: &ProcessPool,
    root: &Path,
    preview: &RewritePreview,
    approval: PublishedApproval,
    squash_message: Option<&str>,
) -> Result<RewriteOutcome> {
    require_git_capability(VcsCapability::Rebase)?;
    let git_dir = git_dir(pool, root).await?;
    if has_in_progress_rewrite(&git_dir) {
        return Err(HistoryRewriteError::OperationInProgress);
    }
    if preview.requires_confirmation && approval != PublishedApproval::Confirmed {
        return Err(HistoryRewriteError::PublishedHistory(
            preview.published.join(", "),
        ));
    }
    let absorb = match &preview.kind {
        RewriteKind::Absorb(spec) => Some(spec),
        _ => None,
    };
    let detach = matches!(
        &preview.kind,
        RewriteKind::CommitCard {
            detach: Some(_),
            ..
        }
    );
    if !detach && absorb.is_none() {
        ensure_clean_working_tree(pool, root).await?;
    }
    // Detach rewrites re-apply the commit's diff after the rebase finishes, so any pre-existing
    // uncommitted work is preserved in a stash backup instead of being popped onto the result.
    let mut stashed = false;
    if detach {
        let status = pool
            .git(["status", "--porcelain", "--untracked-files=no"], root)
            .await?;
        if !status.stdout_trimmed().is_empty() {
            pool.git(
                [
                    "stash",
                    "push",
                    "-m",
                    &format!("hallmark-detach-backup: {}", preview.description),
                ],
                root,
            )
            .await?;
            stashed = true;
        }
    }

    let undo =
        save_undo_record(pool, root, &git_dir, "rewrite", &preview.description, None).await?;
    if let Some(spec) = absorb {
        return apply_absorb(pool, root, &git_dir, preview, spec, &undo).await;
    }
    let todo_path = git_dir.join(TODO_FILE);
    let mut todo_text = preview.todo.join("\n");
    todo_text.push('\n');
    fs::write(&todo_path, todo_text)?;

    // Git invokes GIT_SEQUENCE_EDITOR with the path of the generated todo file appended.
    // `cp "<prepared todo>"` therefore writes our exact sequence without a terminal or shell
    // script file, and works on POSIX sh as well as Git for Windows' bundled sh.
    let mut spec = CommandSpec::git(rebase_args(&preview.base, !detach), root)?
        .with_env(
            "GIT_SEQUENCE_EDITOR",
            format!("cp \"{}\"", slash_path(&todo_path)),
        )
        .with_env("GIT_EDITOR", "true");
    if let Some(message) = squash_message {
        let message_path = git_dir.join(MESSAGE_FILE);
        fs::write(&message_path, message)?;
        spec = spec.with_env(
            "GIT_EDITOR",
            format!("cp \"{}\"", slash_path(&message_path)),
        );
    }
    let out = run_with_output(pool, spec).await?;
    let outcome = finish_rewrite(pool, root, &git_dir, &preview.description, &undo, out).await?;
    if let RewriteOutcome::Applied { .. } = &outcome
        && let RewriteKind::CommitCard {
            detach: Some(detach),
            ..
        } = &preview.kind
    {
        return apply_detached_diff(pool, root, detach, &preview.description, &undo, stashed).await;
    }
    Ok(outcome)
}

/// Re-apply a detached commit diff to the working tree after `git rebase -i` finishes cleanly.
///
/// Interactive rebase refuses to finish with a dirty index or working tree, so detached changes
/// are applied only once the rebase has committed its final state.
async fn apply_detached_diff(
    pool: &ProcessPool,
    root: &Path,
    detach: &DetachSpec,
    description: &str,
    undo: &UndoRecord,
    stashed: bool,
) -> Result<RewriteOutcome> {
    let mut args = match &detach.from {
        Some(from) => vec![
            "diff".to_owned(),
            "--binary".to_owned(),
            from.clone(),
            detach.to.clone(),
        ],
        None => vec![
            "show".to_owned(),
            "--binary".to_owned(),
            "--format=".to_owned(),
            "--root".to_owned(),
            detach.to.clone(),
        ],
    };
    if let Some(path) = &detach.path {
        args.push("--".to_owned());
        args.push(path.clone());
    }
    let patch = pool.git(args, root).await?;
    let apply = CommandSpec::git(["apply", "--3way"], root)?.with_stdin(patch.stdout);
    let out = run_with_output(pool, apply).await?;
    if out.success() {
        if stashed {
            let pop = run_with_output(pool, CommandSpec::git(["stash", "pop"], root)?).await?;
            if !pop.success() {
                let conflicts = working_tree_conflicts(pool, root).await?;
                if !conflicts.is_empty() {
                    return Ok(RewriteOutcome::Conflict {
                        description: description.to_owned(),
                        conflicts,
                        undo: undo.clone(),
                    });
                }
                return Ok(RewriteOutcome::Applied {
                    description: format!(
                        "{description} — changes left uncommitted; prior work kept in stash (pop failed: {})",
                        pop.stderr_utf8().trim()
                    ),
                    undo: undo.clone(),
                });
            }
        }
        return Ok(RewriteOutcome::Applied {
            description: format!("{description} — changes left uncommitted; press alt+z to undo"),
            undo: undo.clone(),
        });
    }
    let conflicts = working_tree_conflicts(pool, root).await?;
    if !conflicts.is_empty() {
        return Ok(RewriteOutcome::Conflict {
            description: description.to_owned(),
            conflicts,
            undo: undo.clone(),
        });
    }
    Err(HistoryRewriteError::Git(GitError::backend(format!(
        "could not leave detached changes uncommitted: {}",
        combine_output(&out.stdout_utf8(), &out.stderr_utf8())
    ))))
}

fn rebase_args(base: &str, autostash: bool) -> Vec<String> {
    let mut args = vec!["rebase".to_owned(), "-i".to_owned()];
    if autostash {
        args.push("--autostash".to_owned());
    }
    if base.is_empty() {
        args.push("--root".to_owned());
    } else {
        args.push(base.to_owned());
    }
    args
}

pub(crate) async fn finish_rewrite(
    pool: &ProcessPool,
    root: &Path,
    git_dir: &Path,
    description: &str,
    undo: &UndoRecord,
    out: CommandOutput,
) -> Result<RewriteOutcome> {
    if out.success() {
        return Ok(RewriteOutcome::Applied {
            description: format!("{description} — press alt+z to undo"),
            undo: undo.clone(),
        });
    }
    let conflicts = working_tree_conflicts(pool, root).await?;
    if !conflicts.is_empty() {
        return Ok(RewriteOutcome::Conflict {
            description: description.to_owned(),
            conflicts,
            undo: undo.clone(),
        });
    }
    if has_in_progress_rewrite(git_dir) {
        let args: &[&str] = if git_dir.join("CHERRY_PICK_HEAD").exists() {
            &["cherry-pick", "--abort"]
        } else {
            &["rebase", "--abort"]
        };
        let _ = pool.git(args, root).await;
    }
    let _ = fs::remove_file(undo_path(git_dir, &undo.id));
    Err(HistoryRewriteError::Git(GitError::backend(format!(
        "history rewrite failed: {}",
        combine_output(&out.stdout_utf8(), &out.stderr_utf8())
    ))))
}

/// Continue an in-progress `git rebase` after conflicts have been staged.
pub async fn continue_rewrite(pool: &ProcessPool, root: &Path) -> Result<RewriteOutcome> {
    require_git_capability(VcsCapability::Rebase)?;
    let git_dir = git_dir(pool, root).await?;
    if !has_in_progress_rewrite(&git_dir) {
        return Err(HistoryRewriteError::OperationInProgress);
    }
    let description = latest_undo_record(&git_dir)
        .map(|r| r.description)
        .unwrap_or_else(|| "Continue history rewrite".to_owned());
    let undo = current_undo_record(&git_dir, &description);
    let spec = CommandSpec::git(["rebase", "--continue"], root)?
        .with_env("GIT_EDITOR", "true")
        .with_env("GIT_SEQUENCE_EDITOR", "true");
    let mut out = run_with_output(pool, spec.clone()).await?;
    // A `git apply --3way` inside an absorb `exec` step leaves staged conflict resolutions;
    // amend that commit first so `rebase --continue` can replay the commits above it.
    if !out.success()
        && out
            .stderr_utf8()
            .contains("you have staged changes in your working tree")
    {
        let amend = run_with_output(
            pool,
            CommandSpec::git(["commit", "--amend", "--no-edit"], root)?
                .with_env("GIT_EDITOR", "true"),
        )
        .await?;
        if amend.success() {
            out = run_with_output(pool, spec).await?;
        }
    }
    let outcome = finish_rewrite(pool, root, &git_dir, &description, &undo, out).await?;
    if let RewriteOutcome::Applied { .. } = &outcome {
        let remainder_path = git_dir.join(ABSORB_REMAINDER_FILE);
        if let Ok(bytes) = fs::read(&remainder_path)
            && !bytes.is_empty()
        {
            let apply = CommandSpec::git(["apply", "--3way"], root)?.with_stdin(bytes);
            let applied = run_with_output(pool, apply).await?;
            if applied.success() {
                let _ = pool.git(["reset", "-q"], root).await;
                let _ = fs::remove_file(&remainder_path);
            } else {
                let conflicts = working_tree_conflicts(pool, root).await?;
                if !conflicts.is_empty() {
                    return Ok(RewriteOutcome::Conflict {
                        description,
                        conflicts,
                        undo,
                    });
                }
                return Err(HistoryRewriteError::Git(GitError::backend(format!(
                    "could not restore uncommitted remainder after absorb: {}",
                    combine_output(&applied.stdout_utf8(), &applied.stderr_utf8())
                ))));
            }
        }
    }
    Ok(outcome)
}

/// Abort an in-progress rebase or cherry-pick, restoring the pre-operation checkout.
pub async fn abort_rewrite(pool: &ProcessPool, root: &Path) -> Result<String> {
    let git_dir = git_dir(pool, root).await?;
    if !has_in_progress_rewrite(&git_dir) {
        return Err(HistoryRewriteError::OperationInProgress);
    }
    let is_cherry_pick = git_dir.join("CHERRY_PICK_HEAD").exists();
    let args: &[&str] = if is_cherry_pick {
        &["cherry-pick", "--abort"]
    } else {
        &["rebase", "--abort"]
    };
    pool.git(args, root).await?;
    if let Some(record) = latest_undo_record(&git_dir) {
        let _ = fs::remove_file(undo_path(&git_dir, &record.id));
    }
    // Restore uncommitted changes set aside before an absorb when its rebase is aborted.
    let remainder_path = git_dir.join(ABSORB_REMAINDER_FILE);
    if let Ok(bytes) = fs::read(&remainder_path)
        && !bytes.is_empty()
    {
        let apply = CommandSpec::git(["apply", "--3way"], root)?.with_stdin(bytes);
        let _ = run_with_output(pool, apply).await;
        let _ = pool.git(["reset", "-q"], root).await;
        let _ = fs::remove_file(&remainder_path);
    }
    Ok(if is_cherry_pick {
        "Aborted cherry-pick — working tree restored".to_owned()
    } else {
        "Aborted history rewrite — working tree restored".to_owned()
    })
}

/// Apply [`ConflictResolution`] values to conflicted paths and continue the operation.
pub async fn resolve_rewrite_conflicts(
    pool: &ProcessPool,
    root: &Path,
    resolutions: &[(String, ConflictResolution)],
) -> Result<RewriteOutcome> {
    for (path, resolution) in resolutions {
        validate_rel_path(path)?;
        let content = resolved_conflict_content(pool, root, path, resolution).await?;
        fs::write(root.join(path), content)?;
        pool.git(["add", "--", path], root).await?;
    }
    let git_dir = git_dir(pool, root).await?;
    if !has_in_progress_rewrite(&git_dir) {
        let description = latest_undo_record(&git_dir)
            .map(|r| r.description)
            .unwrap_or_else(|| "Resolved conflicts".to_owned());
        let undo = current_undo_record(&git_dir, &description);
        return Ok(RewriteOutcome::Applied { description, undo });
    }
    let is_cherry_pick = git_dir.join("CHERRY_PICK_HEAD").exists();
    if is_cherry_pick {
        return continue_cherry_pick(pool, root).await;
    }
    continue_rewrite(pool, root).await
}

/// Compute file content for one [`ConflictResolution`] from git's index stages.
pub async fn resolved_conflict_content(
    pool: &ProcessPool,
    root: &Path,
    path: &str,
    resolution: &ConflictResolution,
) -> Result<String> {
    if let ConflictResolution::Custom(text) = resolution {
        return Ok(text.clone());
    }
    let stage = match resolution {
        ConflictResolution::Ours => 2,
        ConflictResolution::Theirs => 3,
        ConflictResolution::Base => 1,
        ConflictResolution::Both => {
            let ours = index_stage(pool, root, path, 2).await?.unwrap_or_default();
            let theirs = index_stage(pool, root, path, 3).await?.unwrap_or_default();
            return Ok(format!("{ours}\n{theirs}"));
        }
        ConflictResolution::Custom(_) => unreachable!(),
    };
    Ok(index_stage(pool, root, path, stage)
        .await?
        .unwrap_or_default())
}

async fn index_stage(
    pool: &ProcessPool,
    root: &Path,
    path: &str,
    stage: u8,
) -> Result<Option<String>> {
    let spec = format!(":{stage}:{path}");
    Ok(match pool.git(["show", &spec], root).await {
        Ok(out) => Some(String::from_utf8_lossy(&out.stdout).into_owned()),
        // A stage absent from the index (including add/add conflicts with no stage 1).
        Err(GitError::CommandFailed { .. }) => None,
        Err(err) => return Err(err.into()),
    })
}

/// Build a cherry-pick preview for an ordered list of commit OIDs onto `onto`.
pub async fn plan_cherry_pick(
    pool: &ProcessPool,
    root: &Path,
    commits: &[String],
    onto: &str,
    empty_policy: EmptyCommitPolicy,
) -> Result<CherryPickPreview> {
    if commits.is_empty() {
        return Err(HistoryRewriteError::InvalidSelection(
            "select at least one commit to cherry-pick".to_owned(),
        ));
    }
    if !is_hex_oid(onto) {
        safe_name(onto).map_err(|e| HistoryRewriteError::InvalidSelection(e.to_string()))?;
    }
    let mut subjects = Vec::with_capacity(commits.len());
    for oid in commits {
        if !is_hex_oid(oid) {
            return Err(HistoryRewriteError::InvalidSelection(format!(
                "invalid commit id {oid:?}"
            )));
        }
        let out = pool
            .git(["log", "-1", "--format=%s", oid], root)
            .await
            .map_err(|_| HistoryRewriteError::InvalidSelection(format!("unknown commit {oid}")))?;
        subjects.push(out.stdout_trimmed());
    }
    Ok(CherryPickPreview {
        description: format!(
            "Cherry-pick {} commit(s) onto {onto}{}",
            commits.len(),
            if empty_policy == EmptyCommitPolicy::Keep {
                " (keep empty commits)"
            } else {
                ""
            }
        ),
        commits: commits.to_vec(),
        subjects,
        onto: onto.to_owned(),
        empty_policy,
    })
}

/// Apply an ordered multi-commit cherry-pick onto `onto`, preserving working tree safety.
///
/// Switches to `onto` only after confirming the working tree is clean, and records an undo
/// snapshot of the original branch/HEAD before invoking `git cherry-pick`.
pub async fn apply_cherry_pick(
    pool: &ProcessPool,
    root: &Path,
    preview: &CherryPickPreview,
) -> Result<CherryPickOutcome> {
    require_git_capability(VcsCapability::CherryPick)?;
    let git_dir = git_dir(pool, root).await?;
    if has_in_progress_rewrite(&git_dir) {
        return Err(HistoryRewriteError::OperationInProgress);
    }
    ensure_clean_working_tree(pool, root).await?;

    let current_branch = current_branch(pool, root).await?;
    let switching = current_branch.as_deref() != Some(preview.onto.as_str());
    let onto_before = if switching {
        let onto_head = pool
            .git(["rev-parse", &preview.onto], root)
            .await?
            .stdout_trimmed();
        Some((preview.onto.clone(), onto_head))
    } else {
        None
    };
    let undo = save_undo_record(
        pool,
        root,
        &git_dir,
        "cherry-pick",
        &preview.description,
        onto_before.clone(),
    )
    .await?;
    if switching {
        let checkout = pool.git(["checkout", "-q", &preview.onto], root).await;
        if let Err(err) = checkout {
            let _ = fs::remove_file(undo_path(&git_dir, &undo.id));
            return Err(HistoryRewriteError::InvalidSelection(format!(
                "could not check out {}: {err}",
                preview.onto
            )));
        }
    }
    let empty_flag = match preview.empty_policy {
        EmptyCommitPolicy::Drop => "--empty=drop",
        EmptyCommitPolicy::Keep => "--empty=keep",
    };
    let mut args = vec!["cherry-pick".to_owned(), empty_flag.to_owned()];
    args.extend(preview.commits.iter().cloned());
    let out = run_with_output(pool, CommandSpec::git(args, root)?).await?;
    if out.success() {
        return Ok(CherryPickOutcome::Applied {
            count: preview.commits.len(),
            description: format!("{} — press alt+z to undo", preview.description),
            undo,
        });
    }
    let conflicts = working_tree_conflicts(pool, root).await?;
    if !conflicts.is_empty() {
        return Ok(CherryPickOutcome::Conflict {
            description: preview.description.clone(),
            conflicts,
            undo,
        });
    }
    let combined = combine_output(&out.stdout_utf8(), &out.stderr_utf8());
    let lower = combined.to_ascii_lowercase();
    if lower.contains("nothing to commit") || lower.contains("became empty") {
        let _ = pool.git(["cherry-pick", "--quit"], root).await;
        return Ok(CherryPickOutcome::Empty {
            description: format!("{} resulted in an empty commit", preview.description),
            undo,
        });
    }
    let _ = fs::remove_file(undo_path(&git_dir, &undo.id));
    Err(HistoryRewriteError::Git(GitError::backend(format!(
        "cherry-pick failed: {combined}"
    ))))
}

/// Continue an in-progress cherry-pick after conflict resolution.
pub async fn continue_cherry_pick(pool: &ProcessPool, root: &Path) -> Result<RewriteOutcome> {
    let git_dir = git_dir(pool, root).await?;
    if !git_dir.join("CHERRY_PICK_HEAD").exists() {
        return Err(HistoryRewriteError::OperationInProgress);
    }
    let description = latest_undo_record(&git_dir)
        .map(|r| r.description)
        .unwrap_or_else(|| "Continue cherry-pick".to_owned());
    let undo = current_undo_record(&git_dir, &description);
    let spec =
        CommandSpec::git(["cherry-pick", "--continue"], root)?.with_env("GIT_EDITOR", "true");
    let out = run_with_output(pool, spec).await?;
    finish_rewrite(pool, root, &git_dir, &description, &undo, out).await
}

/// Undo the latest (or a specific) history rewrite or cherry-pick.
pub async fn undo_rewrite(
    pool: &ProcessPool,
    root: &Path,
    operation: Option<&str>,
) -> Result<String> {
    let git_dir = git_dir(pool, root).await?;
    if has_in_progress_rewrite(&git_dir) {
        return Err(HistoryRewriteError::OperationInProgress);
    }
    let prospective = operation
        .map(|id| id.strip_prefix("hallmark-rewrite:").unwrap_or(id))
        .map(|id| load_undo_record(&git_dir, id))
        .transpose()?
        .or_else(|| latest_undo_record(&git_dir));
    match &prospective {
        Some(record) if record.absorb_remainder.is_some() => {
            // Absorb leaves the non-absorbed diff uncommitted; undo is safe only when the
            // working tree still matches that exact remainder.
            let current = pool
                .git(["diff", "--binary", "HEAD"], root)
                .await?
                .stdout_utf8();
            if current != record.absorb_remainder.as_deref().unwrap_or_default() {
                return Err(HistoryRewriteError::DirtyWorkingTree);
            }
        }
        _ => ensure_clean_working_tree(pool, root).await?,
    }
    let record = match operation {
        Some(id) => {
            let raw = id.strip_prefix("hallmark-rewrite:").unwrap_or(id);
            load_undo_record(&git_dir, raw)?
        }
        None => latest_undo_record(&git_dir).ok_or_else(|| {
            HistoryRewriteError::UndoUnavailable("no recorded rewrite".to_owned())
        })?,
    };
    if record.before_head.is_empty() {
        return Err(HistoryRewriteError::UndoUnavailable(
            "undo snapshot has no prior HEAD".to_owned(),
        ));
    }
    let branch = current_branch(pool, root).await?;
    if record.onto_before.is_none() && branch != record.branch {
        return Err(HistoryRewriteError::UndoUnavailable(format!(
            "checkout changed from {:?} to {branch:?}",
            record.branch
        )));
    }
    if let Some((onto, onto_head)) = &record.onto_before {
        let branch_ref = format!("refs/heads/{onto}");
        if let Ok(out) = pool
            .git(["show-ref", "--verify", "--quiet", &branch_ref], root)
            .await
            && out.success()
        {
            pool.git(["update-ref", &branch_ref, onto_head], root)
                .await?;
        }
        if branch != record.branch
            && let Some(original) = record.branch.as_deref()
        {
            pool.git(["checkout", "-q", original], root).await?;
        }
    }
    pool.git(["reset", "-q", "--hard", &record.before_head], root)
        .await?;
    // Absorb left the non-absorbed diff uncommitted on the rewritten tip; restore the full
    // pre-absorb working-tree diff on the original history so one-click undo loses nothing.
    if let Some(backup) = record
        .absorb_backup
        .as_ref()
        .or(record.absorb_remainder.as_ref())
        && !backup.is_empty()
    {
        let apply =
            CommandSpec::git(["apply", "--3way"], root)?.with_stdin(backup.as_bytes().to_vec());
        let _ = run_with_output(pool, apply).await;
        let _ = pool.git(["reset", "-q"], root).await;
    }
    let _ = fs::remove_file(git_dir.join(ABSORB_REMAINDER_FILE));
    fs::remove_file(undo_path(&git_dir, &record.id))?;
    Ok(format!(
        "Undid {} — back to {}",
        record.description,
        &record.before_head[..record.before_head.len().min(7)]
    ))
}

/// List recorded undo operations, newest first.
#[must_use]
pub fn undo_records(git_dir: &Path) -> Vec<UndoRecord> {
    let Ok(entries) = fs::read_dir(undo_dir(git_dir)) else {
        return Vec::new();
    };
    let mut records: Vec<UndoRecord> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let text = fs::read_to_string(e.path()).ok()?;
            serde_json::from_str::<UndoRecord>(&text).ok()
        })
        .collect();
    records.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then_with(|| b.id.cmp(&a.id)));
    records
}

/// Working-tree conflicts for the resolver, parsed from git's index stages and markers.
pub async fn working_tree_conflicts(pool: &ProcessPool, root: &Path) -> Result<Vec<Conflict>> {
    let out = match pool
        .git(["diff", "--name-only", "--diff-filter=U", "-z"], root)
        .await
    {
        Ok(out) => out,
        Err(GitError::CommandFailed {
            status: Some(1), ..
        }) => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let paths: Vec<String> = out
        .stdout
        .split(|&b| b == 0)
        .filter(|b| !b.is_empty())
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();
    let mut conflicts = Vec::with_capacity(paths.len());
    for path in paths {
        let text = fs::read_to_string(root.join(&path)).unwrap_or_default();
        let (marker_start, marker_end) = parse_conflict_markers(&text).unwrap_or((0, 0));
        conflicts.push(Conflict {
            id: format!("rewrite:{path}"),
            path: path.clone(),
            change_id: ChangeId("working-copy".to_owned()),
            status: ConflictStatus::Unresolved,
            marker_start: (marker_start > 0).then_some(marker_start),
            marker_end: (marker_end > 0).then_some(marker_end),
            base: index_stage(pool, root, &path, 1).await?,
            ours: index_stage(pool, root, &path, 2).await?,
            theirs: index_stage(pool, root, &path, 3).await?,
            resolved_text: None,
            preferred_side: None,
        });
    }
    Ok(conflicts)
}

async fn ensure_clean_working_tree(pool: &ProcessPool, root: &Path) -> Result<()> {
    let out = pool
        .git(["status", "--porcelain", "--untracked-files=no"], root)
        .await?;
    if !out.stdout_trimmed().is_empty() {
        return Err(HistoryRewriteError::DirtyWorkingTree);
    }
    Ok(())
}

pub(crate) async fn current_branch(pool: &ProcessPool, root: &Path) -> Result<Option<String>> {
    match pool
        .git(["symbolic-ref", "--short", "-q", "HEAD"], root)
        .await
    {
        Ok(out) => Ok(Some(out.stdout_trimmed())),
        Err(GitError::CommandFailed {
            status: Some(1), ..
        }) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub(crate) async fn run_with_output(
    pool: &ProcessPool,
    spec: CommandSpec,
) -> Result<CommandOutput> {
    match pool.submit(spec)?.await {
        Ok(out) => Ok(out),
        Err(GitError::CommandFailed {
            status,
            stdout,
            stderr,
            ..
        }) => Ok(CommandOutput {
            status,
            stdout: stdout.into_bytes(),
            stderr: stderr.into_bytes(),
        }),
        Err(err) => Err(err.into()),
    }
}

fn combine_output(stdout: &str, stderr: &str) -> String {
    [stdout.trim(), stderr.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn undo_dir(git_dir: &Path) -> PathBuf {
    git_dir.join(UNDO_DIR)
}

pub(crate) fn undo_path(git_dir: &Path, id: &str) -> PathBuf {
    undo_dir(git_dir).join(format!("{id}.json"))
}

fn latest_undo_record(git_dir: &Path) -> Option<UndoRecord> {
    undo_records(git_dir).into_iter().next()
}

fn current_undo_record(git_dir: &Path, description: &str) -> UndoRecord {
    latest_undo_record(git_dir).unwrap_or_else(|| UndoRecord {
        id: format!("auto-{}", now_unix()),
        kind: "rewrite".to_owned(),
        description: description.to_owned(),
        before_head: String::new(),
        branch: None,
        onto_before: None,
        absorb_remainder: None,
        absorb_backup: None,
        timestamp: now_unix(),
    })
}

fn write_undo_record(git_dir: &Path, record: &UndoRecord) -> Result<()> {
    fs::write(
        undo_path(git_dir, &record.id),
        serde_json::to_string_pretty(record)?,
    )?;
    Ok(())
}

fn load_undo_record(git_dir: &Path, id: &str) -> Result<UndoRecord> {
    let text = fs::read_to_string(undo_path(git_dir, id))?;
    Ok(serde_json::from_str(&text)?)
}

/// Record a plain-language undo snapshot of the current branch tip before a custom rewrite.
///
/// Custom history operations (such as edit mode) call this once so the single resulting
/// `hallmark-history-undo` entry restores the pre-operation branch and `HEAD`.
pub async fn record_undo_snapshot(
    pool: &ProcessPool,
    root: &Path,
    git_dir: &Path,
    kind: &str,
    description: &str,
) -> Result<UndoRecord> {
    save_undo_record(pool, root, git_dir, kind, description, None).await
}

async fn save_undo_record(
    pool: &ProcessPool,
    root: &Path,
    git_dir: &Path,
    kind: &str,
    description: &str,
    onto_before: Option<(String, String)>,
) -> Result<UndoRecord> {
    let head = pool
        .git(["rev-parse", "HEAD"], root)
        .await?
        .stdout_trimmed();
    let record = UndoRecord {
        id: format!("{kind}-{}-{}", now_unix(), &head[..head.len().min(7)]),
        kind: kind.to_owned(),
        description: description.to_owned(),
        before_head: head,
        branch: current_branch(pool, root).await?,
        onto_before,
        absorb_remainder: None,
        absorb_backup: None,
        timestamp: now_unix(),
    };
    fs::create_dir_all(undo_dir(git_dir))?;
    write_undo_record(git_dir, &record)?;
    Ok(record)
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn is_hex_oid(value: &str) -> bool {
    value.len() >= 7 && value.len() <= 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate_rel_path(path: &str) -> Result<()> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == ".." || part == ".git")
    {
        return Err(HistoryRewriteError::InvalidSelection(format!(
            "invalid repository path {path:?}"
        )));
    }
    Ok(())
}

fn slash_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

// Thin `GitBackend` facade so UI and CLI callers work from a registered `RepoId`.

impl GitBackend {
    /// Load the linear first-parent commit chain for a registered repository.
    pub async fn history_commits(&self, repo: &hallmark_core::RepoId) -> Result<Vec<CommitInfo>> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        load_history(self.pool(), &root).await
    }

    /// Apply a previewed reorder or squash.
    pub async fn rewrite_history(
        &self,
        repo: &hallmark_core::RepoId,
        preview: &RewritePreview,
        approval: PublishedApproval,
        squash_message: Option<&str>,
    ) -> Result<RewriteOutcome> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        apply_rewrite(self.pool(), &root, preview, approval, squash_message).await
    }

    /// Continue an in-progress history rewrite.
    pub async fn continue_history_rewrite(
        &self,
        repo: &hallmark_core::RepoId,
    ) -> Result<RewriteOutcome> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        continue_rewrite(self.pool(), &root).await
    }

    /// Abort an in-progress history rewrite or cherry-pick.
    pub async fn abort_history_rewrite(&self, repo: &hallmark_core::RepoId) -> Result<String> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        abort_rewrite(self.pool(), &root).await
    }

    /// Resolve conflicts for an in-progress rewrite and continue it.
    pub async fn resolve_history_conflicts(
        &self,
        repo: &hallmark_core::RepoId,
        resolutions: &[(String, ConflictResolution)],
    ) -> Result<RewriteOutcome> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        resolve_rewrite_conflicts(self.pool(), &root, resolutions).await
    }

    /// Undo the latest (or a specific) history rewrite or cherry-pick.
    pub async fn undo_history_rewrite(
        &self,
        repo: &hallmark_core::RepoId,
        operation: Option<&str>,
    ) -> Result<String> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        undo_rewrite(self.pool(), &root, operation).await
    }

    /// Build a cherry-pick preview for an ordered selection.
    pub async fn cherry_pick_preview(
        &self,
        repo: &hallmark_core::RepoId,
        commits: &[String],
        onto: &str,
        empty_policy: EmptyCommitPolicy,
    ) -> Result<CherryPickPreview> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        plan_cherry_pick(self.pool(), &root, commits, onto, empty_policy).await
    }

    /// Apply an ordered multi-commit cherry-pick.
    pub async fn cherry_pick_commits(
        &self,
        repo: &hallmark_core::RepoId,
        preview: &CherryPickPreview,
    ) -> Result<CherryPickOutcome> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        apply_cherry_pick(self.pool(), &root, preview).await
    }

    /// Conflicts currently in the working tree for the resolver.
    pub async fn rewrite_conflicts(&self, repo: &hallmark_core::RepoId) -> Result<Vec<Conflict>> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        working_tree_conflicts(self.pool(), &root).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::{ProcessPoolConfig, block_on};

    fn commits() -> Vec<CommitInfo> {
        vec![
            CommitInfo {
                oid: "3333333333333333333333333333333333333333".into(),
                short_id: "3333333".into(),
                subject: "third".into(),
                parents: vec!["2222222222222222222222222222222222222222".into()],
                refs: vec!["HEAD -> main".into()],
                published: false,
            },
            CommitInfo {
                oid: "2222222222222222222222222222222222222222".into(),
                short_id: "2222222".into(),
                subject: "second".into(),
                parents: vec!["1111111111111111111111111111111111111111".into()],
                refs: vec![],
                published: false,
            },
            CommitInfo {
                oid: "1111111111111111111111111111111111111111".into(),
                short_id: "1111111".into(),
                subject: "first".into(),
                parents: vec![],
                refs: vec![],
                published: false,
            },
        ]
    }

    #[test]
    fn reorder_preview_builds_oldest_first_todo_and_marks_base() {
        let preview = plan_reorder(&commits(), 2, 0).expect("preview");
        assert_eq!(preview.base, "");
        assert_eq!(preview.todo.len(), 3);
        assert!(
            preview.todo[0].starts_with("pick 2222222"),
            "{}",
            preview.todo[0]
        );
        assert!(
            preview.todo[2].starts_with("pick 1111111"),
            "{}",
            preview.todo[2]
        );
        assert!(preview.description.contains("Move 1111111"));
        assert!(!preview.requires_confirmation);
        assert!(preview.explanation.contains("Preview"));
        assert!(preview.explanation.contains("undo"));
        assert_eq!(
            plan_reorder(&commits(), 1, 1).unwrap_err().to_string(),
            "invalid history rewrite selection: drop the commit onto a different position to reorder"
        );
    }

    #[test]
    fn squash_preview_requires_adjacent_commits_and_uses_squash_verb() {
        let list = commits();
        let preview = plan_squash(&list, &list[0].oid, &list[1].oid).expect("preview");
        assert_eq!(preview.todo.len(), 3);
        assert!(
            preview.todo[1].starts_with("pick 2222222"),
            "{}",
            preview.todo[1]
        );
        assert!(
            preview.todo[2].starts_with("squash 3333333"),
            "{}",
            preview.todo[2]
        );
        assert!(preview.description.contains("Squash 3333333 into 2222222"));
        assert!(
            plan_squash(&list, &list[0].oid, &list[2].oid).is_err(),
            "non-adjacent squash must be rejected"
        );
    }

    #[test]
    fn published_commits_require_confirmation() {
        let mut list = commits();
        list[1].published = true;
        list[2].published = true;
        let preview = plan_reorder(&list, 2, 0).expect("preview");
        assert!(preview.requires_confirmation);
        assert_eq!(preview.published, vec!["2222222", "1111111"]);
        assert!(preview.explanation.contains("confirmation required"));
    }

    #[test]
    fn parse_commit_log_reads_decorations_and_parents() {
        let oid = "abc".repeat(5);
        let published = HashSet::from([oid.clone()]);
        let raw = format!("{oid}\x1fabc\x1fdef\x1ffeat: thing\x1fHEAD -> main, origin/main\n");
        let log = parse_commit_log(&raw, &published);
        assert_eq!(log.len(), 1);
        assert!(log[0].published);
        assert_eq!(log[0].short_id, "abc");
        assert_eq!(log[0].parents, vec!["def"]);
        assert_eq!(log[0].refs, vec!["HEAD -> main", "origin/main"]);
    }

    #[test]
    fn path_and_oid_validation_rejects_unsafe_input() {
        assert!(is_hex_oid("deadbeef"));
        assert!(!is_hex_oid("../../main"));
        assert!(validate_rel_path("src/a.txt").is_ok());
        assert!(validate_rel_path("../a.txt").is_err());
        assert!(validate_rel_path(".git/config").is_err());
    }

    fn absorb_fixture(name: &str) -> hallmark_test::git::GitRepo {
        let fixture = hallmark_test::git::GitFixture::new().expect("fixture");
        let repo = fixture.init(name).expect("init");
        let base: String = (0..20).map(|i| format!("fn line_{i}() {{}}\n")).collect();
        repo.write_text("src/lane.rs", &base).expect("base lane");
        repo.commit_all("base: absorb fixture")
            .expect("base commit");
        repo.write_text("src/a.rs", "pub fn a() {}\n")
            .expect("a.rs");
        repo.commit_all("feat: absorb target")
            .expect("target commit");
        repo.write_text("src/b.rs", "pub fn b() {}\n")
            .expect("b.rs");
        repo.commit_all("feat: above target").expect("above commit");
        let mut work = base.clone();
        work.insert_str(0, "pub fn absorbed() {}\n");
        work.push_str("pub fn remainder() {}\n");
        repo.write_text("src/lane.rs", &work).expect("working diff");
        repo
    }

    #[test]
    fn absorb_preview_shows_exact_diff_and_rewritten_commits() {
        let repo = absorb_fixture("rebase-absorb-preview");
        let pool = ProcessPool::new(ProcessPoolConfig::default());
        let commits = block_on(load_history(&pool, repo.path())).expect("history");
        let target = commits[1].oid.clone();
        let preview = block_on(plan_absorb(
            &pool,
            repo.path(),
            &commits,
            &AbsorbRequest {
                oid: target.clone(),
                path: "src/lane.rs".to_owned(),
                staged: false,
                hunk_index: Some(0),
                line_index: None,
                description: "src/lane.rs hunk 1".to_owned(),
            },
        ))
        .expect("absorb preview");
        assert_eq!(preview.todo.len(), 4);
        assert!(preview.todo[0].starts_with("pick ") && preview.todo[0].contains("base"));
        assert!(preview.todo[1].starts_with(&format!("pick {target}")));
        assert!(preview.todo[2].starts_with("exec git apply --3way"));
        assert!(preview.todo[3].contains("feat: above target"));
        assert_eq!(preview.rewritten.len(), 1);
        assert!(preview.rewritten[0].contains("feat: above target"));
        let diff = preview.absorb_diff.expect("exact diff");
        assert!(diff.contains("+pub fn absorbed() {}"));
        assert!(!diff.contains("remainder"));
        assert!(preview.description.contains("Absorb confirmed into"));
        assert!(!preview.requires_confirmation);
    }

    #[test]
    fn absorb_refuses_published_target_without_explicit_approval() {
        let repo = absorb_fixture("rebase-absorb-published");
        repo.tag("v1").expect("tag published");
        let pool = ProcessPool::new(ProcessPoolConfig::default());
        let commits = block_on(load_history(&pool, repo.path())).expect("history");
        let before = repo.head().expect("before head");
        let preview = block_on(plan_absorb(
            &pool,
            repo.path(),
            &commits,
            &AbsorbRequest {
                oid: commits[1].oid.clone(),
                path: "src/lane.rs".to_owned(),
                staged: false,
                hunk_index: None,
                line_index: None,
                description: "src/lane.rs".to_owned(),
            },
        ))
        .expect("absorb preview");
        assert!(preview.requires_confirmation);
        assert!(
            matches!(
                block_on(apply_rewrite(
                    &pool,
                    repo.path(),
                    &preview,
                    PublishedApproval::Refuse,
                    None
                )),
                Err(HistoryRewriteError::PublishedHistory(_))
            ),
            "published absorb must require explicit approval"
        );
        assert_eq!(repo.head().expect("unchanged head"), before);
        assert!(
            matches!(
                block_on(apply_rewrite(
                    &pool,
                    repo.path(),
                    &preview,
                    PublishedApproval::Confirmed,
                    None
                )),
                Ok(RewriteOutcome::Applied { .. })
            ),
            "confirmed published absorb applies"
        );
        assert_ne!(repo.head().expect("rewritten head"), before);
    }

    #[test]
    fn absorb_apply_restacks_and_undo_restores_uncommitted_remainder() {
        let repo = absorb_fixture("rebase-absorb-undo");
        let before = repo.head().expect("before head");
        let pool = ProcessPool::new(ProcessPoolConfig::default());
        let commits = block_on(load_history(&pool, repo.path())).expect("history");
        let preview = block_on(plan_absorb(
            &pool,
            repo.path(),
            &commits,
            &AbsorbRequest {
                oid: commits[1].oid.clone(),
                path: "src/lane.rs".to_owned(),
                staged: false,
                hunk_index: Some(0),
                line_index: None,
                description: "src/lane.rs hunk 1".to_owned(),
            },
        ))
        .expect("absorb preview");
        assert!(
            matches!(
                block_on(apply_rewrite(
                    &pool,
                    repo.path(),
                    &preview,
                    PublishedApproval::Refuse,
                    None
                )),
                Ok(RewriteOutcome::Applied { .. })
            ),
            "absorb applies cleanly"
        );
        let target_tree = repo
            .git(["show", "HEAD~1:src/lane.rs"])
            .expect("target tree")
            .stdout;
        assert!(target_tree.contains("pub fn absorbed() {}"));
        assert!(!target_tree.contains("pub fn remainder() {}"));
        let work = std::fs::read_to_string(repo.path().join("src/lane.rs")).expect("worktree");
        assert!(work.contains("pub fn remainder() {}"));
        block_on(undo_rewrite(&pool, repo.path(), None)).expect("undo");
        assert_eq!(repo.head().expect("restored head"), before);
        assert!(
            std::fs::read_to_string(repo.path().join("src/lane.rs"))
                .expect("worktree")
                .contains("pub fn absorbed() {}")
        );
    }
}

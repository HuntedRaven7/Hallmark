//! Guided three-way conflict resolution for merge, rebase, cherry-pick, revert and
//! stash pop.
//!
//! The view model in [`ConflictSession`] parses unmerged index stages (base/ours/theirs),
//! detects content, binary and delete/modify conflicts, and attaches plain-language
//! explanations for each. Resolutions are applied through the bounded [`ProcessPool`]
//! so index and working-tree writes never race with other Git commands; every
//! resolution is checked for leftover conflict markers before it is staged.
//!
//! Git `rerere` is respected: when `rerere.enabled` is set, `git rerere` runs before
//! parsing (reusing recorded resolutions) and after each manual resolution (recording
//! the new resolution). `continue_conflict` and `abort_conflict` are single-call
//! operations for every supported in-progress operation.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use hallmark_core::{
    ChangeId, Conflict, ConflictResolution, ConflictSide, ConflictStatus, VcsCapability,
};
use serde::{Deserialize, Serialize};

use crate::backend::GitBackend;
use crate::detect::require_git_capability;
use crate::error::{GitError, Result};
use crate::paths::validate_rel_path;
use crate::process::ProcessPool;
use crate::stash::parse_conflict_markers;

/// Directory below `.git` holding Hallmark's stash-pop conflict sessions.
const CONFLICT_STATE_DIR: &str = "hallmark-conflicts";

/// Which Git operation left conflicts in the working tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictOperation {
    /// `MERGE_HEAD` is present; `target` is the merged branch/commit.
    Merge { target: String },
    /// `rebase-merge` or `rebase-apply` is present.
    Rebase {
        onto: Option<String>,
        current: Option<u32>,
        total: Option<u32>,
    },
    /// `CHERRY_PICK_HEAD` is present.
    CherryPick { target: String },
    /// `REVERT_HEAD` is present.
    Revert { target: String },
    /// A stash apply/pop conflict, with the originating stash when known.
    StashPop {
        stash_ref: Option<String>,
        label: Option<String>,
    },
    /// Unmerged index entries with no recognizable Git operation marker.
    Unmerged,
}

impl ConflictOperation {
    /// Short user-facing name of the operation.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Merge { .. } => "merge",
            Self::Rebase { .. } => "rebase",
            Self::CherryPick { .. } => "cherry-pick",
            Self::Revert { .. } => "revert",
            Self::StashPop { .. } => "stash pop",
            Self::Unmerged => "conflict resolution",
        }
    }

    /// Plain-language one-click continue description.
    #[must_use]
    pub fn continue_hint(&self) -> String {
        format!("Resolve every file, then finish the {}", self.label())
    }

    /// Plain-language one-click abort description.
    #[must_use]
    pub fn abort_hint(&self) -> String {
        format!(
            "Abort the {} and return to the previous state",
            self.label()
        )
    }
}

/// Shape of a conflict, used to choose a sensible resolution and explanation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    /// Text changed on both sides (Git conflict markers in the working tree).
    #[default]
    Content,
    /// Binary blob changed on both sides; cannot be merged textually.
    Binary,
    /// File deleted on one side and modified on the other.
    DeleteModify,
    /// File added independently on both sides with different contents.
    AddAdd,
}

impl ConflictKind {
    /// Plain-language explanation shown above the three-way result pane.
    #[must_use]
    pub fn explanation(self, path: &str, ours_label: &str, theirs_label: &str) -> String {
        match self {
            Self::Content => format!(
                "Both sides changed {path}. Choose {ours_label} or {theirs_label}, combine both, or edit the result by hand."
            ),
            Self::Binary => format!(
                "{path} is a binary file changed on both sides. Git cannot merge binary contents: choose {ours_label} or {theirs_label}, or replace the file by hand."
            ),
            Self::DeleteModify => format!(
                "{path} was deleted on one side and modified on the other. Choose whether to keep the deletion or the modified file."
            ),
            Self::AddAdd => format!(
                "{path} was added on both sides with different contents. Choose one version or combine them by hand."
            ),
        }
    }
}

/// Effective `git rerere` settings and any paths it reused or still needs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RerereStatus {
    pub enabled: bool,
    pub autoupdate: bool,
    /// Paths already auto-resolved from the rerere cache.
    pub reused: Vec<String>,
    /// Paths still conflicted according to `git rerere remaining`.
    pub remaining: Vec<String>,
}

/// One conflict with everything the resolver UI needs for a three-way view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictView {
    /// Stable identifier within the working copy.
    pub id: String,
    pub path: String,
    pub change_id: ChangeId,
    pub status: ConflictStatus,
    pub kind: ConflictKind,
    /// Plain-language explanation of why this file conflicted.
    pub explanation: String,
    /// 1-based line bounds of the first conflict marker block in the working tree.
    pub marker_start: Option<u64>,
    pub marker_end: Option<u64>,
    /// Number of `<<<<<<<` marker blocks in the working tree file.
    pub marker_count: usize,
    /// Content of index stage 2 (`ours`); `None` for deletions or binary files.
    pub ours: Option<String>,
    /// Content of index stage 3 (`theirs`); `None` for deletions or binary files.
    pub theirs: Option<String>,
    /// Content of index stage 1 (`base`); `None` for add/add conflicts.
    pub base: Option<String>,
    /// Clean auto-merged suggestion, when one is available.
    pub resolved_text: Option<String>,
    pub preferred_side: Option<ConflictSide>,
    /// Whether the blob is binary (never exposes raw bytes in the view model).
    pub is_binary: bool,
    /// Label for the `ours` side, accounting for rebase's inverted sides.
    pub ours_label: String,
    /// Label for the `theirs` side, accounting for rebase's inverted sides.
    pub theirs_label: String,
    /// True when `git rerere` reused a recorded resolution for this path.
    pub rerere_reused: bool,
    /// Resolution already applied to this conflict, if any.
    pub chosen: Option<ConflictResolution>,
}

impl ConflictView {
    /// Convert to the normalized core [`Conflict`] for callers working with domain types.
    #[must_use]
    pub fn to_core(&self) -> Conflict {
        Conflict {
            id: self.id.clone(),
            path: self.path.clone(),
            change_id: self.change_id.clone(),
            status: self.status,
            marker_start: self.marker_start,
            marker_end: self.marker_end,
            ours: self.ours.clone(),
            theirs: self.theirs.clone(),
            base: self.base.clone(),
            resolved_text: self.resolved_text.clone(),
            preferred_side: self.preferred_side,
        }
    }
}

/// Complete view model for one conflicted working tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictSession {
    pub operation: ConflictOperation,
    /// Unresolved conflicts, plus rerere-reused ones marked [`ConflictStatus::Resolved`].
    pub conflicts: Vec<ConflictView>,
    pub rerere: RerereStatus,
    /// True when every conflict has been resolved and continue can be clicked.
    pub can_continue: bool,
    pub continue_hint: String,
    pub abort_hint: String,
    pub warnings: Vec<String>,
}

impl ConflictSession {
    /// Number of conflicts still needing a decision.
    #[must_use]
    pub fn unresolved(&self) -> usize {
        self.conflicts
            .iter()
            .filter(|c| c.status == ConflictStatus::Unresolved)
            .count()
    }
}

/// Result of a one-click continue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictContinueOutcome {
    pub operation: ConflictOperation,
    /// True when the in-progress operation finished cleanly.
    pub completed: bool,
    /// Conflicts remaining (e.g. the next commit during a rebase).
    pub remaining: usize,
    pub head: Option<String>,
    pub warnings: Vec<String>,
}

/// Result of a one-click abort.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictAbortOutcome {
    pub operation: ConflictOperation,
    pub warnings: Vec<String>,
}

/// Result of `git stash pop` started through Hallmark.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StashPopOutcome {
    /// Conflicts surfaced by the pop, if any; empty when the pop applied cleanly.
    pub conflicts: Vec<ConflictView>,
    /// True when the stash was applied and dropped cleanly.
    pub applied_cleanly: bool,
    /// True when the stash is still intact because of conflicts.
    pub stash_kept: bool,
    pub warnings: Vec<String>,
}

/// Session metadata written for a stash pop conflict so continue/abort know the
/// originating stash and the exact pre-pop snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StashConflictSession {
    pub stash_ref: Option<String>,
    pub stash_oid: Option<String>,
    pub label: Option<String>,
    pub snapshot_id: Option<String>,
    pub paths: Vec<String>,
    pub created_at: i64,
}

/// One unmerged index entry's blob contents gathered from `git cat-file --batch`.
#[derive(Clone, Debug, Default)]
struct StageBlobs {
    base: Option<Vec<u8>>,
    ours: Option<Vec<u8>>,
    theirs: Option<Vec<u8>>,
    base_oid: Option<String>,
    ours_oid: Option<String>,
    theirs_oid: Option<String>,
}

/// Whether `bytes` looks binary using Git's NUL-in-first-8000-bytes heuristic.
#[must_use]
pub fn is_binary_blob(bytes: &[u8]) -> bool {
    bytes.iter().take(8000).any(|&b| b == 0)
}

/// Whether UTF-8 `text` contains any Git conflict marker line.
#[must_use]
pub fn has_conflict_markers(text: &str) -> bool {
    text.lines().any(is_marker_line)
}

/// Whether one line is a Git conflict marker (`<<<<<<<`, `|||||||`, `=======`, `>>>>>>>`).
#[must_use]
pub fn is_marker_line(line: &str) -> bool {
    line.starts_with("<<<<<<<")
        || line.starts_with("|||||||")
        || line.starts_with(">>>>>>>")
        || line == "======="
        || line.starts_with("=======\r")
}

/// Number of `<<<<<<<` marker blocks in `text`.
#[must_use]
pub fn count_conflict_blocks(text: &str) -> usize {
    text.lines()
        .filter(|line| line.starts_with("<<<<<<<"))
        .count()
}

/// Classify a conflict from its three stages.
#[must_use]
pub fn classify_conflict(
    ours: Option<&[u8]>,
    theirs: Option<&[u8]>,
    base: Option<&[u8]>,
) -> ConflictKind {
    if ours.is_none() || theirs.is_none() {
        ConflictKind::DeleteModify
    } else if ours.is_some_and(is_binary_blob) || theirs.is_some_and(is_binary_blob) {
        ConflictKind::Binary
    } else if base.is_none() {
        ConflictKind::AddAdd
    } else {
        ConflictKind::Content
    }
}

/// Pure resolution of index stage bytes into the final file contents.
///
/// Returns `Ok(None)` when the chosen resolution is a deletion. Rejects resolutions
/// that would leave conflict markers in a text file or combine binary blobs.
pub fn resolve_stage_bytes(
    kind: ConflictKind,
    resolution: &ConflictResolution,
    ours: Option<&[u8]>,
    theirs: Option<&[u8]>,
    base: Option<&[u8]>,
) -> Result<Option<Vec<u8>>> {
    let chosen = match resolution {
        ConflictResolution::Ours => ours,
        ConflictResolution::Theirs => theirs,
        ConflictResolution::Base => base,
        ConflictResolution::Both => {
            if kind == ConflictKind::Binary {
                return Err(GitError::backend(
                    "cannot combine two binary versions; choose ours, theirs, or replace the file by hand",
                ));
            }
            let left = ours.unwrap_or_default();
            let right = theirs.unwrap_or_default();
            let mut merged = left.to_vec();
            if !merged.is_empty() && !merged.ends_with(b"\n") && !right.is_empty() {
                merged.push(b'\n');
            }
            merged.extend_from_slice(right);
            ensure_marker_free(kind, &merged)?;
            return Ok(Some(merged));
        }
        ConflictResolution::Custom(text) => {
            if kind == ConflictKind::Binary {
                return Err(GitError::backend(
                    "custom text editing is not available for binary conflicts; choose ours or theirs, or replace the file externally",
                ));
            }
            let bytes = text.as_bytes().to_vec();
            ensure_marker_free(kind, &bytes)?;
            return Ok(Some(bytes));
        }
    };
    let bytes = chosen.map(<[u8]>::to_vec);
    if let Some(bytes) = &bytes {
        ensure_marker_free(kind, bytes)?;
    }
    Ok(bytes)
}

fn ensure_marker_free(kind: ConflictKind, bytes: &[u8]) -> Result<()> {
    if kind == ConflictKind::Binary {
        return Ok(());
    }
    let text = String::from_utf8_lossy(bytes);
    if has_conflict_markers(&text) {
        return Err(GitError::backend(
            "resolution still contains conflict markers; edit out every <<<<<<<, =======, ||||||| and >>>>>>> line",
        ));
    }
    Ok(())
}

/// Extract the `ours`, `base` and `theirs` sections of the first marker block in `text`.
#[must_use]
pub fn parse_marker_sections(
    text: &str,
) -> Option<(Option<String>, Option<String>, Option<String>)> {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.iter().position(|line| line.starts_with("<<<<<<<"))?;
    let mut base_sep = None;
    let mut sep = None;
    let mut end = None;
    for (index, line) in lines.iter().enumerate().skip(start + 1) {
        if line.starts_with("|||||||") && base_sep.is_none() {
            base_sep = Some(index);
        } else if (*line == "=======" || line.starts_with("=======\r")) && sep.is_none() {
            sep = Some(index);
        } else if line.starts_with(">>>>>>>") {
            end = Some(index);
            break;
        }
    }
    let sep = sep?;
    let end = end?;
    let join = |slice: &[&str]| -> Option<String> {
        if slice.is_empty() {
            None
        } else {
            Some(format!("{}\n", slice.join("\n")))
        }
    };
    Some((
        join(&lines[start + 1..base_sep.unwrap_or(sep)]),
        base_sep.and_then(|b| join(&lines[b + 1..sep])),
        join(&lines[sep + 1..end]),
    ))
}

/// Parse `git ls-files -u -z` output into `(path, stage, oid)` triples.
#[must_use]
pub fn parse_unmerged_index(data: &[u8]) -> Vec<(String, u8, String)> {
    let mut out = Vec::new();
    for record in data.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let Some(tab) = record.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let meta = String::from_utf8_lossy(&record[..tab]);
        let path = String::from_utf8_lossy(&record[tab + 1..]).into_owned();
        let mut fields = meta.split_whitespace();
        let (Some(_mode), Some(oid), Some(stage)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if let Ok(stage) = stage.parse::<u8>() {
            out.push((path, stage, oid.to_owned()));
        }
    }
    out
}

/// Parse `git cat-file --batch` output into `(oid, contents)` pairs.
#[must_use]
pub fn parse_cat_file_batch(data: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let Some(rel_end) = data[pos..].iter().position(|&b| b == b'\n') else {
            break;
        };
        let end = pos + rel_end;
        let header = String::from_utf8_lossy(&data[pos..end]);
        pos = end + 1;
        let mut fields = header.split(' ');
        let (Some(oid), Some(kind), Some(size_str)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let Ok(size) = size_str.parse::<usize>() else {
            continue;
        };
        if kind == "missing" || data.len() < pos.saturating_add(size) {
            continue;
        }
        out.push((oid.to_owned(), data[pos..pos + size].to_vec()));
        pos += size;
        if data.get(pos) == Some(&b'\n') {
            pos += 1;
        }
    }
    out
}

/// Detect the in-progress conflict operation from `.git` marker files and session data.
#[must_use]
pub fn detect_operation(
    git_dir: &Path,
    session: Option<&StashConflictSession>,
) -> ConflictOperation {
    if git_dir.join("rebase-merge").is_dir() || git_dir.join("rebase-apply").is_dir() {
        let onto = read_trimmed(&git_dir.join("rebase-merge/onto_name"))
            .or_else(|| read_trimmed(&git_dir.join("rebase-merge/onto")))
            .or_else(|| read_trimmed(&git_dir.join("rebase-apply/onto")));
        let current = read_trimmed(&git_dir.join("rebase-merge/msgnum"))
            .or_else(|| read_trimmed(&git_dir.join("rebase-apply/next")))
            .and_then(|s| s.parse().ok());
        let total = read_trimmed(&git_dir.join("rebase-merge/end"))
            .or_else(|| read_trimmed(&git_dir.join("rebase-apply/last")))
            .and_then(|s| s.parse().ok());
        return ConflictOperation::Rebase {
            onto,
            current,
            total,
        };
    }
    if git_dir.join("MERGE_HEAD").is_file() {
        let target = read_trimmed(&git_dir.join("MERGE_MSG"))
            .and_then(|msg| msg.lines().next().map(str::to_owned))
            .filter(|line| !line.is_empty())
            .unwrap_or_else(|| "another branch".to_owned());
        return ConflictOperation::Merge { target };
    }
    if git_dir.join("CHERRY_PICK_HEAD").is_file() {
        return ConflictOperation::CherryPick {
            target: read_trimmed(&git_dir.join("MERGE_MSG"))
                .and_then(|msg| msg.lines().next().map(str::to_owned))
                .unwrap_or_else(|| "cherry-picked commit".to_owned()),
        };
    }
    if git_dir.join("REVERT_HEAD").is_file() {
        return ConflictOperation::Revert {
            target: read_trimmed(&git_dir.join("MERGE_MSG"))
                .and_then(|msg| msg.lines().next().map(str::to_owned))
                .unwrap_or_else(|| "reverted commit".to_owned()),
        };
    }
    if let Some(session) = session {
        return ConflictOperation::StashPop {
            stash_ref: session.stash_ref.clone(),
            label: session.label.clone(),
        };
    }
    ConflictOperation::Unmerged
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_owned())
}

/// Side labels shown in the three-way view (rebase swaps what Git calls ours/theirs).
fn side_labels(operation: &ConflictOperation, branch: Option<&str>) -> (String, String) {
    match operation {
        ConflictOperation::Rebase { onto, .. } => (
            format!(
                "{} (upstream, 'ours' during rebase)",
                onto.as_deref().unwrap_or("onto")
            ),
            "your commit being replayed ('theirs' during rebase)".to_owned(),
        ),
        ConflictOperation::Merge { target } => (
            format!(
                "HEAD{}",
                branch.map(|b| format!(" ({b})")).unwrap_or_default()
            ),
            target.clone(),
        ),
        ConflictOperation::CherryPick { target } => (
            format!(
                "current HEAD{}",
                branch.map(|b| format!(" ({b})")).unwrap_or_default()
            ),
            target.clone(),
        ),
        ConflictOperation::Revert { target } => (
            format!(
                "current HEAD{}",
                branch.map(|b| format!(" ({b})")).unwrap_or_default()
            ),
            target.clone(),
        ),
        ConflictOperation::StashPop { label, .. } => (
            "current working tree".to_owned(),
            label
                .clone()
                .unwrap_or_else(|| "stashed changes".to_owned()),
        ),
        ConflictOperation::Unmerged => ("ours".to_owned(), "theirs".to_owned()),
    }
}

/// Conflict resolver backed by the bounded `git` process pool.
#[derive(Clone, Debug)]
pub struct ConflictResolver {
    pool: Arc<ProcessPool>,
}

impl ConflictResolver {
    #[must_use]
    pub fn new(pool: Arc<ProcessPool>) -> Self {
        Self { pool }
    }

    /// Inspect the current conflict operation, respecting `git rerere`.
    pub async fn session(&self, root: &Path, git_dir: &Path) -> Result<ConflictSession> {
        let rerere = self.run_rerere(root).await?;
        let session = read_stash_session(git_dir);
        let operation = match detect_operation(git_dir, session.as_ref()) {
            ConflictOperation::Rebase {
                onto,
                current,
                total,
            } => ConflictOperation::Rebase {
                onto: self.display_onto(root, onto.as_deref()).await,
                current,
                total,
            },
            other => other,
        };
        let unmerged = self.unmerged_paths(root).await?;
        let branch = self
            .pool
            .git(["symbolic-ref", "--short", "HEAD"], root)
            .await
            .ok()
            .map(|out| out.stdout_trimmed());
        let (ours_label, theirs_label) = side_labels(&operation, branch.as_deref());
        let stages = self.stage_blobs(root, &unmerged).await?;

        let mut conflicts = Vec::with_capacity(unmerged.len());
        let mut warnings = Vec::new();
        for path in &unmerged {
            let blob = stages.get(path).cloned().unwrap_or_default();
            let kind = classify_conflict(
                blob.ours.as_deref(),
                blob.theirs.as_deref(),
                blob.base.as_deref(),
            );
            let worktree = fs::read(root.join(path)).unwrap_or_default();
            let worktree_text = String::from_utf8_lossy(&worktree);
            let marker_bounds = parse_conflict_markers(&worktree_text);
            let marker_count = count_conflict_blocks(&worktree_text);
            let rerere_reused = rerere.enabled
                && matches!(kind, ConflictKind::Content | ConflictKind::AddAdd)
                && rerere.reused.iter().any(|p| p == path);
            let ours = binary_safe_text(blob.ours.as_deref(), kind);
            let theirs = binary_safe_text(blob.theirs.as_deref(), kind);
            let base = binary_safe_text(blob.base.as_deref(), kind);
            let resolved_text = if rerere_reused && !has_conflict_markers(&worktree_text) {
                Some(worktree_text.into_owned())
            } else {
                None
            };
            conflicts.push(ConflictView {
                id: format!("conflict:{path}"),
                path: path.clone(),
                change_id: ChangeId("working-copy".to_owned()),
                status: if rerere_reused {
                    ConflictStatus::Resolved
                } else {
                    ConflictStatus::Unresolved
                },
                kind,
                explanation: kind.explanation(path, &ours_label, &theirs_label),
                marker_start: marker_bounds.map(|(start, _)| start),
                marker_end: marker_bounds.map(|(_, end)| end),
                marker_count,
                ours,
                theirs,
                base,
                resolved_text,
                preferred_side: None,
                is_binary: kind == ConflictKind::Binary,
                ours_label: ours_label.clone(),
                theirs_label: theirs_label.clone(),
                rerere_reused,
                chosen: None,
            });
            if kind == ConflictKind::Binary {
                warnings.push(format!(
                    "{path} is binary: choose one side or replace the file externally"
                ));
            } else if kind == ConflictKind::DeleteModify {
                warnings.push(format!(
                    "{path} is a delete/modify conflict: pick the deletion or the modified file"
                ));
            }
        }
        let can_continue = conflicts
            .iter()
            .all(|c| c.status != ConflictStatus::Unresolved);

        let continue_hint = operation.continue_hint();
        let abort_hint = operation.abort_hint();
        Ok(ConflictSession {
            operation,
            conflicts,
            rerere,
            can_continue,
            continue_hint,
            abort_hint,
            warnings,
        })
    }

    /// Parse literal conflict markers in a revision (or the working tree). Used by
    /// `VcsBackend::conflicts` for changes whose committed content has markers.
    pub async fn marker_conflicts(
        &self,
        root: &Path,
        rev: Option<&str>,
    ) -> Result<Vec<ConflictView>> {
        let tree_rev = rev.filter(|r| *r != "WORKTREE" && *r != "working-copy");
        let mut args = vec![
            "grep".to_owned(),
            "-l".to_owned(),
            "-z".to_owned(),
            "-e".to_owned(),
            "<<<<<<<".to_owned(),
        ];
        if let Some(rev) = tree_rev {
            crate::branch::safe_rev(rev)?;
            args.push(rev.to_owned());
        }
        let paths = match self.pool.git(args, root).await {
            Ok(out) => lines_nul(&out.stdout),
            Err(GitError::CommandFailed {
                status: Some(1), ..
            }) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let prefix = tree_rev.map(|rev| format!("{rev}:"));
        let mut conflicts = Vec::new();
        for raw_path in paths {
            let path = prefix
                .as_deref()
                .and_then(|prefix| raw_path.strip_prefix(prefix))
                .unwrap_or(&raw_path);
            let text = if let Some(rev) = tree_rev {
                let spec = format!("{rev}:{path}");
                match self.pool.git(["show", &spec], root).await {
                    Ok(out) => out.stdout_utf8(),
                    Err(_) => continue,
                }
            } else {
                fs::read_to_string(root.join(&path)).unwrap_or_default()
            };
            let Some(bounds) = parse_conflict_markers(&text) else {
                continue;
            };
            let (ours, base, theirs) = parse_marker_sections(&text).unwrap_or_default();
            conflicts.push(ConflictView {
                id: format!("conflict:{path}"),
                path: path.to_owned(),
                change_id: ChangeId(rev.unwrap_or("working-copy").to_owned()),
                status: ConflictStatus::Unresolved,
                kind: ConflictKind::Content,
                explanation: ConflictKind::Content.explanation(&path, "ours", "theirs"),
                marker_start: Some(bounds.0),
                marker_end: Some(bounds.1),
                marker_count: count_conflict_blocks(&text),
                ours,
                theirs,
                base,
                resolved_text: None,
                preferred_side: None,
                is_binary: false,
                ours_label: "ours".to_owned(),
                theirs_label: "theirs".to_owned(),
                rerere_reused: false,
                chosen: None,
            });
        }
        Ok(conflicts)
    }

    /// Apply one `ConflictResolution` to a conflicted path and stage the result.
    pub async fn resolve(
        &self,
        root: &Path,
        git_dir: &Path,
        path: &str,
        resolution: ConflictResolution,
    ) -> Result<ConflictView> {
        let path = validate_rel_path(path)?;
        let unmerged = self.unmerged_paths(root).await?;
        if !unmerged.iter().any(|p| p == &path) {
            return Err(GitError::backend(format!(
                "{path} is not currently conflicted"
            )));
        }
        let stages = self.stage_blobs(root, std::slice::from_ref(&path)).await?;
        let blob = stages.get(&path).cloned().unwrap_or_default();
        let kind = classify_conflict(
            blob.ours.as_deref(),
            blob.theirs.as_deref(),
            blob.base.as_deref(),
        );
        let final_bytes = resolve_stage_bytes(
            kind,
            &resolution,
            blob.ours.as_deref(),
            blob.theirs.as_deref(),
            blob.base.as_deref(),
        )?;
        let root = root.to_path_buf();
        let write_root = root.clone();
        let path_copy = path.clone();
        let bytes_for_write = final_bytes.clone();
        self.pool
            .submit_fn(move || -> Result<()> {
                let target = write_root.join(&path_copy);
                match &bytes_for_write {
                    Some(bytes) => {
                        if let Some(parent) = target.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        fs::write(&target, bytes)?;
                    }
                    None => {
                        if target.exists() {
                            fs::remove_file(&target)?;
                        }
                    }
                }
                Ok(())
            })?
            .await?;

        if self.rerere_enabled(&root).await? {
            // Record the resolution in rr-cache while the path is still unmerged.
            let _ = self.pool.git(["rerere"], &root).await;
        }
        if final_bytes.is_none() {
            self.pool
                .git(["rm", "-q", "-f", "--", &path], &root)
                .await?;
        } else {
            self.pool.git(["add", "--", &path], &root).await?;
        }

        let session = self.session(&root, git_dir).await?;
        let ours_label = session
            .conflicts
            .first()
            .map(|c| c.ours_label.clone())
            .unwrap_or_else(|| "ours".to_owned());
        let theirs_label = session
            .conflicts
            .first()
            .map(|c| c.theirs_label.clone())
            .unwrap_or_else(|| "theirs".to_owned());
        let explanation = kind.explanation(&path, &ours_label, &theirs_label);
        let text = final_bytes
            .as_ref()
            .map(|b| String::from_utf8_lossy(b).into_owned());
        Ok(ConflictView {
            id: format!("conflict:{path}"),
            path,
            change_id: ChangeId("working-copy".to_owned()),
            status: ConflictStatus::Resolved,
            kind,
            explanation,
            marker_start: None,
            marker_end: None,
            marker_count: 0,
            ours: binary_safe_text(blob.ours.as_deref(), kind),
            theirs: binary_safe_text(blob.theirs.as_deref(), kind),
            base: binary_safe_text(blob.base.as_deref(), kind),
            resolved_text: text,
            preferred_side: None,
            is_binary: kind == ConflictKind::Binary,
            ours_label,
            theirs_label,
            rerere_reused: false,
            chosen: Some(resolution),
        })
    }

    /// Complete the in-progress operation in one click after all conflicts are resolved.
    pub async fn continue_operation(
        &self,
        root: &Path,
        git_dir: &Path,
    ) -> Result<ConflictContinueOutcome> {
        let session = self.session(root, git_dir).await?;
        let operation = session.operation.clone();
        let unmerged = self.unmerged_paths(root).await?;
        // With `rerere.autoupdate=false` Git writes the remembered resolution to the
        // working tree but leaves the path unmerged; stage those paths before continuing.
        for conflict in &session.conflicts {
            if conflict.status == ConflictStatus::Resolved && unmerged.contains(&conflict.path) {
                if root.join(&conflict.path).exists() {
                    self.pool.git(["add", "--", &conflict.path], root).await?;
                } else {
                    self.pool
                        .git(["rm", "-q", "-f", "--", &conflict.path], root)
                        .await?;
                }
            }
        }
        let unmerged = self.unmerged_paths(root).await?;
        if !unmerged.is_empty() {
            return Ok(ConflictContinueOutcome {
                operation,
                completed: false,
                remaining: unmerged.len(),
                head: self.head_oid(root).await,
                warnings: vec![format!(
                    "{} conflicted file(s) still need a resolution before continuing",
                    unmerged.len()
                )],
            });
        }

        let mut warnings = Vec::new();
        match &operation {
            ConflictOperation::Merge { .. } => {
                self.pool.git(["merge", "--continue"], root).await?;
            }
            ConflictOperation::Rebase { .. } => {
                self.pool.git(["rebase", "--continue"], root).await?;
            }
            ConflictOperation::CherryPick { .. } => {
                self.pool.git(["cherry-pick", "--continue"], root).await?;
            }
            ConflictOperation::Revert { .. } => {
                self.pool.git(["revert", "--continue"], root).await?;
            }
            ConflictOperation::StashPop { .. } | ConflictOperation::Unmerged => {
                if let Some(session) = read_stash_session(git_dir) {
                    if let Some(stash_ref) = &session.stash_ref {
                        let _ = self
                            .pool
                            .git(["stash", "drop", "-q", stash_ref], root)
                            .await;
                    }
                    if let Some(snapshot_id) = &session.snapshot_id {
                        let snapshot_dir = git_dir.join("hallmark-undo").join(snapshot_id);
                        let _ = fs::remove_dir_all(snapshot_dir);
                    }
                    let _ = remove_stash_session(git_dir);
                }
            }
        }

        let remaining = self.unmerged_paths(root).await?.len();
        if remaining > 0 {
            warnings.push(format!(
                "the {} stopped on another conflict; resolve the remaining {remaining} file(s)",
                operation.label()
            ));
        }
        Ok(ConflictContinueOutcome {
            operation,
            completed: remaining == 0 && !has_in_progress_operation(git_dir),
            remaining,
            head: self.head_oid(root).await,
            warnings,
        })
    }

    /// Abort the in-progress operation in one click, restoring the prior state.
    pub async fn abort_operation(
        &self,
        root: &Path,
        git_dir: &Path,
    ) -> Result<ConflictAbortOutcome> {
        let session = self.session(root, git_dir).await?;
        let operation = session.operation.clone();
        let mut warnings = Vec::new();
        match &operation {
            ConflictOperation::Merge { .. } => {
                self.pool.git(["merge", "--abort"], root).await?;
            }
            ConflictOperation::Rebase { .. } => {
                self.pool.git(["rebase", "--abort"], root).await?;
            }
            ConflictOperation::CherryPick { .. } => {
                self.pool.git(["cherry-pick", "--abort"], root).await?;
            }
            ConflictOperation::Revert { .. } => {
                self.pool.git(["revert", "--abort"], root).await?;
            }
            ConflictOperation::StashPop { .. } | ConflictOperation::Unmerged => {
                if let Some(state) = read_stash_session(git_dir)
                    && let Some(snapshot_id) = state.snapshot_id
                {
                    let root = root.to_path_buf();
                    let snap_dir = git_dir.to_path_buf();
                    self.pool
                        .submit_fn(move || restore_snapshot(&root, &snap_dir, &snapshot_id))?
                        .await?;
                    let _ = remove_stash_session(git_dir);
                    warnings.push(
                        "restored the pre-pop index and working tree; the stash was left intact"
                            .to_owned(),
                    );
                } else {
                    warnings.push(
                        "this stash pop was started outside Hallmark, so there is no automatic abort snapshot; resolve the files manually or restore them with git checkout"
                            .to_owned(),
                    );
                }
            }
        }
        Ok(ConflictAbortOutcome {
            operation,
            warnings,
        })
    }

    /// Apply or pop a stash with a byte-exact safety snapshot, surfacing conflicts
    /// through the same view model as merge/rebase/cherry-pick.
    pub async fn stash_pop(
        &self,
        root: &Path,
        git_dir: &Path,
        stash_ref: Option<&str>,
    ) -> Result<StashPopOutcome> {
        let stash_ref = stash_ref.unwrap_or("stash@{0}");
        validate_stash_ref(stash_ref)?;
        if has_in_progress_operation(git_dir) {
            return Err(GitError::backend(
                "cannot pop a stash while a merge, rebase, cherry-pick or revert is in progress",
            ));
        }
        let stash_oid = self
            .pool
            .git(
                ["rev-parse", "--verify", &format!("{stash_ref}^{{commit}}")],
                root,
            )
            .await
            .ok()
            .map(|out| out.stdout_trimmed());
        if stash_oid.is_none() {
            return Err(GitError::backend(format!("stash not found: {stash_ref}")));
        }
        let stash_message = self
            .pool
            .git(["log", "-g", "-1", "--format=%gs", stash_ref], root)
            .await
            .ok()
            .map(|out| out.stdout_trimmed());
        let snap_root = root.to_path_buf();
        let snap_git_dir = git_dir.to_path_buf();
        let snapshot_id = self
            .pool
            .submit_fn(move || write_snapshot(&snap_root, &snap_git_dir))?
            .await?;

        let outcome = self.pool.git(["stash", "pop", "-q", stash_ref], root).await;
        match outcome {
            Ok(_) => {
                let _ = fs::remove_dir_all(git_dir.join("hallmark-undo").join(&snapshot_id));
                Ok(StashPopOutcome {
                    conflicts: Vec::new(),
                    applied_cleanly: true,
                    stash_kept: false,
                    warnings: Vec::new(),
                })
            }
            Err(GitError::CommandFailed { .. }) => {
                let conflicting = self.unmerged_paths(root).await?;
                if conflicting.is_empty() {
                    let snap_root = root.to_path_buf();
                    let snap_git_dir = git_dir.to_path_buf();
                    let restore_id = snapshot_id.clone();
                    self.pool
                        .submit_fn(move || {
                            restore_snapshot(&snap_root, &snap_git_dir, &restore_id)
                        })?
                        .await?;
                    return Err(GitError::backend(
                        "stash pop failed without conflicts; restored the previous working tree",
                    ));
                }
                write_stash_session(
                    git_dir,
                    &StashConflictSession {
                        stash_ref: Some(stash_ref.to_owned()),
                        stash_oid,
                        label: stash_message,
                        snapshot_id: Some(snapshot_id),
                        paths: conflicting.clone(),
                        created_at: now_unix(),
                    },
                )?;
                let session = self.session(root, git_dir).await?;
                Ok(StashPopOutcome {
                    conflicts: session.conflicts,
                    applied_cleanly: false,
                    stash_kept: true,
                    warnings: vec![
                        "stash pop conflicted; the stash is kept until you continue or abort"
                            .to_owned(),
                    ],
                })
            }
            Err(err) => Err(err),
        }
    }

    async fn run_rerere(&self, root: &Path) -> Result<RerereStatus> {
        let enabled = self.rerere_enabled(root).await?;
        let autoupdate = self
            .pool
            .git(["config", "--bool", "--get", "rerere.autoupdate"], root)
            .await
            .is_ok_and(|out| out.stdout_trimmed().eq_ignore_ascii_case("true"));
        if !enabled {
            return Ok(RerereStatus {
                enabled: false,
                autoupdate: false,
                reused: Vec::new(),
                remaining: Vec::new(),
            });
        }
        let before = self.unmerged_paths(root).await?;
        let _ = self.pool.git(["rerere"], root).await;
        let after = self.unmerged_paths(root).await?;
        let remaining = match self.pool.git(["rerere", "remaining"], root).await {
            Ok(out) => out
                .stdout_utf8()
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
            Err(_) => after.clone(),
        };
        let mut reused: Vec<String> = before
            .iter()
            .filter(|path| !after.contains(path))
            .cloned()
            .collect();
        // With the default `rerere.autoupdate=false`, Git writes the remembered
        // resolution into the working tree but leaves the index unmerged, and
        // `rerere remaining` is empty because no conflicts are left to resolve.
        for path in &before {
            if reused.contains(path) || remaining.contains(path) {
                continue;
            }
            let content = fs::read(root.join(path)).unwrap_or_default();
            let text = String::from_utf8_lossy(&content);
            if !has_conflict_markers(&text) && !is_binary_blob(&content) {
                reused.push(path.clone());
            }
        }
        Ok(RerereStatus {
            enabled: true,
            autoupdate,
            reused,
            remaining,
        })
    }

    /// Turn `rebase-merge/onto`'s OID into a readable ref name such as `main`.
    async fn display_onto(&self, root: &Path, onto: Option<&str>) -> Option<String> {
        let raw = onto?;
        if (raw.len() == 40 || raw.len() == 64) && raw.chars().all(|c| c.is_ascii_hexdigit()) {
            let out = self
                .pool
                .git(["name-rev", "--name-only", raw], root)
                .await
                .ok()?;
            let name = out.stdout_trimmed();
            if name.is_empty() || name == "undefined" {
                return Some(raw[..8].to_owned());
            }
            let cleaned = name.trim_start_matches("remotes/");
            return Some(
                cleaned
                    .split(['~', '^'])
                    .next()
                    .unwrap_or(cleaned)
                    .to_owned(),
            );
        }
        Some(raw.to_owned())
    }

    async fn rerere_enabled(&self, root: &Path) -> Result<bool> {
        Ok(self
            .pool
            .git(["config", "--bool", "--get", "rerere.enabled"], root)
            .await
            .is_ok_and(|out| out.stdout_trimmed().eq_ignore_ascii_case("true")))
    }

    async fn unmerged_paths(&self, root: &Path) -> Result<Vec<String>> {
        let out = match self
            .pool
            .git(["diff", "--name-only", "--diff-filter=U", "-z"], root)
            .await
        {
            Ok(out) => out,
            Err(GitError::CommandFailed {
                status: Some(1), ..
            }) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        Ok(lines_nul(&out.stdout))
    }

    async fn stage_blobs(
        &self,
        root: &Path,
        paths: &[String],
    ) -> Result<HashMap<String, StageBlobs>> {
        let entries = self.pool.git(["ls-files", "-u", "-z"], root).await?;
        let records = parse_unmerged_index(&entries.stdout);
        let mut grouped: BTreeMap<String, StageBlobs> = BTreeMap::new();
        let mut oids = Vec::new();
        for (path, stage, oid) in records {
            if !paths.is_empty() && !paths.contains(&path) {
                continue;
            }
            let entry = grouped.entry(path).or_default();
            match stage {
                1 => entry.base_oid = Some(oid.clone()),
                2 => entry.ours_oid = Some(oid.clone()),
                3 => entry.theirs_oid = Some(oid.clone()),
                _ => {}
            }
            oids.push(oid);
        }
        if oids.is_empty() {
            return Ok(HashMap::new());
        }
        let stdin = format!("{}\n", oids.join("\n")).into_bytes();
        let blobs = self
            .pool
            .submit(
                crate::process::CommandSpec::git(["cat-file", "--batch"], root)?.with_stdin(stdin),
            )?
            .await?;
        let contents: HashMap<String, Vec<u8>> =
            parse_cat_file_batch(&blobs.stdout).into_iter().collect();
        for entry in grouped.values_mut() {
            entry.base = entry
                .base_oid
                .as_ref()
                .and_then(|oid| contents.get(oid).cloned());
            entry.ours = entry
                .ours_oid
                .as_ref()
                .and_then(|oid| contents.get(oid).cloned());
            entry.theirs = entry
                .theirs_oid
                .as_ref()
                .and_then(|oid| contents.get(oid).cloned());
        }
        Ok(grouped.into_iter().collect())
    }

    async fn head_oid(&self, root: &Path) -> Option<String> {
        self.pool
            .git(["rev-parse", "HEAD"], root)
            .await
            .ok()
            .map(|out| out.stdout_trimmed())
            .filter(|s| !s.is_empty())
    }
}

fn validate_stash_ref(rev: &str) -> Result<()> {
    let indexed = rev
        .strip_prefix("stash@{")
        .and_then(|rest| rest.strip_suffix('}'))
        .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
    let oid = (7..=64).contains(&rev.len()) && rev.chars().all(|c| c.is_ascii_hexdigit());
    if indexed || oid || rev == "refs/stash" {
        Ok(())
    } else {
        Err(GitError::backend(format!("invalid stash reference: {rev}")))
    }
}

fn binary_safe_text(bytes: Option<&[u8]>, kind: ConflictKind) -> Option<String> {
    if kind == ConflictKind::Binary {
        return None;
    }
    bytes.map(|b| String::from_utf8_lossy(b).into_owned())
}

fn lines_nul(data: &[u8]) -> Vec<String> {
    data.split(|&b| b == 0)
        .filter(|bytes| !bytes.is_empty())
        .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
        .collect()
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

fn stash_session_path(git_dir: &Path) -> PathBuf {
    git_dir.join(CONFLICT_STATE_DIR).join("stash-pop.json")
}

fn read_stash_session(git_dir: &Path) -> Option<StashConflictSession> {
    let raw = fs::read_to_string(stash_session_path(git_dir)).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_stash_session(git_dir: &Path, session: &StashConflictSession) -> Result<()> {
    let path = stash_session_path(git_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec_pretty(session)?)?;
    Ok(())
}

fn remove_stash_session(git_dir: &Path) -> Result<()> {
    match fs::remove_file(stash_session_path(git_dir)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Byte-exact snapshot of the index and working tree taken before a stash pop.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct ConflictSnapshot {
    id: String,
    had_index: bool,
    files: Vec<crate::staging::SnapshotFile>,
}

static SNAPSHOT_COUNTER: AtomicU64 = AtomicU64::new(0);

fn write_snapshot(root: &Path, git_dir: &Path) -> Result<String> {
    let counter = SNAPSHOT_COUNTER.fetch_add(1, Ordering::Relaxed);
    let id = format!(
        "stash-pop-{:013}-{:08x}-{:08x}",
        now_unix(),
        std::process::id(),
        counter
    );
    let snap = git_dir.join("hallmark-undo").join(&id);
    fs::create_dir_all(snap.join("worktree"))?;
    let index = git_dir.join("index");
    let had_index = index.is_file();
    if had_index {
        fs::copy(index, snap.join("index"))?;
    }
    let files = collect_worktree_files(root)?;
    let mut entries = Vec::with_capacity(files.len());
    for rel in files {
        let target = root.join(&rel);
        let Ok(meta) = fs::symlink_metadata(&target) else {
            continue;
        };
        if meta.is_dir() {
            continue;
        }
        let saved = snap.join("worktree").join(&rel);
        if let Some(parent) = saved.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&target, &saved)?;
        entries.push(crate::staging::SnapshotFile {
            path: rel,
            existed: true,
        });
    }
    let snapshot = ConflictSnapshot {
        id: id.clone(),
        had_index,
        files: entries,
    };
    fs::write(
        snap.join("meta.json"),
        serde_json::to_vec_pretty(&snapshot)?,
    )?;
    Ok(id)
}

fn collect_worktree_files(root: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == ".git" {
                continue;
            }
            let path = entry.path();
            let rel = path.strip_prefix(base).unwrap_or(&path);
            let rel = crate::paths::slash_string(rel);
            if entry.file_type()?.is_dir() {
                walk(base, &path, out)?;
            } else {
                out.push(rel);
            }
        }
        Ok(())
    }
    walk(root, root, &mut out)?;
    out.sort();
    Ok(out)
}

fn restore_snapshot(root: &Path, git_dir: &Path, id: &str) -> Result<()> {
    let snap = git_dir.join("hallmark-undo").join(id);
    let raw = fs::read(snap.join("meta.json"))?;
    let snapshot: ConflictSnapshot = serde_json::from_slice(&raw)?;
    if snapshot.had_index {
        fs::copy(snap.join("index"), git_dir.join("index"))?;
    }
    for file in &snapshot.files {
        let rel = validate_rel_path(&file.path)?;
        let target = root.join(&rel);
        let saved = snap.join("worktree").join(&rel);
        if file.existed {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&saved, &target)?;
        } else if target.exists() {
            fs::remove_file(&target)?;
        }
    }
    Ok(())
}

impl GitBackend {
    /// Inspect the current conflicts as a ready-to-render view model.
    pub async fn conflict_session(&self, repo: &hallmark_core::RepoId) -> Result<ConflictSession> {
        require_git_capability(VcsCapability::ConflictMarkers)?;
        let (root, git_dir) = crate::backend_repo_paths(self, repo)?;
        ConflictResolver::new(Arc::clone(self.pool()))
            .session(&root, &git_dir)
            .await
    }

    /// Apply ours/theirs/base/both/custom resolution to one conflicted path.
    pub async fn resolve_conflict_view(
        &self,
        repo: &hallmark_core::RepoId,
        path: &str,
        resolution: ConflictResolution,
    ) -> Result<ConflictView> {
        require_git_capability(VcsCapability::ConflictMarkers)?;
        let (root, git_dir) = crate::backend_repo_paths(self, repo)?;
        ConflictResolver::new(Arc::clone(self.pool()))
            .resolve(&root, &git_dir, path, resolution)
            .await
    }

    /// Finish the in-progress merge, rebase, cherry-pick, revert or stash pop.
    pub async fn continue_conflict(
        &self,
        repo: &hallmark_core::RepoId,
    ) -> Result<ConflictContinueOutcome> {
        require_git_capability(VcsCapability::ConflictMarkers)?;
        let (root, git_dir) = crate::backend_repo_paths(self, repo)?;
        ConflictResolver::new(Arc::clone(self.pool()))
            .continue_operation(&root, &git_dir)
            .await
    }

    /// Abort the in-progress operation and restore the prior state.
    pub async fn abort_conflict(
        &self,
        repo: &hallmark_core::RepoId,
    ) -> Result<ConflictAbortOutcome> {
        require_git_capability(VcsCapability::ConflictMarkers)?;
        let (root, git_dir) = crate::backend_repo_paths(self, repo)?;
        ConflictResolver::new(Arc::clone(self.pool()))
            .abort_operation(&root, &git_dir)
            .await
    }

    /// Pop `stash_ref` (default `stash@{0}`) with a safety snapshot and guided conflicts.
    pub async fn stash_pop(
        &self,
        repo: &hallmark_core::RepoId,
        stash_ref: Option<&str>,
    ) -> Result<StashPopOutcome> {
        require_git_capability(VcsCapability::Stash)?;
        require_git_capability(VcsCapability::ConflictMarkers)?;
        let (root, git_dir) = crate::backend_repo_paths(self, repo)?;
        ConflictResolver::new(Arc::clone(self.pool()))
            .stash_pop(&root, &git_dir, stash_ref)
            .await
    }

    /// Read the effective `git rerere` configuration and reuse/remaining status.
    pub async fn rerere_status(&self, repo: &hallmark_core::RepoId) -> Result<RerereStatus> {
        require_git_capability(VcsCapability::Rerere)?;
        let (root, _git_dir) = crate::backend_repo_paths(self, repo)?;
        let resolver = ConflictResolver::new(Arc::clone(self.pool()));
        let mut status = resolver.run_rerere(&root).await?;
        status.enabled = resolver.rerere_enabled(&root).await?;
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_detection_and_counting() {
        let text = "<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n<<<<<<< HEAD\nc\n=======\nd\n>>>>>>> other\n";
        assert!(has_conflict_markers(text));
        assert_eq!(count_conflict_blocks(text), 2);
        assert_eq!(parse_conflict_markers(text), Some((1, 5)));
        assert!(!has_conflict_markers("clean\n====\n"));
        assert!(is_marker_line("||||||| base"));
    }

    #[test]
    fn marker_sections_extract_three_sides() {
        let text = "<<<<<<< HEAD\nmain\n=======\ntheirs\n>>>>>>> other\n";
        assert_eq!(
            parse_marker_sections(text),
            Some((Some("main\n".to_owned()), None, Some("theirs\n".to_owned())))
        );
        let diff3 = "<<<<<<< HEAD\nours\n||||||| base\noriginal\n=======\ntheirs\n>>>>>>> other\n";
        assert_eq!(
            parse_marker_sections(diff3),
            Some((
                Some("ours\n".to_owned()),
                Some("original\n".to_owned()),
                Some("theirs\n".to_owned())
            ))
        );
        assert_eq!(parse_marker_sections("clean\n"), None);
    }

    #[test]
    fn binary_detection_uses_git_nul_heuristic() {
        assert!(is_binary_blob(&[0x00, 0x01, b'x']));
        assert!(!is_binary_blob(b"plain text\n"));
    }

    #[test]
    fn classify_and_explain_delete_modify_and_binary() {
        assert_eq!(
            classify_conflict(None, Some(b"new\n"), Some(b"old\n")),
            ConflictKind::DeleteModify
        );
        assert_eq!(
            classify_conflict(Some(b"a\0"), Some(b"b\0"), None),
            ConflictKind::Binary
        );
        assert_eq!(
            classify_conflict(Some(b"a\n"), Some(b"b\n"), None),
            ConflictKind::AddAdd
        );
        assert_eq!(
            classify_conflict(Some(b"a\n"), Some(b"b\n"), Some(b"base\n")),
            ConflictKind::Content
        );
        let explanation = ConflictKind::DeleteModify.explanation("a.txt", "ours", "theirs");
        assert!(explanation.contains("deleted") && explanation.contains("modified"));
        let binary = ConflictKind::Binary.explanation("blob.bin", "ours", "theirs");
        assert!(binary.contains("binary"));
    }

    #[test]
    fn unmerged_index_and_batch_parsing() {
        let index =
            b"100644 aaa111 1\tbase.txt\x00100644 bbb222 2\tbase.txt\x00100644 ccc333 3\tbase.txt\0";
        let records = parse_unmerged_index(index);
        assert_eq!(records.len(), 3);
        assert_eq!(records[0], ("base.txt".to_owned(), 1, "aaa111".to_owned()));

        let batch = b"aaa111 blob 4\nbase\nbbb222 blob 4\nours\nccc333 missing\n";
        let blobs = parse_cat_file_batch(batch);
        assert_eq!(blobs.len(), 2);
        assert_eq!(blobs[0], ("aaa111".to_owned(), b"base".to_vec()));
        assert_eq!(blobs[1], ("bbb222".to_owned(), b"ours".to_vec()));
    }

    #[test]
    fn resolution_marker_guard_and_binary_rules() {
        let ours = b"line 1\nours\nline 3\n";
        let theirs = b"line 1\ntheirs\nline 3\n";
        let base = b"line 1\nbase\nline 3\n";
        assert_eq!(
            resolve_stage_bytes(
                ConflictKind::Content,
                &ConflictResolution::Ours,
                Some(ours),
                Some(theirs),
                Some(base)
            )
            .unwrap(),
            Some(ours.to_vec())
        );
        assert_eq!(
            resolve_stage_bytes(
                ConflictKind::Content,
                &ConflictResolution::Both,
                Some(ours),
                Some(theirs),
                Some(base)
            )
            .unwrap(),
            Some(b"line 1\nours\nline 3\nline 1\ntheirs\nline 3\n".to_vec())
        );
        assert_eq!(
            resolve_stage_bytes(
                ConflictKind::DeleteModify,
                &ConflictResolution::Ours,
                None,
                Some(theirs),
                Some(base)
            )
            .unwrap(),
            None
        );
        assert!(
            resolve_stage_bytes(
                ConflictKind::Content,
                &ConflictResolution::Custom("<<<<<<< HEAD\na\n>>>>>>> b".to_owned()),
                Some(ours),
                Some(theirs),
                Some(base)
            )
            .is_err()
        );
        assert!(
            resolve_stage_bytes(
                ConflictKind::Binary,
                &ConflictResolution::Both,
                Some(b"a\0"),
                Some(b"b\0"),
                None
            )
            .is_err()
        );
        assert_eq!(
            resolve_stage_bytes(
                ConflictKind::Binary,
                &ConflictResolution::Theirs,
                Some(b"a\0"),
                Some(b"b\0"),
                None
            )
            .unwrap(),
            Some(b"b\0".to_vec())
        );
    }
}

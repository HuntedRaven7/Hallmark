//! GitButler-style apply/unapply of virtual branch lanes onto one working tree (#124).
//!
//! Multiple lanes share a single checkout. Applying a lane materializes its exact staged or
//! branch bytes into the working tree; unapplying removes only that lane's changes by restoring
//! the byte-exact snapshot taken before apply. Every operation first saves an
//! [`UndoSnapshot`] (`UndoKind::LaneApply` / `UndoKind::LaneUnapply`) and a lane-tied named
//! stash through [`GitBackend`], so the Operations Timeline can undo either direction without
//! disturbing other lanes. Both actions refuse when uncommitted overlapping edits would be
//! lost, and explain exactly which files are affected before acting.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

use hallmark_core::{OperationId, RepoId, VcsCapability};
use hallmark_git::process::block_on;
use hallmark_git::{GitBackend, UndoKind};
use serde::{Deserialize, Serialize};

use crate::State;
use crate::changes::{RepoAction, RepoEvent};
use crate::operations_timeline;

/// Direction of one lane apply/unapply operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneApplyOperation {
    Apply,
    Unapply,
}

impl LaneApplyOperation {
    /// Imperative label for buttons and confirmations.
    #[must_use]
    pub const fn verb(self) -> &'static str {
        match self {
            Self::Apply => "Apply",
            Self::Unapply => "Unapply",
        }
    }

    /// Past-tense label for the Operations Timeline.
    #[must_use]
    pub const fn past(self) -> &'static str {
        match self {
            Self::Apply => "Applied",
            Self::Unapply => "Unapplied",
        }
    }

    /// Preposition used in plain-language explanations.
    #[must_use]
    pub const fn preposition(self) -> &'static str {
        match self {
            Self::Apply => "to",
            Self::Unapply => "from",
        }
    }
}

/// Exact state of one lane applied to the shared working tree (#124).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppliedLane {
    pub lane_id: String,
    pub lane_title: String,
    /// Paths touched by the apply, sorted.
    pub affected: Vec<String>,
    /// Exact working-tree bytes written for each path (`None` means the file is absent).
    pub files: BTreeMap<String, Option<Vec<u8>>>,
    /// Git undo snapshot id capturing the exact pre-apply index and working tree.
    pub undo_op: Option<String>,
    /// Lane-tied named stash label created via `GitBackend::stash_lane`.
    pub stash_label: Option<String>,
}

/// Preview awaiting confirmation, explaining which files would be affected before acting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingLaneApply {
    pub lane_id: String,
    pub lane_title: String,
    pub operation: LaneApplyOperation,
    pub affected: Vec<String>,
    pub overlapping: Vec<String>,
    pub explanation: String,
}

/// Plain-language plan computed before an apply/unapply touches the working tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaneApplyPreview {
    pub lane_id: String,
    pub lane_title: String,
    pub operation: LaneApplyOperation,
    pub affected: Vec<String>,
    pub overlapping: Vec<String>,
    pub explanation: String,
    pub safe: bool,
}

/// Successful backend outcome for one apply or unapply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanePerformOutcome {
    pub applied: Option<AppliedLane>,
    pub affected: Vec<String>,
    pub undo_op: Option<OperationId>,
    pub description: String,
}

/// Plain-language warning shown while more than one lane is applied to one checkout.
#[must_use]
pub fn multi_lane_notice(s: &State) -> Option<String> {
    if s.lane_board.applied.len() < 2 {
        return None;
    }
    let mut names: Vec<&str> = s
        .lane_board
        .applied
        .values()
        .map(|lane| lane.lane_title.as_str())
        .collect();
    names.sort_unstable();
    Some(format!(
        "Multiple lanes are applied to one working tree ({}). Stock git switch and Git index commands operate on one branch at a time and can mix or lose lane changes — use Hallmark's Apply / Unapply lane actions instead.",
        names.join(", ")
    ))
}

/// Plain-language notice about affected files for the selected lane, shown before acting.
#[must_use]
pub fn lane_notice(s: &State) -> Option<String> {
    if let Some(notice) = &s.lane_board.apply_notice {
        return Some(notice.clone());
    }
    let (lane_id, lane_title) = requested_lane(s)?;
    let paths = lane_paths(s, &lane_id);
    if paths.is_empty() && !s.lane_board.applied.contains_key(&lane_id) {
        return None;
    }
    let operation = if s.lane_board.applied.contains_key(&lane_id) {
        LaneApplyOperation::Unapply
    } else {
        LaneApplyOperation::Apply
    };
    Some(format!(
        "{} lane {} would affect: {}",
        operation.verb(),
        lane_title,
        describe_paths(&paths)
    ))
}

/// Resolve the lane targeted by a card button or keyboard command.
#[must_use]
pub fn requested_lane(s: &State) -> Option<(String, String)> {
    if let Some(id) = s.lane_board.commit_lane.as_deref()
        && !id.is_empty()
    {
        let title = s
            .sessions
            .active()
            .and_then(|session| session.lanes.iter().find(|lane| lane.id == id))
            .map_or_else(|| id.to_owned(), |lane| lane.title.clone());
        return Some((id.to_owned(), title));
    }
    let session = s.sessions.active()?;
    let lane = session.lanes.get(session.selected_lane);
    Some(match lane {
        Some(lane) => (lane.id.clone(), lane.title.clone()),
        None => ("main".to_owned(), "main".to_owned()),
    })
}

/// Repository-relative paths assigned or staged to `lane_id`.
#[must_use]
pub fn lane_paths(s: &State, lane_id: &str) -> Vec<String> {
    let mut paths = BTreeSet::new();
    for record in &s.assignments.records {
        if record.lane_id == lane_id && !record.path.is_empty() {
            paths.insert(record.path.clone());
        }
    }
    if let Some(staged) = s.lane_board.staged.get(lane_id) {
        for label in staged {
            let path = label
                .split_once(" hunk ")
                .or_else(|| label.split_once(" line "))
                .map_or(label.as_str(), |(path, _)| path);
            if !path.is_empty() {
                paths.insert(path.to_owned());
            }
        }
    }
    // Staged index changes belong to the focused lane until assigned elsewhere (#124); this
    // also recovers lane contents after a restart with session persistence disabled.
    if crate::lane_board::active_lane_id(s).as_deref() == Some(lane_id) {
        for entry in &s.changes.entries {
            if entry.section == crate::changes::ChangeSection::Staged {
                paths.insert(entry.path.clone());
            }
        }
    }
    paths.into_iter().collect()
}

/// Git branch backing `lane_id`, when a local branch matches the lane.
#[must_use]
pub fn lane_branch(s: &State, lane_id: &str) -> Option<String> {
    let lane = s.sessions.active().and_then(|session| {
        session
            .lanes
            .iter()
            .find(|lane| lane.id == lane_id || lane.title == lane_id)
    });
    if let Some(lane) = lane
        && let Some(name) = &lane.ref_name
    {
        let short = name.0.rsplit_once('/').map_or(name.0.as_str(), |(_, r)| r);
        if s.reorder.branches.iter().any(|branch| branch == short) {
            return Some(short.to_owned());
        }
    }
    let candidate = lane.map_or(lane_id, |lane| lane.title.as_str());
    s.reorder
        .branches
        .iter()
        .find(|branch| branch.as_str() == candidate)
        .cloned()
}

/// Compute the exact plan before touching the working tree.
#[must_use]
pub fn preview(
    s: &State,
    lane_id: &str,
    lane_title: &str,
    operation: LaneApplyOperation,
) -> LaneApplyPreview {
    let mut affected: BTreeSet<String> = lane_paths(s, lane_id).into_iter().collect();
    let mut overlapping = Vec::new();

    match operation {
        LaneApplyOperation::Apply => {
            if let (Some(backend), Some(root)) = (&s.backend, &s.changes.repo_root)
                && let Some(branch) = lane_branch(s, lane_id)
            {
                for path in branch_files(
                    backend,
                    root,
                    &branch,
                    s.sessions
                        .active()
                        .and_then(|session| session.target_branch.as_deref()),
                ) {
                    affected.insert(path);
                }
            }
        }
        LaneApplyOperation::Unapply => {
            let Some(applied) = s.lane_board.applied.get(lane_id) else {
                let paths: Vec<String> = affected.into_iter().collect();
                return LaneApplyPreview {
                    lane_id: lane_id.to_owned(),
                    lane_title: lane_title.to_owned(),
                    operation,
                    affected: paths.clone(),
                    overlapping: paths,
                    explanation: format!("Lane {lane_title} is not applied to the workspace"),
                    safe: false,
                };
            };
            affected.extend(applied.affected.iter().cloned());
        }
    }

    let affected: Vec<String> = affected.into_iter().collect();
    for path in &affected {
        if s.lane_board
            .applied
            .iter()
            .any(|(id, lane)| id != lane_id && lane.affected.iter().any(|other| other == path))
        {
            overlapping.push(path.clone());
        }
    }

    if let (Some(backend), Some(root)) = (&s.backend, &s.changes.repo_root) {
        match operation {
            LaneApplyOperation::Apply => {
                let desired = desired_files(
                    backend,
                    root,
                    &affected,
                    lane_branch(s, lane_id).as_deref(),
                    s.sessions
                        .active()
                        .and_then(|session| session.target_branch.as_deref()),
                );
                for path in &affected {
                    let Some(wanted) = desired.get(path) else {
                        continue;
                    };
                    let current = working_bytes(root, path).ok().flatten();
                    let index = index_bytes(backend, root, path);
                    if wanted != &current
                        && *wanted != index
                        && current != index
                        && !overlapping.contains(path)
                    {
                        overlapping.push(path.clone());
                    }
                }
            }
            LaneApplyOperation::Unapply => {
                if let Some(applied) = s.lane_board.applied.get(lane_id) {
                    for path in &affected {
                        let expected = applied.files.get(path).cloned().flatten();
                        let current = working_bytes(root, path).ok().flatten();
                        if (expected != current || !applied.files.contains_key(path))
                            && !overlapping.contains(path)
                        {
                            overlapping.push(path.clone());
                        }
                    }
                }
            }
        }
    }

    overlapping.sort();
    overlapping.dedup();
    let safe = overlapping.is_empty();
    let explanation = if !safe {
        format!(
            "{} lane {} refused: uncommitted overlapping edits in {}. Would affect: {}. No files were changed.",
            operation.verb(),
            lane_title,
            describe_paths(&overlapping),
            describe_paths(&affected)
        )
    } else if affected.is_empty() {
        format!(
            "{} lane {} has no file changes in the workspace",
            operation.verb(),
            lane_title
        )
    } else {
        format!(
            "{} lane {} {} the shared working tree; affected files: {}. Undo is available in the Operations Timeline.",
            operation.verb(),
            lane_title,
            operation.preposition(),
            describe_paths(&affected)
        )
    };
    LaneApplyPreview {
        lane_id: lane_id.to_owned(),
        lane_title: lane_title.to_owned(),
        operation,
        affected,
        overlapping,
        explanation,
        safe,
    }
}

/// Starts an apply/unapply: refuses unsafe overlap immediately, otherwise shows a confirmation
/// explaining which files would be affected before acting.
pub fn request(
    s: &mut State,
    _tx: &mut rune::Tx,
    lane_id: Option<String>,
    operation: LaneApplyOperation,
) {
    let Some(id) = lane_id.or_else(|| requested_lane(s).map(|(id, _)| id)) else {
        s.set_status("No lane selected to apply or unapply");
        return;
    };
    let (id, title) = match requested_lane(s) {
        Some((active_id, active_title)) if active_id == id => (active_id, active_title),
        _ => (
            id.clone(),
            s.sessions
                .active()
                .and_then(|session| session.lanes.iter().find(|lane| lane.id == id))
                .map_or_else(|| id.clone(), |lane| lane.title.clone()),
        ),
    };
    if crate::lane_board::is_jj_board(s) {
        s.set_status("Apply/unapply lanes is Git-only; use jj split or restore instead");
        return;
    }
    if let Some(caps) = s.changes.capabilities
        && !(caps.supports_vcs(VcsCapability::StagingIndex)
            && caps.supports_vcs(VcsCapability::Branches)
            && caps.supports_vcs(VcsCapability::Stash))
    {
        s.set_status("Apply/unapply lanes requires Git branch, index and stash capabilities");
        return;
    }
    let plan = preview(s, &id, &title, operation);
    s.lane_board.apply_notice = Some(plan.explanation.clone());
    if !plan.safe {
        s.lane_board.pending_apply = None;
        s.set_status(plan.explanation.clone());
        return;
    }
    if plan.affected.is_empty() && s.backend.is_some() {
        s.lane_board.pending_apply = None;
        s.set_status(format!(
            "{} lane {title}: no staged or branch file changes",
            operation.verb()
        ));
        return;
    }
    s.lane_board.pending_apply = Some(PendingLaneApply {
        lane_id: plan.lane_id.clone(),
        lane_title: plan.lane_title.clone(),
        operation: plan.operation,
        affected: plan.affected.clone(),
        overlapping: plan.overlapping.clone(),
        explanation: plan.explanation.clone(),
    });
    s.set_status(format!(
        "{} lane {} — {} (press Enter to confirm, Esc to cancel)",
        operation.verb(),
        title,
        plan.explanation
    ));
}

/// Confirms the pending apply/unapply, dispatching it through the normal repository pipeline.
pub fn confirm(s: &mut State, _tx: &mut rune::Tx) {
    let Some(pending) = s.lane_board.pending_apply.take() else {
        s.set_status("No lane apply/unapply confirmation is open");
        return;
    };
    let before = operations_timeline::capture_active_session_metadata(s);
    let action = match pending.operation {
        LaneApplyOperation::Apply => RepoAction::ApplyLane {
            lane_id: pending.lane_id.clone(),
            lane_title: pending.lane_title.clone(),
            paths: lane_paths(s, &pending.lane_id),
            branch: lane_branch(s, &pending.lane_id),
            base: s
                .sessions
                .active()
                .and_then(|session| session.target_branch.clone()),
            already_applied: s.lane_board.applied.clone(),
            before,
        },
        LaneApplyOperation::Unapply => {
            let Some(applied) = s.lane_board.applied.get(&pending.lane_id).cloned() else {
                s.set_status(format!("Lane {} is no longer applied", pending.lane_title));
                return;
            };
            RepoAction::UnapplyLane {
                lane_id: pending.lane_id.clone(),
                lane_title: pending.lane_title.clone(),
                paths: lane_paths(s, &pending.lane_id),
                expected: applied.files.clone(),
                undo_op: applied.undo_op.clone(),
                already_applied: s.lane_board.applied.clone(),
                before,
            }
        }
    };
    if s.backend.is_none() {
        // Demo/session-only workspace (no Git repository): keep applied state consistent so
        // the safety notice and Operations Timeline remain exercisable without a backend.
        match action {
            RepoAction::ApplyLane {
                lane_id,
                lane_title,
                before,
                ..
            } => {
                s.lane_board.applied.insert(
                    lane_id.clone(),
                    AppliedLane {
                        lane_id: lane_id.clone(),
                        lane_title: lane_title.clone(),
                        affected: pending.affected.clone(),
                        ..AppliedLane::default()
                    },
                );
                sync_applied_lanes(s);
                let description = format!("Applied lane {lane_title} to workspace (session only)");
                operations_timeline::record_lane_operation(
                    s,
                    description.clone(),
                    format!("Affected files: {}", describe_paths(&pending.affected)),
                    pending.affected,
                    before,
                    None,
                );
                s.set_status(description);
            }
            RepoAction::UnapplyLane {
                lane_id,
                lane_title,
                before,
                ..
            } => {
                s.lane_board.applied.remove(&lane_id);
                sync_applied_lanes(s);
                let description =
                    format!("Unapplied lane {lane_title} from workspace (session only)");
                operations_timeline::record_lane_operation(
                    s,
                    description.clone(),
                    format!("Affected files: {}", describe_paths(&pending.affected)),
                    pending.affected,
                    before,
                    None,
                );
                s.set_status(description);
            }
            _ => unreachable!(),
        }
        return;
    }
    s.dispatch(action);
}

/// Cancels a pending apply/unapply without changing the working tree.
pub fn cancel(s: &mut State, _tx: &mut rune::Tx) {
    if let Some(pending) = s.lane_board.pending_apply.take() {
        s.set_status(format!(
            "Canceled {} lane {}",
            pending.operation.verb(),
            pending.lane_title
        ));
    }
}

/// Keeps the legacy `applied_lanes` set synchronized with the exact `applied` records.
pub fn sync_applied_lanes(s: &mut State) {
    s.lane_board.applied_lanes = s.lane_board.applied.keys().cloned().collect();
}

/// Executes a repository apply/unapply action and returns the matching UI event.
#[must_use]
pub fn perform_action(
    backend: Option<&Arc<GitBackend>>,
    repo: Option<&RepoId>,
    action: &RepoAction,
) -> Option<RepoEvent> {
    let (backend, repo) = (backend?, repo?);
    match action {
        RepoAction::ApplyLane {
            lane_id,
            lane_title,
            paths,
            branch,
            base,
            already_applied,
            before,
        } => match perform_apply(
            backend,
            repo,
            lane_id,
            lane_title,
            paths,
            branch.as_deref(),
            base.as_deref(),
            already_applied,
        ) {
            Ok(outcome) => Some(RepoEvent::LaneApplied {
                applied: outcome.applied.unwrap_or_else(|| AppliedLane {
                    lane_id: lane_id.clone(),
                    lane_title: lane_title.clone(),
                    ..AppliedLane::default()
                }),
                undo_op: outcome.undo_op,
                description: outcome.description,
                before: before.clone(),
            }),
            Err(err) => Some(RepoEvent::Error(err)),
        },
        RepoAction::UnapplyLane {
            lane_id,
            lane_title,
            paths,
            expected,
            undo_op,
            already_applied,
            before,
        } => match perform_unapply(
            backend,
            repo,
            lane_id,
            lane_title,
            paths,
            expected,
            undo_op.as_deref(),
            already_applied,
        ) {
            Ok(outcome) => Some(RepoEvent::LaneUnapplied {
                lane_id: lane_id.clone(),
                lane_title: lane_title.clone(),
                affected: outcome.affected,
                undo_op: outcome.undo_op,
                description: outcome.description,
                before: before.clone(),
            }),
            Err(err) => Some(RepoEvent::Error(err)),
        },
        _ => None,
    }
}

/// Apply `lane_title`'s exact bytes into the shared working tree (#124).
#[allow(clippy::too_many_arguments)]
pub fn perform_apply(
    backend: &GitBackend,
    repo: &RepoId,
    lane_id: &str,
    lane_title: &str,
    paths: &[String],
    branch: Option<&str>,
    base: Option<&str>,
    already_applied: &BTreeMap<String, AppliedLane>,
) -> Result<LanePerformOutcome, String> {
    let (root, _) = backend.repo_paths(repo).map_err(|e| e.to_string())?;
    let desired = desired_files(backend, &root, paths, branch, base);
    let affected: Vec<String> = desired.keys().cloned().collect();
    for path in &affected {
        if let Some((other_id, other)) = already_applied
            .iter()
            .find(|(id, lane)| id.as_str() != lane_id && lane.affected.contains(path))
        {
            return Err(format!(
                "Apply lane {lane_title} refused: {path} is already applied by lane {} ({other_id}); no files were changed",
                other.lane_title
            ));
        }
        let wanted = desired.get(path).cloned().flatten();
        let current = working_bytes(&root, path)?;
        let index = index_bytes(backend, &root, path);
        if wanted != current && wanted != index && current != index {
            return Err(format!(
                "Apply lane {lane_title} refused: uncommitted overlapping edits in {path}; no files were changed"
            ));
        }
    }
    if affected.is_empty() {
        return Ok(LanePerformOutcome {
            applied: None,
            affected,
            undo_op: None,
            description: format!("Applied lane {lane_title}: no file changes"),
        });
    }
    let snapshot = block_on(backend.snapshot_paths(
        repo,
        UndoKind::LaneApply,
        Some(format!("Applied lane {lane_title} to workspace")),
        &affected,
    ))
    .map_err(|e| format!("could not snapshot working tree before apply: {e}"))?;
    let stash = block_on(backend.stash_lane(repo, lane_id, &affected))
        .ok()
        .flatten();

    // `git stash push -- <paths>` resets those paths to HEAD; restore the exact pre-apply
    // index and working tree from the snapshot before writing only the lane's desired bytes.
    if let Err(err) = block_on(backend.restore_lane_snapshot(repo, &snapshot.operation_id())) {
        return Err(format!(
            "Apply lane {lane_title} failed while restoring index: {err}; previous working tree preserved"
        ));
    }
    for (path, bytes) in &desired {
        if let Err(err) = write_exact_bytes(&root, path, bytes.as_deref()) {
            let _ = block_on(backend.restore_lane_snapshot(repo, &snapshot.operation_id()));
            return Err(format!(
                "Apply lane {lane_title} failed on {path}: {err}; restored exact previous working tree"
            ));
        }
    }
    let description = format!(
        "Applied lane {lane_title} to workspace ({}) — undo in Operations Timeline",
        describe_paths(&affected)
    );
    Ok(LanePerformOutcome {
        applied: Some(AppliedLane {
            lane_id: lane_id.to_owned(),
            lane_title: lane_title.to_owned(),
            affected: affected.clone(),
            files: desired,
            undo_op: Some(snapshot.operation_id().0),
            stash_label: stash.map(|entry| entry.label),
        }),
        affected,
        undo_op: Some(snapshot.operation_id()),
        description,
    })
}

/// Remove only `lane_title`'s changes, refusing uncommitted overlapping edits (#124).
#[allow(clippy::too_many_arguments)]
pub fn perform_unapply(
    backend: &GitBackend,
    repo: &RepoId,
    lane_id: &str,
    lane_title: &str,
    paths: &[String],
    expected: &BTreeMap<String, Option<Vec<u8>>>,
    undo_op: Option<&str>,
    already_applied: &BTreeMap<String, AppliedLane>,
) -> Result<LanePerformOutcome, String> {
    let Some(applied) = already_applied.get(lane_id) else {
        return Err(format!("Lane {lane_title} is not applied to the workspace"));
    };
    let (root, _) = backend.repo_paths(repo).map_err(|e| e.to_string())?;
    let mut affected: BTreeSet<String> = applied.affected.iter().cloned().collect();
    affected.extend(paths.iter().cloned());
    let affected: Vec<String> = affected.into_iter().collect();

    let mut overlapping = Vec::new();
    for path in &affected {
        if already_applied
            .iter()
            .any(|(id, lane)| id.as_str() != lane_id && lane.affected.contains(path))
        {
            overlapping.push(path.clone());
        }
        let Some(wanted) = expected.get(path) else {
            overlapping.push(path.clone());
            continue;
        };
        let current = working_bytes(&root, path)?;
        if *wanted != current && !overlapping.contains(path) {
            overlapping.push(path.clone());
        }
    }
    if !overlapping.is_empty() {
        return Err(format!(
            "Unapply lane {lane_title} refused: uncommitted overlapping edits in {}. Would affect: {}. No files were changed.",
            describe_paths(&overlapping),
            describe_paths(&affected)
        ));
    }
    if affected.is_empty() {
        return Ok(LanePerformOutcome {
            applied: None,
            affected,
            undo_op: None,
            description: format!("Unapplied lane {lane_title}: no file changes"),
        });
    }
    let snapshot = block_on(backend.snapshot_paths(
        repo,
        UndoKind::LaneUnapply,
        Some(format!("Unapplied lane {lane_title} from workspace")),
        &affected,
    ))
    .map_err(|e| format!("could not snapshot working tree before unapply: {e}"))?;
    let _stash = block_on(backend.stash_lane(repo, lane_id, &affected))
        .ok()
        .flatten();

    let restore = || -> Result<(), String> {
        if let Some(op) = undo_op {
            block_on(backend.restore_lane_snapshot(repo, &OperationId(op.to_owned())))
                .map(|_| ())
                .map_err(|e| e.to_string())
        } else {
            for (path, bytes) in expected {
                write_exact_bytes(&root, path, bytes.as_deref())?;
            }
            Ok(())
        }
    };
    if let Err(err) = restore() {
        let _ = block_on(backend.restore_lane_snapshot(repo, &snapshot.operation_id()));
        return Err(format!(
            "Unapply lane {lane_title} failed: {err}; restored exact previous working tree"
        ));
    }
    Ok(LanePerformOutcome {
        applied: None,
        affected: affected.clone(),
        undo_op: Some(snapshot.operation_id()),
        description: format!(
            "Unapplied lane {lane_title} from workspace ({}) — undo in Operations Timeline",
            describe_paths(&affected)
        ),
    })
}

/// Path below `<git-dir>` holding the persisted applied-lane ledger.
const APPLIED_LANES_FILE: &str = "hallmark-lanes/applied.json";

/// Loads the applied-lane ledger written by earlier Hallmark runs (#124).
#[must_use]
pub fn load_applied_lanes(git_dir: &Path) -> BTreeMap<String, AppliedLane> {
    let path = git_dir.join(APPLIED_LANES_FILE);
    let Ok(raw) = fs::read(path) else {
        return BTreeMap::new();
    };
    let Ok(lanes) = serde_json::from_slice::<BTreeMap<String, AppliedLane>>(&raw) else {
        return BTreeMap::new();
    };
    lanes
        .into_iter()
        .filter(|(_, lane)| {
            lane.undo_op.as_deref().is_none_or(|op| {
                let id = op.strip_prefix("hallmark-undo:").unwrap_or(op);
                git_dir
                    .join("hallmark-undo")
                    .join(id)
                    .join("meta.json")
                    .is_file()
            })
        })
        .collect()
}

/// Persists the applied-lane ledger under `<git-dir>` so restart and E2E runs keep exact state.
pub fn save_applied_lanes(
    git_dir: &Path,
    applied: &BTreeMap<String, AppliedLane>,
) -> Result<(), String> {
    let dir = git_dir.join("hallmark-lanes");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("applied.json");
    let bytes = serde_json::to_vec_pretty(applied).map_err(|e| e.to_string())?;
    fs::write(path, bytes).map_err(|e| e.to_string())
}

/// Plain-language list of up to six paths with a count for any remainder.
#[must_use]
pub fn describe_paths(paths: &[String]) -> String {
    if paths.is_empty() {
        return "no files".to_owned();
    }
    let shown = paths
        .iter()
        .take(6)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if paths.len() > 6 {
        format!("{shown} and {} more", paths.len() - 6)
    } else {
        shown
    }
}

fn git_output(backend: &GitBackend, root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    block_on(backend.pool().git(args, root))
        .map(|out| out.stdout)
        .map_err(|e| e.to_string())
}

fn working_bytes(root: &Path, path: &str) -> Result<Option<Vec<u8>>, String> {
    let rel = hallmark_git::paths::validate_rel_path(path).map_err(|e| e.to_string())?;
    let target = root.join(rel);
    match fs::symlink_metadata(&target) {
        Ok(meta) if !meta.is_dir() => fs::read(&target)
            .map(Some)
            .map_err(|e| format!("{path}: {e}")),
        Ok(_) => Err(format!("{path} is a directory; lane operation refused")),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("{path}: {err}")),
    }
}

fn write_exact_bytes(root: &Path, path: &str, bytes: Option<&[u8]>) -> Result<(), String> {
    let rel = hallmark_git::paths::validate_rel_path(path).map_err(|e| e.to_string())?;
    let target = root.join(rel);
    match bytes {
        Some(bytes) => {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("{path}: {e}"))?;
            }
            fs::write(&target, bytes).map_err(|e| format!("{path}: {e}"))
        }
        None => match fs::remove_file(&target) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(format!("{path}: {err}")),
        },
    }
}

fn index_bytes(backend: &GitBackend, root: &Path, path: &str) -> Option<Vec<u8>> {
    let spec = format!(":{path}");
    git_output(backend, root, &["show", &spec]).ok()
}

fn blob_bytes(backend: &GitBackend, root: &Path, rev: &str, path: &str) -> Option<Vec<u8>> {
    let spec = format!("{rev}:{path}");
    git_output(backend, root, &["show", &spec]).ok()
}

fn branch_files(
    backend: &GitBackend,
    root: &Path,
    branch: &str,
    base: Option<&str>,
) -> Vec<String> {
    if git_output(
        backend,
        root,
        &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
    )
    .is_err()
    {
        return Vec::new();
    }
    let base = base.unwrap_or("HEAD");
    if base == branch {
        return Vec::new();
    }
    let Ok(raw) = git_output(
        backend,
        root,
        &["diff", "--name-only", "--no-ext-diff", "-z", base, branch],
    ) else {
        return Vec::new();
    };
    raw.split(|&b| b == 0)
        .filter(|bytes| !bytes.is_empty())
        .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
        .collect()
}

fn desired_files(
    backend: &GitBackend,
    root: &Path,
    paths: &[String],
    branch: Option<&str>,
    base: Option<&str>,
) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut desired = BTreeMap::new();
    if let Some(branch) = branch.filter(|branch| !branch.is_empty())
        && let Some(base) = base
    {
        for path in branch_files(backend, root, branch, Some(base)) {
            desired.insert(path.clone(), blob_bytes(backend, root, branch, &path));
        }
    }
    for path in paths {
        let bytes =
            index_bytes(backend, root, path).or_else(|| working_bytes(root, path).ok().flatten());
        if bytes.is_some() || desired.contains_key(path) {
            desired.insert(path.clone(), bytes);
        }
    }
    desired
}

/// Confirmation overlay listing the exact files an apply/unapply would affect before acting (#124).
#[must_use]
pub fn overlay(s: &State, p: &crate::theme::PaintTokens) -> Option<rune::El> {
    use rune::tok::{space, type_};
    use rune::{col, el, row, text};

    let pending = s.lane_board.pending_apply.as_ref()?;
    let mut files = col().key("lane-apply-files").w_full().gap(2.0);
    for (i, path) in pending.affected.iter().take(8).enumerate() {
        files = files.child(
            text(path.as_str())
                .key(format!("lane-apply-file-{i}"))
                .font(type_::MONO_CAPTION)
                .color(p.text),
        );
    }
    let dialog = col()
        .key("lane-apply-dialog")
        .role("dialog")
        .label(format!(
            "{} lane {}",
            pending.operation.verb(),
            pending.lane_title
        ))
        .w(380.0)
        .padding(space::S3)
        .gap(space::S2)
        .radius(p.radius_lg)
        .fill(p.overlay_bg)
        .border(1.0, p.card_border)
        .child(
            text(format!(
                "{} lane {} {} the shared working tree?",
                pending.operation.verb(),
                pending.lane_title,
                pending.operation.preposition()
            ))
            .key("lane-apply-title")
            .font(type_::SECTION)
            .color(p.text),
        )
        .child(
            text(pending.explanation.as_str())
                .key("lane-apply-explanation")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary)
                .wrap()
                .min_w(0.0),
        )
        .child(files)
        .child(
            row()
                .key("lane-apply-actions")
                .w_full()
                .h(26.0)
                .gap(space::S2)
                .child(crate::a11y::interactive(
                    row()
                        .key("lane-apply-confirm")
                        .h(26.0)
                        .grow(1.0)
                        .min_w(0.0)
                        .px(space::S2)
                        .items_center()
                        .radius(p.radius_sm)
                        .fill(p.control)
                        .border(1.0, p.card_border)
                        .child(
                            text(pending.operation.verb())
                                .font(type_::MONO_CAPTION)
                                .color(p.text),
                        )
                        .on_press(confirm),
                    "button",
                    format!(
                        "Confirm {} lane {}",
                        pending.operation.verb(),
                        pending.lane_title
                    ),
                    p,
                ))
                .child(crate::a11y::interactive(
                    row()
                        .key("lane-apply-cancel")
                        .h(26.0)
                        .px(space::S2)
                        .items_center()
                        .radius(p.radius_sm)
                        .fill(p.control)
                        .border(1.0, p.card_border)
                        .child(text("Cancel").font(type_::MONO_CAPTION).color(p.text))
                        .on_press(cancel),
                    "button",
                    "Cancel lane apply/unapply",
                    p,
                )),
        )
        .child(
            text("Enter to confirm · Esc to cancel · Undo in Operations Timeline")
                .key("lane-apply-hint")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );
    Some(
        el().key("lane-apply-scrim")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(p.scrim)
            .center()
            .child(dialog),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lane_board::LaneBoardState;
    use crate::session::{Session, SessionKind};

    fn state_with_lanes() -> State {
        let mut s = State::new(0);
        let session = Session::new(
            SessionKind::BranchLane,
            "Session 1",
            RepoId("git:test".to_owned()),
            1_700_000_000,
        );
        let _ = s.sessions.add(session);
        s
    }

    #[test]
    fn multi_lane_notice_explains_stock_git_risk() {
        let mut s = state_with_lanes();
        assert!(multi_lane_notice(&s).is_none());
        s.lane_board.applied.insert(
            "lane-1".to_owned(),
            AppliedLane {
                lane_title: "Lane 1".to_owned(),
                ..AppliedLane::default()
            },
        );
        assert!(multi_lane_notice(&s).is_none());
        s.lane_board.applied.insert(
            "lane-2".to_owned(),
            AppliedLane {
                lane_title: "Lane 2".to_owned(),
                ..AppliedLane::default()
            },
        );
        let notice = multi_lane_notice(&s).expect("two applied lanes");
        assert!(notice.contains("git switch"), "{notice}");
        assert!(notice.contains("index"), "{notice}");
        assert!(
            notice.contains("Lane 1") && notice.contains("Lane 2"),
            "{notice}"
        );
    }

    #[test]
    fn preview_explains_affected_files_and_refuses_unapplied_lane() {
        let mut s = state_with_lanes();
        s.lane_board.staged.insert(
            "lane-1".to_owned(),
            vec!["src/a.rs".to_owned(), "src/b.rs hunk 0".to_owned()],
        );
        let plan = preview(&s, "lane-1", "Lane 1", LaneApplyOperation::Apply);
        assert!(plan.safe);
        assert_eq!(plan.affected, vec!["src/a.rs", "src/b.rs"]);
        assert!(
            plan.explanation.contains("src/a.rs"),
            "{}",
            plan.explanation
        );
        let blocked = preview(&s, "lane-1", "Lane 1", LaneApplyOperation::Unapply);
        assert!(!blocked.safe);
        assert!(blocked.explanation.contains("not applied"));
    }

    #[test]
    fn description_summarizes_many_paths() {
        let paths: Vec<String> = (0..8).map(|i| format!("file-{i}.txt")).collect();
        assert_eq!(
            describe_paths(&paths),
            "file-0.txt, file-1.txt, file-2.txt, file-3.txt, file-4.txt, file-5.txt and 2 more"
        );
    }

    #[test]
    fn session_only_apply_unapply_is_undoable_via_timeline() {
        let mut s = state_with_lanes();
        let mut tx = rune::Tx::default();
        s.lane_board
            .staged
            .insert("lane-1".to_owned(), vec!["src/a.rs".to_owned()]);
        request(
            &mut s,
            &mut tx,
            Some("lane-1".to_owned()),
            LaneApplyOperation::Apply,
        );
        assert!(s.lane_board.pending_apply.is_some());
        confirm(&mut s, &mut tx);
        assert!(s.lane_board.applied.contains_key("lane-1"));
        assert!(s.lane_board.applied_lanes.contains("lane-1"));
        let entry = s
            .timeline
            .entries
            .iter()
            .find(|e| e.description.contains("Applied lane"))
            .cloned()
            .expect("timeline apply entry");
        let result = operations_timeline::revert_entry(&mut s, &entry).expect("timeline undo");
        assert!(
            result.message.contains("Undo: Applied lane"),
            "{}",
            result.message
        );
        assert!(!s.lane_board.applied_lanes.contains("lane-1"));
    }

    #[test]
    fn applied_lanes_restored_on_session_metadata_revert() {
        let mut s = state_with_lanes();
        s.lane_board.applied.insert(
            "lane-1".to_owned(),
            AppliedLane {
                lane_id: "lane-1".to_owned(),
                lane_title: "Lane 1".to_owned(),
                ..AppliedLane::default()
            },
        );
        sync_applied_lanes(&mut s);
        let before = operations_timeline::capture_active_session_metadata(&s);
        s.lane_board.applied.clear();
        sync_applied_lanes(&mut s);
        operations_timeline::record_lane_operation(
            &mut s,
            "Unapplied lane Lane 1",
            "src/a.rs",
            vec!["src/a.rs".to_owned()],
            before,
            None,
        );
        let entry = s
            .timeline
            .entries
            .iter()
            .find(|e| e.description == "Unapplied lane Lane 1")
            .cloned()
            .expect("unapply entry");
        operations_timeline::revert_entry(&mut s, &entry).expect("revert");
        assert!(s.lane_board.applied_lanes.contains("lane-1"));
    }

    #[test]
    fn lane_notice_and_state_defaults_are_serde_safe() {
        let s = State::new(0);
        assert_eq!(s.lane_board.applied.len(), 0);
        let saved: LaneBoardState = serde_json::from_str("{}").expect("default lane board");
        assert!(saved.applied.is_empty());
        assert!(saved.pending_apply.is_none());
        let applied = AppliedLane {
            lane_id: "lane-1".to_owned(),
            lane_title: "Lane 1".to_owned(),
            affected: vec!["src/a.rs".to_owned()],
            files: BTreeMap::from([("src/a.rs".to_owned(), Some(b"bytes".to_vec()))]),
            undo_op: Some("hallmark-undo:snap-1".to_owned()),
            stash_label: Some("hallmark:auto-stash:lane/lane-1:token".to_owned()),
        };
        let json = serde_json::to_string(&applied).expect("serialize applied lane");
        let decoded: AppliedLane = serde_json::from_str(&json).expect("decode applied lane");
        assert_eq!(decoded, applied);
    }
}

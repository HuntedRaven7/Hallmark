//! Working-copy change view for jj (#33), adapted through capability flags.
//!
//! jj has no staging index: every edit is automatically snapshotted into the mutable working-copy
//! change (`@`), which is compared directly against its parent. The view therefore never pretends
//! there is a Staged/Unstaged split. Stage-like actions map onto jj's native history editing:
//! split a selected file, hunk or line into a separate change, or restore a file back to the
//! parent, with bookmark and operation-log undo entry points exposed through [`JjBackend`].
//!
//! All repository reads and writes run off the frame loop (at startup or on a Rune task thread),
//! their results arriving as [`RepoEvent`]s on the UI thread.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use hallmark_core::{
    Bookmark, CapabilitySet, Change, ChangeId, Diff, FileStatus, HunkSelection, OperationId, Repo,
    RepoId, VcsBackend, VcsCapabilities, VcsCapability,
};
use hallmark_git::process::block_on;
use hallmark_git::status::{StageStatus, Status, StatusEntry};
use hallmark_jj::history_edit::{AbsorbRequest, SquashRequest};
use hallmark_jj::{
    BookmarkView, JjBackend, SplitRequest, SplitSelection, UndoEntry, find_git_root, find_jj_root,
};
use hallmark_review::risk::RepoState;
use hallmark_review::verify::VerificationStore;
use rune::tok::{space, type_};
use rune::{Color, Cx, El, GrowthSpec, ScrollSpec, Tx, col, el, row, text};

use crate::State;
use crate::assignment::{
    AssignmentBackend, AssignmentRecord, assignment_label, working_tree_bytes,
};
use crate::changes::{self, ChangeSection, RepoEvent, RepoSnapshot};
use crate::command::CommandId;
use crate::diff_view;
use crate::lane_board::AssignmentGranularity;
use crate::theme;

/// Plain-language repository metadata read from [`JjBackend`] off the frame loop.
#[derive(Clone, Debug, Default)]
pub struct JjMeta {
    pub change_id: String,
    pub description: String,
    pub parent_description: String,
    pub colocated: bool,
    pub bookmarks: Vec<Bookmark>,
    pub bookmark_view: BookmarkView,
    pub undo_entries: Vec<UndoEntry>,
    /// Plain-language description of the most recent jj action, shown in the status bar.
    pub last_action: Option<String>,
}

/// UI state of the jj working-copy view.
#[derive(Clone, Debug)]
pub struct JjViewState {
    pub loaded: bool,
    pub repo_root: Option<PathBuf>,
    pub capabilities: Option<CapabilitySet>,
    pub meta: JjMeta,
    pub show_help: bool,
    /// Path awaiting explicit restore confirmation.
    pub pending_restore: Option<String>,
    pub last_error: Option<String>,
}

impl Default for JjViewState {
    fn default() -> Self {
        Self::new()
    }
}

impl JjViewState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            loaded: false,
            repo_root: None,
            capabilities: None,
            meta: JjMeta::default(),
            show_help: false,
            pending_restore: None,
            last_error: None,
        }
    }
}

/// Off-thread jj repository operation requested by the UI.
#[derive(Clone, Debug)]
pub enum JjAction {
    Refresh,
    SplitFile(String),
    SplitHunk(HunkSelection),
    SplitLine(HunkSelection),
    RestoreFile(String),
    RestoreAll,
    UndoLast,
    /// Restore to the parent of a specific [`UndoEntry`] operation via `restore_to_operation`.
    RestoreToOperation(OperationId),
    /// Squash `@` into its parent, optionally restricted to `paths` (#129).
    Squash(Vec<String>),
    /// Absorb `@` changes into mutable ancestors, optionally restricted to `paths` (#129).
    Absorb(Vec<String>),
    CreateBookmark,
    /// Assign a file/hunk/line to a lane via `jj split` (#119).
    Assign {
        lane_id: String,
        lane_title: String,
        path: String,
        granularity: AssignmentGranularity,
        hunk_index: Option<usize>,
        line_index: Option<usize>,
    },
    /// Reverse a lane assignment via `jj restore` (file) or op-log undo (partial).
    Unassign {
        path: String,
        key: Option<String>,
        granularity: AssignmentGranularity,
    },
    /// Move an existing local jj bookmark onto `@`.
    MoveBookmark(String),
}

/// Plain-language explanation shown in the jj lane board and notice banner (#129).
pub const NO_STAGING_EXPLANATION: &str = "jj snapshots edits into @ automatically — no staging area; split, restore, squash or absorb instead";

/// Plain-language explanation for a capability-gated or Git-only action.
#[must_use]
pub fn capability_explanation(cap: VcsCapability) -> &'static str {
    match cap {
        VcsCapability::StagingIndex | VcsCapability::PartialStaging => {
            "jj has no staging area — edits are snapshotted into @; use split, restore, squash or absorb"
        }
        VcsCapability::Stash => "Git stash is not available in jj — use split or a new change",
        VcsCapability::Branches => "Git branches are not available in jj — use bookmarks",
        VcsCapability::Bookmarks => "Bookmark operations require the bookmarks capability",
        VcsCapability::OpLog => "Operation-log undo requires the op_log capability",
        VcsCapability::Squash => "Squash requires the squash capability",
        VcsCapability::Absorb => "Absorb requires the absorb capability",
        VcsCapability::Split => "Split requires the split capability",
        VcsCapability::Undo => "Undo requires the undo capability",
        _ => "Action unavailable under the active capability profile",
    }
}

/// Whether `cap` is enabled in the active jj capability profile.
#[must_use]
pub fn supports(caps: Option<&CapabilitySet>, cap: VcsCapability) -> bool {
    caps.is_some_and(|caps| caps.supports_vcs(cap))
}

/// Short `@` lane title including the working-copy change id.
#[must_use]
pub fn active_lane_label(meta: &JjMeta) -> String {
    let short: String = meta.change_id.chars().take(8).collect();
    if short.is_empty() {
        "@".to_owned()
    } else {
        format!("@ {short}")
    }
}

/// Lanes derived from the jj working-copy change and local bookmarks (#129).
///
/// `@` is always first and active; every local bookmark maps to a named lane.
#[must_use]
pub fn lanes_from_meta(meta: &JjMeta) -> Vec<(String, String)> {
    let mut lanes = vec![("@".to_owned(), active_lane_label(meta))];
    for bookmark in meta
        .bookmark_view
        .local
        .iter()
        .chain(meta.bookmarks.iter().filter(|b| b.remote.is_none()))
    {
        if lanes
            .iter()
            .any(|(id, _)| id.as_str() == bookmark.name.as_str())
        {
            continue;
        }
        lanes.push((bookmark.name.clone(), bookmark.name.clone()));
    }
    lanes
}

/// Detect an existing `.jj/` workspace without ever creating one.
///
/// Returns `None` when there is no `.jj/` or no supported `jj` binary, so a plain Git
/// repository (or a machine without `jj`) keeps the standard Git Changes view.
pub fn open_jj(path: &Path) -> Result<Option<(JjBackend, Repo)>, String> {
    if find_jj_root(path).is_none() {
        return Ok(None);
    }
    let Ok(backend) = JjBackend::new() else {
        return Ok(None);
    };
    match block_on(backend.open(path)) {
        Ok(repo) => Ok(Some((backend, repo))),
        Err(err) => Err(err.to_string()),
    }
}

/// Apply jj's capability profile to both the shared [`changes::ChangesState`] and this view.
///
/// `StagingIndex`, `PartialStaging` and `Stash` are absent while `WorkingCopyChange`, `Bookmarks`,
/// `OpLog` and `Split` are present, so the UI reads flags rather than guessing a backend name.
pub fn apply_capabilities(state: &mut State) {
    let caps = CapabilitySet::vcs(VcsCapabilities::jj());
    state.changes.capabilities = Some(caps);
    state.jj_view.capabilities = Some(caps);
}

/// Section heading derived from capability flags (jj has no index to stage into).
#[must_use]
pub fn section_label(caps: Option<&CapabilitySet>) -> &'static str {
    match caps {
        Some(caps)
            if !caps.supports_vcs(VcsCapability::StagingIndex)
                && caps.supports_vcs(VcsCapability::WorkingCopyChange) =>
        {
            "Working copy (@)"
        }
        _ => "Unstaged",
    }
}

/// Whether the capability profile calls for the jj working-copy presentation.
#[must_use]
pub fn is_working_copy_change(caps: Option<&CapabilitySet>) -> bool {
    caps.is_some_and(|caps| {
        !caps.supports_vcs(VcsCapability::StagingIndex)
            && caps.supports_vcs(VcsCapability::WorkingCopyChange)
    })
}

/// Take freshly loaded jj metadata out of the event sink (no I/O in the frame loop).
pub fn drain_jj_meta(state: &mut State) {
    let pending = state
        .jj_meta
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(meta) = pending {
        if let Some(message) = &meta.last_action {
            state.pending_status = Some(message.clone());
        }
        state.jj_view.meta = meta;
        state.jj_view.last_error = None;
    }
}

pub fn record_error(state: &mut State, err: &str) {
    if state.jj_view.loaded {
        state.jj_view.last_error = Some(err.to_owned());
    }
}

/// Read `@` vs its parent and build both the shared snapshot and jj metadata.
///
/// Must be called off the frame loop (startup or a task thread).
pub fn load_jj(backend: &JjBackend, repo: &RepoId) -> Result<(RepoSnapshot, JjMeta), String> {
    block_on(load_jj_async(backend, repo))
}

async fn load_jj_async(
    backend: &JjBackend,
    repo: &RepoId,
) -> Result<(RepoSnapshot, JjMeta), String> {
    let wc = backend
        .change(repo, &ChangeId::new("@"))
        .await
        .map_err(|e| e.to_string())?;
    let parent = backend.change(repo, &ChangeId::new("@-")).await.ok();
    let diff = wc.diff.clone();
    let status = status_from_diff(&diff, &wc);
    let bookmarks = backend.bookmarks(repo).await.unwrap_or_default();
    let bookmark_view = BookmarkView::from_bookmarks(bookmarks.clone());
    let undo_entries = backend.undo_history(repo, 8).await.unwrap_or_default();
    let colocated = find_git_root(Path::new(repo.as_str())).is_some();
    let meta = JjMeta {
        change_id: wc.id.as_str().to_owned(),
        description: wc.description.clone(),
        parent_description: parent.map(|p| p.title).unwrap_or_else(|| "root".to_owned()),
        colocated,
        bookmarks,
        bookmark_view,
        undo_entries,
        last_action: None,
    };
    let snapshot = RepoSnapshot {
        status,
        staged_diff: Diff::default(),
        unstaged_diff: diff,
        sync: None,
        outgoing_commits: Vec::new(),
        outgoing_diff: Diff::default(),
        risk_report: hallmark_review::risk::RiskReport::default(),
        working_risk_report: hallmark_review::risk::RiskReport::default(),
        repo_state: RepoState::default(),
        verify_config: None,
        verify_store: VerificationStore::default(),
    };
    Ok((snapshot, meta))
}

/// Represent `@`'s diff as a single working-copy section in [`changes::ChangesState`].
///
/// The staged side is always empty: jj has no index, so there is no split to maintain.
fn status_from_diff(diff: &Diff, wc: &Change) -> Status {
    let mut entries: Vec<StatusEntry> = diff
        .files
        .iter()
        .map(|file| {
            let unstaged = if wc.has_conflicts || file.status == FileStatus::Conflicted {
                StageStatus::Unmerged
            } else {
                match file.status {
                    FileStatus::Added | FileStatus::Untracked | FileStatus::Copied => {
                        StageStatus::Added
                    }
                    FileStatus::Deleted => StageStatus::Deleted,
                    FileStatus::Renamed => StageStatus::Renamed,
                    _ => StageStatus::Modified,
                }
            };
            StatusEntry {
                path: file.path.clone(),
                staged: StageStatus::Unmodified,
                unstaged,
            }
        })
        .collect();
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Status {
        entries,
        head: Some("@".to_owned()),
        ..Status::default()
    }
}

/// Execute `action` on a task thread and return a single UI event.
#[must_use]
pub fn perform(
    backend: Option<&Arc<JjBackend>>,
    repo: Option<&RepoId>,
    meta_sink: &Arc<Mutex<Option<JjMeta>>>,
    action: JjAction,
) -> RepoEvent {
    let (Some(backend), Some(repo)) = (backend, repo) else {
        return RepoEvent::Error("No jj repository open".to_owned());
    };
    if matches!(action, JjAction::Assign { .. } | JjAction::Unassign { .. }) {
        return match action {
            JjAction::Assign {
                lane_id,
                lane_title,
                path,
                granularity,
                hunk_index,
                line_index,
            } => jj_assign(
                backend,
                repo,
                &lane_id,
                &lane_title,
                &path,
                granularity,
                hunk_index,
                line_index,
            ),
            JjAction::Unassign {
                path,
                key,
                granularity,
            } => jj_unassign(backend, repo, &path, key, granularity),
            _ => unreachable!("assignment actions handled above"),
        };
    }
    let result = match action {
        JjAction::Refresh => Ok(None),
        JjAction::SplitFile(path) => block_on(backend.split(
            repo,
            SplitRequest {
                selection: SplitSelection::Files(vec![path.clone()]),
                selected_message: Some(format!("Split {path} from working copy")),
                ..SplitRequest::default()
            },
        ))
        .map(|_| Some(format!("Split {path} into its own change")))
        .map_err(|e| e.to_string()),
        JjAction::SplitHunk(selection) => block_on(backend.split(
            repo,
            SplitRequest {
                selection: SplitSelection::Hunks(vec![selection.clone()]),
                selected_message: Some(format!(
                    "Split hunk in {} from working copy",
                    selection.path
                )),
                ..SplitRequest::default()
            },
        ))
        .map(|_| {
            Some(format!(
                "Split hunk in {} into its own change",
                selection.path
            ))
        })
        .map_err(|e| e.to_string()),
        JjAction::SplitLine(selection) => block_on(backend.split(
            repo,
            SplitRequest {
                selection: SplitSelection::Lines(vec![selection.clone()]),
                selected_message: Some(format!(
                    "Split line in {} from working copy",
                    selection.path
                )),
                ..SplitRequest::default()
            },
        ))
        .map(|_| {
            Some(format!(
                "Split line in {} into its own change",
                selection.path
            ))
        })
        .map_err(|e| e.to_string()),
        JjAction::RestoreFile(path) => block_on(backend.restore(repo, std::slice::from_ref(&path)))
            .map(|_| Some(format!("Restored {path} to its parent")))
            .map_err(|e| e.to_string()),
        JjAction::RestoreAll => block_on(backend.restore(repo, &[]))
            .map(|_| Some("Restored working copy to its parent".to_owned()))
            .map_err(|e| e.to_string()),
        JjAction::UndoLast => block_on(backend.undo(repo, None))
            .map(|op| Some(format!("Undid: {}", op.description)))
            .map_err(|e| e.to_string()),
        JjAction::RestoreToOperation(op) => block_on(backend.restore_to_operation(repo, &op))
            .map(|operation| Some(format!("Restored to: {}", operation.description)))
            .map_err(|e| e.to_string()),
        JjAction::Squash(paths) => block_on(backend.squash(
            repo,
            SquashRequest {
                from: Some("@".to_owned()),
                paths,
                ..SquashRequest::default()
            },
        ))
        .map(|change| Some(format!("Squashed @ into {}", change.id.as_str())))
        .map_err(|e| e.to_string()),
        JjAction::Absorb(paths) => block_on(backend.absorb(
            repo,
            AbsorbRequest {
                paths,
                ..AbsorbRequest::default()
            },
        ))
        .map(|changes| {
            Some(format!(
                "Absorbed @ into {} ancestor change(s)",
                changes.len()
            ))
        })
        .map_err(|e| e.to_string()),
        JjAction::CreateBookmark => create_bookmark_at_working_copy(backend, repo).map(Some),
        JjAction::MoveBookmark(name) => block_on(backend.move_bookmark(repo, &name, "@"))
            .map(|_| Some(format!("Moved bookmark '{name}' to @")))
            .map_err(|e| e.to_string()),
        JjAction::Assign { .. } | JjAction::Unassign { .. } => {
            unreachable!("assignment actions return before the general dispatch")
        }
    };
    match result {
        Ok(last_action) => match load_jj(backend, repo) {
            Ok((snapshot, mut meta)) => {
                meta.last_action = last_action;
                *meta_sink.lock().unwrap_or_else(|e| e.into_inner()) = Some(meta);
                RepoEvent::Loaded(Box::new(snapshot))
            }
            Err(err) => RepoEvent::Error(err),
        },
        Err(err) => RepoEvent::Error(err),
    }
}

fn jj_root(repo: &RepoId) -> Result<PathBuf, String> {
    find_jj_root(Path::new(repo.as_str()))
        .and_then(|root| std::fs::canonicalize(root).ok())
        .ok_or_else(|| "jj workspace root unavailable".to_owned())
}

fn jj_conflict_explanations(backend: &JjBackend, repo: &RepoId) -> Vec<String> {
    block_on(backend.conflicts(repo, &ChangeId::new("working-copy")))
        .unwrap_or_default()
        .into_iter()
        .map(|conflict| {
            format!(
                "Conflict in {} ({:?}): resolve before assignment",
                conflict.path, conflict.status
            )
        })
        .collect()
}

/// Assign a file, hunk or line to a lane via `jj split` (#119).
///
/// jj has no staging index: the selected work is split into its own change while the working
/// tree bytes stay byte-for-byte identical.
#[allow(clippy::too_many_arguments)]
fn jj_assign(
    backend: &JjBackend,
    repo: &RepoId,
    lane_id: &str,
    lane_title: &str,
    path: &str,
    granularity: AssignmentGranularity,
    hunk_index: Option<usize>,
    line_index: Option<usize>,
) -> RepoEvent {
    let caps = backend.capabilities();
    if caps.supports_vcs(VcsCapability::StagingIndex)
        || caps.supports_vcs(VcsCapability::PartialStaging)
        || !caps.supports_vcs(VcsCapability::WorkingCopyChange)
        || !caps.supports_vcs(VcsCapability::Split)
    {
        return RepoEvent::Error(
            "assignment requires jj working-copy split capabilities; no Git index is assumed"
                .to_owned(),
        );
    }
    let root = match jj_root(repo) {
        Ok(root) => root,
        Err(err) => return RepoEvent::Error(err),
    };
    let before = match working_tree_bytes(&root, path) {
        Ok(bytes) => bytes,
        Err(err) => return RepoEvent::Error(err),
    };
    let conflicts = jj_conflict_explanations(backend, repo);
    if !conflicts.is_empty() {
        return RepoEvent::Conflicts(conflicts);
    }
    let label = assignment_label(path, granularity, hunk_index, line_index);
    let selection = match granularity {
        AssignmentGranularity::File => SplitSelection::Files(vec![path.to_owned()]),
        AssignmentGranularity::Hunk => SplitSelection::Hunks(vec![HunkSelection {
            path: path.to_owned(),
            hunk_index: hunk_index.unwrap_or(0),
            line_indices: None,
        }]),
        AssignmentGranularity::Line => SplitSelection::Lines(vec![HunkSelection {
            path: path.to_owned(),
            hunk_index: hunk_index.unwrap_or(0),
            line_indices: line_index.map(|index| vec![index]),
        }]),
    };
    let request = SplitRequest {
        rev: None,
        selection,
        selected_message: Some(format!("Assign {label} to lane {lane_title}")),
        remaining_message: Some("Unassigned working copy".to_owned()),
    };
    if let Err(err) = block_on(backend.split(repo, request)) {
        let conflicts = jj_conflict_explanations(backend, repo);
        return if conflicts.is_empty() {
            RepoEvent::Error(format!("{err}; working-tree bytes were preserved"))
        } else {
            RepoEvent::Conflicts(conflicts)
        };
    }
    if working_tree_bytes(&root, path).ok().flatten() != before {
        let _ = block_on(backend.undo(repo, None));
        return RepoEvent::Error(format!(
            "jj split changed working-tree bytes for {path}; undone to preserve work"
        ));
    }
    RepoEvent::Assigned(AssignmentRecord::new(
        lane_id,
        lane_title,
        path,
        granularity,
        hunk_index,
        line_index,
        None,
        AssignmentBackend::JjSplit,
    ))
}

/// Reverse a jj lane assignment via `jj restore` (whole file) or op-log undo (hunk/line).
fn jj_unassign(
    backend: &JjBackend,
    repo: &RepoId,
    path: &str,
    key: Option<String>,
    granularity: AssignmentGranularity,
) -> RepoEvent {
    let root = match jj_root(repo) {
        Ok(root) => root,
        Err(err) => return RepoEvent::Error(err),
    };
    let before = match working_tree_bytes(&root, path) {
        Ok(bytes) => bytes,
        Err(err) => return RepoEvent::Error(err),
    };
    let result = match granularity {
        AssignmentGranularity::File => {
            block_on(backend.restore(repo, &[path.to_owned()])).map(|_| ())
        }
        AssignmentGranularity::Hunk | AssignmentGranularity::Line => {
            block_on(backend.undo(repo, None)).map(|_| ())
        }
    };
    if let Err(err) = result {
        let conflicts = jj_conflict_explanations(backend, repo);
        return if conflicts.is_empty() {
            RepoEvent::Error(format!("{err}; working-tree bytes were preserved"))
        } else {
            RepoEvent::Conflicts(conflicts)
        };
    }
    if working_tree_bytes(&root, path).ok().flatten() != before {
        return RepoEvent::Error(format!(
            "unassignment of {path} changed working-tree bytes; refusing to lose work"
        ));
    }
    RepoEvent::Unassigned {
        path: path.to_owned(),
        key,
    }
}

fn create_bookmark_at_working_copy(backend: &JjBackend, repo: &RepoId) -> Result<String, String> {
    let wc = block_on(backend.change(repo, &ChangeId::new("@"))).map_err(|e| e.to_string())?;
    let short: String = wc.id.as_str().chars().take(8).collect();
    let name = if short.is_empty() {
        "hallmark-wc".to_owned()
    } else {
        format!("hallmark-{short}")
    };
    let bookmarks = block_on(backend.bookmarks(repo)).unwrap_or_default();
    let exists = bookmarks
        .iter()
        .any(|b| b.name == name && b.remote.is_none());
    if exists {
        block_on(backend.move_bookmark(repo, &name, "@"))
            .map(|_| format!("Moved bookmark '{name}' to @"))
            .map_err(|e| e.to_string())
    } else {
        block_on(backend.create_bookmark(repo, &name, Some("@")))
            .map(|_| format!("Created bookmark '{name}' at @"))
            .map_err(|e| e.to_string())
    }
}

/// UI handlers for capability-adapted Changes commands in a jj workspace.
pub fn handle_changes_command(s: &mut State, tx: &mut Tx, id: CommandId) {
    match id {
        "changes.next_file" => changes::next_file(s, tx),
        "changes.previous_file" => changes::previous_file(s, tx),
        "changes.unstaged_section" => {
            s.changes.select_section(ChangeSection::Unstaged);
            changes::sync_view(s);
            s.set_status("Working copy (@) vs parent");
        }
        "changes.stage_file" => split_file(s, tx),
        "changes.stage_hunk" => split_hunk(s, tx),
        "changes.stage_line" => split_line(s, tx),
        "changes.discard_file" => restore_file(s, tx),
        "changes.confirm_discard" => confirm_restore(s, tx),
        "changes.cancel_discard" => cancel_restore(s, tx),
        "changes.undo_discard" => undo_last(s, tx),
        "changes.load_large_file" => changes::load_large_file(s, tx),
        "changes.staged_section"
        | "changes.unstage_file"
        | "changes.unstage_hunk"
        | "changes.unstage_line"
        | "changes.stage_all" => {
            let caps = s.jj_view.capabilities.or(s.changes.capabilities);
            let detail = if supports(caps.as_ref(), VcsCapability::Split) {
                "use split, restore, squash or absorb instead"
            } else {
                capability_explanation(VcsCapability::StagingIndex)
            };
            s.set_status(format!(
                "jj has no staging area — edits are snapshotted into @; {detail}"
            ));
        }
        _ => {}
    }
}

fn selected_path(s: &State) -> Option<String> {
    s.changes
        .selected_entry()
        .filter(|e| e.section == ChangeSection::Unstaged)
        .map(|e| e.path.clone())
}

fn gate(s: &mut State, cap: VcsCapability) -> bool {
    if supports(
        s.jj_view
            .capabilities
            .as_ref()
            .or(s.changes.capabilities.as_ref()),
        cap,
    ) {
        true
    } else {
        s.set_status(capability_explanation(cap));
        false
    }
}

pub fn split_file(s: &mut State, _: &mut Tx) {
    if !gate(s, VcsCapability::Split) {
        return;
    }
    let Some(path) = selected_path(s) else {
        s.set_status("Select a file in @ to split".to_owned());
        return;
    };
    s.jj_view.pending_restore = None;
    s.pending_status = Some(format!("Split {path} into its own change"));
    s.dispatch_jj(JjAction::SplitFile(path));
}

pub fn split_hunk(s: &mut State, _: &mut Tx) {
    if !gate(s, VcsCapability::Split) {
        return;
    }
    let Some(selection) = s.changes.hunk_selection(s, true) else {
        s.set_status("Select a file with diff hunks to split".to_owned());
        return;
    };
    s.jj_view.pending_restore = None;
    s.pending_status = Some(format!(
        "Split hunk in {} into its own change",
        selection.path
    ));
    s.dispatch_jj(JjAction::SplitHunk(selection));
}

pub fn split_line(s: &mut State, _: &mut Tx) {
    if !gate(s, VcsCapability::Split) {
        return;
    }
    let Some(selection) = s.changes.hunk_selection(s, false) else {
        s.set_status("Select a diff line to split into its own change".to_owned());
        return;
    };
    s.jj_view.pending_restore = None;
    s.pending_status = Some(format!(
        "Split line in {} into its own change",
        selection.path
    ));
    s.dispatch_jj(JjAction::SplitLine(selection));
}

pub fn restore_file(s: &mut State, _: &mut Tx) {
    if !gate(s, VcsCapability::WorkingCopyChange) {
        return;
    }
    let Some(path) = selected_path(s) else {
        s.set_status("Select a file in @ to restore".to_owned());
        return;
    };
    if s.jj_view.pending_restore.as_deref() == Some(path.as_str()) {
        s.jj_view.pending_restore = None;
        s.pending_status = Some(format!("Restored {path} to its parent"));
        s.dispatch_jj(JjAction::RestoreFile(path));
    } else {
        s.jj_view.pending_restore = Some(path.clone());
        s.set_status(format!(
            "Confirm restore {path} to parent (alt+y to confirm, alt+n to cancel)"
        ));
    }
}

pub fn confirm_restore(s: &mut State, _: &mut Tx) {
    if let Some(path) = s.jj_view.pending_restore.take() {
        s.pending_status = Some(format!("Restored {path} to its parent"));
        s.dispatch_jj(JjAction::RestoreFile(path));
    }
}

pub fn cancel_restore(s: &mut State, _: &mut Tx) {
    if s.jj_view.pending_restore.take().is_some() {
        s.set_status("Restore cancelled".to_owned());
    }
}

pub fn restore_all(s: &mut State, _: &mut Tx) {
    if !gate(s, VcsCapability::WorkingCopyChange) {
        return;
    }
    s.jj_view.pending_restore = None;
    s.pending_status = Some("Restored working copy to its parent".to_owned());
    s.dispatch_jj(JjAction::RestoreAll);
}

pub fn undo_last(s: &mut State, _: &mut Tx) {
    s.jj_view.pending_restore = None;
    if !supports(
        s.jj_view
            .capabilities
            .as_ref()
            .or(s.changes.capabilities.as_ref()),
        VcsCapability::Undo,
    ) {
        s.set_status(capability_explanation(VcsCapability::Undo));
        return;
    }
    s.pending_status = Some("Undoing last jj operation".to_owned());
    s.dispatch_jj(JjAction::UndoLast);
}

/// Undoes one specific [`UndoEntry`] by restoring its parent operation (#129).
///
/// The parent operation is the repository state immediately before `entry` ran, so
/// `restore_to_operation` removes only that operation and everything recorded after it.
pub fn undo_entry(s: &mut State, entry: &UndoEntry) {
    if !supports(
        s.jj_view
            .capabilities
            .as_ref()
            .or(s.changes.capabilities.as_ref()),
        VcsCapability::OpLog,
    ) {
        s.set_status(capability_explanation(VcsCapability::OpLog));
        return;
    }
    if !entry.restorable {
        s.set_status("jj root operation cannot be restored".to_owned());
        return;
    }
    let Some(parent) = entry.operation.parents.first().cloned() else {
        s.set_status("This jj operation has no parent to restore".to_owned());
        return;
    };
    s.jj_view.pending_restore = None;
    let message = entry.menu_label();
    s.pending_status = Some(message.clone());
    s.set_status(message);
    s.dispatch_jj(JjAction::RestoreToOperation(parent));
}

/// Undoes the most recent restorable entry from the jj operation log (#129).
pub fn undo_latest_entry(s: &mut State, tx: &mut Tx) {
    let Some(entry) = s
        .jj_view
        .meta
        .undo_entries
        .iter()
        .find(|entry| entry.restorable && !entry.operation.parents.is_empty())
        .cloned()
    else {
        undo_last(s, tx);
        return;
    };
    undo_entry(s, &entry);
}

pub fn squash_at_working_copy(s: &mut State, _: &mut Tx) {
    if !supports(
        s.jj_view
            .capabilities
            .as_ref()
            .or(s.changes.capabilities.as_ref()),
        VcsCapability::Squash,
    ) {
        s.set_status(capability_explanation(VcsCapability::Squash));
        return;
    }
    s.jj_view.pending_restore = None;
    let message = "Squashed working copy @ into its parent".to_owned();
    s.pending_status = Some(message.clone());
    s.set_status(message);
    s.dispatch_jj(JjAction::Squash(Vec::new()));
}

pub fn absorb_at_working_copy(s: &mut State, _: &mut Tx) {
    if !supports(
        s.jj_view
            .capabilities
            .as_ref()
            .or(s.changes.capabilities.as_ref()),
        VcsCapability::Absorb,
    ) {
        s.set_status(capability_explanation(VcsCapability::Absorb));
        return;
    }
    s.jj_view.pending_restore = None;
    let message = "Absorbed working copy @ into ancestor changes".to_owned();
    s.pending_status = Some(message.clone());
    s.set_status(message);
    s.dispatch_jj(JjAction::Absorb(Vec::new()));
}

pub fn bookmark_at_working_copy(s: &mut State, _: &mut Tx) {
    if !supports(
        s.jj_view
            .capabilities
            .as_ref()
            .or(s.changes.capabilities.as_ref()),
        VcsCapability::Bookmarks,
    ) {
        s.set_status(capability_explanation(VcsCapability::Bookmarks));
        return;
    }
    s.pending_status = Some("Creating jj bookmark at @".to_owned());
    s.dispatch_jj(JjAction::CreateBookmark);
}

pub fn toggle_snapshot_help(s: &mut State, _: &mut Tx) {
    s.jj_view.show_help = !s.jj_view.show_help;
    s.set_status(if s.jj_view.show_help {
        "Auto-snapshot help shown"
    } else {
        "Auto-snapshot help hidden"
    });
}

pub fn on_select_row(s: &mut State, entry_index: usize) {
    s.changes.select_index(entry_index);
    changes::sync_view(s);
    if let Some(entry) = s.changes.selected_entry() {
        s.set_status(format!("{}: {}", entry.status_label(), entry.path));
    }
}

/// Renders the jj working-copy view: plain auto-snapshot notice, capability-adapted file list,
/// stage-like split/restore actions, bookmarks and op-log undo, plus the shared diff pane.
pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    let p = s.theme.paint();
    let caps = s.jj_view.capabilities.or(s.changes.capabilities);
    let section = section_label(caps.as_ref());
    let notice = "jj automatically snapshots your working tree into @ — there is no staging area";

    let button = |key: &'static str, label: &'static str, run: fn(&mut State, &mut Tx)| -> El {
        theme::focus_ring(
            row()
                .key(key)
                .role("button")
                .label(label)
                .h(22.0)
                .px(space::S2)
                .center_y()
                .radius(p.radius_sm)
                .fill(p.control)
                .border(1.0, p.card_border)
                .child(text(label).font(type_::MONO_CAPTION).color(p.text))
                .on_press(run),
            &p,
        )
    };

    let snapshot_banner = row()
        .key("jj-auto-snapshot-notice")
        .role("note")
        .label("Automatic working-copy snapshot explanation")
        .w_full()
        .h(32.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.accent_subtle)
        .border(1.0, p.accent_selection_border)
        .child(
            text(notice)
                .key("jj-snapshot-notice-text")
                .font(type_::MONO_CAPTION)
                .color(p.text)
                .truncate_fade(),
        )
        .child(el().grow(1.0).min_w(0.0))
        .child(button("jj-help-toggle", "?", toggle_snapshot_help));

    let mut body = col()
        .key("jj-view")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(snapshot_banner);

    if s.jj_view.show_help {
        body = body.child(
            col()
                .key("jj-snapshot-help")
                .role("region")
                .label("How jj snapshots, splits and restores changes")
                .w_full()
                .padding(space::S2)
                .gap(space::S1)
                .fill(p.card)
                .border(1.0, p.separator)
                .child(
                    text("jj snapshots every file edit into the working-copy change (@) automatically. @ is shown against its parent; there is no staging index or staged section.")
                        .key("jj-help-snapshot")
                        .font(type_::MONO_CAPTION)
                        .color(p.text),
                )
                .child(
                    text("To set aside part of @, split the selected file, hunk or line into its own change — the rest stays in @. Restore returns a file to its parent; the operation log undoes almost any action.")
                        .key("jj-help-split")
                        .font(type_::MONO_CAPTION)
                        .color(p.text_secondary),
                )
                .child(
                    text("Bookmarks replace Git branches. Hallmark never creates .jj/ without your consent.")
                        .key("jj-help-bookmarks")
                        .font(type_::MONO_CAPTION)
                        .color(p.text_secondary),
                ),
        );
    }

    let file_count = visible_entry_count(s);
    let change_id: String = s.jj_view.meta.change_id.chars().take(8).collect();
    let summary = if change_id.is_empty() {
        format!("@ · {file_count} file(s)")
    } else {
        format!("@ {change_id} · {file_count} file(s)")
    };
    let controls = row()
        .key("jj-controls")
        .role("toolbar")
        .label("Working-copy actions")
        .w_full()
        .h(28.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.separator)
        .child(button("jj-split-file", "Split file", split_file))
        .child(button("jj-split-hunk", "Split hunk", split_hunk))
        .child(button("jj-split-line", "Split line", split_line))
        .child(button("jj-restore-file", "Restore", restore_file))
        .child(button(
            "jj-bookmark-button",
            "Bookmark @",
            bookmark_at_working_copy,
        ))
        .child(button("jj-undo-button", "Undo", undo_last))
        .child(el().grow(1.0))
        .child(
            text(summary)
                .key("jj-change-summary")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );

    let bookmark_text = if s.jj_view.meta.bookmark_view.local.is_empty() {
        "Bookmarks: none".to_owned()
    } else {
        let names: Vec<&str> = s
            .jj_view
            .meta
            .bookmark_view
            .local
            .iter()
            .map(|b| b.name.as_str())
            .collect();
        format!("Bookmarks: {}", names.join(", "))
    };
    let undo_text = match s.jj_view.meta.undo_entries.first() {
        Some(entry) => entry.menu_label(),
        None => "Operation log: empty".to_owned(),
    };
    let ledger = row()
        .key("jj-ledger")
        .role("status")
        .label("jj bookmarks and operation log")
        .w_full()
        .h(22.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.card)
        .border(1.0, p.separator)
        .child(
            text(bookmark_text)
                .key("jj-bookmarks")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary)
                .truncate_fade(),
        )
        .child(el().grow(1.0).min_w(0.0))
        .child(
            text(undo_text)
                .key("jj-undo-entry")
                .font(type_::MONO_CAPTION)
                .color(p.accent)
                .truncate_fade(),
        );

    let section_header = row()
        .key("jj-section-working-copy")
        .role("row")
        .label(format!("{section} ({file_count} file(s))"))
        .h(changes::LIST_ROW_HEIGHT)
        .w_full()
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.control)
        .border(1.0, p.separator)
        .child(
            text(section)
                .key("jj-section-label")
                .font(type_::LABEL)
                .color(p.text),
        )
        .child(
            text(format!("{file_count} file(s)"))
                .font(type_::MONO_CAPTION)
                .color(p.accent),
        );

    let list = col()
        .key("jj-file-list")
        .role("listbox")
        .label("Working-copy files")
        .w_full()
        .h(196.0)
        .scroll(ScrollSpec::default())
        .child(
            col()
                .key("jj-file-rows")
                .w_full()
                .growth(GrowthSpec::default())
                .virtual_rows(
                    file_count,
                    changes::LIST_ROW_HEIGHT,
                    |_s: &State, i| Cow::Owned(format!("jj-row-{i}")),
                    |s: &State, i| render_file_row(s, i),
                ),
        );

    let notice_text = s
        .jj_view
        .last_error
        .clone()
        .or_else(|| s.changes.active_notice().map(str::to_owned))
        .or_else(|| {
            s.changes.selected_entry().map(|e| {
                format!(
                    "{} {} (+{} -{})",
                    e.status_label(),
                    e.path,
                    e.additions,
                    e.deletions
                )
            })
        })
        .unwrap_or_else(|| "Working copy @ matches its parent — no changes".to_owned());
    let notice_color = if s.jj_view.last_error.is_some() || s.changes.active_notice().is_some() {
        p.warning
    } else {
        p.text_secondary
    };
    let hint = if s.jj_view.pending_restore.is_some() {
        "Confirm: alt+y / alt+n"
    } else {
        "alt+s split file · alt+h split hunk · alt+l split line · alt+d restore · alt+z undo"
    };
    let notice_row = row()
        .key("jj-notice")
        .w_full()
        .h(22.0)
        .px(space::S2)
        .items_center()
        .fill(p.card)
        .border(1.0, p.separator)
        .child(
            text(notice_text.as_str())
                .key("jj-notice-text")
                .font(type_::MONO_CAPTION)
                .color(notice_color)
                .truncate_fade(),
        )
        .child(el().grow(1.0).min_w(0.0))
        .child(text(hint).font(type_::MONO_CAPTION).color(p.accent));

    body = body
        .child(controls)
        .child(ledger)
        .child(section_header)
        .child(list)
        .child(notice_row)
        .child(diff_view::view(s, cx));
    body
}

fn visible_entry_count(s: &State) -> usize {
    s.changes
        .entries
        .iter()
        .filter(|e| e.section == ChangeSection::Unstaged)
        .count()
}

fn visible_entry(s: &State, row_index: usize) -> Option<usize> {
    s.changes
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.section == ChangeSection::Unstaged)
        .nth(row_index)
        .map(|(index, _)| index)
}

fn render_file_row(s: &State, row_index: usize) -> El {
    let p = s.theme.paint();
    let Some(entry_index) = visible_entry(s, row_index) else {
        return row().h(changes::LIST_ROW_HEIGHT);
    };
    let Some(entry) = s.changes.entries.get(entry_index) else {
        return row().h(changes::LIST_ROW_HEIGHT);
    };
    let selected = s.changes.selected == entry_index;
    let badge_color = match entry.status {
        FileStatus::Added | FileStatus::Copied => p.success,
        FileStatus::Deleted | FileStatus::Conflicted => p.danger,
        FileStatus::Renamed | FileStatus::Untracked => p.warning,
        _ => p.accent,
    };
    let mut r = theme::focus_ring(
        row()
            .role("option")
            .label(format!("{} {}", entry.status_label(), entry.path))
            .checked(selected)
            .h(changes::LIST_ROW_HEIGHT)
            .w_full()
            .px(space::S2)
            .gap(space::S2)
            .items_center()
            .fill(if selected {
                p.accent_selection_bg
            } else {
                Color::TRANSPARENT
            })
            .border(
                1.0,
                if selected {
                    p.accent_selection_border
                } else {
                    Color::TRANSPARENT
                },
            )
            .on_press(move |st: &mut State, _: &mut Tx| on_select_row(st, entry_index))
            .child(
                text(entry.status_label())
                    .key(format!("jj-status-{entry_index}"))
                    .font(type_::MONO_CAPTION)
                    .color(badge_color),
            )
            .child(
                text(entry.path.as_str())
                    .key(format!("jj-file-{entry_index}"))
                    .font(type_::BODY)
                    .color(p.text)
                    .truncate_fade(),
            ),
        &p,
    );
    if entry.binary {
        r = r.child(text("binary").font(type_::MONO_CAPTION).color(p.warning));
    }
    r.child(el().grow(1.0)).child(
        text(format!("+{} -{}", entry.additions, entry.deletions))
            .font(type_::MONO_CAPTION)
            .color(p.text_secondary),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_core::{DiffLine, LineKind, LineRange};

    fn sample_diff() -> Diff {
        Diff {
            files: vec![hallmark_core::FileDiff {
                path: "a.txt".to_owned(),
                status: FileStatus::Modified,
                old_mode: None,
                new_mode: None,
                rename: None,
                binary: None,
                hunks: vec![hallmark_core::Hunk {
                    old_range: LineRange::new(1, 1),
                    new_range: LineRange::new(1, 1),
                    header: None,
                    lines: vec![
                        DiffLine {
                            kind: LineKind::Removed,
                            text: "one".to_owned(),
                            old_line: Some(1),
                            new_line: None,
                        },
                        DiffLine {
                            kind: LineKind::Added,
                            text: "ONE".to_owned(),
                            old_line: None,
                            new_line: Some(1),
                        },
                    ],
                }],
                mode_change_only: false,
            }],
            truncated: false,
        }
    }

    #[test]
    fn status_from_diff_populates_only_the_working_copy_side() {
        let diff = sample_diff();
        let wc = Change {
            id: ChangeId::new("abc123"),
            commit_id: None,
            parents: Vec::new(),
            kind: hallmark_core::ChangeKind::WorkingCopy,
            status: hallmark_core::ChangeStatus::Modified,
            title: String::new(),
            description: String::new(),
            author: None,
            timestamp: None,
            bookmarks: Vec::new(),
            branches: Vec::new(),
            diff: diff.clone(),
            is_working_copy: true,
            has_conflicts: false,
        };
        let status = status_from_diff(&diff, &wc);
        assert_eq!(status.entries.len(), 1);
        assert_eq!(status.entries[0].path, "a.txt");
        assert_eq!(status.entries[0].staged, StageStatus::Unmodified);
        assert_eq!(status.entries[0].unstaged, StageStatus::Modified);
        assert_eq!(status.head.as_deref(), Some("@"));
    }

    #[test]
    fn capability_profile_selects_working_copy_section() {
        let jj = CapabilitySet::vcs(VcsCapabilities::jj());
        assert!(is_working_copy_change(Some(&jj)));
        assert_eq!(section_label(Some(&jj)), "Working copy (@)");
        assert!(!jj.supports_vcs(VcsCapability::StagingIndex));
        assert!(!jj.supports_vcs(VcsCapability::PartialStaging));

        let git = CapabilitySet::vcs(VcsCapabilities::git());
        assert!(!is_working_copy_change(Some(&git)));
        assert_eq!(section_label(Some(&git)), "Unstaged");
        assert_eq!(section_label(None), "Unstaged");
    }

    #[test]
    fn jj_capabilities_enable_history_editing_and_bookmarks_without_index() {
        let jj = CapabilitySet::vcs(VcsCapabilities::jj());
        for cap in [
            VcsCapability::WorkingCopyChange,
            VcsCapability::Bookmarks,
            VcsCapability::OpLog,
            VcsCapability::Split,
            VcsCapability::Squash,
            VcsCapability::Absorb,
            VcsCapability::Undo,
        ] {
            assert!(supports(Some(&jj), cap), "jj should support {cap}");
        }
        for cap in [
            VcsCapability::StagingIndex,
            VcsCapability::PartialStaging,
            VcsCapability::Stash,
            VcsCapability::Branches,
        ] {
            assert!(!supports(Some(&jj), cap), "jj must not expose {cap}");
        }
        assert!(NO_STAGING_EXPLANATION.contains("no staging area"));
        assert!(capability_explanation(VcsCapability::StagingIndex).contains("split"));
    }

    #[test]
    fn jj_lanes_map_working_copy_and_local_bookmarks() {
        let mut meta = JjMeta {
            change_id: "abcdef1234567890".to_owned(),
            description: "working copy: two files".to_owned(),
            ..JjMeta::default()
        };
        assert_eq!(active_lane_label(&meta), "@ abcdef12");
        assert_eq!(
            lanes_from_meta(&meta),
            vec![("@".to_owned(), "@ abcdef12".to_owned())]
        );

        meta.bookmarks = vec![
            hallmark_core::Bookmark {
                name: "feature".to_owned(),
                target: Some(hallmark_core::CommitId::new("111122223333")),
                remote: None,
                is_tracked: false,
            },
            hallmark_core::Bookmark {
                name: "origin/main".to_owned(),
                target: None,
                remote: Some("origin".to_owned()),
                is_tracked: true,
            },
        ];
        meta.bookmark_view = BookmarkView::from_bookmarks(meta.bookmarks.clone());
        let lanes = lanes_from_meta(&meta);
        assert_eq!(
            lanes,
            vec![
                ("@".to_owned(), "@ abcdef12".to_owned()),
                ("feature".to_owned(), "feature".to_owned()),
            ]
        );
    }
}

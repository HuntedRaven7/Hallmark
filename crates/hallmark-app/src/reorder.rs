//! Drag-and-drop history rewrite (#59) and cherry-pick (#60) UI state and views.
//!
//! Commit rows in the History view carry a typed [`CommitDrag`] payload. Dropping one onto
//! a neighbouring commit previews a reorder or squash; dropping one onto a branch or commit
//! in the cherry-pick target strip previews an ordered cherry-pick. Every gesture has a
//! keyboard equivalent, and no preview writes to the repository until confirmed.
//!
//! Backend work runs off the UI thread through [`crate::State::dispatch_reorder`] and arrives
//! as a [`ReorderEvent`]; a frame only reads state.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hallmark_core::{Conflict, ConflictResolution, RepoId};
use hallmark_git::process::block_on;
use hallmark_git::{
    CherryPickOutcome, CherryPickPreview, CommitInfo, DetachSpec, EmptyCommitPolicy,
    PublishedApproval, RewriteKind, RewriteOutcome, RewritePreview,
};
use rune::tok::{space, type_};
use rune::{Chord, ChordKey, ChordMod, DragPayload, El, Tx, col, el, row, text};

use crate::State;
use crate::command::Command;
use crate::shell::{ViewId, set_view};
use crate::theme::{self, PaintTokens};

/// What happens when a commit row is dropped onto another commit row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DragMode {
    #[default]
    Reorder,
    Squash,
}

impl DragMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Reorder => "Reorder",
            Self::Squash => "Squash",
        }
    }
}

/// Typed payload carried by a dragged commit row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitDrag {
    pub oid: String,
    /// Index into [`ReorderState::commits`] (newest first).
    pub index: usize,
    /// Ordered OIDs to apply when dropped on a cherry-pick target.
    pub selection: Vec<String>,
}

/// `+`/`−` line counts and changed paths of one commit, read off-thread (#122).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitStats {
    pub insertions: u64,
    pub deletions: u64,
    pub files: Vec<String>,
}

/// Commit-card rubbing action from the lane board (#122).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommitCardAction {
    EditMessage {
        short_id: String,
        message: String,
    },
    UncommitFile {
        short_id: String,
        path: String,
    },
    UndoCommit {
        short_id: String,
    },
    Split {
        short_id: String,
    },
    SquashWithPrevious {
        short_id: String,
    },
    /// `delta` is in lane-board display order (`-1` = up / older, `+1` = down / newer).
    Move {
        short_id: String,
        delta: isize,
    },
    /// Move a commit onto another lane card (displayed as a reorder in the shared rail).
    MoveToLane {
        short_id: String,
        lane_index: usize,
    },
}

/// Off-thread history rewrite request.
#[derive(Clone, Debug)]
pub enum ReorderAction {
    RefreshHistory,
    PreviewReorder {
        from: usize,
        to: usize,
    },
    PreviewSquash {
        source: String,
        target: String,
    },
    ContinueRewrite,
    AbortRewrite,
    UndoRewrite,
    ResolveConflict {
        path: String,
        resolution: ConflictResolution,
    },
    PreviewCherryPick {
        commits: Vec<String>,
        onto: String,
    },
    /// Preview absorbing an uncommitted selection into a commit and restacking above (#120).
    PreviewAbsorb(hallmark_git::rebase_ops::AbsorbRequest),
}

/// Result of an off-thread history rewrite request, drained on the UI thread.
#[derive(Clone, Debug)]
pub enum ReorderEvent {
    History {
        commits: Vec<CommitInfo>,
        branches: Vec<String>,
        /// `+`/`−` line stats and changed paths keyed by short id (#122).
        stats: BTreeMap<String, CommitStats>,
    },
    RewritePreview(RewritePreview),
    CherryPickPreview(CherryPickPreview),
    Applied(String),
    Conflict {
        description: String,
        conflicts: Vec<Conflict>,
    },
    Error(String),
}

/// UI state of the history rewrite and cherry-pick features.
#[derive(Clone, Debug, Default)]
pub struct ReorderState {
    /// Linear first-parent chain of `HEAD`, newest first.
    pub commits: Vec<CommitInfo>,
    /// Local branch names usable as cherry-pick targets.
    pub branches: Vec<String>,
    pub mode: DragMode,
    /// Row currently showing a drop highlight (index into `commits`).
    pub drop_hover: Option<usize>,
    /// Preview shown in the confirmation dialog before applying a rewrite.
    pub rewrite_preview: Option<RewritePreview>,
    /// Preview shown in the confirmation dialog before applying a cherry-pick.
    pub cherry_preview: Option<CherryPickPreview>,
    /// Multi-commit selection for cherry-pick (ordered by selection position).
    pub selected_commits: Vec<String>,
    /// Index into `branches` used by keyboard cherry-pick commands.
    pub target_branch: usize,
    /// Explicit user confirmation for rewriting published commits.
    pub published_confirmed: bool,
    /// Conflicts from an in-progress rebase or cherry-pick, for the resolver.
    pub conflicts: Vec<Conflict>,
    /// In-progress operation description.
    pub in_progress: Option<String>,
    pub empty_policy: EmptyCommitPolicy,
    pub last_error: Option<String>,
    /// `+`/`−` stats per commit short id for expanded commit cards (#122).
    pub commit_stats: BTreeMap<String, CommitStats>,
    /// Message supplied to `GIT_EDITOR` when applying a reword preview (#122).
    pub pending_squash_message: Option<String>,
}

impl ReorderState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Index into [`Self::commits`] for an OID, if present in the linear chain.
    #[must_use]
    pub fn index_of(&self, oid: &str) -> Option<usize> {
        self.commits.iter().position(|c| c.oid == oid)
    }

    /// Selected branch for cherry-pick, if any.
    #[must_use]
    pub fn current_target(&self) -> Option<&str> {
        self.branches.get(self.target_branch).map(String::as_str)
    }

    /// Toggle `oid` in the ordered multi-commit cherry-pick selection.
    pub fn toggle_selection(&mut self, oid: &str) {
        if let Some(pos) = self.selected_commits.iter().position(|c| c == oid) {
            self.selected_commits.remove(pos);
        } else {
            self.selected_commits.push(oid.to_owned());
        }
    }

    /// Commit OIDs selected for cherry-pick, or `fallback` when none are selected.
    #[must_use]
    pub fn cherry_selection(&self, fallback: &str) -> Vec<String> {
        if self.selected_commits.is_empty() {
            vec![fallback.to_owned()]
        } else {
            self.selected_commits.clone()
        }
    }

    /// Clear transient preview and conflict state after a successful operation.
    pub fn clear_operation(&mut self) {
        self.rewrite_preview = None;
        self.cherry_preview = None;
        self.conflicts.clear();
        self.in_progress = None;
        self.published_confirmed = false;
        self.drop_hover = None;
        self.last_error = None;
        self.pending_squash_message = None;
    }
}

// ---- Off-thread execution -------------------------------------------------------------

fn event_err(e: impl std::fmt::Display) -> ReorderEvent {
    ReorderEvent::Error(e.to_string())
}

/// Working-tree root of a registered repository.
fn managed_root(backend: &hallmark_git::GitBackend, repo: &RepoId) -> Option<std::path::PathBuf> {
    backend
        .registry()
        .managed(repo)
        .map(|m| std::path::PathBuf::from(&m.repo.root))
}

/// Whether an edit-mode session (#123) owns the in-progress rebase for this repo.
fn edit_mode_active(backend: &hallmark_git::GitBackend, root: &Path) -> bool {
    let git_dir = block_on(hallmark_git::rebase_ops::git_dir(backend.pool(), root))
        .unwrap_or_else(|_| root.join(".git"));
    hallmark_git::edit_mode::active_session(&git_dir).is_some()
}

impl From<crate::edit_mode::EditModeEvent> for ReorderEvent {
    fn from(event: crate::edit_mode::EditModeEvent) -> Self {
        match event {
            crate::edit_mode::EditModeEvent::Saved { status, .. }
            | crate::edit_mode::EditModeEvent::Cancelled { status, .. }
            | crate::edit_mode::EditModeEvent::Entered { status, .. } => {
                ReorderEvent::Applied(status)
            }
            crate::edit_mode::EditModeEvent::Conflict {
                description,
                conflicts,
                ..
            } => ReorderEvent::Conflict {
                description,
                conflicts,
            },
            crate::edit_mode::EditModeEvent::Error(err) => ReorderEvent::Error(err),
        }
    }
}

/// Parse `git show --numstat --format=` output into `+`/`−` counts and file paths (#122).
#[must_use]
pub fn parse_numstat(raw: &str) -> CommitStats {
    let mut stat = CommitStats::default();
    for line in raw.lines() {
        let mut parts = line.splitn(3, '\t');
        let (Some(ins), Some(del), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if let Ok(n) = ins.parse::<u64>() {
            stat.insertions = stat.insertions.saturating_add(n);
        }
        if let Ok(n) = del.parse::<u64>() {
            stat.deletions = stat.deletions.saturating_add(n);
        }
        let path = path.trim();
        let path = path.split(" => ").last().unwrap_or(path).trim();
        if !path.is_empty() && !stat.files.iter().any(|p| p == path) {
            stat.files.push(path.to_owned());
        }
    }
    stat
}

/// Execute a rewrite action on a task thread and return one UI event.
#[must_use]
pub fn perform(
    backend: Option<&Arc<hallmark_git::GitBackend>>,
    repo: Option<&RepoId>,
    commits: &[CommitInfo],
    action: ReorderAction,
) -> ReorderEvent {
    let (Some(backend), Some(repo)) = (backend, repo) else {
        return ReorderEvent::Error("No repository open".to_owned());
    };
    let err = event_err;
    match action {
        ReorderAction::RefreshHistory => match block_on(backend.history_commits(repo)) {
            Ok(history) => {
                let branches = match block_on(
                    backend.pool().git(
                        ["branch", "--format=%(refname:short)"],
                        backend
                            .registry()
                            .managed(repo)
                            .map(|m| std::path::PathBuf::from(&m.repo.root))
                            .unwrap_or_default(),
                    ),
                ) {
                    Ok(out) => out
                        .stdout_utf8()
                        .lines()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect(),
                    Err(_) => Vec::new(),
                };
                let root = backend
                    .registry()
                    .managed(repo)
                    .map(|m| std::path::PathBuf::from(&m.repo.root))
                    .unwrap_or_default();
                let mut stats = BTreeMap::new();
                if !root.as_os_str().is_empty() {
                    for commit in &history {
                        if let Ok(out) = block_on(backend.pool().git(
                            [
                                "show",
                                "--numstat",
                                "--format=",
                                "--no-ext-diff",
                                &commit.oid,
                            ],
                            &root,
                        )) {
                            let stat = parse_numstat(&out.stdout_utf8());
                            stats.insert(commit.short_id.clone(), stat);
                        }
                    }
                }
                ReorderEvent::History {
                    commits: history,
                    branches,
                    stats,
                }
            }
            Err(e) => err(e),
        },
        ReorderAction::PreviewReorder { from, to } => {
            match hallmark_git::rebase_ops::plan_reorder(commits, from, to) {
                Ok(preview) => ReorderEvent::RewritePreview(preview),
                Err(e) => err(e),
            }
        }
        ReorderAction::PreviewSquash { source, target } => {
            match hallmark_git::rebase_ops::plan_squash(commits, &source, &target) {
                Ok(preview) => ReorderEvent::RewritePreview(preview),
                Err(e) => err(e),
            }
        }
        ReorderAction::ContinueRewrite => match block_on(backend.continue_history_rewrite(repo)) {
            Ok(RewriteOutcome::Applied { description, .. }) => ReorderEvent::Applied(description),
            Ok(RewriteOutcome::Conflict {
                description,
                conflicts,
                ..
            }) => ReorderEvent::Conflict {
                description,
                conflicts,
            },
            Err(e) => err(e),
        },
        ReorderAction::AbortRewrite => {
            if let Some(root) = managed_root(backend, repo)
                && edit_mode_active(backend, &root)
            {
                let git_dir = block_on(hallmark_git::rebase_ops::git_dir(backend.pool(), &root))
                    .unwrap_or_else(|_| root.join(".git"));
                return crate::edit_mode::perform(
                    Some(backend),
                    Some(repo),
                    Some(&git_dir),
                    crate::edit_mode::EditModeAction::Cancel,
                )
                .into();
            }
            match block_on(backend.abort_history_rewrite(repo)) {
                Ok(message) => ReorderEvent::Applied(message),
                Err(e) => err(e),
            }
        }
        ReorderAction::UndoRewrite => match block_on(backend.undo_history_rewrite(repo, None)) {
            Ok(message) => ReorderEvent::Applied(message),
            Err(e) => err(e),
        },
        ReorderAction::ResolveConflict { path, resolution } => {
            if let Some(root) = managed_root(backend, repo)
                && edit_mode_active(backend, &root)
            {
                let git_dir = block_on(hallmark_git::rebase_ops::git_dir(backend.pool(), &root))
                    .unwrap_or_else(|_| root.join(".git"));
                return crate::edit_mode::perform(
                    Some(backend),
                    Some(repo),
                    Some(&git_dir),
                    crate::edit_mode::EditModeAction::ResolveConflict { path, resolution },
                )
                .into();
            }
            match block_on(backend.resolve_history_conflicts(repo, &[(path, resolution)])) {
                Ok(RewriteOutcome::Applied { description, .. }) => {
                    ReorderEvent::Applied(description)
                }
                Ok(RewriteOutcome::Conflict {
                    description,
                    conflicts,
                    ..
                }) => ReorderEvent::Conflict {
                    description,
                    conflicts,
                },
                Err(e) => err(e),
            }
        }
        ReorderAction::PreviewCherryPick {
            commits: selected,
            onto,
        } => {
            match block_on(backend.cherry_pick_preview(
                repo,
                &selected,
                &onto,
                EmptyCommitPolicy::Drop,
            )) {
                Ok(preview) => ReorderEvent::CherryPickPreview(preview),
                Err(e) => err(e),
            }
        }
        ReorderAction::PreviewAbsorb(request) => {
            let root = backend
                .registry()
                .managed(repo)
                .map(|m| PathBuf::from(&m.repo.root))
                .unwrap_or_default();
            match block_on(hallmark_git::rebase_ops::plan_absorb(
                backend.pool(),
                &root,
                commits,
                &request,
            )) {
                Ok(preview) => ReorderEvent::RewritePreview(preview),
                Err(e) => err(e),
            }
        }
    }
}

/// Run already-previewed rewrite/cherry-pick operations off thread.
#[derive(Clone, Debug)]
pub enum PreviewedAction {
    Rewrite {
        preview: Box<RewritePreview>,
        approval: PublishedApproval,
        squash_message: Option<String>,
    },
    CherryPick(CherryPickPreview),
}

/// Execute an explicit previewed action.
#[must_use]
pub fn perform_previewed(
    backend: Option<&Arc<hallmark_git::GitBackend>>,
    repo: Option<&RepoId>,
    action: PreviewedAction,
) -> ReorderEvent {
    let (Some(backend), Some(repo)) = (backend, repo) else {
        return ReorderEvent::Error("No repository open".to_owned());
    };
    let err = event_err;
    match action {
        PreviewedAction::Rewrite {
            preview,
            approval,
            squash_message,
        } => match block_on(backend.rewrite_history(
            repo,
            &preview,
            approval,
            squash_message.as_deref(),
        )) {
            Ok(RewriteOutcome::Applied { description, .. }) => ReorderEvent::Applied(description),
            Ok(RewriteOutcome::Conflict {
                description,
                conflicts,
                ..
            }) => ReorderEvent::Conflict {
                description,
                conflicts,
            },
            Err(e) => err(e),
        },
        PreviewedAction::CherryPick(preview) => {
            match block_on(backend.cherry_pick_commits(repo, &preview)) {
                Ok(CherryPickOutcome::Applied { description, .. })
                | Ok(CherryPickOutcome::Empty { description, .. }) => {
                    ReorderEvent::Applied(description)
                }
                Ok(CherryPickOutcome::Conflict {
                    description,
                    conflicts,
                    ..
                }) => ReorderEvent::Conflict {
                    description,
                    conflicts,
                },
                Err(e) => err(e),
            }
        }
    }
}

impl State {
    /// Queues a rewrite action on Rune's task pool, or executes it synchronously in headless mode.
    pub fn dispatch_reorder(&mut self, action: ReorderAction) {
        if self.headless {
            let commits = self.reorder.commits.clone();
            let event = perform(
                self.backend.as_ref(),
                self.repo_id.as_ref(),
                &commits,
                action,
            );
            self.handle_reorder_event(event);
            return;
        }
        let Some(backend) = self.backend.clone() else {
            self.handle_reorder_event(ReorderEvent::Error("No repository open".to_owned()));
            return;
        };
        let repo = self.repo_id.clone();
        let commits = self.reorder.commits.clone();
        let sink = Arc::clone(&self.reorder_events);
        let waker = self.waker.clone();
        let spawned = rune::task::spawn("hallmark-reorder", move || {
            let event = perform(Some(&backend), repo.as_ref(), &commits, action);
            sink.lock().unwrap_or_else(|e| e.into_inner()).push(event);
            if let Some(waker) = &waker {
                waker();
            }
        });
        if spawned.is_err() {
            self.handle_reorder_event(ReorderEvent::Error(
                "Could not start background history task".to_owned(),
            ));
        }
    }

    /// Queues an already-previewed mutation off thread (or runs it synchronously in headless mode).
    pub fn dispatch_previewed(&mut self, action: PreviewedAction) {
        if self.headless {
            let event = perform_previewed(self.backend.as_ref(), self.repo_id.as_ref(), action);
            self.handle_reorder_event(event);
            return;
        }
        let Some(backend) = self.backend.clone() else {
            self.handle_reorder_event(ReorderEvent::Error("No repository open".to_owned()));
            return;
        };
        let repo = self.repo_id.clone();
        let sink = Arc::clone(&self.reorder_events);
        let waker = self.waker.clone();
        let spawned = rune::task::spawn("hallmark-reorder-apply", move || {
            let event = perform_previewed(Some(&backend), repo.as_ref(), action);
            sink.lock().unwrap_or_else(|e| e.into_inner()).push(event);
            if let Some(waker) = &waker {
                waker();
            }
        });
        if spawned.is_err() {
            self.handle_reorder_event(ReorderEvent::Error(
                "Could not start background history task".to_owned(),
            ));
        }
    }

    /// Drains events from off-thread history rewrite tasks.
    pub fn take_reorder_events(&mut self) -> Vec<ReorderEvent> {
        let mut events = self
            .reorder_events
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *events)
    }

    /// Applies one off-thread history event without performing any I/O in a frame.
    pub fn handle_reorder_event(&mut self, event: ReorderEvent) {
        match event {
            ReorderEvent::History {
                commits,
                branches,
                stats,
            } => {
                self.reorder.commits = commits;
                self.reorder.branches = branches;
                self.reorder.commit_stats = stats;
                self.reorder.target_branch = self
                    .reorder
                    .target_branch
                    .min(self.reorder.branches.len().saturating_sub(1));
                self.reorder
                    .selected_commits
                    .retain(|oid| self.reorder.commits.iter().any(|c| &c.oid == oid));
            }
            ReorderEvent::RewritePreview(preview) => {
                self.reorder.rewrite_preview = Some(preview.clone());
                self.reorder.cherry_preview = None;
                self.set_status(preview.explanation);
            }
            ReorderEvent::CherryPickPreview(preview) => {
                self.reorder.cherry_preview = Some(preview.clone());
                self.reorder.rewrite_preview = None;
                self.set_status(preview.description.clone());
            }
            ReorderEvent::Applied(message) => {
                sync_edit_mode_commit(self);
                self.reorder.clear_operation();
                // Show the plain-language `undo.rs` entry after every rewrite (#122).
                crate::operations_timeline::refresh(self);
                self.timeline.selected = 0;
                self.lane_board.timeline_selected = 0;
                let undo_label = self.timeline.entries.first().map_or_else(
                    || "Undo last history rewrite".to_owned(),
                    |entry| entry.description.clone(),
                );
                self.lane_board.last_rewrite_undo = Some(undo_label.clone());
                let status = format!("{message} · one-click undo: {undo_label}");
                self.set_status(status.clone());
                self.pending_status = Some(status);
                self.dispatch(changes_action_refresh());
                self.dispatch_reorder(ReorderAction::RefreshHistory);
            }
            ReorderEvent::Conflict {
                description,
                conflicts,
            } => {
                sync_edit_mode_commit(self);
                self.reorder.conflicts = conflicts.clone();
                self.reorder.in_progress = Some(description.clone());
                self.reorder.rewrite_preview = None;
                self.reorder.cherry_preview = None;
                self.set_status(format!(
                    "{description} — {} conflict(s) need the resolver",
                    conflicts.len()
                ));
                self.dispatch(changes_action_refresh());
            }
            ReorderEvent::Error(err) => {
                self.reorder.last_error = Some(err.clone());
                self.set_status(err);
            }
        }
    }
}

fn changes_action_refresh() -> crate::changes::RepoAction {
    crate::changes::RepoAction::Refresh
}

/// Keeps the banner's target commit in sync with the persisted edit-mode session.
fn sync_edit_mode_commit(s: &mut State) {
    let session = s
        .backend
        .as_ref()
        .zip(s.repo_id.as_ref())
        .and_then(|(backend, repo)| block_on(backend.edit_mode_session(repo)).ok().flatten());
    s.lane_board.edit_mode_commit = session.map(|session| session.target_short_id);
}

// ---- Commands ------------------------------------------------------------------------

const fn shift_alt_key(key: ChordKey) -> Chord {
    Chord::new(key).with(ChordMod::Alt).with(ChordMod::Shift)
}

/// Keyboard equivalents and palette commands for #59 and #60.
pub fn commands() -> Vec<Command> {
    vec![
        Command {
            id: "reorder.mode",
            title: "Toggle drag mode (Reorder / Squash)",
            category: "History",
            chord: shift_alt_key(ChordKey::Char('m')),
            run: toggle_mode,
        },
        Command {
            id: "reorder.move_up",
            title: "Preview moving commit up",
            category: "History",
            chord: shift_alt_key(ChordKey::Up),
            run: move_up,
        },
        Command {
            id: "reorder.move_down",
            title: "Preview moving commit down",
            category: "History",
            chord: shift_alt_key(ChordKey::Down),
            run: move_down,
        },
        Command {
            id: "reorder.squash",
            title: "Preview squash with previous commit",
            category: "History",
            chord: shift_alt_key(ChordKey::Char('s')),
            run: squash_neighbor,
        },
        Command {
            id: "reorder.confirm_published",
            title: "Confirm rewriting published history",
            category: "History",
            chord: shift_alt_key(ChordKey::Char('c')),
            run: confirm_published,
        },
        Command {
            id: "reorder.apply",
            title: "Apply previewed history operation",
            category: "History",
            chord: Chord::new(ChordKey::Enter)
                .with(ChordMod::Alt)
                .with(ChordMod::Shift),
            run: apply_preview,
        },
        Command {
            id: "reorder.abort",
            title: "Cancel preview or abort operation",
            category: "History",
            chord: shift_alt_key(ChordKey::Char('x')),
            run: abort_or_cancel,
        },
        Command {
            id: "reorder.undo",
            title: "Undo last history rewrite",
            category: "History",
            chord: shift_alt_key(ChordKey::Char('z')),
            run: undo_rewrite,
        },
        Command {
            id: "cherry.toggle_selection",
            title: "Toggle commit for multi-commit cherry-pick",
            category: "History",
            chord: shift_alt_key(ChordKey::Char('t')),
            run: toggle_selection,
        },
        Command {
            id: "cherry.cycle_target",
            title: "Next cherry-pick target branch",
            category: "History",
            chord: shift_alt_key(ChordKey::Char('b')),
            run: cycle_target,
        },
        Command {
            id: "cherry.preview",
            title: "Preview cherry-pick onto target branch",
            category: "History",
            chord: shift_alt_key(ChordKey::Char('p')),
            run: preview_cherry_pick,
        },
    ]
}

/// Index of the history commit currently selected by the user, if any.
fn selected_commit_index(s: &State) -> Option<usize> {
    let node = s.history.selected_node()?;
    s.reorder.index_of(&node.id)
}

pub fn toggle_mode(s: &mut State, _: &mut Tx) {
    s.reorder.mode = match s.reorder.mode {
        DragMode::Reorder => DragMode::Squash,
        DragMode::Squash => DragMode::Reorder,
    };
    s.set_status(format!("Drag mode: {}", s.reorder.mode.label()));
}

pub fn move_up(s: &mut State, _: &mut Tx) {
    if let Some(from) = selected_commit_index(s)
        && from > 0
    {
        s.dispatch_reorder(ReorderAction::PreviewReorder { from, to: from - 1 });
    }
}

pub fn move_down(s: &mut State, _: &mut Tx) {
    if let Some(from) = selected_commit_index(s)
        && from + 1 < s.reorder.commits.len()
    {
        s.dispatch_reorder(ReorderAction::PreviewReorder { from, to: from + 1 });
    }
}

pub fn squash_neighbor(s: &mut State, _: &mut Tx) {
    if let Some(index) = selected_commit_index(s)
        && index + 1 < s.reorder.commits.len()
    {
        let source = s.reorder.commits[index].oid.clone();
        let target = s.reorder.commits[index + 1].oid.clone();
        s.dispatch_reorder(ReorderAction::PreviewSquash { source, target });
    }
}

pub fn confirm_published(s: &mut State, _: &mut Tx) {
    s.reorder.published_confirmed = !s.reorder.published_confirmed;
    s.set_status(if s.reorder.published_confirmed {
        "Confirmed rewriting published history".to_owned()
    } else {
        "Published history rewrite confirmation cleared".to_owned()
    });
}

pub fn apply_preview(s: &mut State, _: &mut Tx) {
    if !s.reorder.conflicts.is_empty() {
        s.set_status("Resolve conflicts before continuing".to_owned());
        return;
    }
    if let Some(preview) = s.reorder.rewrite_preview.clone() {
        let approval = if preview.requires_confirmation && s.reorder.published_confirmed {
            PublishedApproval::Confirmed
        } else {
            PublishedApproval::Refuse
        };
        let squash_message = s.reorder.pending_squash_message.clone();
        s.dispatch_previewed(PreviewedAction::Rewrite {
            preview: Box::new(preview),
            approval,
            squash_message,
        });
    } else if let Some(preview) = s.reorder.cherry_preview.clone() {
        s.dispatch_previewed(PreviewedAction::CherryPick(preview));
    }
}

pub fn abort_or_cancel(s: &mut State, _: &mut Tx) {
    if s.reorder.rewrite_preview.is_some() || s.reorder.cherry_preview.is_some() {
        s.reorder.rewrite_preview = None;
        s.reorder.cherry_preview = None;
        s.set_status("Preview cancelled — nothing was changed".to_owned());
    } else if s.reorder.in_progress.is_some() || !s.reorder.conflicts.is_empty() {
        s.dispatch_reorder(ReorderAction::AbortRewrite);
    }
}

pub fn undo_rewrite(s: &mut State, _: &mut Tx) {
    s.dispatch_reorder(ReorderAction::UndoRewrite);
}

pub fn toggle_selection(s: &mut State, _: &mut Tx) {
    if let Some(node) = s.history.selected_node() {
        s.reorder.toggle_selection(&node.id);
        s.set_status(format!(
            "{} commit(s) selected for cherry-pick",
            s.reorder.selected_commits.len()
        ));
    }
}

pub fn cycle_target(s: &mut State, _: &mut Tx) {
    if !s.reorder.branches.is_empty() {
        s.reorder.target_branch = (s.reorder.target_branch + 1) % s.reorder.branches.len();
        s.set_status(format!(
            "Cherry-pick target: {}",
            s.reorder.current_target().unwrap_or_default()
        ));
    }
}

pub fn preview_cherry_pick(s: &mut State, _: &mut Tx) {
    let Some(node) = s.history.selected_node() else {
        return;
    };
    let Some(onto) = s.reorder.current_target().map(str::to_owned) else {
        s.set_status("No target branch available for cherry-pick".to_owned());
        return;
    };
    let commits = s.reorder.cherry_selection(&node.id);
    s.dispatch_reorder(ReorderAction::PreviewCherryPick { commits, onto });
}

/// Handle a commit row drop from the History view (reorder or squash preview).
pub fn on_commit_drop(s: &mut State, drag: &CommitDrag, target_index: usize, tx: &mut Tx) {
    if drag.index == target_index {
        return;
    }
    set_view(s, tx, ViewId::History);
    match s.reorder.mode {
        DragMode::Reorder => {
            s.dispatch_reorder(ReorderAction::PreviewReorder {
                from: drag.index,
                to: target_index,
            });
        }
        DragMode::Squash => {
            let target = s.reorder.commits.get(target_index).map(|c| c.oid.clone());
            if let Some(target) = target {
                s.dispatch_reorder(ReorderAction::PreviewSquash {
                    source: drag.oid.clone(),
                    target,
                });
            }
        }
    }
}

/// Handle a drop onto a branch or commit cherry-pick target.
pub fn on_cherry_pick_drop(s: &mut State, drag: &CommitDrag, onto: &str, tx: &mut Tx) {
    set_view(s, tx, ViewId::History);
    let commits = drag.selection.clone();
    s.dispatch_reorder(ReorderAction::PreviewCherryPick {
        commits,
        onto: onto.to_owned(),
    });
}

// ---- Commit card rubbing (#122) --------------------------------------------------------

fn shell_safe(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric()
                || matches!(c, ' ' | '-' | '_' | '.' | ':' | '/' | ',' | '!' | '?')
            {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn sanitize_subject(subject: &str) -> String {
    subject.replace(['\r', '\n', '#'], " ")
}

/// Shell predicate checking whether `path` exists in `commit`'s first parent.
fn path_exists_in_parent(commit: &CommitInfo, path: &str) -> String {
    match commit.parents.first() {
        Some(parent) => format!(
            "git cat-file -e {parent}:\"{}\" 2>/dev/null",
            shell_safe(path)
        ),
        None => "false".to_owned(),
    }
}

/// Shell snippet reverting `path` in `commit` to its parent state (index + working tree).
fn clear_path_snippet(commit: &CommitInfo, path: &str) -> String {
    let safe = shell_safe(path);
    let exists = path_exists_in_parent(commit, path);
    let parent = commit.parents.first().map_or("", String::as_str);
    format!(
        "if {exists}; then git checkout {parent} -- \"{safe}\"; else git rm -f -- \"{safe}\"; fi"
    )
}

fn card_explanation(description: &str, published: &[String], todo: &[String]) -> String {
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
    lines
        .push("Conflicts use the resolver; every rewrite can be undone with one click.".to_owned());
    lines.join("\n")
}

fn position_of(commits: &[CommitInfo], short_id: &str) -> Result<usize, String> {
    commits
        .iter()
        .position(|c| c.short_id == short_id || c.oid == short_id)
        .ok_or_else(|| format!("commit {short_id} is not in the current history"))
}

/// Build a preview for a commit-card rubbing action.
///
/// Card actions are expressed as `git rebase -i` todos so they share published-history
/// approval, the guided conflict resolver and the `undo.rs` undo record with drag rewrites.
/// Detach actions (uncommit file, undo commit, split) re-apply the detached diff at the end
/// of the todo so content is preserved in the working tree for further rubbing.
pub fn plan_card_action(
    commits: &[CommitInfo],
    action: &CommitCardAction,
) -> Result<(RewritePreview, Option<String>), String> {
    let base = commits
        .last()
        .and_then(|c| c.parents.first().cloned())
        .unwrap_or_default();

    match action {
        CommitCardAction::Move { short_id, delta } => {
            let from = position_of(commits, short_id)?;
            let to = (from as isize + delta) as usize;
            if to >= commits.len() {
                return Err("Cannot move commit past the end of the rail".to_owned());
            }
            let preview = hallmark_git::rebase_ops::plan_reorder(commits, from, to)
                .map_err(|e| e.to_string())?;
            return Ok((preview, None));
        }
        CommitCardAction::SquashWithPrevious { short_id } => {
            let idx = position_of(commits, short_id)?;
            let previous = commits
                .get(idx + 1)
                .ok_or_else(|| "No previous commit to squash with".to_owned())?;
            let preview =
                hallmark_git::rebase_ops::plan_squash(commits, &commits[idx].oid, &previous.oid)
                    .map_err(|e| e.to_string())?;
            return Ok((preview, None));
        }
        CommitCardAction::MoveToLane {
            short_id,
            lane_index,
        } => {
            let from = position_of(commits, short_id)?;
            let to = commits
                .len()
                .saturating_sub(1 + (*lane_index).min(commits.len().saturating_sub(1)));
            let preview = hallmark_git::rebase_ops::plan_reorder(commits, from, to)
                .map_err(|e| e.to_string())?;
            return Ok((preview, None));
        }
        CommitCardAction::EditMessage { .. }
        | CommitCardAction::UncommitFile { .. }
        | CommitCardAction::UndoCommit { .. }
        | CommitCardAction::Split { .. } => {}
    }

    let (short_id, path) = match action {
        CommitCardAction::EditMessage { short_id, .. } => (short_id.as_str(), None),
        CommitCardAction::UncommitFile { short_id, path } => {
            (short_id.as_str(), Some(path.as_str()))
        }
        CommitCardAction::UndoCommit { short_id } => (short_id.as_str(), None),
        CommitCardAction::Split { short_id } => (short_id.as_str(), None),
        _ => unreachable!("move/squash actions returned above"),
    };
    let idx = position_of(commits, short_id)?;
    let target = &commits[idx];
    let mut todo = Vec::with_capacity(commits.len() + 2);
    for (i, c) in commits.iter().enumerate().rev() {
        if i == idx {
            match action {
                CommitCardAction::EditMessage { message, .. } => {
                    let subject = message.lines().next().unwrap_or(&c.subject);
                    todo.push(format!("reword {} {}", c.oid, sanitize_subject(subject)));
                }
                CommitCardAction::UncommitFile { path, .. } => {
                    todo.push(format!("pick {} {}", c.oid, sanitize_subject(&c.subject)));
                    todo.push(format!(
                        "exec {} && git commit --amend --no-edit",
                        clear_path_snippet(c, path)
                    ));
                }
                CommitCardAction::UndoCommit { .. } => {
                    todo.push(format!("drop {} # {}", c.oid, sanitize_subject(&c.subject)));
                }
                CommitCardAction::Split { .. } => {
                    todo.push(format!(
                        "exec git commit --allow-empty -m '{}'",
                        shell_safe(&c.subject)
                    ));
                }
                _ => unreachable!(),
            }
        } else {
            todo.push(format!("pick {} {}", c.oid, sanitize_subject(&c.subject)));
        }
    }
    let description = match action {
        CommitCardAction::EditMessage { message, .. } => format!(
            "Edit message of {} {}",
            target.short_id,
            message.lines().next().unwrap_or("").trim()
        ),
        CommitCardAction::UncommitFile { path, .. } => {
            format!("Uncommit {path} from {}", target.short_id)
        }
        CommitCardAction::UndoCommit { .. } => {
            format!("Undo commit {} {}", target.short_id, target.subject)
        }
        CommitCardAction::Split { .. } => format!("Split {} {}", target.short_id, target.subject),
        _ => unreachable!(),
    };
    let label = match action {
        CommitCardAction::EditMessage { .. } => "Edit message",
        CommitCardAction::UncommitFile { .. } => "Uncommit file",
        CommitCardAction::UndoCommit { .. } => "Undo commit",
        CommitCardAction::Split { .. } => "Split commit",
        _ => unreachable!(),
    };
    let published = if target.published {
        vec![target.short_id.clone()]
    } else {
        Vec::new()
    };
    let requires_confirmation = !published.is_empty();
    let explanation = card_explanation(&description, &published, &todo);
    let squash_message = match action {
        CommitCardAction::EditMessage { message, .. } => Some(message.clone()),
        _ => None,
    };
    let detach = matches!(
        action,
        CommitCardAction::UncommitFile { .. }
            | CommitCardAction::UndoCommit { .. }
            | CommitCardAction::Split { .. }
    )
    .then(|| DetachSpec {
        from: target.parents.first().cloned(),
        to: target.oid.clone(),
        path: path.map(str::to_owned),
    });
    Ok((
        RewritePreview {
            kind: RewriteKind::CommitCard {
                action: label.to_owned(),
                detach,
            },
            description,
            todo,
            base,
            published,
            requires_confirmation,
            explanation,
            absorb_diff: None,
            rewritten: Vec::new(),
        },
        squash_message,
    ))
}

/// Preview one commit-card action immediately from the loaded history (no I/O in a frame).
pub fn preview_card_action(s: &mut State, action: CommitCardAction) {
    if s.backend.is_none() {
        s.set_status("Commit card action requires an open repository");
        return;
    }
    if s.reorder.commits.is_empty() {
        s.set_status("No commits available for this action");
        return;
    }
    match plan_card_action(&s.reorder.commits, &action) {
        Ok((preview, squash_message)) => {
            s.reorder.pending_squash_message = squash_message;
            s.handle_reorder_event(ReorderEvent::RewritePreview(preview));
        }
        Err(err) => {
            s.reorder.last_error = Some(err.clone());
            s.set_status(err);
        }
    }
}

/// Squash one lane-board commit card onto an adjacent commit (drag or keyboard equivalent).
pub fn preview_commit_drop(s: &mut State, source_short_id: &str, target_short_id: &str) {
    let Some(src) = s
        .reorder
        .commits
        .iter()
        .position(|c| c.short_id == source_short_id)
    else {
        s.set_status("Squash: source commit not found");
        return;
    };
    let Some(dst) = s
        .reorder
        .commits
        .iter()
        .position(|c| c.short_id == target_short_id)
    else {
        s.set_status("Squash: target commit not found");
        return;
    };
    if src == dst {
        return;
    }
    if src.abs_diff(dst) != 1 {
        s.set_status("Squash requires two adjacent commits — move the commit first");
        return;
    }
    let source = s.reorder.commits[src].oid.clone();
    let target = s.reorder.commits[dst].oid.clone();
    s.dispatch_reorder(ReorderAction::PreviewSquash { source, target });
}

/// Move the selected commit card onto another lane (previewed as a reorder).
pub fn preview_move_to_lane(s: &mut State, source_short_id: &str, lane_index: usize) {
    let Some(from) = s
        .reorder
        .commits
        .iter()
        .position(|c| c.short_id == source_short_id)
    else {
        s.set_status("Move to lane: commit not found");
        return;
    };
    let to = s
        .reorder
        .commits
        .len()
        .saturating_sub(1 + lane_index.min(s.reorder.commits.len().saturating_sub(1)));
    s.dispatch_reorder(ReorderAction::PreviewReorder { from, to });
}

// ---- Rendering ------------------------------------------------------------------------

/// Build the typed drag payload for a history commit row at `index`.
#[must_use]
pub fn drag_payload_for(s: &State, index: usize) -> Option<DragPayload> {
    let commit = s.reorder.commits.get(index)?;
    let selection = s.reorder.cherry_selection(&commit.oid);
    Some(DragPayload::new(CommitDrag {
        oid: commit.oid.clone(),
        index,
        selection,
    }))
}

/// Cherry-pick target strip rendered above the history rows (one line of wiring in `history.rs`).
#[must_use]
pub fn cherry_targets_view(s: &State, p: &PaintTokens) -> El {
    let mut strip = row()
        .key("cherry-targets")
        .role("toolbar")
        .label("Cherry-pick targets")
        .w_full()
        .h(26.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.separator)
        .child(
            text("Drop commit on branch to cherry-pick:")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );
    if s.reorder.branches.is_empty() {
        strip = strip.child(
            text("no branches")
                .key("cherry-target-empty")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );
    }
    for (i, branch) in s.reorder.branches.iter().enumerate() {
        let branch_for_drop = branch.clone();
        let branch_for_press = branch.clone();
        let target = row()
            .key(format!("cherry-target-{i}"))
            .role("button")
            .label(format!("Cherry-pick onto {branch}"))
            .h(20.0)
            .px(space::S2)
            .center_y()
            .radius(p.radius_sm)
            .fill(if i == s.reorder.target_branch {
                p.accent_selection_bg
            } else {
                p.control
            })
            .border(
                1.0,
                if i == s.reorder.target_branch {
                    p.accent_selection_border
                } else {
                    p.card_border
                },
            )
            .child(
                text(branch.as_str())
                    .font(type_::MONO_CAPTION)
                    .color(p.text),
            )
            .accepts_payload(|_: &State, p: &DragPayload| p.is::<CommitDrag>())
            .on_payload_drop_as(move |st: &mut State, drag: &CommitDrag, _point, tx| {
                on_cherry_pick_drop(st, drag, &branch_for_drop, tx);
            })
            .focusable(true)
            .on_press(move |st: &mut State, _: &mut Tx| {
                st.reorder.target_branch = i;
                st.set_status(format!("Cherry-pick target: {branch_for_press}"));
            });
        strip = strip.child(theme::focus_ring(target, p));
    }
    strip.child(el().grow(1.0)).child(
        text(format!(
            "{}/{} selected",
            s.reorder.selected_commits.len(),
            s.reorder.commits.len()
        ))
        .key("cherry-selection-count")
        .font(type_::MONO_CAPTION)
        .color(p.text_secondary),
    )
}

/// Modal preview / conflict resolver overlay, rendered by the shell when active.
#[must_use]
pub fn overlay(s: &State, p: &PaintTokens) -> Option<El> {
    let has_conflicts = !s.reorder.conflicts.is_empty();
    let preview = s.reorder.rewrite_preview.as_ref();
    let cherry = s.reorder.cherry_preview.as_ref();
    if !has_conflicts && preview.is_none() && cherry.is_none() {
        return None;
    }

    let mut body = col()
        .key("reorder-dialog-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(space::S2);
    if let Some(preview) = preview {
        body = body
            .child(
                text(preview.description.as_str())
                    .key("reorder-preview-title")
                    .font(type_::SECTION)
                    .color(p.text),
            )
            .child(
                text(preview.explanation.as_str())
                    .key("reorder-preview-explanation")
                    .font(type_::MONO_CAPTION)
                    .wrap()
                    .color(if preview.requires_confirmation {
                        p.danger
                    } else {
                        p.text_secondary
                    }),
            );
        let mut steps = col()
            .key("reorder-preview-todo")
            .w_full()
            .min_h(0.0)
            .gap(2.0);
        for (i, line) in preview.todo.iter().enumerate() {
            steps = steps.child(
                text(line.as_str())
                    .key(format!("reorder-todo-{i}"))
                    .font(type_::MONO_CAPTION)
                    .truncate_fade()
                    .color(p.text),
            );
        }
        if let Some(diff) = &preview.absorb_diff {
            steps = steps.child(
                text("Exact diff to absorb:")
                    .key("reorder-absorb-diff-title")
                    .font(type_::LABEL)
                    .color(p.accent),
            );
            let lines: Vec<&str> = diff.lines().take(60).collect();
            for (i, line) in lines.iter().enumerate() {
                steps = steps.child(
                    text(*line)
                        .key(format!("reorder-absorb-diff-{i}"))
                        .font(type_::MONO_CAPTION)
                        .truncate_fade()
                        .color(if line.starts_with('+') && !line.starts_with("+++") {
                            p.success
                        } else if line.starts_with('-') && !line.starts_with("---") {
                            p.danger
                        } else {
                            p.text_secondary
                        }),
                );
            }
            if diff.lines().count() > 60 {
                steps = steps.child(
                    text("… diff truncated in preview")
                        .key("reorder-absorb-diff-truncated")
                        .font(type_::MONO_CAPTION)
                        .color(p.text_secondary),
                );
            }
        }
        if !preview.rewritten.is_empty() {
            steps = steps.child(
                text(format!(
                    "Commits rewritten by restack ({}):",
                    preview.rewritten.len()
                ))
                .key("reorder-absorb-rewritten-title")
                .font(type_::LABEL)
                .color(p.accent),
            );
            for (i, line) in preview.rewritten.iter().take(20).enumerate() {
                steps = steps.child(
                    text(format!("  {line}"))
                        .key(format!("reorder-absorb-rewritten-{i}"))
                        .font(type_::MONO_CAPTION)
                        .truncate_fade()
                        .color(p.text),
                );
            }
        }
        body = body.child(
            steps
                .grow(1.0)
                .min_h(0.0)
                .scroll(rune::ScrollSpec::default()),
        );
    }
    if let Some(cherry) = cherry {
        body = body
            .child(
                text(cherry.description.as_str())
                    .key("cherry-preview-title")
                    .font(type_::SECTION)
                    .color(p.text),
            )
            .child(
                text(format!(
                    "Order ({} → {}):",
                    cherry.onto,
                    cherry.subjects.join(" · ")
                ))
                .key("cherry-preview-order")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
            );
    }
    if has_conflicts {
        body = body.child(
            text("Conflicts — choose a side to resolve and continue:")
                .key("reorder-conflicts-title")
                .font(type_::SECTION)
                .color(p.danger),
        );
        for (i, conflict) in s.reorder.conflicts.iter().enumerate() {
            body = body.child(
                row()
                    .key(format!("reorder-conflict-{i}"))
                    .role("row")
                    .label(format!("Conflict in {}", conflict.path))
                    .w_full()
                    .gap(space::S2)
                    .items_center()
                    .child(
                        text(conflict.path.as_str())
                            .font(type_::MONO_CAPTION)
                            .color(p.text),
                    )
                    .child(el().grow(1.0))
                    .child(conflict_button(
                        format!("reorder-conflict-ours-{i}"),
                        "Use ours",
                        &conflict.path,
                        ConflictResolution::Ours,
                        p,
                    ))
                    .child(conflict_button(
                        format!("reorder-conflict-theirs-{i}"),
                        "Use theirs",
                        &conflict.path,
                        ConflictResolution::Theirs,
                        p,
                    ))
                    .child(conflict_button(
                        format!("reorder-conflict-both-{i}"),
                        "Use both",
                        &conflict.path,
                        ConflictResolution::Both,
                        p,
                    )),
            );
        }
    }

    let confirm_label = if preview.is_some_and(|p| p.requires_confirmation) {
        if s.reorder.published_confirmed {
            "Confirm published rewrite (alt+shift+Enter)"
        } else {
            "Confirm published history first (alt+shift+c)"
        }
    } else {
        "Apply preview (alt+shift+Enter)"
    };
    let can_apply = (preview.is_some() || cherry.is_some())
        && !has_conflicts
        && !preview.is_some_and(|p| p.requires_confirmation && !s.reorder.published_confirmed);
    let confirm = theme::focus_ring(
        row()
            .key("reorder-confirm")
            .role("button")
            .label(confirm_label)
            .h(28.0)
            .px(space::S3)
            .center_y()
            .radius(p.radius_sm)
            .fill(if can_apply { p.accent_bg } else { p.control })
            .border(1.0, p.card_border)
            .child(text(confirm_label).font(type_::LABEL).color(if can_apply {
                p.text_on_accent
            } else {
                p.text
            }))
            .on_press(apply_preview),
        p,
    );
    let cancel = theme::focus_ring(
        row()
            .key("reorder-cancel")
            .role("button")
            .label("Cancel / abort")
            .h(28.0)
            .px(space::S3)
            .center_y()
            .radius(p.radius_sm)
            .fill(p.control)
            .border(1.0, p.card_border)
            .child(text("Cancel / abort").font(type_::LABEL).color(p.text))
            .on_press(abort_or_cancel),
        p,
    );

    let dialog = col()
        .key("reorder-overlay")
        .role("dialog")
        .label("History rewrite preview")
        .w(600.0)
        .h(380.0)
        .padding(space::S3)
        .gap(space::S2)
        .radius(p.radius_lg)
        .fill(p.overlay_bg)
        .border(1.0, p.card_border)
        .child(
            text("History rewrite preview")
                .key("reorder-overlay-title")
                .font(type_::TITLE)
                .color(p.text),
        )
        .child(body)
        .child(row().gap(space::S2).child(confirm).child(cancel));

    Some(
        el().key("reorder-scrim")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(p.scrim)
            .center()
            .child(dialog),
    )
}

fn conflict_button(
    key: String,
    label: &'static str,
    path: &str,
    resolution: ConflictResolution,
    p: &PaintTokens,
) -> El {
    let path = path.to_owned();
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
            .border(1.0, p.accent_selection_border)
            .child(text(label).font(type_::MONO_CAPTION).color(p.text))
            .on_press(move |st: &mut State, _: &mut Tx| {
                st.dispatch_reorder(ReorderAction::ResolveConflict {
                    path: path.clone(),
                    resolution: resolution.clone(),
                });
            }),
        p,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_commit_selection_is_ordered_and_toggleable() {
        let mut state = ReorderState::new();
        state.toggle_selection("aaa");
        state.toggle_selection("bbb");
        assert_eq!(state.cherry_selection("ccc"), vec!["aaa", "bbb"]);
        state.toggle_selection("aaa");
        assert_eq!(state.cherry_selection("ccc"), vec!["bbb"]);
        assert_eq!(state.cherry_selection("ccc"), vec!["bbb"]);
    }

    #[test]
    fn registry_contains_keyboard_reorder_and_cherry_commands() {
        use crate::command::CommandRegistry;
        use crate::shell::default_commands;
        let registry = CommandRegistry::new(default_commands()).expect("commands");
        for id in [
            "reorder.move_up",
            "reorder.move_down",
            "reorder.squash",
            "reorder.mode",
            "reorder.apply",
            "reorder.abort",
            "reorder.undo",
            "reorder.confirm_published",
            "cherry.toggle_selection",
            "cherry.cycle_target",
            "cherry.preview",
        ] {
            assert!(registry.get(id).is_some(), "missing command {id}");
        }
    }

    fn sample_commits() -> Vec<CommitInfo> {
        vec![
            CommitInfo {
                oid: "3333333".to_owned(),
                short_id: "333".to_owned(),
                subject: "third".to_owned(),
                parents: vec!["2222222".to_owned()],
                refs: Vec::new(),
                published: false,
            },
            CommitInfo {
                oid: "2222222".to_owned(),
                short_id: "222".to_owned(),
                subject: "second".to_owned(),
                parents: vec!["1111111".to_owned()],
                refs: Vec::new(),
                published: false,
            },
            CommitInfo {
                oid: "1111111".to_owned(),
                short_id: "111".to_owned(),
                subject: "first".to_owned(),
                parents: Vec::new(),
                refs: Vec::new(),
                published: true,
            },
        ]
    }

    #[test]
    fn parses_numstat_including_binary_and_rename_lines() {
        let stats =
            parse_numstat("3\t1\tsrc/a.rs\n-\t-\tassets/logo.png\n2\t0\told.rs => new.rs\n");
        assert_eq!(stats.insertions, 5);
        assert_eq!(stats.deletions, 1);
        assert_eq!(stats.files, vec!["src/a.rs", "assets/logo.png", "new.rs"]);
    }

    #[test]
    fn card_action_plans_preserve_published_guard_and_detached_diff() {
        let commits = sample_commits();
        let (edit, message) = plan_card_action(
            &commits,
            &CommitCardAction::EditMessage {
                short_id: "333".to_owned(),
                message: "feat: reworded".to_owned(),
            },
        )
        .expect("edit plan");
        assert_eq!(message.as_deref(), Some("feat: reworded"));
        assert!(edit.todo.iter().any(|l| l.starts_with("reword 3333333")));
        assert!(!edit.requires_confirmation);

        let (published_edit, _) = plan_card_action(
            &commits,
            &CommitCardAction::EditMessage {
                short_id: "111".to_owned(),
                message: "base: reworded".to_owned(),
            },
        )
        .expect("published edit plan");
        assert!(published_edit.requires_confirmation);
        assert_eq!(published_edit.published, vec!["111"]);

        let (uncommit, _) = plan_card_action(
            &commits,
            &CommitCardAction::UncommitFile {
                short_id: "333".to_owned(),
                path: "src/a.rs".to_owned(),
            },
        )
        .expect("uncommit file plan");
        assert!(
            uncommit
                .todo
                .iter()
                .any(|l| l.contains("git cat-file -e 2222222:\"src/a.rs\"")
                    && l.contains("git checkout 2222222 -- \"src/a.rs\"")
                    && l.contains("git commit --amend --no-edit"))
        );
        assert_eq!(
            uncommit.kind,
            RewriteKind::CommitCard {
                action: "Uncommit file".to_owned(),
                detach: Some(DetachSpec {
                    from: Some("2222222".to_owned()),
                    to: "3333333".to_owned(),
                    path: Some("src/a.rs".to_owned()),
                }),
            }
        );

        let (undo, _) = plan_card_action(
            &commits,
            &CommitCardAction::UndoCommit {
                short_id: "222".to_owned(),
            },
        )
        .expect("undo commit plan");
        assert!(undo.todo.iter().any(|l| l.starts_with("drop 2222222")));
        assert_eq!(
            undo.kind,
            RewriteKind::CommitCard {
                action: "Undo commit".to_owned(),
                detach: Some(DetachSpec {
                    from: Some("1111111".to_owned()),
                    to: "2222222".to_owned(),
                    path: None,
                }),
            }
        );

        let (split, _) = plan_card_action(
            &commits,
            &CommitCardAction::Split {
                short_id: "333".to_owned(),
            },
        )
        .expect("split plan");
        assert!(
            split
                .todo
                .iter()
                .any(|l| l.contains("git commit --allow-empty -m 'third'"))
        );
        assert_eq!(
            split.kind,
            RewriteKind::CommitCard {
                action: "Split commit".to_owned(),
                detach: Some(DetachSpec {
                    from: Some("2222222".to_owned()),
                    to: "3333333".to_owned(),
                    path: None,
                }),
            }
        );

        let (squash, _) = plan_card_action(
            &commits,
            &CommitCardAction::SquashWithPrevious {
                short_id: "333".to_owned(),
            },
        )
        .expect("squash plan");
        assert!(squash.description.contains("Squash"));
        assert!(
            plan_card_action(
                &commits,
                &CommitCardAction::SquashWithPrevious {
                    short_id: "111".to_owned(),
                }
            )
            .is_err()
        );
    }
}

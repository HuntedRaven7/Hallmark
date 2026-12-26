//! Hallmark's Rune UI: app shell, command palette, keyboard model, and virtualized diff viewer.
//!
//! The M0 spike's 2,000-line generated unified diff remains the main pane's content when no
//! repository is open, so CI can verify GPU text rendering, large-buffer scrolling, PNG snapshots
//! and element-tree dumps without a display server. Once a repository is opened, the Changes view
//! (#16) and Pre-push review view (#28) share [`diff_view`] while adding their own state and
//! command groups.

#![forbid(unsafe_code)]

pub mod a11y;
pub mod agent_review;
pub mod agent_task_tab;
pub mod assignment;
pub mod badge_cues;
pub mod changes;
pub mod command;
pub mod commit;
pub mod contrast;
pub mod desktop;
pub mod diff_view;
pub mod edit_mode;
pub mod focus_pane;
pub mod history;
pub mod huge_diff;
pub mod jj_view;
pub mod lane_apply;
pub mod lane_board;
pub mod operations_timeline;
pub mod pr_review;
pub mod pre_push;
pub mod reorder;
pub mod session;
pub mod session_store;
pub mod shell;
pub mod split_view;
pub mod stacked_lanes;
pub mod syntax;
pub mod tabs;
pub mod theme;
pub mod word_diff;
pub mod worktree_dashboard;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use command::{CommandId, CommandRegistry};
use hallmark_core::{RepoId, VcsBackend};
use hallmark_git::GitBackend;
use hallmark_git::process::block_on;
use hallmark_review::risk::RiskConfig;
use rune::Waker;
use shell::{PaletteState, ViewId};

pub use shell::{app, app_spec, headless_runtime, run};

/// One line of a unified diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    /// Sign of the line in the diff: `'+'` (added), `'-'` (removed), `' '` (context), `'@'` (hunk).
    pub kind: char,
    pub text: String,
}

/// The app's state, shared by the windowed binary and headless tests.
pub struct State {
    pub title: String,
    pub lines: Vec<DiffLine>,
    /// Line indices of hunk headers, for keyboard hunk navigation.
    pub hunk_lines: Vec<usize>,
    pub selected_hunk: usize,
    pub diff_view: diff_view::DiffViewerState,
    pub history: history::HistoryState,
    pub view: ViewId,
    pub sidebar_open: bool,
    pub palette: Option<PaletteState>,
    pub registry: CommandRegistry,
    pub status: String,
    pub last_command: Option<CommandId>,
    /// Changes view state (#16).
    pub changes: changes::ChangesState,
    /// Pre-push review view state for the active session (#28, #126).
    pub pre_push: pre_push::PrePushState,
    /// In-memory pre-push review state preserved per active session tab (#126).
    pub pre_push_by_session: BTreeMap<session::SessionId, pre_push::PrePushState>,
    /// Streaming huge-diff model for 100k+ line diffs (#63), set by `--hallmark-huge-diff`.
    pub huge_diff: Option<huge_diff::HugeDiffModel>,
    /// Agent findings, provenance, checkpoints and approvals (#67-#70).
    pub agent_review: agent_review::AgentReviewState,
    /// Agent task session tab state: per-repo permissions, single-use approvals,
    /// isolated worktree and side-by-side comparison (#131).
    pub agent_task: agent_task_tab::AgentTaskState,
    /// Active Git backend, when a real repository is open.
    pub backend: Option<Arc<GitBackend>>,
    /// Active jj backend, when an existing `.jj/` workspace is open (#33).
    pub jj: Option<Arc<hallmark_jj::JjBackend>>,
    /// jj working-copy view state (#33).
    pub jj_view: jj_view::JjViewState,
    /// Fresh jj metadata produced by off-thread tasks, drained on the UI thread.
    pub jj_meta: Arc<Mutex<Option<jj_view::JjMeta>>>,
    pub repo_id: Option<RepoId>,
    /// Plain-language status applied once the next repository refresh finishes.
    pub pending_status: Option<String>,
    /// Set by handlers that supply their own status text so `shell::execute` keeps it.
    pub status_pinned: bool,
    /// Wakeup hook installed by `AppSpec::setup` for off-thread work.
    pub waker: Option<Waker>,
    /// Events emitted by off-thread repository tasks.
    pub events: Arc<Mutex<Vec<changes::RepoEvent>>>,
    /// Drag-and-drop reorder/squash and cherry-pick state (#59/#60).
    pub reorder: reorder::ReorderState,
    /// Events emitted by off-thread history rewrite tasks.
    pub reorder_events: Arc<Mutex<Vec<reorder::ReorderEvent>>>,
    /// Worktree dashboard state (#62).
    pub worktrees: worktree_dashboard::WorktreeDashboardState,
    /// Workspace session registry backing the M7 tab strip (#115).
    pub sessions: session::SessionRegistry,
    /// UI state of the session tab strip (#113).
    pub tabs: tabs::TabsState,
    /// Active Yaru theme state, persistence and OS preference (#137).
    pub theme: theme::ThemeState,
    /// Events emitted by off-thread worktree tasks.
    pub worktree_events: Arc<Mutex<Vec<worktree_dashboard::WorktreeEvent>>>,
    /// Versioned workspace snapshot read at launch and written on session transitions (#116).
    pub session_store: session_store::SessionStore,
    /// Recovery status of the on-disk session store (#116).
    pub session_store_status: session_store::LoadStatus,
    /// Headless E2E runs perform repository work synchronously so captures are deterministic.
    pub headless: bool,
    /// Top workspace bar state: target branch, upstream pill, repo switcher (#114).
    pub workspace_bar: shell::WorkspaceBarState,
    /// Auxiliary rail panel (Agent sessions / Operations Timeline / Settings / Lane board) (#114).
    pub rail_panel: Option<shell::RailPanel>,
    /// Desktop integration capabilities and Linux GTK/portal inputs (#139).
    pub desktop: desktop::DesktopState,
    /// M7 Focus pane and lane board selection state (#125).
    pub focus_pane: focus_pane::FocusPaneState,
    /// Keyboard navigation state and alternatives to drags on the M7 lane board (#133).
    pub lane_board: lane_board::LaneBoardState,
    /// Global and per-session Operations Timeline with plain-language undo (#128).
    pub timeline: operations_timeline::OperationsTimelineState,
    /// Commit message editor for lane staged drop zones (#118).
    pub commit_editor: commit::CommitEditorState,
    /// Ledger of lane assignments and surfaced conflict explanations (#119).
    pub assignments: assignment::AssignmentState,
    /// PR review session tab state: normalized detail, CI, threads and approval gates (#130).
    pub pr_review: pr_review::PrReviewState,
    /// Events emitted by off-thread PR review tasks (#130).
    pub pr_review_events: Arc<Mutex<Vec<pr_review::PrReviewEvent>>>,
    /// Composer fields for PR inline comments, suggestions and review summaries (#130).
    pub pr_comment_edit: rune::TextEdit,
    pub pr_suggestion_edit: rune::TextEdit,
    pub pr_summary_edit: rune::TextEdit,
    /// Stacked lanes topology, approval previews and stack PR badges (#121).
    pub stacked_lanes: stacked_lanes::StackedLanesState,
    /// Events emitted by off-thread stack operations (#121).
    pub stacked_events: Arc<Mutex<Vec<stacked_lanes::StackedEvent>>>,
    /// Split comparison layout state (#132).
    pub split_view: split_view::SplitViewState,
}

impl Default for State {
    fn default() -> Self {
        Self::new(2_000)
    }
}

impl State {
    /// Generates a deterministic synthetic diff with `line_count` rows.
    pub fn new(line_count: usize) -> Self {
        let mut lines = Vec::with_capacity(line_count);
        let mut hunk_lines = Vec::new();
        for i in 0..line_count {
            if i % 100 == 0 {
                hunk_lines.push(i);
                lines.push(DiffLine {
                    kind: '@',
                    text: format!("@@ -{},0 +{},0 @@", i + 1, i + 1),
                });
                continue;
            }
            let kind = match i % 7 {
                0 | 1 => '+',
                2 | 3 => '-',
                _ => ' ',
            };
            let indent = if i % 3 == 0 { "  " } else { " " };
            let crlf = if matches!(kind, '+' | '-') { "\r" } else { "" };
            lines.push(DiffLine {
                kind,
                text: format!(
                    "{kind}{indent}fn review_change_{i}() -> Result<Diff, Error> {{{crlf}"
                ),
            });
        }
        let diff_view = diff_view::DiffViewerState::from_unified_lines(&lines, &hunk_lines);
        let mut registry =
            CommandRegistry::new(shell::default_commands()).expect("built-in commands");
        theme::register_commands(&mut registry).expect("theme commands");
        let theme = theme::ThemeState::new();
        let status = if theme.override_mode.is_some()
            || theme.override_accent.is_some()
            || theme.custom_error.is_some()
        {
            theme.status_message()
        } else {
            format!("View: {}", ViewId::Changes.label())
        };
        Self {
            title: "Hallmark — Diff".to_owned(),
            lines,
            hunk_lines,
            diff_view,
            history: history::HistoryState::new(2_000),
            selected_hunk: 0,
            view: ViewId::Changes,
            sidebar_open: true,
            palette: None,
            registry,
            status,
            last_command: None,
            changes: changes::ChangesState::new(),
            pre_push: pre_push::PrePushState::new(),
            pre_push_by_session: BTreeMap::new(),
            huge_diff: None,
            agent_review: agent_review::AgentReviewState::default(),
            agent_task: agent_task_tab::AgentTaskState::default(),
            backend: None,
            jj: None,
            jj_view: jj_view::JjViewState::new(),
            jj_meta: Arc::new(Mutex::new(None)),
            repo_id: None,
            pending_status: None,
            status_pinned: false,
            waker: None,
            events: Arc::new(Mutex::new(Vec::new())),
            reorder: reorder::ReorderState::new(),
            reorder_events: Arc::new(Mutex::new(Vec::new())),
            worktrees: worktree_dashboard::WorktreeDashboardState::new(),
            sessions: session::SessionRegistry::new(),
            tabs: tabs::TabsState::default(),
            theme,
            worktree_events: Arc::new(Mutex::new(Vec::new())),
            session_store: session_store::SessionStore::current(),
            session_store_status: session_store::LoadStatus::Missing,
            headless: false,
            workspace_bar: shell::WorkspaceBarState::default(),
            rail_panel: None,
            desktop: desktop::DesktopState::default(),
            focus_pane: focus_pane::FocusPaneState::default(),
            lane_board: lane_board::LaneBoardState::default(),
            timeline: operations_timeline::OperationsTimelineState::default(),
            commit_editor: commit::CommitEditorState::default(),
            assignments: assignment::AssignmentState::default(),
            pr_review: pr_review::PrReviewState::default(),
            pr_review_events: Arc::new(Mutex::new(Vec::new())),
            pr_comment_edit: rune::TextEdit::new(""),
            pr_suggestion_edit: rune::TextEdit::new(""),
            pr_summary_edit: rune::TextEdit::new(""),
            stacked_lanes: stacked_lanes::StackedLanesState::default(),
            stacked_events: Arc::new(Mutex::new(Vec::new())),
            split_view: split_view::SplitViewState::default(),
        }
    }

    /// Opens a real Git repository at `path` and loads its status, diffs and outgoing review.
    ///
    /// Called once at startup (never in a frame), so the blocking reads and the initial verify
    /// command happen before the first frame is rendered.
    pub fn open_repo(path: &Path) -> Result<Self, String> {
        // An existing `.jj/` workspace uses the working-copy change view (#33). Detection is
        // read-only; Hallmark never creates `.jj/` implicitly.
        if let Some((jj, repo)) = jj_view::open_jj(path)? {
            let (snapshot, meta) = jj_view::load_jj(&jj, &repo.id)?;
            let mut state = Self::new(0);
            state.title = format!("Hallmark — {} (jj @)", repo.name);
            state.jj = Some(Arc::new(jj));
            state.jj_view.loaded = true;
            state.jj_view.repo_root = Some(PathBuf::from(&repo.root));
            jj_view::apply_capabilities(&mut state);
            state.jj_view.meta = meta;
            state.repo_id = Some(repo.id.clone());
            state.workspace_bar = shell::WorkspaceBarState::from_repo(&repo);
            state.changes.repo_root = Some(PathBuf::from(&repo.root));
            state.theme.set_repo_root(Some(Path::new(&repo.root)));
            state.history = history::HistoryState::from_repo(
                path,
                hallmark_git::history::LoadOptions::default(),
            )
            .unwrap_or_else(|_| history::HistoryState::new(0));
            state.pending_status = Some(format!("Opened {} (jj working copy @)", repo.name));
            state.handle_event(changes::RepoEvent::Loaded(Box::new(snapshot)));
            if state.sessions.is_empty() {
                let session = session::Session::from_jj_workspace(
                    repo.id.clone(),
                    &state.jj_view.meta.change_id,
                    &state.jj_view.meta.description,
                    &state.jj_view.meta.bookmarks,
                    crate::session::unix_now(),
                );
                let _ = state.sessions.add(session);
                tabs::sync_badges(&mut state);
            }
            changes::sync_view(&mut state);
            state.restore_sessions();
            agent_task_tab::load_from_repo(&mut state, Path::new(&repo.root));
            tabs::sync_badges(&mut state);
            crate::operations_timeline::refresh(&mut state);
            return Ok(state);
        }
        let backend = Arc::new(GitBackend::new());
        let repo = block_on(backend.open(path)).map_err(|e| e.to_string())?;
        let snapshot = changes::load_snapshot(&backend, &repo.id, &RiskConfig::default())
            .map_err(|e| e.to_string())?;
        let mut state = Self::new(0);
        state.title = format!("Hallmark — {}", repo.name);
        state.backend = Some(Arc::clone(&backend));
        state.repo_id = Some(repo.id.clone());
        state.workspace_bar = shell::WorkspaceBarState::from_backend(&backend, &repo);
        state.changes.repo_root = Some(PathBuf::from(&repo.root));
        state.theme.set_repo_root(Some(Path::new(&repo.root)));
        state.agent_review = agent_review::AgentReviewState::load_from_repo(Path::new(&repo.root));
        state.changes.capabilities = Some(backend.capabilities());
        state.history =
            history::HistoryState::from_repo(path, hallmark_git::history::LoadOptions::default())
                .unwrap_or_else(|_| history::HistoryState::new(0));
        // Startup-only synchronous load (never inside a frame) so the first frame and headless
        // E2E captures already contain the linear commit chain and worktree dashboard rows.
        if let Ok(commits) = block_on(backend.history_commits(&repo.id)) {
            for commit in &commits {
                if let Ok(out) = block_on(backend.pool().git(
                    [
                        "show",
                        "--numstat",
                        "--format=",
                        "--no-ext-diff",
                        &commit.oid,
                    ],
                    path,
                )) {
                    state.reorder.commit_stats.insert(
                        commit.short_id.clone(),
                        reorder::parse_numstat(&out.stdout_utf8()),
                    );
                }
            }
            state.reorder.commits = commits;
        }
        if let Ok(out) = block_on(
            backend
                .pool()
                .git(["branch", "--format=%(refname:short)"], path),
        ) {
            state.reorder.branches = out
                .stdout_utf8()
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
        }
        state.worktrees.base_path = path.parent().map(Path::to_path_buf);
        if let Ok((rows, _)) = block_on(backend.worktree_rows(&repo.id)) {
            state.worktrees.rows = rows;
        }
        state.pending_status = Some(format!("Opened {}", repo.name));
        state.handle_event(changes::RepoEvent::Loaded(Box::new(snapshot)));
        changes::sync_view(&mut state);
        agent_review::refresh_checkpoints(&mut state);
        agent_review::sync_view(&mut state);
        state.restore_sessions();
        agent_task_tab::load_from_repo(&mut state, Path::new(&repo.root));
        if let Ok((_, git_dir)) = backend.repo_paths(&repo.id) {
            state.lane_board.applied = crate::lane_apply::load_applied_lanes(&git_dir);
            crate::lane_apply::sync_applied_lanes(&mut state);
        }
        tabs::sync_badges(&mut state);
        // Restore an active edit-mode session (#123) from `<git-dir>/hallmark-edit-mode`,
        // including any conflicts from a rebase that stopped mid-edit.
        if let Ok(session) = block_on(backend.edit_mode_session(&repo.id))
            && let Some(session) = session
        {
            state.lane_board.edit_mode_commit = Some(session.target_short_id.clone());
            let git_dir = block_on(hallmark_git::rebase_ops::git_dir(
                backend.pool(),
                Path::new(&repo.root),
            ))
            .ok();
            if let Some(git_dir) = git_dir
                && hallmark_git::rebase_ops::has_in_progress_rewrite(&git_dir)
                && let Ok(conflicts) = block_on(backend.rewrite_conflicts(&repo.id))
            {
                state.reorder.conflicts = conflicts;
                state.reorder.in_progress = Some(format!(
                    "Resolve conflicts while editing {}",
                    session.target_short_id
                ));
            }
        }
        // Surface the one-click plain-language undo button for the latest history rewrite
        // (#122/#123) even after a restart, using the persisted undo snapshot description.
        if let Ok(git_dir) = block_on(hallmark_git::rebase_ops::git_dir(
            backend.pool(),
            Path::new(&repo.root),
        )) && let Some(record) = hallmark_git::rebase_ops::undo_records(&git_dir).first()
        {
            state.lane_board.last_rewrite_undo = Some(record.description.clone());
        }
        // Startup-only load of local stack topology and stack PR badges (#121).
        let trunk = stacked_lanes::trunk_name(&state);
        if let Ok(graph) = block_on(backend.local_stack(&repo.id, Some(&trunk), &[])) {
            state.stacked_lanes.local_graph = Some(graph);
        }
        state.stacked_lanes.pr_views = stacked_lanes::load_pr_views_from_env();
        crate::operations_timeline::refresh(&mut state);
        Ok(state)
    }

    /// Installs the runtime wakeup hook so off-thread Git work and OS theme changes schedule a frame.
    pub fn set_waker(&mut self, waker: Waker) {
        if !self.headless {
            self.theme.install_os_watcher(waker.clone());
        }
        self.waker = Some(waker);
    }

    /// Sets a custom status message that the shell's command executor will not overwrite.
    pub fn set_status(&mut self, message: impl Into<String>) {
        self.status = message.into();
        self.status_pinned = true;
    }

    /// Drains events emitted by off-thread repository tasks.
    pub fn take_events(&mut self) -> Vec<changes::RepoEvent> {
        let mut events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *events)
    }

    /// Drains events emitted by off-thread PR review tasks (#130).
    pub fn take_pr_review_events(&mut self) -> Vec<pr_review::PrReviewEvent> {
        let mut events = self
            .pr_review_events
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *events)
    }

    /// Queues a PR review action on Rune's task pool, or executes it synchronously in headless
    /// E2E mode so captures are deterministic regardless of runner speed.
    pub fn dispatch_pr_review(&mut self, action: pr_review::PrReviewAction) {
        if self.headless {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("headless Tokio runtime");
            let event = rt.block_on(pr_review::perform(action));
            pr_review::handle_event(self, event);
            return;
        }
        let sink = Arc::clone(&self.pr_review_events);
        let waker = self.waker.clone();
        let spawned = rune::task::spawn("hallmark-pr-review", move || {
            // Rune's task threads do not enter a Tokio runtime; forge HTTP clients need
            // one for timeouts and connection pooling.
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("PR review Tokio runtime");
            let event = rt.block_on(pr_review::perform(action));
            sink.lock().unwrap_or_else(|e| e.into_inner()).push(event);
            if let Some(waker) = &waker {
                waker();
            }
        });
        if spawned.is_err() {
            pr_review::handle_event(
                self,
                pr_review::PrReviewEvent::Error {
                    session_id: None,
                    message: "Could not start PR review task".to_owned(),
                },
            );
        }
    }

    /// Queues a repository operation on Rune's task pool, or executes it synchronously in
    /// headless E2E mode for deterministic snapshots.
    pub fn dispatch(&mut self, action: changes::RepoAction) {
        if self.headless {
            let event = changes::perform(
                self.backend.as_ref(),
                self.repo_id.as_ref(),
                &self.pre_push.risk_config,
                action,
            );
            self.handle_event(event);
            return;
        }
        let Some(backend) = self.backend.clone() else {
            self.handle_event(changes::RepoEvent::Error("No repository open".to_owned()));
            return;
        };
        let repo = self.repo_id.clone();
        let risk_config = self.pre_push.risk_config.clone();
        let sink = Arc::clone(&self.events);
        let waker = self.waker.clone();
        let spawned = rune::task::spawn("hallmark-repo", move || {
            let event = changes::perform(Some(&backend), repo.as_ref(), &risk_config, action);
            sink.lock().unwrap_or_else(|e| e.into_inner()).push(event);
            if let Some(waker) = &waker {
                waker();
            }
        });
        if spawned.is_err() {
            self.handle_event(changes::RepoEvent::Error(
                "Could not start background repository task".to_owned(),
            ));
        }
    }

    /// Queues a jj repository operation on Rune's task pool, or executes it synchronously in
    /// headless E2E mode for deterministic snapshots.
    pub fn dispatch_jj(&mut self, action: jj_view::JjAction) {
        if self.headless {
            let event = jj_view::perform(
                self.jj.as_ref(),
                self.repo_id.as_ref(),
                &self.jj_meta,
                action,
            );
            self.handle_event(event);
            return;
        }
        let Some(backend) = self.jj.clone() else {
            self.handle_event(changes::RepoEvent::Error(
                "No jj repository open".to_owned(),
            ));
            return;
        };
        let repo = self.repo_id.clone();
        let sink = Arc::clone(&self.jj_meta);
        let events = Arc::clone(&self.events);
        let waker = self.waker.clone();
        let spawned = rune::task::spawn("hallmark-jj", move || {
            let event = jj_view::perform(Some(&backend), repo.as_ref(), &sink, action);
            events.lock().unwrap_or_else(|e| e.into_inner()).push(event);
            if let Some(waker) = &waker {
                waker();
            }
        });
        if spawned.is_err() {
            self.handle_event(changes::RepoEvent::Error(
                "Could not start background jj task".to_owned(),
            ));
        }
    }

    /// Applies one off-thread repository event to both views and the shared diff viewer.
    pub fn handle_event(&mut self, event: changes::RepoEvent) {
        match event {
            changes::RepoEvent::Loaded(snapshot) => {
                self.changes.apply_snapshot(&snapshot);
                jj_view::drain_jj_meta(self);
                self.pre_push.apply_snapshot(&snapshot);
                if self.view == ViewId::Review {
                    pre_push::sync_view(self);
                } else {
                    changes::sync_view(self);
                }
                agent_review::sync_view(self);
                tabs::sync_badges(self);
                if self.view == ViewId::Focus {
                    focus_pane::sync_view(self);
                }
                let message = self
                    .pending_status
                    .take()
                    .unwrap_or_else(|| format!("Loaded {} change(s)", self.changes.entries.len()));
                self.set_status(message);
                self.changes.last_error = None;
                self.pre_push.last_error = None;
            }
            changes::RepoEvent::Action(message) => {
                self.pending_status = Some(message.clone());
                self.set_status(message);
                self.dispatch(changes::RepoAction::Refresh);
                if self.backend.is_some() {
                    self.dispatch_reorder(reorder::ReorderAction::RefreshHistory);
                    self.dispatch_worktrees(worktree_dashboard::WorktreeAction::Refresh);
                }
            }
            changes::RepoEvent::Discard(snapshot) => {
                self.changes.undo_stack.push(snapshot.clone());
                let message = format!("Discarded {} — press alt+z to undo", snapshot.description);
                self.pending_status = Some(message.clone());
                self.set_status(message);
                self.dispatch(changes::RepoAction::Refresh);
            }
            changes::RepoEvent::Assigned(record) => {
                let message = format!(
                    "Assigned {} to lane {} ({})",
                    record.label(),
                    record.lane_title,
                    record.backend.label()
                );
                let already_listed =
                    self.lane_board
                        .staged
                        .get(&record.lane_id)
                        .is_some_and(|entries| {
                            entries.iter().any(|entry| {
                                entry == &record.path
                                    || entry.starts_with(&format!("{} hunk ", record.path))
                                    || entry.starts_with(&format!("{} line ", record.path))
                            })
                        });
                if !already_listed {
                    self.lane_board
                        .staged
                        .entry(record.lane_id.clone())
                        .or_default()
                        .push(record.label());
                }
                self.assignments.record(record);
                self.assignments.clear_conflicts();
                self.pending_status = Some(message.clone());
                self.set_status(message);
                if self.jj_view.loaded {
                    self.dispatch_jj(jj_view::JjAction::Refresh);
                } else {
                    self.dispatch(changes::RepoAction::Refresh);
                }
                if self.backend.is_some() {
                    self.dispatch_reorder(reorder::ReorderAction::RefreshHistory);
                    self.dispatch_worktrees(worktree_dashboard::WorktreeAction::Refresh);
                }
            }
            changes::RepoEvent::Unassigned { path, key } => {
                if let Some(key) = key {
                    self.assignments.remove(&key);
                } else {
                    self.assignments
                        .records
                        .retain(|record| record.path != path);
                }
                let hunk_prefix = format!("{path} hunk ");
                let line_prefix = format!("{path} line ");
                for entries in self.lane_board.staged.values_mut() {
                    entries.retain(|entry| {
                        entry != &path
                            && !entry.starts_with(&hunk_prefix)
                            && !entry.starts_with(&line_prefix)
                    });
                }
                self.assignments.clear_conflicts();
                let message = format!("Unassigned {path} — restored to Unassigned changes");
                self.pending_status = Some(message.clone());
                self.set_status(message);
                if self.jj_view.loaded {
                    self.dispatch_jj(jj_view::JjAction::Refresh);
                } else {
                    self.dispatch(changes::RepoAction::Refresh);
                }
            }
            changes::RepoEvent::LaneApplied {
                applied,
                undo_op,
                description,
                before,
            } => {
                self.lane_board.apply_notice = Some(description.clone());
                let affected = applied.affected.clone();
                self.lane_board
                    .applied
                    .insert(applied.lane_id.clone(), applied);
                crate::lane_apply::sync_applied_lanes(self);
                crate::operations_timeline::record_lane_operation(
                    self,
                    description.clone(),
                    format!(
                        "Affected files: {}",
                        crate::lane_apply::describe_paths(&affected)
                    ),
                    affected,
                    before,
                    undo_op,
                );
                self.pending_status = Some(description.clone());
                self.set_status(description);
                self.dispatch(changes::RepoAction::Refresh);
                if self.backend.is_some() {
                    self.dispatch_reorder(reorder::ReorderAction::RefreshHistory);
                }
                tabs::sync_badges(self);
            }
            changes::RepoEvent::LaneUnapplied {
                lane_id,
                affected,
                undo_op,
                description,
                before,
                ..
            } => {
                self.lane_board.applied.remove(&lane_id);
                crate::lane_apply::sync_applied_lanes(self);
                self.lane_board.apply_notice = Some(description.clone());
                crate::operations_timeline::record_lane_operation(
                    self,
                    description.clone(),
                    format!(
                        "Affected files: {}",
                        crate::lane_apply::describe_paths(&affected)
                    ),
                    affected,
                    before,
                    undo_op,
                );
                self.pending_status = Some(description.clone());
                self.set_status(description);
                self.dispatch(changes::RepoAction::Refresh);
                if self.backend.is_some() {
                    self.dispatch_reorder(reorder::ReorderAction::RefreshHistory);
                }
                tabs::sync_badges(self);
            }
            changes::RepoEvent::Conflicts(explanations) => {
                self.assignments.set_conflicts(explanations);
                self.pending_status = None;
                self.changes.last_error = Some("Assignment blocked by conflicts".to_owned());
                self.dispatch(changes::RepoAction::Refresh);
                self.set_status(
                    "Assignment blocked by conflicts — resolve in the conflict resolver",
                );
            }
            changes::RepoEvent::Verified(verification) => {
                self.pending_status = None;
                self.set_status(format!("Verify: {:?}", verification.status));
                pre_push::record_verification(self, verification.clone());
                agent_review::record_verification(self, &verification);
            }
            changes::RepoEvent::Error(err) => {
                self.pending_status = None;
                self.changes.last_error = Some(err.clone());
                self.pre_push.last_error = Some(err.clone());
                jj_view::record_error(self, &err);
                self.set_status(err);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_a_large_deterministic_diff() {
        let a = State::new(2_000);
        let b = State::new(2_000);
        assert_eq!(a.lines.len(), 2_000);
        assert_eq!(a.lines, b.lines);
        assert_eq!(a.lines[0].kind, '@');
        assert_eq!(a.hunk_lines.len(), 20);
    }

    #[test]
    fn headless_frame_builds_the_diff_view() {
        let state = State::new(500);
        let rt = headless_runtime(state);
        assert!(rt.find("hallmark-window").is_some());
        assert!(rt.find("diff-header").is_some());
        assert!(rt.find("diff-viewport").is_some());
        let tree = rt.accessibility_json().to_string();
        assert!(tree.contains("Hallmark"), "tree: {tree}");
    }

    fn mounted_row_indices(rt: &rune::Runtime<State>) -> Vec<usize> {
        let mut indices: Vec<usize> = rt
            .elements()
            .iter()
            .filter_map(|e| e.key.as_deref())
            .filter_map(|k| k.strip_prefix("diff-line-"))
            .filter_map(|n| n.parse().ok())
            .collect();
        indices.sort_unstable();
        indices.dedup();
        indices
    }

    #[test]
    fn scrolls_a_large_buffer_without_mounting_every_row() {
        let mut rt = headless_runtime(State::new(2_000));
        let initial = mounted_row_indices(&rt);
        assert!(!initial.is_empty(), "no diff rows mounted");
        assert!(
            initial.len() < 300,
            "virtual_rows should mount a window of rows, not all 2000: {}",
            initial.len()
        );
        assert_eq!(initial[0], 0);

        let (x, y) = rt.find("diff-viewport").expect("diff viewport");
        rt.wheel(x, y, -4_000.0);
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        let scrolled = mounted_row_indices(&rt);
        assert!(
            scrolled[0] > initial[0],
            "wheel did not scroll the virtualized diff: {} -> {}",
            initial[0],
            scrolled[0]
        );
        assert!(
            scrolled.len() < 300,
            "still virtualized after scroll: {}",
            scrolled.len()
        );
    }
}

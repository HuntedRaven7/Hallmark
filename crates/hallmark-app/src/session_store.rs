//! Versioned on-disk session store and workspace restore (#116).
//!
//! Persists the M7 workspace as `.hallmark/sessions.json` inside the repository root:
//! open tabs and lane assignments, active tab, per-tab selected lane/hunk, reviewed marks,
//! target branch, and layout state. The file is a local UI cache, never a source of truth
//! for repository contents: loading a missing, legacy, corrupt or future-version file always
//! falls back to a clean default without failing startup.
//!
//! Design constraints (ADR 0001 / ADR 0006):
//! - No file I/O in the frame loop. Reads happen once at startup; writes happen on session
//!   transitions (via [`crate::State::schedule_session_persistence`]) or explicitly in tests.
//! - No credentials or secrets: only a whitelisted set of serde-safe fields is written,
//!   free text is scrubbed for token-like patterns, and paths are stored relative to the
//!   repository's parent directory wherever possible.
//! - Headless E2E captures disable persistence by default (via [`persistence_enabled`] or
//!   `State::headless`), so snapshots stay deterministic. Set `HALLMARK_SESSION_STORE=1` in
//!   an E2E capture to explicitly exercise launch-time restore.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use hallmark_core::RepoId;
use rune::task;
use serde::{Deserialize, Serialize};

use crate::State;
use crate::diff_view::{DiffSide, LineAnchor};
use crate::session::{SessionId, SessionRegistry, unix_now};
use crate::shell::ViewId;

/// Current on-disk schema version.
pub const STORE_VERSION: u32 = 1;
/// Local-state directory inside the repository root (gitignored).
pub const STORE_DIR: &str = ".hallmark";
/// Versioned session store file name inside [`STORE_DIR`].
pub const STORE_FILE: &str = "sessions.json";

/// Repo-relative forward-slash path and hunk index reviewed by the user.
pub type ReviewMark = (String, usize);

/// Granularity of a working-tree-to-lane assignment.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum AssignmentGranularity {
    #[default]
    File,
    Hunk,
    Line,
}

/// Which focus pane the workspace was using.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FocusPane {
    #[default]
    Diff,
    HugeDiff,
}

/// Serde-safe equivalent of [`diff_view::LineAnchor`] with a relative path.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LineAnchorRecord {
    pub path: String,
    pub side: String,
    pub old_line: Option<u64>,
    pub new_line: Option<u64>,
    pub hunk_index: usize,
    pub line_index: usize,
}

impl LineAnchorRecord {
    #[must_use]
    pub fn from_diff_view(anchor: &LineAnchor, base: &Path) -> Self {
        Self {
            path: relativize_path(base, &anchor.path),
            side: match anchor.side {
                DiffSide::Old => "old",
                DiffSide::New => "new",
            }
            .to_owned(),
            old_line: anchor.old_line,
            new_line: anchor.new_line,
            hunk_index: anchor.hunk_index,
            line_index: anchor.line_index,
        }
    }

    #[must_use]
    pub fn to_diff_view(&self, base: &Path) -> LineAnchor {
        LineAnchor {
            path: resolve_path(base, &self.path),
            side: if self.side == "old" {
                DiffSide::Old
            } else {
                DiffSide::New
            },
            old_line: self.old_line,
            new_line: self.new_line,
            hunk_index: self.hunk_index,
            line_index: self.line_index,
        }
    }
}

/// Per-tab UI selection, scroll and review state (ADR 0006 `SessionTab`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TabState {
    pub session_id: SessionId,
    pub selected_lane: Option<usize>,
    /// Selected hunk in the Focus pane (0-based).
    pub selected_hunk: Option<usize>,
    /// Selected diff line anchor in the Focus pane.
    pub selected_anchor: Option<LineAnchorRecord>,
    pub focus_scroll: f32,
    pub lane_scroll: f32,
    pub filter: String,
    /// Reviewed `(relative path, hunk index)` marks for this tab.
    pub review_marks: BTreeSet<ReviewMark>,
    pub target_branch: Option<String>,
    pub order: usize,
}

/// Exact portion of the working tree assigned to a lane or commit card (ADR 0006 `Assignment`).
///
/// Contains no backend-specific `HunkSelection` or jj operation ids: those are regenerated
/// from the working tree on restore.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AssignmentRecord {
    pub id: String,
    pub session_id: SessionId,
    pub lane_id: String,
    pub card_id: Option<String>,
    /// Repo-relative forward-slash path.
    pub path: String,
    pub granularity: AssignmentGranularity,
    pub anchor: Option<LineAnchorRecord>,
    pub hunk_index: Option<usize>,
    pub line_indices: Vec<usize>,
    pub order: usize,
}

/// Workspace-wide layout state persisted across restarts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayoutState {
    pub view: String,
    pub sidebar_open: bool,
    pub active_session_id: Option<SessionId>,
    pub tab_scroll: f32,
    pub unassigned_scroll: f32,
    pub lane_scroll: f32,
    pub focus_scroll: f32,
    pub focus_width: f32,
    pub lane_width: f32,
    pub nav_rail_width: f32,
    pub focus_pane: FocusPane,
    pub filter: String,
    /// Active split orientation (`"horizontal"` or `"vertical"`), when a split is open (#132).
    pub split_axis: Option<String>,
    /// Sash position of pane 1 (`0.2..=0.8`).
    pub split_ratio: f32,
    /// Focused split pane (`0` or `1`).
    pub split_focus: usize,
    /// Whether hunk navigation is synchronized across split panes.
    pub split_sync: bool,
    /// Session displayed in each split pane.
    pub split_pane_sessions: Vec<Option<SessionId>>,
    /// Active repository tab group key.
    pub active_tab_group: Option<String>,
    /// Per-repository target branch chosen in the tab group bar.
    pub tab_group_targets: BTreeMap<String, String>,
}

/// Relative repository identity recorded in the store.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoRecord {
    pub name: String,
    /// Repository root relative to [`store_base`] (e.g. `repo` or `.`).
    pub root: String,
    /// Opaque id or relative path; never an absolute user path.
    pub repo_id: Option<String>,
    /// Isolated worktree paths relative to [`store_base`].
    pub worktrees: Vec<String>,
    pub updated_at: i64,
}

/// Versioned JSON envelope for `.hallmark/sessions.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionStore {
    pub version: u32,
    pub repo: RepoRecord,
    pub registry: SessionRegistry,
    pub tabs: BTreeMap<SessionId, TabState>,
    pub assignments: Vec<AssignmentRecord>,
    pub layout: LayoutState,
}

impl SessionStore {
    /// An empty store stamped with the current schema version.
    #[must_use]
    pub fn current() -> Self {
        Self {
            version: STORE_VERSION,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.registry.is_empty() && self.tabs.is_empty() && self.assignments.is_empty()
    }

    #[must_use]
    pub fn tab(&self, id: &SessionId) -> Option<&TabState> {
        self.tabs.get(id)
    }

    #[must_use]
    pub fn tab_mut(&mut self, id: &SessionId) -> Option<&mut TabState> {
        self.tabs.get_mut(id)
    }

    #[must_use]
    pub fn reviewed_marks(&self, id: &SessionId) -> Option<&BTreeSet<ReviewMark>> {
        self.tabs.get(id).map(|tab| &tab.review_marks)
    }

    #[must_use]
    pub fn target_branch(&self, id: &SessionId) -> Option<&str> {
        self.tabs
            .get(id)
            .and_then(|tab| tab.target_branch.as_deref())
            .or_else(|| {
                self.registry
                    .find(id)
                    .and_then(|session| session.target_branch.as_deref())
            })
    }

    /// Assignments for `session_id` (and optionally a single `lane_id`).
    pub fn assignments_for<'a>(
        &'a self,
        session_id: &'a SessionId,
        lane_id: Option<&'a str>,
    ) -> impl Iterator<Item = &'a AssignmentRecord> + 'a {
        self.assignments.iter().filter(move |assignment| {
            assignment.session_id == *session_id
                && lane_id.is_none_or(|lane| assignment.lane_id == lane)
        })
    }

    /// Snapshots `state` into a sanitized, path-relative store.
    #[must_use]
    pub fn from_state(state: &State, root: &Path) -> Self {
        let base = store_base(root);
        let mut registry = state.sessions.clone();
        let mut worktrees = BTreeSet::new();
        for session in registry.sessions_mut() {
            sanitize_session(session, &base, &mut worktrees);
        }

        let mut tabs = state.session_store.tabs.clone();
        for session in registry.sessions() {
            let order = tabs.len();
            let tab = tabs.entry(session.id.clone()).or_insert_with(|| TabState {
                session_id: session.id.clone(),
                order,
                ..TabState::default()
            });
            tab.session_id = session.id.clone();
            if tab.selected_lane.is_none() {
                tab.selected_lane = Some(session.selected_lane);
            }
            if tab.target_branch.is_none() {
                tab.target_branch = session.target_branch.clone();
            }
            if tab.selected_hunk.is_none() && state.sessions.active_id() == Some(&session.id) {
                tab.selected_hunk = Some(state.selected_hunk);
                if let Some(anchor) = state.diff_view.selected_anchor() {
                    tab.selected_anchor = Some(LineAnchorRecord::from_diff_view(anchor, &base));
                }
            }
            sanitize_tab(tab);
        }
        tabs.retain(|id, tab| tab.session_id == *id && registry.find(id).is_some());

        let mut assignments = state.session_store.assignments.clone();
        for assignment in &mut assignments {
            sanitize_assignment(assignment);
        }
        assignments.retain(|a| !a.path.is_empty() && registry.find(&a.session_id).is_some());

        let layout = LayoutState {
            view: view_name(state.view).to_owned(),
            sidebar_open: state.sidebar_open,
            active_session_id: registry.active_id().cloned(),
            focus_pane: state.session_store.layout.focus_pane,
            focus_width: finite_scroll(state.session_store.layout.focus_width),
            lane_width: finite_scroll(state.session_store.layout.lane_width),
            nav_rail_width: finite_scroll(state.session_store.layout.nav_rail_width),
            tab_scroll: finite_scroll(state.session_store.layout.tab_scroll),
            unassigned_scroll: finite_scroll(state.session_store.layout.unassigned_scroll),
            lane_scroll: finite_scroll(state.session_store.layout.lane_scroll),
            focus_scroll: finite_scroll(state.session_store.layout.focus_scroll),
            filter: redact_secrets(&state.session_store.layout.filter),
            split_axis: state.lane_board.split.map(|axis| {
                match axis {
                    crate::lane_board::SplitAxis::Horizontal => "horizontal",
                    crate::lane_board::SplitAxis::Vertical => "vertical",
                }
                .to_owned()
            }),
            split_ratio: crate::split_view::SplitViewState::clamp_ratio(state.split_view.ratio),
            split_focus: state.lane_board.split_focus.min(1),
            split_sync: state.lane_board.split_sync,
            split_pane_sessions: state
                .split_view
                .panes
                .iter()
                .map(|pane| pane.session_id.clone())
                .collect(),
            active_tab_group: state
                .tabs
                .groups
                .active
                .as_deref()
                .map(|key| sanitize_repo_id(&base, key)),
            tab_group_targets: state
                .tabs
                .groups
                .groups
                .iter()
                .filter_map(|(key, group)| {
                    group
                        .target_branch
                        .as_deref()
                        .map(|target| (sanitize_repo_id(&base, key), redact_secrets(target)))
                })
                .collect(),
        };
        let mut store = Self {
            version: STORE_VERSION,
            repo: RepoRecord {
                name: redact_secrets(&root.file_name().map_or_else(
                    || "workspace".to_owned(),
                    |name| name.to_string_lossy().into_owned(),
                )),
                root: relativize_path(&base, &root.to_string_lossy()),
                repo_id: state
                    .repo_id
                    .as_ref()
                    .map(|id| sanitize_repo_id(&base, id.as_str())),
                worktrees: worktrees.into_iter().collect(),
                updated_at: unix_now(),
            },
            registry,
            tabs,
            assignments,
            layout,
        };
        let _ = store.sanitize();
        store
    }

    /// Restores this snapshot into `state`, rebasing stored paths and repo ids onto `root`.
    pub fn apply_to_state(&self, state: &mut State, root: &Path) {
        let base = store_base(root);
        let mut registry = self.registry.clone();
        for session in registry.sessions_mut() {
            if let Some(live_id) = &state.repo_id {
                session.repo_id = live_id.clone();
            }
            for lane in &mut session.lanes {
                if let Some(path) = &mut lane.worktree_path {
                    *path = resolve_path(&base, path);
                }
            }
            if session.selected_lane >= session.lanes.len() {
                session.selected_lane = session.lanes.len().saturating_sub(1);
            }
        }
        state.sessions = registry;
        state.view = parse_view(&self.layout.view);
        state.sidebar_open = self.layout.sidebar_open;
        state.lane_board.split = match self.layout.split_axis.as_deref() {
            Some("horizontal") => Some(crate::lane_board::SplitAxis::Horizontal),
            Some("vertical") => Some(crate::lane_board::SplitAxis::Vertical),
            _ => None,
        };
        state.lane_board.split_focus = self.layout.split_focus.min(1);
        state.lane_board.split_sync = self.layout.split_sync;
        state.split_view.ratio =
            crate::split_view::SplitViewState::clamp_ratio(self.layout.split_ratio);
        for (index, pane) in state.split_view.panes.iter_mut().enumerate() {
            pane.session_id = self
                .layout
                .split_pane_sessions
                .get(index)
                .and_then(|id| id.clone())
                .filter(|id| state.sessions.find(id).is_some());
        }
        for (key, target) in &self.layout.tab_group_targets {
            let group = state.tabs.groups.groups.entry(key.clone()).or_default();
            group.repo = key.clone();
            group.target_branch = Some(target.clone());
        }
        state.tabs.groups.active = self.layout.active_tab_group.clone();
        crate::tabs::sync_groups(state);
        state.session_store = self.clone();

        let active = state.sessions.active_id().cloned();
        if let Some(tab) = active.as_ref().and_then(|id| self.tabs.get(id)) {
            let hunk = tab.selected_hunk.unwrap_or(0);
            state.selected_hunk = hunk;
            state.diff_view.select_hunk(hunk);
            if let Some(anchor) = &tab.selected_anchor {
                let anchor = anchor.to_diff_view(&base);
                state.diff_view.select_anchor(anchor.clone());
                if state.view == ViewId::Changes {
                    state.changes.selected_line = Some(anchor);
                }
            }
        }
    }

    /// Validates and repairs a parsed or constructed store, returning repair descriptions.
    pub fn sanitize(&mut self) -> Vec<String> {
        let mut repairs = Vec::new();
        if self.version > STORE_VERSION {
            repairs.push(format!("unexpected version {}", self.version));
            self.version = STORE_VERSION;
        } else if self.version == 0 {
            // Legacy stores without a version field are migrated in place.
            self.version = STORE_VERSION;
        }
        for note in self.registry.sanitize_in_place() {
            repairs.push(note);
        }
        for session in self.registry.sessions_mut() {
            if redact_secrets_in_session(session) {
                repairs.push("redacted sensitive text".to_owned());
            }
            for lane in &mut session.lanes {
                if let Some(path) = &mut lane.worktree_path {
                    let clean = sanitize_relative_path(path);
                    if clean != *path {
                        *path = clean;
                        repairs.push("normalized worktree path".to_owned());
                    }
                }
            }
        }
        for (id, tab) in &mut self.tabs {
            let mut dirty = tab.session_id != *id;
            tab.session_id = id.clone();
            if self.registry.find(id).is_none() {
                repairs.push(format!("dropped orphan tab {id}"));
                continue;
            }
            dirty |= redact_secrets_in_tab(tab);
            dirty |= normalize_marks(&mut tab.review_marks);
            tab.focus_scroll = finite_scroll(tab.focus_scroll);
            tab.lane_scroll = finite_scroll(tab.lane_scroll);
            if let Some(anchor) = &mut tab.selected_anchor {
                let path = sanitize_relative_path(&anchor.path);
                if path != anchor.path {
                    anchor.path = path;
                    dirty = true;
                }
            }
            if dirty {
                repairs.push(format!("sanitized tab {id}"));
            }
        }
        for session in self.registry.sessions() {
            let order = self.tabs.len();
            self.tabs
                .entry(session.id.clone())
                .or_insert_with(|| TabState {
                    session_id: session.id.clone(),
                    selected_lane: Some(session.selected_lane),
                    target_branch: session.target_branch.clone(),
                    order,
                    ..TabState::default()
                });
        }
        self.tabs
            .retain(|id, tab| tab.session_id == *id && self.registry.find(id).is_some());

        let mut assignments = std::mem::take(&mut self.assignments);
        for assignment in &mut assignments {
            sanitize_assignment(assignment);
        }
        assignments.retain(|a| !a.path.is_empty() && self.registry.find(&a.session_id).is_some());
        self.assignments = assignments;

        self.layout.view = redact_secrets(&self.layout.view);
        self.layout.filter = redact_secrets(&self.layout.filter);
        self.layout.active_session_id = self.registry.active_id().cloned();
        self.layout.tab_scroll = finite_scroll(self.layout.tab_scroll);
        self.layout.unassigned_scroll = finite_scroll(self.layout.unassigned_scroll);
        self.layout.lane_scroll = finite_scroll(self.layout.lane_scroll);
        self.layout.focus_scroll = finite_scroll(self.layout.focus_scroll);
        self.layout.focus_width = finite_scroll(self.layout.focus_width);
        self.layout.lane_width = finite_scroll(self.layout.lane_width);
        self.layout.nav_rail_width = finite_scroll(self.layout.nav_rail_width);
        self.layout.split_axis = match self.layout.split_axis.as_deref() {
            Some("horizontal" | "vertical") => self.layout.split_axis.clone(),
            _ => {
                if self.layout.split_axis.is_some() {
                    repairs.push("cleared invalid split axis".to_owned());
                }
                None
            }
        };
        if self.layout.split_ratio != 0.0 {
            let clamped_ratio =
                crate::split_view::SplitViewState::clamp_ratio(self.layout.split_ratio);
            if (clamped_ratio - self.layout.split_ratio).abs() > f32::EPSILON {
                repairs.push("clamped split ratio".to_owned());
            }
            self.layout.split_ratio = clamped_ratio;
        }
        if self.layout.split_focus > 1 {
            self.layout.split_focus = 0;
            repairs.push("clamped split focus".to_owned());
        }
        self.layout.split_pane_sessions.truncate(2);
        self.layout.split_pane_sessions.retain(|id| {
            id.as_ref()
                .is_none_or(|id| self.registry.find(id).is_some())
        });
        let known_repo = |key: &str| {
            self.registry
                .sessions()
                .iter()
                .any(|session| session.repo_id.as_str() == key)
        };
        let active_group = self
            .layout
            .active_tab_group
            .as_deref()
            .map(redact_secrets)
            .filter(|key| known_repo(key));
        self.layout.active_tab_group = active_group;
        let targets = std::mem::take(&mut self.layout.tab_group_targets);
        self.layout.tab_group_targets = targets
            .into_iter()
            .filter(|(key, _)| known_repo(key))
            .map(|(key, target)| {
                (
                    redact_secrets(key.as_str()),
                    redact_secrets(target.as_str()),
                )
            })
            .collect();
        self.repo.root = sanitize_relative_path(&self.repo.root);
        self.repo.name = redact_secrets(&self.repo.name);
        self.repo.repo_id = self
            .repo
            .repo_id
            .as_deref()
            .map(sanitize_relative_path)
            .filter(|id| !id.is_empty());
        self.repo.worktrees = std::mem::take(&mut self.repo.worktrees)
            .into_iter()
            .map(|path| sanitize_relative_path(&path))
            .filter(|path| !path.is_empty())
            .collect();
        repairs
    }
}

/// How the store was resolved at startup. Never an error that prevents launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadStatus {
    /// Current-version store loaded cleanly.
    Loaded,
    /// No store file exists yet.
    Missing,
    /// An older schema was migrated to [`STORE_VERSION`].
    Migrated { from: u32 },
    /// File was corrupt, semantically invalid or from a newer unsupported version; defaults used.
    Recovered { reason: String },
    /// Persistence is disabled (headless E2E or explicit flag), so no disk read occurred.
    Disabled,
}

impl fmt::Display for LoadStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Loaded => f.write_str("session store loaded"),
            Self::Missing => f.write_str("session store missing"),
            Self::Migrated { from } => write!(f, "migrated session store from v{from}"),
            Self::Recovered { reason } => write!(f, "recovered default session store: {reason}"),
            Self::Disabled => f.write_str("session persistence disabled"),
        }
    }
}

/// Errors from explicit store reads/writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    Io(String),
    Serialize(String),
    UnsupportedVersion(u32),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "session store I/O error: {err}"),
            Self::Serialize(err) => write!(f, "session store serialization error: {err}"),
            Self::UnsupportedVersion(version) => {
                write!(f, "unsupported session store version {version}")
            }
        }
    }
}

impl std::error::Error for StoreError {}

/// Path of the versioned store inside `root` (`.hallmark/sessions.json`).
#[must_use]
pub fn store_path(root: &Path) -> PathBuf {
    root.join(STORE_DIR).join(STORE_FILE)
}

/// Base directory used to keep stored paths relative: the repository's parent directory.
#[must_use]
pub fn store_base(root: &Path) -> PathBuf {
    root.parent().unwrap_or(root).to_path_buf()
}

/// Whether the process was launched in a headless/E2E context.
#[must_use]
pub fn headless_requested() -> bool {
    if env_flag("HALLMARK_E2E") || env_flag("HALLMARK_HEADLESS") {
        return true;
    }
    std::env::args_os().any(|arg| {
        let arg = arg.to_string_lossy();
        let flag = arg.as_ref();
        flag == "--snap"
            || flag == "--tree"
            || flag == "--script"
            || flag == "--hallmark-headless"
            || flag.starts_with("--snap=")
            || flag.starts_with("--tree=")
            || flag.starts_with("--script=")
    })
}

/// Whether session persistence should read or write `.hallmark/sessions.json`.
///
/// `HALLMARK_SESSION_STORE` explicitly overrides headless detection so E2E restart tests can
/// opt in while all other headless captures stay deterministic.
#[must_use]
pub fn persistence_enabled() -> bool {
    if let Ok(value) = std::env::var("HALLMARK_SESSION_STORE") {
        let value = value.to_ascii_lowercase();
        if matches!(value.as_str(), "0" | "false" | "off" | "no" | "disabled") {
            return false;
        }
        if matches!(value.as_str(), "1" | "true" | "on" | "yes" | "enabled") {
            return true;
        }
    }
    if env_flag("HALLMARK_NO_SESSION_STORE") || env_flag("HALLMARK_DISABLE_PERSISTENCE") {
        return false;
    }
    !headless_requested()
}

/// Loads the store for `root`, falling back to a clean current-version default on any failure.
#[must_use]
pub fn load(root: &Path) -> (SessionStore, LoadStatus) {
    let path = store_path(root);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return (SessionStore::current(), LoadStatus::Missing);
        }
        Err(err) => {
            return (
                SessionStore::current(),
                LoadStatus::Recovered {
                    reason: format!("could not read {}: {err}", path.display()),
                },
            );
        }
    };
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(err) => {
            return (
                SessionStore::current(),
                LoadStatus::Recovered {
                    reason: format!("invalid UTF-8: {err}"),
                },
            );
        }
    };
    load_str(text)
}

/// Pure JSON loader used by tests and migration tooling.
#[must_use]
pub fn load_str(json: &str) -> (SessionStore, LoadStatus) {
    let value: serde_json::Value = match serde_json::from_str(json) {
        Ok(value) => value,
        Err(err) => {
            return (
                SessionStore::current(),
                LoadStatus::Recovered {
                    reason: format!("malformed JSON: {err}"),
                },
            );
        }
    };
    if !value.is_object() {
        return (
            SessionStore::current(),
            LoadStatus::Recovered {
                reason: "store root must be a JSON object".to_owned(),
            },
        );
    }
    let version = value
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    if version > u64::from(STORE_VERSION) {
        return (
            SessionStore::current(),
            LoadStatus::Recovered {
                reason: format!("unsupported future version {version}"),
            },
        );
    }
    let mut store: SessionStore = match serde_json::from_value(value) {
        Ok(store) => store,
        Err(err) => {
            return (
                SessionStore::current(),
                LoadStatus::Recovered {
                    reason: format!("invalid store fields: {err}"),
                },
            );
        }
    };
    let repaired = store.sanitize();
    if !repaired.is_empty() {
        return (
            store,
            LoadStatus::Recovered {
                reason: repaired.join("; "),
            },
        );
    }
    if version < u64::from(STORE_VERSION) {
        return (
            store,
            LoadStatus::Migrated {
                from: version as u32,
            },
        );
    }
    (store, LoadStatus::Loaded)
}

/// Atomically writes `store` to `.hallmark/sessions.json` under `root`.
pub fn save(root: &Path, store: &SessionStore) -> Result<(), StoreError> {
    let existing_version = fs::read_to_string(store_path(root))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| value.get("version").and_then(serde_json::Value::as_u64));
    if let Some(version) = existing_version
        && version > u64::from(STORE_VERSION)
    {
        return Err(StoreError::UnsupportedVersion(version as u32));
    }
    let dir = root.join(STORE_DIR);
    fs::create_dir_all(&dir).map_err(|err| StoreError::Io(err.to_string()))?;
    let tmp = dir.join(format!("{STORE_FILE}.{}.tmp", std::process::id()));
    let mut clean = store.clone();
    clean.sanitize();
    let bytes =
        serde_json::to_vec_pretty(&clean).map_err(|err| StoreError::Serialize(err.to_string()))?;
    fs::write(&tmp, &bytes).map_err(|err| StoreError::Io(err.to_string()))?;
    let path = store_path(root);
    // `fs::rename` over an existing destination fails on Windows; remove first there.
    let _ = fs::remove_file(&path);
    if let Err(err) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(StoreError::Io(err.to_string()));
    }
    Ok(())
}

/// Converts `path` to a forward-slash path relative to `base`, keeping sibling worktrees
/// relative and dropping absolute locations outside `base` (no user home paths in JSON).
#[must_use]
pub fn relativize_path(base: &Path, path: &str) -> String {
    let path = redact_secrets(path);
    if path.is_empty() || path.contains("://") || path.starts_with('~') {
        return Path::new(&path)
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    }
    let candidate = Path::new(&path);
    let absolute = if candidate.is_absolute() || candidate.has_root() {
        candidate.to_path_buf()
    } else {
        base.join(Path::new(&sanitize_relative_path(&path)))
    };
    match absolute.strip_prefix(base) {
        Ok(relative) => normalize_components(relative),
        Err(_) => candidate
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned()),
    }
}

/// Resolves a stored relative path against `base` into a lexical absolute path.
#[must_use]
pub fn resolve_path(base: &Path, stored: &str) -> String {
    if stored.is_empty() {
        return String::new();
    }
    let candidate = Path::new(stored);
    let absolute = if candidate.is_absolute() || candidate.has_root() {
        candidate.to_path_buf()
    } else {
        base.join(candidate)
    };
    normalize_components(&absolute)
}

/// Redacts URL credentials, bearer tokens and common forge token patterns from free text.
#[must_use]
pub fn redact_secrets(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut out = text.to_owned();
    // scheme://user:password@host -> scheme://[redacted]@host
    if let Some(scheme_end) = out.find("://") {
        let after_scheme = scheme_end + 3;
        if let Some(rel_at) = out[after_scheme..].find('@') {
            let at = after_scheme + rel_at;
            if !out[after_scheme..at].contains('/') {
                out.replace_range(after_scheme..at, "[redacted]");
            }
        }
    }
    let lower = out.to_ascii_lowercase();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    if let Some(bearer) = lower.find("bearer ") {
        let start = bearer + 7;
        let end = out[start..]
            .find(|c: char| c.is_whitespace() || c == ',' || c == ';')
            .map_or(out.len(), |offset| start + offset);
        if end > start {
            ranges.push((start, end));
        }
    }
    for key in [
        "token=",
        "password=",
        "secret=",
        "api_key=",
        "apikey=",
        "authorization:",
    ] {
        let mut cursor = 0;
        while let Some(rel) = lower[cursor..].find(key) {
            let start = cursor + rel + key.len();
            let end = out[start..]
                .find(|c: char| c.is_whitespace() || c == ',' || c == ';' || c == '&')
                .map_or(out.len(), |offset| start + offset);
            if end > start {
                ranges.push((start, end));
            }
            cursor = start;
        }
    }
    for prefix in [
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "sk-",
    ] {
        let mut cursor = 0;
        while let Some(rel) = lower[cursor..].find(prefix) {
            let start = cursor + rel;
            let mut end = start + prefix.len();
            for ch in out[end..].chars() {
                if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                    end += ch.len_utf8();
                } else {
                    break;
                }
            }
            // Require a plausible token body so ordinary words like "task-fix" are untouched.
            let min_body = if prefix == "sk-" { 12 } else { 8 };
            if end >= start + prefix.len() + min_body {
                ranges.push((start, end));
            }
            cursor = end.max(cursor + 1);
        }
    }
    ranges.sort_unstable_by_key(|(start, _)| *start);
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    for (start, end) in merged.into_iter().rev() {
        out.replace_range(start..end, "[redacted]");
    }
    out
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

impl State {
    /// Reports the repository root used for session store reads and writes.
    #[must_use]
    pub fn repo_root(&self) -> Option<PathBuf> {
        self.changes
            .repo_root
            .clone()
            .or_else(|| self.jj_view.repo_root.clone())
            .or_else(|| {
                self.repo_id.as_ref().and_then(|id| {
                    let path = Path::new(id.as_str());
                    path.is_dir().then(|| path.to_path_buf())
                })
            })
    }

    /// Restores workspace state once at launch (never from the frame loop).
    pub fn restore_sessions(&mut self) -> LoadStatus {
        let status = if self.headless || !persistence_enabled() {
            LoadStatus::Disabled
        } else {
            match self.repo_root() {
                Some(root) => {
                    let (store, status) = load(&root);
                    if !store.is_empty() {
                        store.apply_to_state(self, &root);
                        self.status = format!(
                            "Restored {} session(s) from {STORE_FILE}",
                            store.registry.len()
                        );
                    }
                    self.session_store = store;
                    status
                }
                None => LoadStatus::Missing,
            }
        };
        self.session_store_status = status.clone();
        status
    }

    /// Persists the current workspace synchronously (used by startup and deterministic tests).
    pub fn persist_sessions(&self) -> Result<(), StoreError> {
        if self.headless || !persistence_enabled() {
            return Ok(());
        }
        let Some(root) = self.repo_root() else {
            return Ok(());
        };
        let store = SessionStore::from_state(self, &root);
        save(&root, &store)
    }

    /// Schedules an off-thread save on a session transition; no I/O occurs in `view`.
    ///
    /// Returns whether a background task was started. Headless runs never write to disk.
    pub fn schedule_session_persistence(&self) -> bool {
        if self.headless || !persistence_enabled() {
            return false;
        }
        let Some(root) = self.repo_root() else {
            return false;
        };
        let store = SessionStore::from_state(self, &root);
        let waker = self.waker.clone();
        task::spawn("hallmark-sessions", move || {
            let _ = save(&root, &store);
            if let Some(waker) = &waker {
                waker();
            }
        })
        .is_ok()
    }
}

fn view_name(view: ViewId) -> &'static str {
    match view {
        ViewId::Changes => "changes",
        ViewId::Review => "review",
        ViewId::History => "history",
        ViewId::Worktrees => "worktrees",
        ViewId::Keymap => "keymap",
        ViewId::Focus => "focus",
        ViewId::PullRequest => "pr_review",
        ViewId::AgentTask => "agent_task",
    }
}

fn parse_view(name: &str) -> ViewId {
    match name {
        "pr_review" => ViewId::PullRequest,
        "agent_task" => ViewId::AgentTask,
        "focus" => ViewId::Focus,
        "review" => ViewId::Review,
        "history" => ViewId::History,
        "worktrees" => ViewId::Worktrees,
        "keymap" => ViewId::Keymap,
        _ => ViewId::Changes,
    }
}

fn finite_scroll(value: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        0.0
    }
}

fn normalize_components(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => {
                parts.push(prefix.as_os_str().to_string_lossy().into_owned());
            }
            Component::RootDir => {
                if parts.is_empty() {
                    parts.push(String::new());
                }
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if parts
                    .last()
                    .is_some_and(|part| part != ".." && !part.is_empty())
                {
                    parts.pop();
                } else if parts.last().is_none_or(|part| part != "..") {
                    parts.push("..".to_owned());
                }
            }
            Component::Normal(name) => parts.push(name.to_string_lossy().into_owned()),
        }
    }
    if parts.len() == 1 && parts[0].is_empty() {
        "/".to_owned()
    } else {
        parts.join("/")
    }
}

/// Rejects absolute paths, URLs and home-relative paths in stored fields, keeping only a
/// clean relative path (or the final file name for out-of-tree absolute locations).
#[must_use]
pub fn sanitize_relative_path(path: &str) -> String {
    let redacted = redact_secrets(path);
    if redacted.is_empty() {
        return String::new();
    }
    if redacted.contains("://") || redacted.starts_with('~') {
        return Path::new(&redacted)
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    }
    let candidate = Path::new(&redacted);
    // Treat root-relative Unix paths as absolute on every platform so `/home/...`
    // never leaks into the store from a Windows host.
    if candidate.is_absolute() || candidate.has_root() {
        return candidate
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    }
    let mut parts: Vec<String> = Vec::new();
    for component in candidate.components() {
        match component {
            Component::Normal(name) => parts.push(name.to_string_lossy().into_owned()),
            Component::ParentDir => {
                if !parts.is_empty() && parts.last().is_some_and(|last| last != "..") {
                    parts.pop();
                }
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    parts.join("/")
}

fn sanitize_repo_id(base: &Path, id: &str) -> String {
    let clean = redact_secrets(id);
    if Path::new(&clean).is_absolute() || clean.contains('/') || clean.contains('\\') {
        relativize_path(base, &clean)
    } else {
        clean
    }
}

fn sanitize_session(
    session: &mut crate::session::Session,
    base: &Path,
    worktrees: &mut BTreeSet<String>,
) {
    session.title = redact_secrets(&session.title);
    session.target_branch = session.target_branch.as_deref().map(redact_secrets);
    session.agent = session.agent.as_deref().map(redact_secrets);
    session.repo_id = RepoId::new(sanitize_repo_id(base, session.repo_id.as_str()));
    for lane in &mut session.lanes {
        lane.title = redact_secrets(&lane.title);
        if let Some(path) = &mut lane.worktree_path {
            *path = relativize_path(base, path);
            if !path.is_empty() {
                worktrees.insert(path.clone());
            }
        }
    }
}

fn sanitize_tab(tab: &mut TabState) {
    tab.filter = redact_secrets(&tab.filter);
    tab.target_branch = tab.target_branch.as_deref().map(redact_secrets);
    tab.focus_scroll = finite_scroll(tab.focus_scroll);
    tab.lane_scroll = finite_scroll(tab.lane_scroll);
    if let Some(anchor) = &mut tab.selected_anchor {
        anchor.path = sanitize_relative_path(&anchor.path);
    }
    normalize_marks(&mut tab.review_marks);
}

fn normalize_marks(marks: &mut BTreeSet<ReviewMark>) -> bool {
    let before = std::mem::take(marks);
    let cleaned: BTreeSet<ReviewMark> = before
        .iter()
        .map(|(path, hunk)| (sanitize_relative_path(path), *hunk))
        .filter(|(path, _)| !path.is_empty())
        .collect();
    let changed = cleaned != before;
    *marks = cleaned;
    changed
}

fn sanitize_assignment(assignment: &mut AssignmentRecord) {
    assignment.id = redact_secrets(&assignment.id);
    assignment.lane_id = redact_secrets(&assignment.lane_id);
    assignment.card_id = assignment.card_id.as_deref().map(redact_secrets);
    assignment.path = sanitize_relative_path(&assignment.path);
    if let Some(anchor) = &mut assignment.anchor {
        anchor.path = sanitize_relative_path(&anchor.path);
    }
}

fn redact_field(field: &mut String) -> bool {
    let clean = redact_secrets(field);
    if clean != *field {
        *field = clean;
        true
    } else {
        false
    }
}

fn redact_optional(field: &mut Option<String>) -> bool {
    field.as_mut().is_some_and(redact_field)
}

fn redact_secrets_in_session(session: &mut crate::session::Session) -> bool {
    let mut dirty = false;
    dirty |= redact_field(&mut session.title);
    dirty |= redact_field(&mut session.repo_id.0);
    dirty |= redact_optional(&mut session.target_branch);
    dirty |= redact_optional(&mut session.agent);
    for lane in &mut session.lanes {
        dirty |= redact_field(&mut lane.title);
    }
    dirty
}

fn redact_secrets_in_tab(tab: &mut TabState) -> bool {
    let mut dirty = redact_field(&mut tab.filter);
    dirty |= redact_optional(&mut tab.target_branch);
    dirty
}

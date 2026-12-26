//! Window layout, command palette, and the built-in keybinding model.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hallmark_core::{RefName, Remote, Repo, RepoId, Worktree, WorktreeId, WorktreeStatus};
use hallmark_git::{GitBackend, PullStrategy, Sync, process::block_on};
use rune::tok::{space, type_};
use rune::{
    App, AppSpec, Chord, ChordKey, ChordMod, Cx, El, Env, GrowthSpec, Key, KeyEvent, KeyPlatform,
    Mods, ScrollSpec, Titlebar, Tx, col, el, row, text, text_input,
};

use crate::State;
use crate::a11y;
use crate::agent_review;
use crate::changes;
use crate::command::{Command, CommandId, CommandRegistry, SearchHit};
use crate::desktop;
use crate::lane_apply;
use crate::lane_board;
use crate::operations_timeline;
use crate::stacked_lanes;
use crate::theme::{self, PaintTokens};
use crate::{
    diff_view, history, huge_diff, jj_view, pre_push, reorder, session, tabs, worktree_dashboard,
};

/// Height of the client-drawn headerbar band, matching Rune's caption controls (#139).
pub const HEADERBAR_HEIGHT: f32 = 44.0;

/// The active view in the main pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewId {
    Changes,
    Review,
    History,
    Worktrees,
    Keymap,
    /// Three-pane M7 lane board with the staged/unstaged/outgoing Focus pane (#125).
    Focus,
    /// Worktree-backed PR review session tab (#130).
    PullRequest,
    /// Agent task session tab: provenance, inline findings, checkpoints and approvals (#131).
    AgentTask,
}

impl ViewId {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Changes => "Changes",
            Self::Review => "Review",
            Self::History => "History",
            Self::Worktrees => "Worktrees",
            Self::Keymap => "Keybindings",
            Self::Focus => "Focus",
            Self::PullRequest => "PR review",
            Self::AgentTask => "Agent task",
        }
    }
}

/// Auxiliary panel shown in the main pane from the left navigation rail (#114).
///
/// The five `ViewId` views stay authoritative for existing views and smoke scripts; these panels
/// give the M7 rail destinations (Agent sessions, Operations Timeline, Settings) a real pane
/// without changing the persisted `ViewId` vocabulary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RailPanel {
    AgentSessions,
    Operations,
    Settings,
    LaneBoard,
}

impl RailPanel {
    pub const fn label(self) -> &'static str {
        match self {
            Self::AgentSessions => "Agent sessions",
            Self::Operations => "Operations Timeline",
            Self::Settings => "Settings",
            Self::LaneBoard => "Lane board",
        }
    }
}

/// One entry in the top bar's repository switcher, sourced from `RepoRegistry`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoEntry {
    pub id: RepoId,
    pub name: String,
    pub root: String,
}

/// State of the top workspace bar: target branch, upstream commits, repo switcher (#114).
///
/// All repository data is populated by [`Self::from_backend`] at startup or by explicit
/// fetch/update handlers; the frame loop only reads these fields.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceBarState {
    /// Selected target ref (e.g. `origin/main`), derived from Git upstream/remote HEAD.
    pub target_branch: Option<String>,
    /// Candidate refs offered by the target branch selector.
    pub candidates: Vec<String>,
    /// Remote used by fetch/update, derived from the selected target and `Repo::remotes`.
    pub remote: Option<String>,
    /// Commits on `target_branch` not in `HEAD` (the "N upstream commits" pill).
    pub upstream_commits: usize,
    /// Commits on `HEAD` not in `target_branch`.
    pub local_commits: usize,
    /// Whether the target branch menu is open.
    pub target_menu: bool,
    /// Whether the repository switcher menu is open.
    pub repo_menu: bool,
    /// Name of the currently open repository.
    pub repo_name: String,
    /// Repositories offered by the switcher, from `RepoRegistry::quick_switcher`.
    pub repo_entries: Vec<RepoEntry>,
}

impl WorkspaceBarState {
    /// Derives display state from a `hallmark-core` `Repo` without any Git queries.
    #[must_use]
    pub fn from_repo(repo: &Repo) -> Self {
        let target_branch = repo
            .head
            .as_ref()
            .filter(|head| head.as_str() != "HEAD")
            .map(|head| head.short_name().to_owned());
        let remote = repo.remotes.first().map(|r| r.name.clone());
        let mut candidates = Vec::new();
        if let Some(remote) = &remote
            && let Some(target) = &target_branch
        {
            candidates.push(format!("{remote}/{target}"));
        }
        Self {
            target_branch,
            candidates,
            remote,
            repo_name: repo.name.clone(),
            ..Self::default()
        }
    }

    /// Loads target branch, candidate refs, ahead/behind counts and repo switcher entries
    /// from `GitBackend` / `RepoRegistry` (startup and fetch/update handlers only).
    #[must_use]
    pub fn from_backend(backend: &GitBackend, repo: &Repo) -> Self {
        let mut bar = Self::from_repo(repo);
        bar.refresh_candidates(backend, repo);
        bar.refresh_repo_entries(backend);
        bar.refresh_upstream(backend, repo);
        bar
    }

    /// Reloads remote-tracking refs and resolves the default target ref from backend data.
    pub fn refresh_candidates(&mut self, backend: &GitBackend, repo: &Repo) {
        let root = Path::new(&repo.root);
        let sync = Sync::new(Arc::clone(backend.pool()));
        let mut candidates = Vec::new();
        if let Ok(out) = block_on(backend.pool().git(
            [
                "for-each-ref",
                "--format=%(refname:short)%00%(symref)",
                "refs/remotes",
            ],
            root,
        )) {
            for line in out.stdout_utf8().lines() {
                let mut parts = line.split('\0');
                let Some(ref_name) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let symref = parts.next().unwrap_or("").trim();
                // `origin/HEAD` is a symbolic ref whose short name is just `origin`; skip it.
                if symref.is_empty() && !ref_name.ends_with("/HEAD") {
                    candidates.push(ref_name.to_owned());
                }
            }
        }
        let local_branch = block_on(sync.current_branch(root)).ok().flatten();
        if let Some(local) = &local_branch {
            candidates.push(local.clone());
        }
        let upstream = block_on(backend.ahead_behind(&repo.id, None))
            .ok()
            .and_then(|status| status.upstream);
        let remote_head = repo.remotes.first().and_then(|remote| {
            let head_ref = format!("refs/remotes/{}/HEAD", remote.name);
            block_on(
                backend
                    .pool()
                    .git(["symbolic-ref", "--short", &head_ref], root),
            )
            .ok()
            .map(|out| out.stdout_trimmed())
            .filter(|name| !name.is_empty())
        });
        self.target_branch = choose_target_branch(
            upstream.as_deref(),
            remote_head.as_deref(),
            local_branch.as_deref(),
            &candidates,
        );
        self.candidates = candidates;
    }

    /// Recomputes ahead/behind counts and the remote name for the selected target.
    pub fn refresh_upstream(&mut self, backend: &GitBackend, repo: &Repo) {
        let root = Path::new(&repo.root);
        let sync = Sync::new(Arc::clone(backend.pool()));
        self.remote = self
            .target_branch
            .as_deref()
            .and_then(|target| remote_for_target(target, &repo.remotes))
            .map(str::to_owned)
            .or_else(|| repo.remotes.first().map(|r| r.name.clone()));
        let local = repo
            .head
            .as_ref()
            .map_or_else(|| "HEAD".to_owned(), |head| head.short_name().to_owned());
        if let Some(target) = &self.target_branch
            && let Ok((ahead, behind)) = block_on(sync.count_ahead_behind(root, &local, target))
        {
            self.local_commits = ahead as usize;
            self.upstream_commits = behind as usize;
        } else {
            self.local_commits = 0;
            self.upstream_commits = 0;
        }
    }

    /// Refreshes the repository switcher entries from `RepoRegistry`.
    pub fn refresh_repo_entries(&mut self, backend: &GitBackend) {
        self.repo_entries = backend
            .quick_switcher("")
            .into_iter()
            .take(12)
            .map(|m| RepoEntry {
                id: m.repo.id,
                name: m.repo.name,
                root: m.repo.root,
            })
            .collect();
    }

    /// Label shown in the target branch selector.
    #[must_use]
    pub fn target_label(&self) -> String {
        self.target_branch
            .clone()
            .unwrap_or_else(|| "No target".to_owned())
    }

    /// Label shown in the upstream commits pill.
    #[must_use]
    pub fn upstream_label(&self) -> String {
        format!(
            "{} upstream commit{}",
            self.upstream_commits,
            if self.upstream_commits == 1 { "" } else { "s" }
        )
    }

    /// Closes both workspace bar menus.
    pub fn close_menus(&mut self) {
        self.target_menu = false;
        self.repo_menu = false;
    }

    /// Whether either workspace bar menu is open.
    #[must_use]
    pub fn menu_open(&self) -> bool {
        self.target_menu || self.repo_menu
    }
}

/// Resolves the target ref from backend-provided upstream, remote HEAD and candidate refs.
///
/// Never assumes a particular branch name such as `main`: the first configured tracking upstream
/// wins, then the remote's symbolic HEAD, then a remote-tracking ref matching the local branch,
/// then the first remote-tracking ref.
#[must_use]
pub fn choose_target_branch(
    upstream: Option<&str>,
    remote_head: Option<&str>,
    local_branch: Option<&str>,
    candidates: &[String],
) -> Option<String> {
    if let Some(upstream) = upstream.filter(|s| !s.is_empty()) {
        return Some(upstream.to_owned());
    }
    if let Some(remote_head) = remote_head.filter(|s| !s.is_empty()) {
        return Some(remote_head.to_owned());
    }
    if let Some(local) = local_branch.filter(|s| !s.is_empty()) {
        let suffix = format!("/{local}");
        if let Some(candidate) = candidates
            .iter()
            .find(|c| !c.ends_with("/HEAD") && c.ends_with(&suffix))
        {
            return Some(candidate.clone());
        }
    }
    candidates
        .iter()
        .find(|c| !c.ends_with("/HEAD") && c.contains('/'))
        .cloned()
}

/// Remote name owning `target` according to `Repo::remotes`.
#[must_use]
pub fn remote_for_target<'a>(target: &str, remotes: &'a [Remote]) -> Option<&'a str> {
    let (remote, _) = target.split_once('/')?;
    remotes
        .iter()
        .find(|r| r.name == remote)
        .map(|r| r.name.as_str())
}

/// Live state of the command palette.
#[derive(Debug)]
pub struct PaletteState {
    pub query: rune::TextEdit,
    pub selected: usize,
}

impl Default for PaletteState {
    fn default() -> Self {
        Self {
            query: rune::TextEdit::new(""),
            selected: 0,
        }
    }
}

const fn mod_key(key: ChordKey) -> Chord {
    Chord::new(key).with(ChordMod::Primary)
}

const fn mod_alt_key(key: ChordKey) -> Chord {
    Chord::new(key).with(ChordMod::Primary).with(ChordMod::Alt)
}

/// Built-in commands. Feature modules add commands here or call [`CommandRegistry::register`].
pub fn default_commands() -> Vec<Command> {
    let mut commands = vec![
        Command {
            id: "palette.open",
            title: "Open command palette",
            category: "Shell",
            chord: mod_key(ChordKey::Char('p')),
            run: command_palette,
        },
        Command {
            id: "palette.close",
            title: "Close command palette",
            category: "Palette",
            chord: Chord::new(ChordKey::Escape),
            run: close_palette,
        },
        Command {
            id: "palette.next",
            title: "Next palette result",
            category: "Palette",
            chord: Chord::new(ChordKey::Down),
            run: palette_next,
        },
        Command {
            id: "palette.previous",
            title: "Previous palette result",
            category: "Palette",
            chord: Chord::new(ChordKey::Up),
            run: palette_previous,
        },
        Command {
            id: "palette.execute",
            title: "Run selected command",
            category: "Palette",
            chord: Chord::new(ChordKey::Enter),
            run: palette_execute,
        },
        Command {
            id: "shell.focus_next",
            title: "Focus next control",
            category: "Shell",
            chord: Chord::new(ChordKey::Tab),
            run: focus_next,
        },
        Command {
            id: "shell.focus_previous",
            title: "Focus previous control",
            category: "Shell",
            chord: Chord::new(ChordKey::Tab).with(ChordMod::Shift),
            run: focus_previous,
        },
        Command {
            id: "shell.toggle_sidebar",
            title: "Toggle sidebar",
            category: "Shell",
            chord: mod_key(ChordKey::Char('b')),
            run: toggle_sidebar,
        },
        Command {
            id: "view.changes",
            title: "Go to Changes",
            category: "View",
            chord: mod_key(ChordKey::Char('1')),
            run: open_changes,
        },
        Command {
            id: "view.review",
            title: "Go to Review",
            category: "View",
            chord: mod_key(ChordKey::Char('2')),
            run: open_review,
        },
        Command {
            id: "view.history",
            title: "Go to History",
            category: "View",
            chord: mod_key(ChordKey::Char('3')),
            run: open_history,
        },
        Command {
            id: "view.worktrees",
            title: "Go to Worktrees",
            category: "View",
            chord: mod_key(ChordKey::Char('4')),
            run: open_worktrees,
        },
        Command {
            id: "view.keymap",
            title: "Show keybindings",
            category: "View",
            chord: mod_key(ChordKey::Char('k')),
            run: open_keymap,
        },
        Command {
            id: "workspace.agent_sessions",
            title: "Open agent sessions",
            category: "Workspace",
            chord: mod_alt_key(ChordKey::Char('v')),
            run: open_agent_sessions,
        },
        Command {
            id: "workspace.operations",
            title: "Open operations timeline",
            category: "Workspace",
            chord: mod_alt_key(ChordKey::Char('t')),
            run: open_operations,
        },
        Command {
            id: "workspace.settings",
            title: "Open settings",
            category: "Workspace",
            chord: mod_alt_key(ChordKey::Char('s')),
            run: open_settings,
        },
        Command {
            id: "workspace.target_branch",
            title: "Select target branch",
            category: "Workspace",
            chord: mod_alt_key(ChordKey::Char('b')),
            run: toggle_target_menu,
        },
        Command {
            id: "workspace.fetch",
            title: "Fetch upstream commits",
            category: "Workspace",
            chord: mod_alt_key(ChordKey::Char('f')),
            run: fetch_upstream,
        },
        Command {
            id: "workspace.update",
            title: "Update from upstream",
            category: "Workspace",
            chord: mod_alt_key(ChordKey::Char('u')),
            run: update_upstream,
        },
        Command {
            id: "workspace.repo_switcher",
            title: "Switch repository",
            category: "Workspace",
            chord: mod_alt_key(ChordKey::Char('r')),
            run: toggle_repo_menu,
        },
        Command {
            id: "diff.next_hunk",
            title: "Next hunk",
            category: "Diff",
            chord: mod_key(ChordKey::Down),
            run: next_hunk,
        },
        Command {
            id: "diff.previous_hunk",
            title: "Previous hunk",
            category: "Diff",
            chord: mod_key(ChordKey::Up),
            run: previous_hunk,
        },
    ];
    commands.extend(diff_view::commands());
    commands.extend(history::commands());
    commands.extend(changes::commands());
    commands.extend(pre_push::commands());
    commands.extend(reorder::commands());
    commands.extend(worktree_dashboard::commands());
    commands.extend(agent_review::commands());
    commands.extend(crate::agent_task_tab::commands());
    commands.extend(tabs::commands());
    commands.extend(crate::pr_review::commands());
    commands.extend(lane_board::commands());
    commands.extend(crate::split_view::commands());
    commands.extend(crate::focus_pane::commands());
    commands.extend(crate::desktop::commands());
    commands
}

/// Sets the main view.
pub fn set_view(s: &mut State, tx: &mut Tx, view: ViewId) {
    if s.palette.is_some() {
        close_palette(s, tx);
    }
    s.rail_panel = None;
    s.workspace_bar.close_menus();
    s.view = view;
    if view == ViewId::Review {
        s.pre_push.drawer_open = false;
    }
    match view {
        ViewId::Changes => changes::sync_view(s),
        ViewId::Review => pre_push::sync_view(s),
        ViewId::History => {
            s.history.sync_filters();
        }
        ViewId::Worktrees => {
            if s.backend.is_some() {
                s.dispatch_worktrees(worktree_dashboard::WorktreeAction::Refresh);
            }
        }
        ViewId::Keymap => {}
        ViewId::Focus => crate::focus_pane::sync_view(s),
        ViewId::PullRequest => {}
        ViewId::AgentTask => crate::agent_task_tab::sync_view(s),
    }
    if view != ViewId::Focus && view != ViewId::AgentTask {
        agent_review::sync_view(s);
    }
    s.status = format!("View: {}", view.label());
}

pub fn open_changes(s: &mut State, tx: &mut Tx) {
    set_view(s, tx, ViewId::Changes);
}

/// Opens the M7 three-pane lane board and Focus diff pane (#125).
pub fn open_focus(s: &mut State, tx: &mut Tx) {
    set_view(s, tx, ViewId::Focus);
}

pub fn open_review(s: &mut State, tx: &mut Tx) {
    set_view(s, tx, ViewId::Review);
}

pub fn open_history(s: &mut State, tx: &mut Tx) {
    set_view(s, tx, ViewId::History);
}

pub fn open_worktrees(s: &mut State, tx: &mut Tx) {
    set_view(s, tx, ViewId::Worktrees);
}

pub fn open_keymap(s: &mut State, tx: &mut Tx) {
    set_view(s, tx, ViewId::Keymap);
}

/// Opens the worktree-backed PR review pane (#130).
pub fn open_pull_request(s: &mut State, tx: &mut Tx) {
    set_view(s, tx, ViewId::PullRequest);
}

/// Opens the agent sessions panel from the left rail.
pub fn open_agent_sessions(s: &mut State, tx: &mut Tx) {
    set_view(s, tx, ViewId::Changes);
    s.rail_panel = Some(RailPanel::AgentSessions);
    s.agent_review.panel_open = true;
    changes::sync_view(s);
    agent_review::sync_view(s);
    s.set_status("View: Agent sessions");
}

/// Opens the operations timeline panel from the left rail.
pub fn open_operations(s: &mut State, tx: &mut Tx) {
    set_view(s, tx, ViewId::Changes);
    s.rail_panel = Some(RailPanel::Operations);
    operations_timeline::refresh(s);
    operations_timeline::preview_selected(s);
    s.set_status("View: Operations Timeline");
}

/// Opens the settings panel from the left rail.
pub fn open_settings(s: &mut State, tx: &mut Tx) {
    set_view(s, tx, ViewId::Changes);
    s.rail_panel = Some(RailPanel::Settings);
    s.set_status("View: Settings");
}

/// Toggles the target branch selector menu, refreshing candidate refs from `GitBackend`.
pub fn toggle_target_menu(s: &mut State, tx: &mut Tx) {
    s.workspace_bar.repo_menu = false;
    s.workspace_bar.target_menu = !s.workspace_bar.target_menu;
    if s.workspace_bar.target_menu {
        if let Some((backend, repo)) = active_git_repo(s) {
            s.workspace_bar.refresh_candidates(&backend, &repo);
            s.workspace_bar.refresh_upstream(&backend, &repo);
        }
        if s.workspace_bar.candidates.is_empty() {
            s.workspace_bar.target_menu = false;
            s.set_status("No target branches available");
            return;
        }
        tx.focus("top-target-option-0", true);
        s.set_status("Select target branch");
    } else {
        s.set_status(format!("Target branch: {}", s.workspace_bar.target_label()));
    }
}

/// Selects one candidate target ref and recomputes the upstream commit count.
pub fn select_target(s: &mut State, tx: &mut Tx, index: usize) {
    let Some(candidate) = s.workspace_bar.candidates.get(index).cloned() else {
        return;
    };
    s.workspace_bar.target_branch = Some(candidate.clone());
    s.workspace_bar.target_menu = false;
    if let Some((backend, repo)) = active_git_repo(s) {
        s.workspace_bar.refresh_upstream(&backend, &repo);
    }
    tabs::sync_groups(s);
    tx.return_focus("top-target-branch", true);
    s.set_status(format!(
        "Target branch: {candidate} — {}",
        s.workspace_bar.upstream_label()
    ));
}

/// Fetches the target's remote and refreshes upstream commit counts through `GitBackend`.
pub fn fetch_upstream(s: &mut State, _tx: &mut Tx) {
    let Some((backend, repo)) = active_git_repo(s) else {
        s.set_status("Fetch unavailable: no Git repository open");
        return;
    };
    let Some(remote) = s.workspace_bar.remote.clone() else {
        s.set_status("Fetch unavailable: no remote configured");
        return;
    };
    match block_on(backend.fetch_remote(&repo.id, &remote, None)) {
        Ok(_) => {
            s.workspace_bar.refresh_candidates(&backend, &repo);
            s.workspace_bar.refresh_upstream(&backend, &repo);
            s.workspace_bar.refresh_repo_entries(&backend);
            tabs::sync_groups(s);
            s.set_status(format!(
                "Fetched {remote}: {}",
                s.workspace_bar.upstream_label()
            ));
        }
        Err(err) => s.set_status(format!("Fetch failed: {err}")),
    }
}

/// Integrates upstream commits using the repository's configured pull strategy.
pub fn update_upstream(s: &mut State, _tx: &mut Tx) {
    let Some((backend, repo)) = active_git_repo(s) else {
        s.set_status("Update unavailable: no Git repository open");
        return;
    };
    let Some(remote) = s.workspace_bar.remote.clone() else {
        s.set_status("Update unavailable: no remote configured");
        return;
    };
    let branch = repo
        .head
        .as_ref()
        .map(|head| head.short_name().to_owned())
        .filter(|name| name != "HEAD");
    let strategy =
        block_on(backend.configured_pull_strategy(&repo.id)).unwrap_or(PullStrategy::Merge);
    match block_on(backend.pull(&repo.id, &remote, branch.as_deref(), strategy)) {
        Ok(_) => {
            s.workspace_bar.refresh_candidates(&backend, &repo);
            s.workspace_bar.refresh_upstream(&backend, &repo);
            s.workspace_bar.refresh_repo_entries(&backend);
            s.dispatch(changes::RepoAction::Refresh);
            tabs::sync_groups(s);
            s.set_status(format!(
                "Updated from {}: {}",
                s.workspace_bar.target_label(),
                s.workspace_bar.upstream_label()
            ));
        }
        Err(err) => s.set_status(format!("Update failed: {err}")),
    }
}

/// Toggles the repository switcher menu, sourcing entries from `RepoRegistry`.
pub fn toggle_repo_menu(s: &mut State, tx: &mut Tx) {
    s.workspace_bar.target_menu = false;
    s.workspace_bar.repo_menu = !s.workspace_bar.repo_menu;
    if s.workspace_bar.repo_menu {
        if let Some(backend) = s.backend.as_ref() {
            s.workspace_bar.refresh_repo_entries(backend);
        }
        if s.workspace_bar.repo_entries.is_empty() {
            s.workspace_bar.repo_menu = false;
            s.set_status("No repositories in registry");
            return;
        }
        tx.focus("top-repo-option-0", true);
        s.set_status("Switch repository");
    } else {
        s.set_status(format!("Repository: {}", s.workspace_bar.repo_name));
    }
}

/// Creates a new branch lane session from the top workspace bar.
pub fn new_branch_session(s: &mut State, tx: &mut Tx) {
    execute(s, tx, "tabs.new_branch_lane");
}

/// Switches the active repository via `RepoRegistry::switch` and reloads its state.
pub fn select_repo(s: &mut State, _tx: &mut Tx, index: usize) {
    let Some(entry) = s.workspace_bar.repo_entries.get(index).cloned() else {
        return;
    };
    let Some(backend) = s.backend.clone() else {
        s.workspace_bar.repo_menu = false;
        s.set_status("Repository switch unavailable: no Git backend");
        return;
    };
    if let Err(err) = backend.switch(&entry.id) {
        s.workspace_bar.repo_menu = false;
        s.set_status(format!("Repository switch failed: {err}"));
        return;
    }
    s.workspace_bar.close_menus();
    let root = PathBuf::from(&entry.root);
    if s.changes.repo_root.as_deref() != Some(root.as_path()) {
        let headless = s.headless;
        let waker = s.waker.clone();
        match State::open_repo(&root) {
            Ok(mut opened) => {
                opened.headless = headless;
                opened.waker = waker;
                opened.workspace_bar.repo_menu = false;
                opened.set_status(format!("Opened repository: {}", entry.name));
                *s = opened;
                return;
            }
            Err(err) => {
                s.set_status(format!("Could not open {}: {err}", entry.name));
                return;
            }
        }
    }
    s.workspace_bar.repo_name = entry.name.clone();
    tabs::sync_groups(s);
    s.set_status(format!("Repository: {}", entry.name));
}

/// Closes workspace bar menus and returns focus to their trigger control.
pub fn close_workspace_menus(s: &mut State, tx: &mut Tx) -> bool {
    if !s.workspace_bar.menu_open() {
        return false;
    }
    let trigger = if s.workspace_bar.target_menu {
        "top-target-branch"
    } else {
        "top-repo-switcher"
    };
    s.workspace_bar.close_menus();
    tx.return_focus(trigger, true);
    s.set_status(format!("View: {}", s.view.label()));
    true
}

/// Returns the active `GitBackend` and its registered `Repo` when a Git repository is open.
pub fn active_git_repo(s: &State) -> Option<(GitBackend, Repo)> {
    let backend = <GitBackend as Clone>::clone(s.backend.as_ref()?);
    let id = backend.registry().active().or_else(|| s.repo_id.clone())?;
    let repo = backend.registry().get(&id)?;
    Some((backend, repo))
}

/// Opens or closes the command palette.
pub fn command_palette(s: &mut State, tx: &mut Tx) {
    if s.palette.is_some() {
        close_palette(s, tx);
        return;
    }
    s.workspace_bar.close_menus();
    s.palette = Some(PaletteState::default());
    tx.focus("palette-search", true);
    s.status = "Command palette".to_owned();
}

pub fn close_palette(s: &mut State, tx: &mut Tx) {
    if s.palette.take().is_some() {
        tx.return_focus("header-palette-button", true);
        s.status = format!("View: {}", s.view.label());
    }
}

/// Fuzzy-filtered command ids for the current palette query.
///
/// Derived on demand from `State` (not cached), so Rune's `text_input` edits immediately update
/// the results without an extra edit-change callback.
pub fn palette_hits(s: &State) -> Vec<CommandId> {
    let Some(p) = &s.palette else {
        return Vec::new();
    };
    s.registry
        .search(p.query.text.as_str(), KeyPlatform::current())
        .into_iter()
        .map(|hit| hit.command.id)
        .collect()
}

pub fn palette_next(s: &mut State, _: &mut Tx) {
    let hits = palette_hits(s);
    if let Some(p) = &mut s.palette
        && !hits.is_empty()
    {
        p.selected = (p.selected + 1) % hits.len();
    }
}

pub fn palette_previous(s: &mut State, _: &mut Tx) {
    let hits = palette_hits(s);
    if let Some(p) = &mut s.palette
        && !hits.is_empty()
    {
        p.selected = (p.selected + hits.len() - 1) % hits.len();
    }
}

pub fn palette_execute(s: &mut State, tx: &mut Tx) {
    let hits = palette_hits(s);
    let id = s.palette.as_ref().and_then(|p| {
        hits.get(p.selected.min(hits.len().saturating_sub(1)))
            .copied()
    });
    if let Some(id) = id {
        close_palette(s, tx);
        execute(s, tx, id);
    }
}

pub fn focus_next(s: &mut State, tx: &mut Tx) {
    let scope = if s.palette.is_some() {
        "command-palette"
    } else {
        "hallmark-window"
    };
    tx.focus_next_in(scope, true);
}

pub fn focus_previous(s: &mut State, tx: &mut Tx) {
    let scope = if s.palette.is_some() {
        "command-palette"
    } else {
        "hallmark-window"
    };
    tx.focus_previous_in(scope, true);
}

pub fn toggle_sidebar(s: &mut State, _: &mut Tx) {
    s.sidebar_open = !s.sidebar_open;
    s.status = format!(
        "Sidebar {}",
        if s.sidebar_open { "shown" } else { "hidden" }
    );
}

pub fn next_hunk(s: &mut State, _: &mut Tx) {
    if crate::split_view::step_hunk(s, 1) {
        return;
    }
    let count = s.diff_view.hunks().len();
    if count == 0 {
        return;
    }
    s.selected_hunk = (s.selected_hunk + 1).min(count - 1);
    s.diff_view.select_hunk(s.selected_hunk);
    sync_hunk_selection(s);
    s.status = format!("Hunk {} of {}", s.selected_hunk + 1, count);
}

pub fn previous_hunk(s: &mut State, _: &mut Tx) {
    if crate::split_view::step_hunk(s, -1) {
        return;
    }
    let count = s.diff_view.hunks().len();
    if count == 0 {
        return;
    }
    s.selected_hunk = s.selected_hunk.saturating_sub(1);
    s.diff_view.select_hunk(s.selected_hunk);
    sync_hunk_selection(s);
    s.status = format!("Hunk {} of {}", s.selected_hunk + 1, count);
}

fn sync_hunk_selection(s: &mut State) {
    match s.view {
        ViewId::Changes => s.changes.selected_line = s.diff_view.selected_anchor().cloned(),
        ViewId::Review => s.pre_push.selected_hunk = s.selected_hunk,
        ViewId::Focus => s.focus_pane.selected_hunk = s.selected_hunk,
        _ => {}
    }
}

/// Runs a command by id, recording a human-readable status for accessibility and tests.
pub fn execute(s: &mut State, tx: &mut Tx, id: CommandId) {
    let Some(command) = s.registry.get(id).copied() else {
        return;
    };
    s.status_pinned = false;
    if s.lane_board.split.is_some() && crate::split_view::handle_shared_command(s, tx, command.id) {
        // Split view handles hunk navigation for the focused pane (and both panes when synced).
    } else if s.view == ViewId::Focus && crate::focus_pane::handle_shared_command(s, tx, id) {
        // Focus pane handles shared diff/review/file commands against its own selection.
    } else if s.jj_view.loaded && command.id.starts_with("changes.") {
        jj_view::handle_changes_command(s, tx, command.id);
    } else {
        (command.run)(s, tx);
    }
    if !s.status_pinned && !s.status.starts_with("Focus: ") {
        s.status = format!("Command: {}", command.title);
    }
    s.last_command = Some(id);
}

/// Window-wide key capture installed on [`App::on_key_capture`].
///
/// Runs before Rune's focus navigation and text inputs, so keybindings work wherever focus is.
/// While the palette is open, text editing keys pass through to its focused `text_input` and
/// [`palette_hits`] derives results from the edited query text.
pub fn on_key_capture(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    // History filter inputs mutate `TextEdit` directly; recompute only when their text changed.
    s.history.sync_filters();
    if s.palette.is_none() && lane_board::handle_prompt_key(s, ev, tx) {
        return true;
    }
    // While a text field is focused, plain editing keys (and palette clipboard chords) reach
    // the field; modified command chords still resolve through the registry.
    if tx.text_focused() && is_text_editing_key(ev) {
        let plain_edit = matches!(
            ev.key,
            Key::Text(_)
                | Key::Backspace
                | Key::Delete
                | Key::Left
                | Key::Right
                | Key::Home
                | Key::End
        ) && !ev.mods.alt
            && !ev.mods.shift
            && !ev.mods.cmd
            && !ev.mods.ctrl
            && !ev.mods.logo;
        if s.palette.is_some() || plain_edit {
            return false;
        }
    }
    if ev.key == Key::Escape {
        if close_workspace_menus(s, tx) {
            return true;
        }
        if s.tabs.menu_open() {
            tabs::close_menus(s, tx);
            return true;
        }
    }
    if s.palette.is_none() && s.pre_push.drawer_open && ev.key == Key::Escape {
        pre_push::close_drawer(s);
        return true;
    }
    if s.palette.is_none() && s.pr_review.has_overlay() && ev.key == Key::Escape {
        crate::pr_review::cancel_overlays(s, tx);
        return true;
    }
    // M7 direct tab activation: `mod+1..9` when multiple session tabs are open.
    // Registered numeric chords use `mod+alt+1..9` so CommandRegistry stays conflict-free
    // with `view.*` (`mod+1..4`) on every platform.
    if s.sessions.len() > 1 && ev.mods.cmd && !ev.mods.alt && !ev.mods.shift {
        let digit = match &ev.key {
            Key::Command(d @ '1'..='9') => Some(*d),
            Key::Text(text) if text.len() == 1 => {
                text.chars().next().filter(|c| ('1'..='9').contains(c))
            }
            _ => None,
        };
        if let Some(digit) = digit {
            tabs::activate_index(s, tx, (digit as u32 - '1' as u32) as usize);
            return true;
        }
    }
    let Some(command) = s.registry.lookup_tx(ev, tx).copied() else {
        return false;
    };
    // Palette-navigation chords only apply while the palette is open; otherwise Enter/Space
    // must reach Rune's focused-button activation (left rail, top bar, dialogs).
    if s.palette.is_none()
        && matches!(
            command.id,
            "palette.execute" | "palette.close" | "palette.next" | "palette.previous"
        )
    {
        return false;
    }
    if s.palette.is_some() && !command.id.starts_with("palette.") {
        // Executing a non-palette command from the palette dismisses it first.
        close_palette(s, tx);
    }
    if command.id == "palette.execute" {
        // Delegates to the selected command, which records its own status.
        palette_execute(s, tx);
    } else {
        execute(s, tx, command.id);
    }
    true
}

fn is_text_editing_key(ev: &KeyEvent) -> bool {
    matches!(
        ev.key,
        Key::Text(_)
            | Key::Backspace
            | Key::Delete
            | Key::Left
            | Key::Right
            | Key::Home
            | Key::End
            | Key::Command('a' | 'c' | 'v' | 'x' | 'z' | 'y')
    )
}

/// The Rune app spec used by both the windowed binary and headless tooling.
pub fn app_spec() -> AppSpec<State> {
    AppSpec {
        setup: Some(|s, waker| s.set_waker(waker)),
        poll: Some(poll),
        families: (theme::FONT_SANS_CSS, theme::FONT_MONO_CSS),
        ..AppSpec::new("Hallmark", (900.0, 640.0), State::default, view)
    }
}

/// Per-frame callback draining off-thread repository events without performing any I/O.
fn poll(s: &mut State, _dt: f64, tx: &mut Tx) -> bool {
    if s.lane_board.reopen_lane_board {
        s.lane_board.reopen_lane_board = false;
        s.rail_panel = Some(RailPanel::LaneBoard);
    }
    if let Some(pending) = s.lane_board.pending_new_session_action.take() {
        lane_board::apply_pending_new_session(s, tx, pending);
    }
    let events = s.take_events();
    let reorder_events = s.take_reorder_events();
    let worktree_events = s.take_worktree_events();
    let pr_review_events = s.take_pr_review_events();
    let stacked_events = s.take_stacked_events();
    let any = !events.is_empty()
        || !reorder_events.is_empty()
        || !worktree_events.is_empty()
        || !pr_review_events.is_empty()
        || !stacked_events.is_empty();
    for event in events {
        s.handle_event(event);
    }
    for event in reorder_events {
        s.handle_reorder_event(event);
    }
    for event in worktree_events {
        s.handle_worktree_event(event);
    }
    for event in pr_review_events {
        crate::pr_review::handle_event(s, event);
    }
    for event in stacked_events {
        s.handle_stacked_event(event);
    }
    any
}

/// Builds the Rune app with the global command key handler and headerbar-style titlebar.
///
/// On Linux, `own_frame(true)` asks Rune for the same client-side frame it uses on GNOME Wayland:
/// caption buttons follow the desktop's button layout over the headerbar band. On macOS and
/// Windows, Rune replaces the native titlebar with traffic lights / caption buttons over the same
/// band. `Cx::chrome_insets()` reserves the exact space those controls occupy, so no control is
/// hidden underneath them (#139).
pub fn app() -> App<State> {
    App::new(app_spec())
        .titlebar(Titlebar::new(HEADERBAR_HEIGHT).own_frame(cfg!(target_os = "linux")))
        .on_key_capture(on_key_capture)
}

/// Builds the initial state from `--hallmark-repo` / `HALLMARK_REPO` and optional
/// `--hallmark-view` / `HALLMARK_VIEW` startup overrides.
///
/// Unknown Rune flags (including these) are ignored by Rune's headless tooling parser and passed
/// through as extra app arguments, so headless E2E captures can open real fixture repositories.
pub fn state_from_args() -> State {
    let args: Vec<String> = std::env::args().collect();
    let mut repo = std::env::var("HALLMARK_REPO").ok();
    let mut view = std::env::var("HALLMARK_VIEW").ok();
    let mut huge_diff_lines = std::env::var("HALLMARK_HUGE_DIFF")
        .ok()
        .and_then(|value| value.parse::<usize>().ok());
    let mut tab_count = std::env::var("HALLMARK_TABS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok());
    let mut group_count = std::env::var("HALLMARK_GROUPS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok());
    let mut split_axis = std::env::var("HALLMARK_SPLIT").ok();
    let mut split_ratio = std::env::var("HALLMARK_SPLIT_RATIO")
        .ok()
        .and_then(|value| value.parse::<f32>().ok());
    let mut split_sync = std::env::var("HALLMARK_SPLIT_SYNC").as_deref() == Ok("1");
    let mut agent_task = std::env::var("HALLMARK_AGENT_TASK").ok();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--hallmark-repo" => {
                if let Some(value) = args.get(i + 1) {
                    repo = Some(value.clone());
                    i += 1;
                }
            }
            "--hallmark-view" => {
                if let Some(value) = args.get(i + 1) {
                    view = Some(value.clone());
                    i += 1;
                }
            }
            "--hallmark-huge-diff" => {
                if let Some(value) = args.get(i + 1) {
                    huge_diff_lines = value.parse::<usize>().ok();
                    i += 1;
                }
            }
            "--hallmark-tabs" => {
                if let Some(value) = args.get(i + 1) {
                    tab_count = value.parse::<usize>().ok();
                    i += 1;
                }
            }
            "--hallmark-groups" => {
                if let Some(value) = args.get(i + 1) {
                    group_count = value.parse::<usize>().ok();
                    i += 1;
                }
            }
            "--hallmark-split" => {
                if let Some(value) = args.get(i + 1) {
                    split_axis = Some(value.clone());
                    i += 1;
                }
            }
            "--hallmark-split-ratio" => {
                if let Some(value) = args.get(i + 1) {
                    split_ratio = value.parse::<f32>().ok();
                    i += 1;
                }
            }
            "--hallmark-split-sync" => {
                split_sync = true;
            }
            "--hallmark-agent-task" => {
                if let Some(value) = args.get(i + 1) {
                    agent_task = Some(value.clone());
                    i += 1;
                }
            }
            other if other.starts_with("--hallmark-repo=") => {
                repo = Some(other.trim_start_matches("--hallmark-repo=").to_owned());
            }
            other if other.starts_with("--hallmark-view=") => {
                view = Some(other.trim_start_matches("--hallmark-view=").to_owned());
            }
            other if other.starts_with("--hallmark-huge-diff=") => {
                huge_diff_lines = other
                    .trim_start_matches("--hallmark-huge-diff=")
                    .parse::<usize>()
                    .ok();
            }
            other if other.starts_with("--hallmark-tabs=") => {
                tab_count = other
                    .trim_start_matches("--hallmark-tabs=")
                    .parse::<usize>()
                    .ok();
            }
            other if other.starts_with("--hallmark-groups=") => {
                group_count = other
                    .trim_start_matches("--hallmark-groups=")
                    .parse::<usize>()
                    .ok();
            }
            other if other.starts_with("--hallmark-split=") => {
                split_axis = Some(other.trim_start_matches("--hallmark-split=").to_owned());
            }
            other if other.starts_with("--hallmark-split-ratio=") => {
                split_ratio = other
                    .trim_start_matches("--hallmark-split-ratio=")
                    .parse::<f32>()
                    .ok();
            }
            "--hallmark-split-sync=1" => {
                split_sync = true;
            }
            other if other.starts_with("--hallmark-agent-task=") => {
                agent_task = Some(
                    other
                        .trim_start_matches("--hallmark-agent-task=")
                        .to_owned(),
                );
            }
            _ => {}
        }
        i += 1;
    }
    let mut state = match repo {
        Some(path) => State::open_repo(Path::new(&path)).unwrap_or_else(|err| State {
            title: format!("Could not open repository: {err}"),
            status: format!("Could not open repository: {err}"),
            ..State::default()
        }),
        None => State::default(),
    };
    if let Some(lines) = huge_diff_lines {
        state.huge_diff = Some(huge_diff::generated(lines));
        state.title = format!("Hallmark — Huge diff ({lines} rows)");
    }
    if let Some(count) = tab_count {
        tabs::seed_demo_sessions(&mut state, count);
    }
    state.headless = args.iter().any(|arg| {
        arg == "--snap"
            || arg == "--tree"
            || arg == "--script"
            || arg.starts_with("--snap=")
            || arg.starts_with("--tree=")
            || arg.starts_with("--script=")
    });
    state.pr_review.accounts = crate::pr_review::load_accounts(state.headless);
    if state.pr_review.active_account.is_none() {
        state.pr_review.active_account = crate::pr_review::env_config()
            .account
            .or_else(|| state.pr_review.accounts.first().map(|a| a.id.clone()));
    }
    if let Some(groups) = group_count {
        tabs::seed_demo_groups(&mut state, groups, 2);
    }
    if std::env::var("HALLMARK_STACK_LANES").as_deref() == Ok("1") {
        stacked_lanes::seed_stack_session(&mut state);
    }
    if let Some(axis) = split_axis.as_deref() {
        let axis = match axis {
            "vertical" | "v" => Some(lane_board::SplitAxis::Vertical),
            "horizontal" | "h" => Some(lane_board::SplitAxis::Horizontal),
            _ => None,
        };
        if let Some(axis) = axis {
            crate::split_view::seed_demo_split(
                &mut state,
                axis,
                split_ratio.unwrap_or(0.5),
                split_sync,
            );
        }
    }
    tabs::sync_badges(&mut state);
    if let Some(task) = agent_task
        && let Some(root) = state.agent_review.repo_root.clone()
    {
        let who = state
            .agent_task
            .agent
            .clone()
            .unwrap_or_else(|| "agent".to_owned());
        if let Ok(path) =
            crate::agent_task_tab::create_isolated_worktree(&mut state, &root, &task, &who)
        {
            let repo = state
                .repo_id
                .clone()
                .unwrap_or_else(|| RepoId::new("workspace"));
            let worktree = Worktree {
                id: WorktreeId::new(format!("agent-{task}-{who}")),
                path: path.to_string_lossy().into_owned(),
                head: Some(RefName::new(format!("hallmark/agent/{task}/{who}"))),
                working_copy: None,
                status: WorktreeStatus::Active,
                is_main: false,
            };
            let session = session::Session::from_agent_task(
                repo,
                &task,
                &who,
                Some(&worktree),
                session::unix_now(),
            );
            let mut tx = Tx::default();
            if let Err(err) = tabs::open_session(&mut state, &mut tx, session) {
                state.set_status(err.to_string());
            }
        }
        state.view = ViewId::AgentTask;
        state.agent_review.panel_open = true;
    }
    tabs::sync_groups(&mut state);
    if let Some(view_name) = view.as_deref() {
        state.view = match view_name {
            "review" => ViewId::Review,
            "history" => ViewId::History,
            "worktrees" => ViewId::Worktrees,
            "keymap" => ViewId::Keymap,
            "focus" => ViewId::Focus,
            "pr_review" | "pr-review" => ViewId::PullRequest,
            "agent_task" | "agent-task" => {
                state.agent_review.panel_open = true;
                ViewId::AgentTask
            }
            "agent" => {
                state.agent_review.panel_open = true;
                ViewId::Changes
            }
            "lane-board" | "lane_board" => {
                state.rail_panel = Some(RailPanel::LaneBoard);
                ViewId::Changes
            }
            "operations" => {
                state.rail_panel = Some(RailPanel::Operations);
                ViewId::Changes
            }
            "settings" => {
                state.rail_panel = Some(RailPanel::Settings);
                ViewId::Changes
            }
            _ => ViewId::Changes,
        };
    }
    if state.headless {
        state.desktop.file_dialogs = false;
    }
    state.desktop.keyring = desktop::probe_keyring(state.headless);
    if state.theme.mode() == crate::theme::ThemeMode::System {
        state.theme.sync_desktop_preferences();
    }
    if state.rail_panel == Some(RailPanel::Operations) {
        operations_timeline::preview_selected(&mut state);
    }
    if state.view == ViewId::Focus {
        crate::focus_pane::sync_view(&mut state);
    } else if state.view == ViewId::Review {
        pre_push::sync_view(&mut state);
    } else if state.view != ViewId::PullRequest {
        changes::sync_view(&mut state);
    }
    if state.view == ViewId::AgentTask {
        crate::agent_task_tab::sync_view(&mut state);
    } else {
        agent_review::sync_view(&mut state);
    }
    state
}

/// Launches the Rune app (or processes headless CLI flags such as `--snap`, `--tree`, `--script`).
pub fn run() {
    app().with_state(state_from_args()).run();
}

/// Builds a headless runtime with the same key handler as the windowed app.
pub fn headless_runtime(state: State) -> rune::Runtime<State> {
    let env = Env {
        system_dark: true,
        scale: 1.0,
    };
    let mut rt = app().headless_runtime((900.0, 640.0), env);
    rt.state = state;
    rt.frame(0.0);
    rt
}

/// Icon-style button in the left navigation rail with tooltip and accessible label (#114).
///
/// Rune activates focused `.on_press` controls with Enter or Space, so Tab + Enter/Space is the
/// keyboard equivalent of clicking any rail destination.
#[allow(clippy::too_many_arguments)]
fn rail_button(
    key: &'static str,
    glyph: &'static str,
    caption: &'static str,
    label: &'static str,
    help: &'static str,
    active: bool,
    run: fn(&mut State, &mut Tx),
    p: &PaintTokens,
) -> El {
    let button = col()
        .key(key)
        .role("button")
        .label(label)
        .help(help)
        .checked(active)
        .h(46.0)
        .w_full()
        .center()
        .gap(1.0)
        .radius(p.radius_sm)
        .fill(if active {
            p.accent_selection_bg
        } else {
            rune::Color::TRANSPARENT
        })
        .border(
            1.0,
            if active {
                p.accent_selection_border
            } else {
                p.separator
            },
        )
        .child(
            text(glyph)
                .font(type_::TITLE)
                .color(if active { p.text } else { p.text_secondary }),
        )
        .child(text(caption).font(type_::MONO_CAPTION).color(if active {
            p.text
        } else {
            p.text_secondary
        }))
        .hover_fill(p.control_hover)
        .press_fill(p.control_press)
        .on_press(run);
    theme::focus_ring(button, p).on_focus_change(move |s: &mut State, on: bool, _: &mut Tx| {
        if on && !s.status_pinned {
            s.status = format!("Focus: {label}");
        }
    })
}

/// Compact top workspace bar control with tooltip, accessible label and visible focus ring.
#[allow(clippy::too_many_arguments)]
fn bar_button(
    key: &'static str,
    role: &'static str,
    label: impl Into<String>,
    help: impl Into<String>,
    text_label: impl Into<String>,
    run: fn(&mut State, &mut Tx),
    p: &PaintTokens,
    emphasized: bool,
) -> El {
    let button = row()
        .key(key)
        .role(role)
        .label(label.into())
        .help(help.into())
        .h(28.0)
        .px(space::S1)
        .gap(space::S2)
        .center_y()
        .radius(p.radius_sm)
        .fill(if emphasized {
            p.accent_selection_bg
        } else {
            p.control
        })
        .border(
            1.0,
            if emphasized {
                p.accent_selection_border
            } else {
                p.card_border
            },
        )
        .child(
            text(text_label.into())
                .font(type_::LABEL)
                .color(if emphasized { p.text } else { p.text_secondary }),
        )
        .hover_fill(p.control_hover)
        .press_fill(p.control_press)
        .on_press(run);
    theme::focus_ring(button, p)
}

/// In-app Ubuntu-style window controls used only where Rune reports no OS-drawn caption buttons
/// and no server-side decorations (notably headless Linux captures).
fn window_controls(p: &PaintTokens) -> El {
    let button = |key: &'static str,
                  glyph: &'static str,
                  label: &'static str,
                  run: fn(&mut State, &mut Tx)| {
        theme::focus_ring(
            row()
                .key(key)
                .role("button")
                .label(label)
                .help(label)
                .w(26.0)
                .h(26.0)
                .center()
                .radius(p.radius_sm)
                .fill(rune::Color::TRANSPARENT)
                .border(1.0, p.header_text_secondary)
                .child(text(glyph).font(type_::LABEL).color(p.header_text))
                .on_press(run),
            p,
        )
        // OS caption buttons are not part of the app's Tab order; keep the fallback out too.
        .focusable(false)
    };
    row()
        .key("headerbar-window-controls")
        .role("group")
        .label("Window controls")
        .gap(space::S1)
        .no_window_drag()
        .child(button("window-close", "×", "Close window", |_, tx| {
            tx.close_window()
        }))
        .child(button(
            "window-minimize",
            "−",
            "Minimize window",
            |_, tx| tx.minimize(),
        ))
        .child(button(
            "window-maximize",
            "□",
            "Maximize window",
            |_, tx| tx.toggle_maximized(),
        ))
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    let p = s.theme.paint();
    let count = s.lines.len();

    let palette_button = theme::focus_ring(
        row()
            .key("header-palette-button")
            .role("button")
            .label("Open command palette")
            .help("Open command palette (mod+p)")
            .h(28.0)
            .px(space::S2)
            .gap(space::S2)
            .center_y()
            .radius(p.radius_sm)
            .fill(p.control)
            .border(1.0, p.card_border)
            .child(text("⌘P").font(type_::MONO_CAPTION).color(p.text))
            .on_press(command_palette),
        &p,
    )
    .on_focus_change(|st: &mut State, on: bool, _: &mut Tx| {
        if on && !st.status_pinned {
            st.status = "Focus: Open command palette".to_owned();
        }
    });

    let bar = &s.workspace_bar;
    let target_label = bar.target_label();
    let upstream_label = bar.upstream_label();
    let target_button = bar_button(
        "top-target-branch",
        "combobox",
        format!("Target branch: {target_label}"),
        format!(
            "Choose the target branch for upstream commits (mod+alt+b); currently {target_label}"
        ),
        target_label.clone(),
        toggle_target_menu,
        &p,
        bar.target_menu,
    );
    let upstream_button = bar_button(
        "top-upstream-pill",
        "button",
        upstream_label.clone(),
        format!(
            "Fetch from {} and check upstream commits (mod+alt+f)",
            bar.remote.as_deref().unwrap_or("remote")
        ),
        upstream_label.clone(),
        fetch_upstream,
        &p,
        bar.upstream_commits > 0,
    );
    let mut workspace_controls = row()
        .key("workspace-top-bar")
        .role("toolbar")
        .label("Workspace bar")
        .gap(space::S1)
        .items_center()
        .child(target_button)
        .child(upstream_button);
    if bar.upstream_commits > 0 {
        workspace_controls = workspace_controls.child(bar_button(
            "top-update-button",
            "button",
            format!("Update from {target_label}"),
            format!(
                "Pull {} upstream commit(s) from {} (mod+alt+u)",
                bar.upstream_commits,
                bar.remote.as_deref().unwrap_or("remote")
            ),
            "Update",
            update_upstream,
            &p,
            false,
        ));
    }
    workspace_controls = workspace_controls
        .child(bar_button(
            "top-repo-switcher",
            "combobox",
            format!("Repository: {}", bar.repo_name),
            "Switch between registered repositories (mod+alt+r)",
            bar.repo_name.clone(),
            toggle_repo_menu,
            &p,
            bar.repo_menu,
        ))
        .child(bar_button(
            "top-new-session",
            "button",
            "New branch / session",
            "Create a new branch lane session (mod+alt+n)",
            "+ Session",
            new_branch_session,
            &p,
            false,
        ));

    let insets = cx.chrome_insets();
    let native_controls = desktop::has_native_controls(cx);
    let mut header = row()
        .key("diff-header")
        .role("banner")
        .label("Hallmark toolbar")
        .help(s.desktop.summary(native_controls))
        .w_full()
        .h(HEADERBAR_HEIGHT)
        .px(space::S1)
        .gap(space::S1)
        .items_center()
        .window_drag_thresholded()
        .fill(p.header_bg)
        .border(1.0, p.card_border);
    if insets.leading > 0.0 {
        header = header.child(
            el().key("headerbar-leading-inset")
                .w(insets.leading)
                .h_full()
                .no_window_drag(),
        );
    } else if !native_controls {
        header = header.child(window_controls(&p));
    }
    header = header.child(palette_button).child(
        text(s.title.as_str())
            .key("diff-title")
            .font(type_::TITLE)
            .color(p.header_text),
    );
    header = header.child(
        text(format!("{count} lines"))
            .key("diff-line-count")
            .font(type_::LABEL)
            .color(p.header_text_secondary),
    );
    header = header
        .child(el().grow(1.0).no_window_drag())
        .child(workspace_controls.no_window_drag());
    if insets.trailing > 0.0 {
        header = header.child(
            el().key("headerbar-trailing-inset")
                .w(insets.trailing)
                .h_full()
                .no_window_drag(),
        );
    }
    let headerbar = col()
        .key("headerbar")
        .role("banner")
        .label("Hallmark headerbar")
        .w_full()
        .fill(p.header_bg)
        .child(header)
        .child(tabs::view(s, cx));

    let mut body = row().key("shell-body").w_full().grow(1.0).min_h(0.0);

    if s.sidebar_open {
        let mut sidebar = col()
            .key("shell-sidebar")
            .role("navigation")
            .label("Main navigation")
            .w(56.0)
            .h_full()
            .padding(space::S1)
            .gap(space::S1)
            .fill(p.sidebar_bg)
            .border(1.0, p.border)
            .child(
                text("H")
                    .key("nav-rail-mark")
                    .font(type_::SECTION)
                    .color(p.text_secondary)
                    .help("Hallmark navigation rail"),
            );
        let active_view = s.rail_panel.is_none();
        for (key, glyph, caption, label, help, view_id, run) in [
            (
                "nav-changes",
                "~",
                "Work",
                "Workspace",
                "Workspace — Changes and staging (mod+1)",
                ViewId::Changes,
                open_changes as fn(&mut State, &mut Tx),
            ),
            (
                "nav-review",
                "R",
                "Rev",
                "Reviews / Inbox",
                "Reviews / Inbox — pre-push review (mod+2)",
                ViewId::Review,
                open_review,
            ),
            (
                "nav-history",
                "H",
                "Hist",
                "History",
                "History and commit graph (mod+3)",
                ViewId::History,
                open_history,
            ),
            (
                "nav-worktrees",
                "T",
                "Wtree",
                "Worktrees",
                "Worktrees dashboard (mod+4)",
                ViewId::Worktrees,
                open_worktrees,
            ),
            (
                "nav-keymap",
                "K",
                "Keys",
                "Keybindings",
                "Keybindings and conflicts (mod+k)",
                ViewId::Keymap,
                open_keymap,
            ),
        ] {
            sidebar = sidebar.child(rail_button(
                key,
                glyph,
                caption,
                label,
                help,
                active_view && s.view == view_id,
                run,
                &p,
            ));
        }
        sidebar = sidebar
            .child(rail_button(
                "nav-agent",
                "A",
                "Agent",
                "Agent sessions",
                "Agent sessions and findings (mod+alt+v)",
                s.rail_panel == Some(RailPanel::AgentSessions),
                open_agent_sessions,
                &p,
            ))
            .child(rail_button(
                "nav-operations",
                "O",
                "Ops",
                "Operations Timeline",
                "Operations timeline and undo history (mod+alt+t)",
                s.rail_panel == Some(RailPanel::Operations),
                open_operations,
                &p,
            ))
            .child(rail_button(
                "nav-settings",
                "S",
                "Prefs",
                "Settings",
                "Theme and workspace settings (mod+alt+s)",
                s.rail_panel == Some(RailPanel::Settings),
                open_settings,
                &p,
            ))
            .child(rail_button(
                "nav-focus",
                "F",
                "Focus",
                "Focus pane",
                "Focus pane — staged, unstaged and outgoing diff (mod+5)",
                active_view && s.view == ViewId::Focus,
                open_focus,
                &p,
            ))
            .child(rail_button(
                "nav-pr-review",
                "P",
                "PR",
                "PR review",
                "Worktree-backed PR review session (alt+6)",
                active_view && s.view == ViewId::PullRequest,
                open_pull_request,
                &p,
            ));
        body = body.child(sidebar);
    }

    let pane_title = s.rail_panel.map_or_else(
        || s.view.label().to_owned(),
        |panel| panel.label().to_owned(),
    );
    let main_header = row()
        .key("view-header")
        .w_full()
        .h(32.0)
        .px(space::S3)
        .gap(space::S2)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.separator)
        .child(
            text(pane_title)
                .key("view-title")
                .font(type_::TITLE)
                .color(p.header_text),
        )
        .child(el().grow(1.0))
        .children(crate::split_view::header_controls(s, &p))
        .child(
            text(s.status.as_str())
                .key("view-status")
                .font(type_::LABEL)
                .color(p.header_text_secondary)
                .truncate(),
        );

    let main_body = match s.rail_panel {
        Some(RailPanel::AgentSessions) => row()
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(changes::view(s, cx).grow(1.0).min_w(0.0))
            .child(agent_review::view(s, cx)),
        Some(RailPanel::Operations) => operations_view(s, &p),
        Some(RailPanel::Settings) => settings_view(s, cx, &p),
        Some(RailPanel::LaneBoard) => lane_board::view(s, cx),
        None => match s.view {
            ViewId::Keymap => keymap_view(s, &p),
            ViewId::History => history::view(s, cx),
            ViewId::Changes if s.jj_view.loaded => jj_view::view(s, cx),
            ViewId::Changes if s.huge_diff.is_some() => huge_diff::view(s, cx),
            ViewId::Changes => {
                if s.agent_review.panel_open {
                    row()
                        .w_full()
                        .grow(1.0)
                        .min_h(0.0)
                        .child(changes::view(s, cx).grow(1.0).min_w(0.0))
                        .child(agent_review::view(s, cx))
                } else {
                    changes::view(s, cx)
                }
            }
            ViewId::Review => pre_push::view(s, cx),
            ViewId::Worktrees => worktree_dashboard::view(s, cx),
            ViewId::Focus => crate::focus_pane::view(s, cx),
            ViewId::PullRequest => crate::pr_review::view(s, cx),
            ViewId::AgentTask => crate::agent_task_tab::view(s, cx),
        },
    };

    let main_body = if s.lane_board.split.is_some() {
        crate::split_view::view(s, cx, main_body)
    } else {
        main_body
    };
    let main = col()
        .key("shell-main")
        .role("main")
        .label("Main pane")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .fill(p.bg)
        .child(main_header)
        .child(main_body);
    body = body.child(main);

    let status = row()
        .key("shell-status")
        .role("status")
        .label("Status bar")
        .w_full()
        .h(26.0)
        .px(space::S3)
        .gap(space::S3)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.card_border)
        .child(
            text(format!("{} commands", s.registry.commands().len()))
                .key("status-command-count")
                .font(type_::MONO_CAPTION)
                .color(p.header_text_secondary),
        )
        .child(el().grow(1.0))
        .child(
            text(s.status.as_str())
                .key("status-message")
                .font(type_::MONO_CAPTION)
                .color(p.header_text)
                .truncate(),
        );

    let mut root = col()
        .key("hallmark-window")
        .role("application")
        .label("Hallmark")
        .w_full()
        .h_full()
        .fill(p.bg)
        .child(headerbar);
    if let Some(warning) = lane_apply::multi_lane_notice(s) {
        root = root.child(
            row()
                .key("workspace-lane-warning")
                .role("status")
                .label("Applied lanes stock Git safety notice")
                .w_full()
                .h(26.0)
                .px(space::S3)
                .items_center()
                .fill(p.warning_bg)
                .border(1.0, p.card_border)
                .child(
                    text(warning.as_str())
                        .font(type_::LABEL)
                        .color(p.text)
                        .truncate_fade(),
                ),
        );
    }

    if let Some(banner) = crate::edit_mode::banner(s) {
        root = root.child(banner);
    }

    if s.workspace_bar.target_menu {
        root = root.child(target_menu(s, &p));
    } else if s.workspace_bar.repo_menu {
        root = root.child(repo_menu(s, &p));
    }
    root = root.child(body).child(status);

    if s.commit_editor.open {
        root = root.child(crate::commit::view(s, cx));
    } else if let Some(palette) = &s.palette {
        root = root.child(palette_overlay(s, palette, &p));
    } else if s.pre_push.drawer_open && s.view != ViewId::Review {
        root = root.child(pre_push_drawer(s, cx, &p));
    } else if let Some(overlay) = crate::pr_review::overlay(s, &p) {
        root = root.child(overlay);
    } else if let Some(overlay) = tabs::overlay(s, &p) {
        root = root.child(overlay);
    } else if let Some(overlay) = reorder::overlay(s, &p) {
        root = root.child(overlay);
    } else if let Some(overlay) = lane_board::prompt_overlay(s, &p) {
        root = root.child(overlay);
    } else if let Some(overlay) = lane_apply::overlay(s, &p) {
        root = root.child(overlay);
    }
    root
}

fn target_menu(s: &State, p: &PaintTokens) -> El {
    let mut rows = col()
        .key("top-target-options")
        .w_full()
        .gap(2.0)
        .growth(GrowthSpec::default());
    for (i, candidate) in s.workspace_bar.candidates.iter().enumerate() {
        let active = s.workspace_bar.target_branch.as_deref() == Some(candidate.as_str());
        let option = row()
            .key(format!("top-target-option-{i}"))
            .role("option")
            .label(candidate.clone())
            .checked(active)
            .h(28.0)
            .w_full()
            .px(space::S2)
            .items_center()
            .radius(p.radius_sm)
            .fill(if active {
                p.accent_selection_bg
            } else {
                rune::Color::TRANSPARENT
            })
            .border(
                1.0,
                if active {
                    p.accent_selection_border
                } else {
                    p.separator
                },
            )
            .child(text(candidate.as_str()).font(type_::LABEL).color(p.text))
            .on_press(move |st: &mut State, tx: &mut Tx| select_target(st, tx, i));
        rows = rows.child(theme::focus_ring(option, p));
    }
    col()
        .key("top-target-menu")
        .role("listbox")
        .label("Target branches")
        .w(320.0)
        .h(184.0)
        .padding(space::S2)
        .gap(space::S1)
        .radius(p.radius_sm)
        .fill(p.card)
        .border(1.0, p.card_border)
        .scroll(ScrollSpec::default())
        .child(rows)
}

fn repo_menu(s: &State, p: &PaintTokens) -> El {
    let mut rows = col()
        .key("top-repo-options")
        .w_full()
        .gap(2.0)
        .growth(GrowthSpec::default());
    for (i, entry) in s.workspace_bar.repo_entries.iter().enumerate() {
        let active = s.workspace_bar.repo_name == entry.name;
        let option = row()
            .key(format!("top-repo-option-{i}"))
            .role("option")
            .label(format!("{} — {}", entry.name, entry.root))
            .checked(active)
            .h(30.0)
            .w_full()
            .px(space::S2)
            .gap(space::S2)
            .items_center()
            .radius(p.radius_sm)
            .fill(if active {
                p.accent_selection_bg
            } else {
                rune::Color::TRANSPARENT
            })
            .border(
                1.0,
                if active {
                    p.accent_selection_border
                } else {
                    p.separator
                },
            )
            .child(text(entry.name.as_str()).font(type_::LABEL).color(p.text))
            .on_press(move |st: &mut State, tx: &mut Tx| select_repo(st, tx, i));
        rows = rows.child(theme::focus_ring(option, p));
    }
    col()
        .key("top-repo-menu")
        .role("listbox")
        .label("Repositories")
        .w(360.0)
        .h(184.0)
        .padding(space::S2)
        .gap(space::S1)
        .radius(p.radius_sm)
        .fill(p.card)
        .border(1.0, p.card_border)
        .scroll(ScrollSpec::default())
        .child(rows)
}

/// Operations timeline panel: backend `undo.rs` / jj op-log entries with snapshot preview,
/// session filter and one-click plain-language undo (#128).
fn operations_view(s: &State, p: &PaintTokens) -> El {
    let entries = operations_timeline::visible_entries(s);
    let options = operations_timeline::filter_options(s);
    let mut filter_bar = row()
        .key("timeline-filter-bar")
        .w_full()
        .gap(space::S1)
        .padding(space::S1)
        .fill(p.card)
        .border(1.0, p.separator)
        .scroll(ScrollSpec::default());
    for (i, (id, label)) in options.iter().enumerate() {
        let active = &s.timeline.filter == id;
        let key = if id.is_none() {
            "timeline-filter-all".to_owned()
        } else {
            format!("timeline-filter-session-{}", i - 1)
        };
        let filter = id.clone();
        let label_text = label.clone();
        let accessible = format!("Timeline filter: {label_text}");
        let status_text = accessible.clone();
        filter_bar = filter_bar.child(a11y::interactive(
            row()
                .key(key)
                .w(132.0)
                .h(24.0)
                .px(space::S2)
                .center_y()
                .radius(p.radius_sm)
                .fill(if active {
                    p.accent_selection_bg
                } else {
                    p.control
                })
                .border(
                    1.0,
                    if active {
                        p.accent_selection_border
                    } else {
                        p.card_border
                    },
                )
                .checked(active)
                .child(
                    text(label_text.as_str())
                        .font(type_::LABEL)
                        .color(p.text)
                        .truncate(),
                )
                .on_press(move |st: &mut State, _tx: &mut Tx| {
                    operations_timeline::set_filter(st, filter.clone());
                    st.set_status(status_text.clone());
                }),
            "button",
            accessible,
            p,
        ));
    }

    let mut rows = col()
        .key("operations-rows")
        .w_full()
        .gap(space::S1)
        .growth(GrowthSpec::default());
    for (i, entry) in entries.iter().enumerate() {
        let selected = s.timeline.selected == i;
        let row_text = entry.row_text();
        let access = format!("Timeline entry {}: {row_text}", i + 1);
        rows = rows.child(a11y::interactive(
            row()
                .key(format!("operations-row-{i}"))
                .h(38.0)
                .w_full()
                .px(space::S2)
                .gap(space::S2)
                .items_center()
                .radius(p.radius_sm)
                .fill(if selected {
                    p.accent_selection_bg
                } else {
                    p.card
                })
                .border(
                    1.0,
                    if selected {
                        p.accent_selection_border
                    } else {
                        p.separator
                    },
                )
                .checked(selected)
                .child(
                    text(row_text.as_str())
                        .font(type_::LABEL)
                        .color(p.text)
                        .truncate(),
                )
                .on_press(move |st: &mut State, _tx: &mut Tx| {
                    operations_timeline::select(st, i);
                }),
            "option",
            access,
            p,
        ));
    }
    if entries.is_empty() {
        rows = rows.child(
            text("No operations in this timeline")
                .key("operations-empty")
                .font(type_::BODY)
                .color(p.text_secondary),
        );
    }
    rows = rows.child(
        bar_button(
            "operations-undo-discard",
            "button",
            "Undo last discard (alt+z)".to_owned(),
            "Undo last discard".to_owned(),
            "Undo last discard",
            crate::changes::undo_discard,
            p,
            false,
        )
        .w(220.0),
    );

    let mut preview = col()
        .key("timeline-preview")
        .role("region")
        .label("Operation snapshot preview")
        .w(300.0)
        .h_full()
        .min_h(0.0)
        .padding(space::S2)
        .gap(space::S1)
        .fill(p.card)
        .border(1.0, p.separator)
        .scroll(ScrollSpec::default())
        .child(
            text("Snapshot preview")
                .key("timeline-preview-title")
                .font(type_::SECTION)
                .color(p.text),
        );
    if let Some(entry) = entries.get(s.timeline.selected.min(entries.len().saturating_sub(1))) {
        let snapshot = s.timeline.preview.as_ref();
        let files: Vec<String> = snapshot
            .map(|snap| snap.files.clone())
            .unwrap_or_else(|| entry.files.clone());
        let diff = snapshot.map(|snap| snap.diff.as_str()).unwrap_or("");
        preview = preview
            .child(
                text(entry.description.as_str())
                    .key("timeline-preview-description")
                    .font(type_::LABEL)
                    .color(p.text)
                    .wrap()
                    .wrap_anywhere()
                    .max_lines(2),
            )
            .child(
                text(format!(
                    "{} · {} · {}",
                    operations_timeline::format_timestamp(entry.timestamp),
                    entry.session_label,
                    entry.backend.label()
                ))
                .key("timeline-preview-meta")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary)
                .truncate(),
            )
            .child(
                text(if files.is_empty() {
                    "No affected files".to_owned()
                } else {
                    format!("Files: {}", files.join(", "))
                })
                .key("timeline-preview-files")
                .font(type_::LABEL)
                .color(p.text_secondary)
                .wrap()
                .wrap_anywhere()
                .max_lines(3),
            )
            .child(
                text(if diff.is_empty() {
                    "No diff recorded"
                } else {
                    diff
                })
                .key("timeline-preview-diff")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary)
                .wrap()
                .wrap_anywhere()
                .max_lines(8),
            );
        for (i, warning) in entry.warnings().iter().enumerate() {
            preview = preview.child(
                text(format!("Warning: {warning}"))
                    .key(format!("timeline-preview-warning-{i}"))
                    .font(type_::LABEL)
                    .color(p.warning)
                    .wrap()
                    .wrap_anywhere()
                    .max_lines(3),
            );
        }
        preview = preview.child(
            bar_button(
                "timeline-revert-button",
                "button",
                format!("Undo: {}", entry.description),
                "Restore this operation's snapshot".to_owned(),
                "Revert selected operation",
                operations_timeline::revert_selected,
                p,
                true,
            )
            .w(276.0),
        );
    }

    col()
        .key("operations-viewport")
        .role("region")
        .label("Operations timeline")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(space::S2)
        .gap(space::S1)
        .child(filter_bar)
        .child(
            row()
                .key("timeline-body")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .gap(space::S2)
                .child(
                    col()
                        .key("timeline-list")
                        .grow(1.0)
                        .min_w(0.0)
                        .min_h(0.0)
                        .scroll(ScrollSpec::default())
                        .child(rows),
                )
                .child(preview),
        )
}

/// Settings panel: theme controls, Linux desktop integration, keybindings and session info.
fn settings_view(s: &State, cx: &mut Cx<State>, p: &PaintTokens) -> El {
    let desktop_lines = s.desktop.summary_lines(desktop::has_native_controls(cx));
    let mut rows = col()
        .key("settings-rows")
        .w_full()
        .gap(space::S1)
        .growth(GrowthSpec::default())
        .child(
            text(s.theme.status_message())
                .key("settings-theme-status")
                .font(type_::SECTION)
                .color(p.text),
        );
    for (i, line) in desktop_lines.iter().enumerate() {
        rows = rows.child(
            text(line.as_str())
                .key(format!("settings-desktop-line-{i}"))
                .font(type_::BODY)
                .color(p.text_secondary),
        );
    }
    rows = rows
        .child(
            text(format!("Session store: {:?}", s.session_store_status))
                .key("settings-session-store")
                .font(type_::BODY)
                .color(p.text_secondary),
        )
        .child(
            text(format!("Target branch: {}", s.workspace_bar.target_label()))
                .key("settings-target-branch")
                .font(type_::BODY)
                .color(p.text_secondary),
        );
    for (key, label, run) in [
        (
            "settings-cycle-mode",
            "Cycle theme mode",
            settings_cycle_mode as fn(&mut State, &mut Tx),
        ),
        (
            "settings-mixed-theme",
            "Use Yaru Mixed",
            settings_mixed_theme,
        ),
        (
            "settings-follow-system",
            "Follow system theme",
            settings_follow_system,
        ),
        (
            "settings-next-accent",
            "Select next accent",
            settings_select_accent,
        ),
        ("settings-reset-theme", "Reset theme", settings_reset),
        (
            "settings-open-repository",
            "Open repository…",
            settings_open_repository,
        ),
        ("settings-keybindings", "Show keybindings", open_keymap),
    ] {
        let button = bar_button(key, "button", label, label, label, run, p, false).w(240.0);
        rows = rows.child(if key == "settings-open-repository" {
            button.disabled(!s.desktop.file_dialogs)
        } else {
            button
        });
    }
    col()
        .key("settings-viewport")
        .role("region")
        .label("Settings")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(space::S2)
        .gap(space::S1)
        .scroll(ScrollSpec::default())
        .child(rows)
}

fn settings_cycle_mode(s: &mut State, tx: &mut Tx) {
    execute(s, tx, "theme.cycle_mode");
}

fn settings_select_accent(s: &mut State, tx: &mut Tx) {
    execute(s, tx, "theme.select_accent");
}

fn settings_reset(s: &mut State, tx: &mut Tx) {
    execute(s, tx, "theme.reset");
}

fn settings_mixed_theme(s: &mut State, tx: &mut Tx) {
    execute(s, tx, "desktop.mixed_theme");
}

fn settings_follow_system(s: &mut State, tx: &mut Tx) {
    execute(s, tx, "desktop.follow_system");
}

fn settings_open_repository(s: &mut State, tx: &mut Tx) {
    execute(s, tx, "desktop.open_repository");
}

/// Per-session pre-push review drawer over the workspace pane (M7, issue #126).
///
/// Reuses [`pre_push::view`] so the active tab gets the same outgoing commit summary, combined
/// diff, risk annotations, verification strip and guarded push button as the Review view.
fn pre_push_drawer(s: &State, cx: &mut Cx<State>, p: &PaintTokens) -> El {
    let title = s.sessions.active().map_or_else(
        || "Pre-push review".to_owned(),
        |session| format!("Pre-push review — {}", session.title),
    );
    let header = row()
        .key("pre-push-drawer-header")
        .role("banner")
        .label(title.clone())
        .w_full()
        .h(30.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.separator)
        .child(text(title.as_str()).font(type_::LABEL).color(p.header_text))
        .child(el().grow(1.0))
        .child(theme::focus_ring(
            row()
                .key("pre-push-drawer-close")
                .role("button")
                .label("Close pre-push review drawer")
                .h(22.0)
                .w(28.0)
                .center()
                .radius(p.radius_sm)
                .fill(p.control)
                .border(1.0, p.card_border)
                .child(text("x").font(type_::MONO_CAPTION).color(p.text))
                .on_press(|st: &mut State, _: &mut Tx| pre_push::close_drawer(st)),
            p,
        ));

    let drawer = col()
        .key("pre-push-drawer")
        .role("dialog")
        .label("Pre-push review drawer")
        .modal(true, pre_push::close_drawer)
        .w(840.0)
        .h(520.0)
        .padding(space::S2)
        .gap(2.0)
        .radius(p.radius_lg)
        .fill(p.bg)
        .border(1.0, p.card_border)
        .child(header)
        .child(pre_push::view(s, cx).grow(1.0).min_h(0.0));

    el().key("pre-push-drawer-scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(p.scrim)
        .center()
        .child(drawer)
}

/// Grouped shortcut cheat sheet: session, lane, assignment, absorb, edit-mode, timeline and
/// split commands are grouped by category, with keyboard alternatives for every drag gesture.
fn keymap_view(s: &State, p: &PaintTokens) -> El {
    let platform = KeyPlatform::current();
    let conflicts = s.registry.conflicts(platform);
    let mut rows = col()
        .key("keymap-rows")
        .w_full()
        .gap(space::S1)
        .growth(GrowthSpec::default())
        .child(
            text(if conflicts.is_empty() {
                "No key conflicts".to_owned()
            } else {
                format!("{} key conflict(s)", conflicts.len())
            })
            .key("keymap-conflicts")
            .font(type_::SECTION)
            .color(if conflicts.is_empty() {
                p.text_secondary
            } else {
                p.danger
            }),
        );
    for conflict in &conflicts {
        rows = rows.child(
            text(format!(
                "{}: {} / {}",
                conflict.chord, conflict.first, conflict.second
            ))
            .key("keymap-conflict-row")
            .font(type_::MONO_CAPTION)
            .color(p.danger),
        );
    }
    let mut alternatives = col()
        .key("keymap-drag-alternatives")
        .role("group")
        .label("Keyboard alternatives for drags")
        .w_full()
        .gap(space::S1)
        .child(
            text("Keyboard alternatives for drags")
                .font(type_::SECTION)
                .color(p.accent),
        );
    for (i, (gesture, chord)) in [
        ("Session tab reorder", "alt+shift+left / right"),
        (
            "Lane switch / reorder",
            "alt+left / right, mod+alt+left / right",
        ),
        ("Assign selection to lane", "mod+alt+enter"),
        ("Unassign selection", "mod+alt+shift+u"),
        ("Absorb into commit", "alt+shift+e"),
        (
            "Commit reorder / squash",
            "alt+shift+up / down, alt+shift+s",
        ),
    ]
    .iter()
    .enumerate()
    {
        alternatives = alternatives.child(
            text(format!("{gesture}: {chord}"))
                .key(format!("keymap-drag-alternative-{i}"))
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );
    }
    rows = rows.child(alternatives);

    let mut groups: Vec<(&'static str, Vec<&Command>)> = Vec::new();
    for command in s.registry.commands() {
        if let Some((_, entries)) = groups
            .iter_mut()
            .find(|(category, _)| *category == command.category)
        {
            entries.push(command);
        } else {
            groups.push((command.category, vec![command]));
        }
    }
    for (category, entries) in groups {
        let slug = category.to_lowercase().replace(' ', "-");
        rows = rows.child(
            row()
                .key(format!("keymap-group-{slug}"))
                .role("group")
                .label(format!("{category} shortcuts"))
                .h(26.0)
                .w_full()
                .px(space::S2)
                .gap(space::S2)
                .items_center()
                .fill(p.header_bg)
                .border(1.0, p.separator)
                .child(
                    text(format!("{category} — {} commands", entries.len()))
                        .font(type_::SECTION)
                        .color(p.header_text),
                ),
        );
        for command in entries {
            let chord = s
                .registry
                .keymap()
                .label(command.id, platform)
                .unwrap_or_default();
            let run = command.run;
            rows = rows.child(a11y::interactive(
                row()
                    .key(format!("keymap-row-{}", command.id))
                    .h(24.0)
                    .w_full()
                    .px(space::S2)
                    .gap(space::S2)
                    .items_center()
                    .fill(p.card)
                    .border(1.0, p.separator)
                    .child(text(command.title).font(type_::BODY).color(p.text))
                    .child(el().grow(1.0))
                    .child(
                        text(chord.clone())
                            .font(type_::MONO_CAPTION)
                            .color(p.accent),
                    )
                    .on_press(move |st: &mut State, tx: &mut Tx| run(st, tx)),
                "button",
                format!("{} ({}); {}", command.title, chord, command.id),
                p,
            ));
        }
    }
    col()
        .key("keymap-viewport")
        .role("region")
        .label("Keybindings and conflicts")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(space::S2)
        .gap(space::S1)
        .scroll(ScrollSpec::default())
        .child(rows)
}

fn palette_overlay(s: &State, palette: &PaletteState, p: &PaintTokens) -> El {
    let hits = palette_hits(s);
    let selected = palette.selected.min(hits.len().saturating_sub(1));
    let mut results = col()
        .key("palette-results")
        .role("listbox")
        .label("Matching commands")
        .w_full()
        .h(240.0)
        .gap(2.0)
        .scroll(ScrollSpec::default());
    if let Some(id) = hits.get(selected) {
        results = results.active_descendant(format!("palette-result-{id}"));
    }
    let mut list = col().key("palette-result-rows").w_full().gap(2.0);
    if hits.is_empty() {
        list = list.child(
            text("No matching commands")
                .key("palette-empty")
                .font(type_::BODY)
                .color(p.text_secondary),
        );
    }
    for (i, &id) in hits.iter().enumerate() {
        let Some(command) = s.registry.get(id) else {
            continue;
        };
        let chord = s
            .registry
            .keymap()
            .label(id, KeyPlatform::current())
            .unwrap_or_default();
        let is_selected = i == selected;
        let option = row()
            .key(format!("palette-result-{id}"))
            .role("option")
            .label(format!(
                "{} [{}] ({})",
                command.title, command.category, chord
            ))
            .checked(is_selected)
            .h(30.0)
            .w_full()
            .px(space::S2)
            .gap(space::S2)
            .items_center()
            .radius(p.radius_sm)
            .fill(if is_selected {
                p.accent_selection_bg
            } else {
                rune::Color::TRANSPARENT
            })
            .border(
                1.0,
                if is_selected {
                    p.accent_selection_border
                } else {
                    p.separator
                },
            )
            .child(text(command.title).font(type_::BODY).color(p.text))
            .child(el().grow(1.0))
            .child(
                text(chord)
                    .font(type_::MONO_CAPTION)
                    .color(p.text_secondary),
            )
            .on_press(move |st: &mut State, tx: &mut Tx| {
                close_palette(st, tx);
                execute(st, tx, id);
            });
        list = list.child(theme::focus_ring(option, p));
    }
    results = results.child(list);

    let search = text_input(&palette.query, type_::BODY.lh(28.0))
        .key("palette-search")
        .label("Search commands")
        .placeholder("Search commands…", p.text_secondary)
        .single_line()
        .w_full()
        .px(space::S2)
        .radius(p.radius_sm)
        .fill(p.input_bg)
        .border(1.0, p.card_border)
        .color(p.text)
        .on_edit(|s: &mut State| &mut s.palette.as_mut().expect("palette").query);

    let dialog = col()
        .key("command-palette")
        .role("dialog")
        .label("Command palette")
        .modal(true, |s: &mut State| s.palette = None)
        .w(520.0)
        .padding(space::S3)
        .gap(space::S2)
        .radius(p.radius_lg)
        .fill(p.overlay_bg)
        .border(1.0, p.card_border)
        .child(search)
        .child(results)
        .child(
            text("↑↓ select · Enter run · Tab focus · Esc close")
                .key("palette-hint")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );

    el().key("palette-scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(p.scrim)
        .center()
        .child(dialog)
}

/// Helper used by palette tests to inspect ranked hits.
pub fn score_commands<'a>(registry: &'a CommandRegistry, query: &str) -> Vec<SearchHit<'a>> {
    registry.search(query, KeyPlatform::current())
}

/// Convenience constructor for a key event used in headless tests.
pub fn key_event(key: Key, mods: Mods) -> KeyEvent {
    KeyEvent { key, mods }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_core::{RefName, RepoId, VcsKind, WorktreeId};

    fn core_repo(head: &str, remote: &str) -> Repo {
        Repo {
            id: RepoId::new("repo-1"),
            name: "fixture".to_owned(),
            root: "/tmp/fixture".to_owned(),
            kind: VcsKind::Git,
            remotes: vec![Remote {
                name: remote.to_owned(),
                url: "/tmp/origin.git".to_owned(),
                forge: None,
            }],
            head: Some(RefName(format!("refs/heads/{head}"))),
            colocated: false,
            worktree: Some(WorktreeId::new("repo-1")),
        }
    }

    #[test]
    fn target_branch_is_derived_from_backend_data_never_hardcoded() {
        let candidates = vec![
            "origin/trunk".to_owned(),
            "upstream/release".to_owned(),
            "trunk".to_owned(),
        ];
        assert_eq!(
            choose_target_branch(Some("upstream/release"), None, Some("trunk"), &candidates),
            Some("upstream/release".to_owned())
        );
        assert_eq!(
            choose_target_branch(None, Some("origin/trunk"), Some("trunk"), &candidates),
            Some("origin/trunk".to_owned())
        );
        assert_eq!(
            choose_target_branch(None, None, Some("trunk"), &candidates),
            Some("origin/trunk".to_owned())
        );
        assert_eq!(
            choose_target_branch(None, None, Some("other"), &candidates),
            Some("origin/trunk".to_owned())
        );
        assert_eq!(choose_target_branch(None, None, None, &[]), None);

        let repo = core_repo("trunk", "origin");
        let bar = WorkspaceBarState::from_repo(&repo);
        assert_eq!(bar.target_branch.as_deref(), Some("trunk"));
        assert_eq!(bar.remote.as_deref(), Some("origin"));
        assert_eq!(bar.candidates, vec!["origin/trunk"]);
        assert_eq!(bar.repo_name, "fixture");
        assert_eq!(bar.upstream_label(), "0 upstream commits");
        assert_eq!(bar.target_label(), "trunk");
    }

    #[test]
    fn remote_for_target_uses_configured_remotes() {
        let remotes = core_repo("trunk", "origin").remotes;
        assert_eq!(remote_for_target("origin/trunk", &remotes), Some("origin"));
        assert_eq!(remote_for_target("fork/trunk", &remotes), None);
        assert_eq!(remote_for_target("trunk", &remotes), None);
    }

    #[test]
    fn rail_and_workspace_bar_render_with_tooltips_and_labels() {
        let mut state = State::new(200);
        state.workspace_bar.target_branch = Some("origin/trunk".to_owned());
        state.workspace_bar.candidates = vec!["origin/trunk".to_owned()];
        state.workspace_bar.upstream_commits = 2;
        state.workspace_bar.local_commits = 1;
        let mut rt = headless_runtime(state);
        settle_frames(&mut rt);

        for key in [
            "shell-sidebar",
            "nav-changes",
            "nav-review",
            "nav-history",
            "nav-worktrees",
            "nav-agent",
            "nav-operations",
            "nav-keymap",
            "nav-settings",
            "workspace-top-bar",
            "top-target-branch",
            "top-upstream-pill",
            "top-update-button",
            "top-repo-switcher",
            "top-new-session",
            "header-palette-button",
        ] {
            assert!(rt.find(key).is_some(), "missing element key {key:?}");
        }
        for (role, label) in [
            ("navigation", "Main navigation"),
            ("button", "Workspace"),
            ("button", "Reviews / Inbox"),
            ("button", "Agent sessions"),
            ("button", "Operations Timeline"),
            ("button", "Settings"),
            ("combobox", "Target branch: origin/trunk"),
            ("button", "2 upstream commits"),
            ("button", "New branch / session"),
        ] {
            rt.find_by_role(role, label)
                .unwrap_or_else(|e| panic!("missing {role} {label:?}: {e}"));
        }
        let elements = rt.elements();
        let helps: Vec<&str> = elements.iter().filter_map(|e| e.help.as_deref()).collect();
        for help in [
            "Workspace — Changes and staging (mod+1)",
            "Operations timeline and undo history (mod+alt+t)",
            "Choose the target branch for upstream commits",
            "Fetch from",
            "Create a new branch lane session",
        ] {
            assert!(
                helps.iter().any(|h| h.contains(help)),
                "missing tooltip {help:?}; tooltips: {helps:?}"
            );
        }
    }

    #[test]
    fn rail_keyboard_activation_and_menus_change_state() {
        let mut rt = headless_runtime(State::new(200));
        settle_frames(&mut rt);
        rt.focus_by_role("button", "History");
        rt.key(key_event(Key::Text(" ".to_owned()), Mods::NONE));
        settle_frames(&mut rt);
        assert_eq!(rt.state.view, ViewId::History);
        assert_eq!(rt.state.rail_panel, None);

        rt.focus_by_role("button", "Operations Timeline");
        rt.key(key_event(Key::Text(" ".to_owned()), Mods::NONE));
        settle_frames(&mut rt);
        assert_eq!(rt.state.rail_panel, Some(RailPanel::Operations));
        assert!(rt.find("operations-viewport").is_some());

        rt.focus_by_role("button", "Settings");
        rt.key(key_event(Key::Text(" ".to_owned()), Mods::NONE));
        settle_frames(&mut rt);
        assert_eq!(rt.state.rail_panel, Some(RailPanel::Settings));
        assert!(rt.find("settings-viewport").is_some());

        rt.click("nav-changes");
        settle_frames(&mut rt);
        assert_eq!(rt.state.view, ViewId::Changes);
        assert_eq!(rt.state.rail_panel, None);
    }

    #[test]
    fn workspace_commands_have_no_key_conflicts_and_are_accessible() {
        let registry = CommandRegistry::new(default_commands()).expect("built-in commands");
        assert!(registry.conflicts(KeyPlatform::Linux).is_empty());
        assert!(registry.conflicts(KeyPlatform::Mac).is_empty());
        assert!(registry.conflicts(KeyPlatform::Windows).is_empty());
        for id in [
            "view.changes",
            "view.review",
            "view.history",
            "view.worktrees",
            "view.keymap",
            "workspace.agent_sessions",
            "workspace.operations",
            "workspace.settings",
            "workspace.target_branch",
            "workspace.fetch",
            "workspace.update",
            "workspace.repo_switcher",
        ] {
            assert!(registry.get(id).is_some(), "missing command {id:?}");
        }
    }

    fn settle_frames(rt: &mut rune::Runtime<State>) {
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }
    }

    #[test]
    fn headerbar_combines_window_controls_tabs_and_workspace_actions() {
        let mut state = State::new(200);
        state.desktop.keyring = desktop::KeyringStatus::SystemKeyring;
        let mut rt = headless_runtime(state);
        settle_frames(&mut rt);
        for key in [
            "headerbar",
            "diff-header",
            "diff-title",
            "header-palette-button",
            "session-tab-strip",
            "workspace-top-bar",
            "top-target-branch",
            "top-upstream-pill",
            "top-repo-switcher",
            "top-new-session",
        ] {
            assert!(rt.find(key).is_some(), "missing headerbar key {key:?}");
        }
        // Rune reports OS-drawn controls on macOS and Windows; headless Linux uses the in-app
        // Ubuntu-style fallback cluster.
        if cfg!(target_os = "linux") {
            for key in [
                "headerbar-window-controls",
                "window-close",
                "window-minimize",
                "window-maximize",
            ] {
                assert!(rt.find(key).is_some(), "missing headerbar key {key:?}");
            }
            assert_eq!(
                rt.state.desktop.window_controls_label(false),
                "In-app Ubuntu headerbar controls"
            );
        } else {
            assert!(rt.find("headerbar-window-controls").is_none());
            let inset = if cfg!(target_os = "macos") {
                "headerbar-leading-inset"
            } else {
                "headerbar-trailing-inset"
            };
            assert!(
                rt.find(inset).is_some(),
                "missing OS window-control inset {inset:?}"
            );
        }
        let tree = rt.accessibility_json().to_string();
        assert!(
            tree.contains("Keyring: system secret service"),
            "headerbar help should describe desktop integration: {tree}"
        );
        assert!(
            tree.contains("Window controls"),
            "missing window controls accessibility label"
        );
    }

    #[test]
    fn settings_exposes_mixed_variant_and_desktop_integration() {
        let mut state = State::new(200);
        state.desktop.keyring = desktop::KeyringStatus::HeadlessMemory;
        state.desktop.file_dialogs = false;
        let mut rt = headless_runtime(state);
        settle_frames(&mut rt);
        rt.click("nav-settings");
        settle_frames(&mut rt);
        for key in [
            "settings-viewport",
            "settings-desktop-line-0",
            "settings-desktop-line-1",
            "settings-desktop-line-2",
            "settings-mixed-theme",
            "settings-follow-system",
            "settings-open-repository",
        ] {
            assert!(rt.find(key).is_some(), "missing settings key {key:?}");
        }
        let tree = rt.accessibility_json().to_string();
        assert!(
            tree.contains("Keyring: in-memory (headless)"),
            "headless keyring status missing: {tree}"
        );
        assert!(
            tree.contains("Window controls:"),
            "desktop integration summary missing: {tree}"
        );
        rt.click("settings-mixed-theme");
        settle_frames(&mut rt);
        assert_eq!(rt.state.theme.mode(), crate::theme::ThemeMode::Mixed);
    }

    #[test]
    fn drawer_mounts_review_view_and_closes_on_escape() {
        let mut s = State::new(0);
        s.pre_push.loaded = true;
        s.pre_push.drawer_open = true;
        let mut rt = headless_runtime(s);
        let tree: serde_json::Value =
            serde_json::from_str(&rt.accessibility_json().to_string()).expect("tree json");
        let text = tree.to_string();
        for key in [
            "pre-push-drawer",
            "pre-push-drawer-header",
            "pre-push-drawer-close",
            "pre-push-view",
            "review-summary",
            "review-controls",
        ] {
            assert!(text.contains(key), "missing {key} in {text}");
        }
        assert!(
            tree["warnings"]
                .as_array()
                .is_none_or(|warnings| warnings.is_empty()),
            "drawer layout warnings: {}",
            tree["warnings"]
        );
        rt.key(key_event(Key::Escape, Mods::NONE));
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.pre_push.drawer_open);
    }
}

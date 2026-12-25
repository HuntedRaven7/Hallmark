//! Serde-safe session model, registry and lifecycle (#115).
//!
//! This module backs the M7 tab strip by unifying branch lanes, stacked lanes,
//! PR reviews, jj change stacks and worktree/agent tasks. It has no UI or I/O
//! dependencies: sessions are plain JSON-safe data, capability gating is driven
//! explicitly by [`CapabilitySet`], and closing a session never deletes refs,
//! changes or isolated worktrees.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use hallmark_core::{
    Bookmark, Branch, Capability, CapabilitySet, Change, ChangeId, CheckStatus, ForgeCapabilities,
    ForgeCapability, ForgeKind, RefName, RepoId, ReviewState, VcsCapabilities, VcsCapability,
    VcsKind, Worktree, WorktreeId,
};
use hallmark_forge::github::PrDetail;
use hallmark_git::pr_checkout::{PrCheckout, PrCheckoutManager, PrCheckoutSpec, PrHeadSource};
use serde::{Deserialize, Serialize};

/// Opaque, JSON-safe identifier for one tab/session.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(pub String);

impl SessionId {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for SessionId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SessionId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

/// What kind of work a session represents.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    /// One Git branch lane (including unassigned changes being committed to a new branch).
    #[default]
    BranchLane,
    /// A stack of related branch lanes with parent/child relationships.
    Stack,
    /// A forge pull request or merge request, read-mostly until checkout is approved.
    PullRequest,
    /// A jj working-copy change, bookmark or stack of jj changes.
    JjChange,
    /// An agent task or linked worktree with checkpoints and approval gating.
    WorktreeTask,
}

impl SessionKind {
    /// Stable label for diagnostics and accessibility text.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::BranchLane => "Branch",
            Self::Stack => "Stack",
            Self::PullRequest => "Pull request",
            Self::JjChange => "jj change",
            Self::WorktreeTask => "Worktree task",
        }
    }
}

/// One lane inside a session: a branch, jj change, PR head or isolated task worktree.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionLane {
    /// Stable key within the session (branch name, jj change id, `pr/<n>`, task name).
    pub id: String,
    /// Human-readable label for the lane.
    pub title: String,
    /// Ref tracked by this lane, when known.
    pub ref_name: Option<RefName>,
    /// Change or commit id tracked by this lane, when known.
    pub change_id: Option<ChangeId>,
    /// Linked worktree backing this lane, when isolated.
    pub worktree_id: Option<WorktreeId>,
    /// Path of the isolated worktree backing this lane, when isolated.
    pub worktree_path: Option<String>,
    /// Whether that isolated worktree has unsaved (uncommitted/untracked) changes.
    pub dirty: bool,
    /// Whether this lane is pinned against reordering or automatic cleanup.
    pub pinned: bool,
}

impl SessionLane {
    #[must_use]
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn is_isolated(&self) -> bool {
        self.worktree_path.is_some()
    }
}

/// Badges rendered on a session tab.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionBadges {
    pub draft: bool,
    pub conflicted: bool,
    pub ci_failed: bool,
    pub ci_running: bool,
    pub approvals: usize,
    pub comments: usize,
    pub unread: usize,
    pub ahead: u64,
    pub behind: u64,
    /// Main working tree has uncommitted or unassigned changes.
    pub dirty_worktree: bool,
    /// Session has an isolated worktree (PR checkout or agent task).
    pub isolated: bool,
}

/// One serde-safe workspace session shown as a tab.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
    pub id: SessionId,
    pub kind: SessionKind,
    pub title: String,
    pub repo_id: RepoId,
    /// Base/target branch of the session, when known (e.g. `main`).
    pub target_branch: Option<String>,
    pub lanes: Vec<SessionLane>,
    pub selected_lane: usize,
    pub badges: SessionBadges,
    /// Creation time as Unix seconds.
    pub created_at: i64,
    /// Last session mutation as Unix seconds.
    pub updated_at: i64,
    /// Pinned tabs keep their position and cannot be reordered or closed accidentally.
    #[serde(default)]
    pub pinned: bool,
    /// Local VCS backend used by this session.
    #[serde(default)]
    pub vcs: VcsKind,
    /// Forge provider associated with this session, when applicable.
    #[serde(default)]
    pub forge: Option<ForgeKind>,
    /// PR number for [`SessionKind::PullRequest`] sessions.
    #[serde(default)]
    pub pr_number: Option<u64>,
    /// Whether the user approved checking this PR out into an isolated worktree.
    ///
    /// PR sessions are read-mostly until this is set.
    #[serde(default)]
    pub pr_checkout_approved: bool,
    /// Agent name for [`SessionKind::WorktreeTask`] sessions.
    #[serde(default)]
    pub agent: Option<String>,
}

impl Session {
    /// Creates an empty session with `now` as both timestamps (`0` means current Unix time).
    #[must_use]
    pub fn new(kind: SessionKind, title: impl Into<String>, repo_id: RepoId, now: i64) -> Self {
        let timestamp = unix_now_if_zero(now);
        Self {
            id: SessionId::default(),
            kind,
            title: title.into(),
            repo_id,
            target_branch: None,
            lanes: Vec::new(),
            selected_lane: 0,
            badges: SessionBadges::default(),
            created_at: timestamp,
            updated_at: timestamp,
            pinned: false,
            vcs: VcsKind::Git,
            forge: None,
            pr_number: None,
            pr_checkout_approved: false,
            agent: None,
        }
    }

    /// Creates a "Commit to new branch" session from unassigned working-tree changes.
    ///
    /// The new branch does not exist yet, so the lane has no `ref_name`; the dirty badge
    /// preserves the fact that unassigned work must be committed before closing is clean.
    #[must_use]
    pub fn from_unassigned_changes(
        repo_id: RepoId,
        target_branch: impl Into<String>,
        new_branch: impl Into<String>,
        now: i64,
    ) -> Self {
        let new_branch = new_branch.into();
        let mut session = Self::new(SessionKind::BranchLane, new_branch.clone(), repo_id, now);
        session.target_branch = Some(target_branch.into());
        session.badges.dirty_worktree = true;
        session.lanes.push(SessionLane::new(
            new_branch.clone(),
            format!("Unassigned changes → {new_branch}"),
        ));
        session
    }

    /// Creates a branch lane session from an existing local or remote Git branch.
    #[must_use]
    pub fn from_branch(repo_id: RepoId, branch: &Branch, now: i64) -> Self {
        let target_branch = branch
            .upstream
            .as_ref()
            .map(|upstream| upstream.short_name().to_owned())
            .filter(|name| name != &branch.name)
            .or_else(|| (branch.name != "main").then(|| "main".to_owned()));
        let mut session = Self::new(SessionKind::BranchLane, branch.name.clone(), repo_id, now);
        session.target_branch = target_branch;
        session.badges.ahead = branch.ahead;
        session.badges.behind = branch.behind;
        let mut lane = SessionLane::new(branch.name.clone(), branch.name.clone());
        lane.ref_name = Some(branch.ref_name.clone());
        lane.change_id = branch
            .target
            .as_ref()
            .map(|oid| ChangeId::new(oid.as_str()));
        lane.pinned = branch.is_head;
        session.lanes.push(lane);
        session
    }

    /// Creates a branch lane session from a fully qualified local or remote ref.
    #[must_use]
    pub fn from_branch_ref(
        repo_id: RepoId,
        ref_name: impl Into<RefName>,
        target_branch: Option<String>,
        now: i64,
    ) -> Self {
        let ref_name = ref_name.into();
        let title = ref_name.short_name().to_owned();
        let mut session = Self::new(SessionKind::BranchLane, title.clone(), repo_id, now);
        session.target_branch = target_branch;
        let mut lane = SessionLane::new(title.clone(), title);
        lane.ref_name = Some(ref_name);
        session.lanes.push(lane);
        session
    }

    /// Creates a stacked branch-lane session from ordered branches (base first).
    #[must_use]
    pub fn from_branch_stack(
        repo_id: RepoId,
        branches: &[Branch],
        title: impl Into<String>,
        now: i64,
    ) -> Self {
        let mut session = Self::new(SessionKind::Stack, title, repo_id, now);
        session.lanes = branches
            .iter()
            .map(|branch| {
                let mut lane = SessionLane::new(branch.name.clone(), branch.name.clone());
                lane.ref_name = Some(branch.ref_name.clone());
                lane.change_id = branch
                    .target
                    .as_ref()
                    .map(|oid| ChangeId::new(oid.as_str()));
                lane
            })
            .collect();
        session.target_branch = branches
            .first()
            .and_then(|base| base.upstream.as_ref())
            .map(|upstream| upstream.short_name().to_owned());
        session
    }

    /// Creates a read-only PR session from [`GitHubProvider::pr_detail`] output.
    ///
    /// The session starts with `pr_checkout_approved = false` so local editing actions are
    /// gated off until a checkout into an isolated worktree is explicitly approved.
    #[must_use]
    pub fn from_pr_detail(repo_id: RepoId, detail: &PrDetail, now: i64) -> Self {
        let pr = &detail.pr;
        let title = format!("#{} {}", pr.number, pr.title);
        let mut session = Self::new(SessionKind::PullRequest, title.clone(), repo_id, now);
        session.target_branch = Some(pr.target_branch.clone());
        session.forge = Some(ForgeKind::GitHub);
        session.pr_number = Some(pr.number);
        session.badges = SessionBadges {
            draft: pr.draft,
            conflicted: pr.mergeable == Some(false),
            ci_failed: pr.checks.iter().any(|check| {
                matches!(
                    check.status,
                    CheckStatus::Failure | CheckStatus::Cancelled | CheckStatus::TimedOut
                )
            }),
            ci_running: pr
                .checks
                .iter()
                .any(|check| matches!(check.status, CheckStatus::Pending | CheckStatus::Running)),
            approvals: pr
                .reviewers
                .iter()
                .filter(|reviewer| reviewer.state == ReviewState::Approved)
                .count(),
            comments: pr.comments.len(),
            unread: detail.timeline.len(),
            ..SessionBadges::default()
        };
        let mut lane = SessionLane::new(format!("pr/{}", pr.number), title);
        lane.ref_name = Some(RefName(format!("refs/pull/{}/head", pr.number)));
        lane.change_id = Some(ChangeId::new(pr.head_commit.as_str()));
        session.lanes.push(lane);
        session
    }

    /// Creates a PR session with an approved [`PrCheckoutManager`] worktree attached.
    #[must_use]
    pub fn from_pr_checkout(
        repo_id: RepoId,
        detail: &PrDetail,
        checkout: &PrCheckout,
        now: i64,
    ) -> Self {
        let mut session = Self::from_pr_detail(repo_id, detail, now);
        if let Some(lane) = session.lanes.first_mut() {
            lane.ref_name = checkout
                .worktree
                .head
                .clone()
                .or_else(|| Some(checkout.fetched_ref.clone()));
            lane.change_id = Some(ChangeId::new(checkout.head.as_str()));
            lane.worktree_id = Some(checkout.worktree.id.clone());
            lane.worktree_path = Some(checkout.worktree.path.clone());
        }
        session.approve_pr_checkout();
        session
    }

    /// Creates a jj session from the working-copy change or any committed jj change.
    #[must_use]
    pub fn from_jj_change(repo_id: RepoId, change: &Change, now: i64) -> Self {
        let title = if change.title.is_empty() {
            change.id.to_string()
        } else {
            change.title.clone()
        };
        let mut session = Self::new(SessionKind::JjChange, title.clone(), repo_id, now);
        session.vcs = VcsKind::Jj;
        session.target_branch = change
            .bookmarks
            .first()
            .map(|bookmark| bookmark.name.clone());
        session.badges.conflicted = change.has_conflicts;
        session.badges.dirty_worktree = change.is_working_copy;
        let mut lane = SessionLane::new(change.id.to_string(), title);
        lane.change_id = Some(change.id.clone());
        session.lanes.push(lane);
        session
    }

    /// Creates a jj session from a bookmark, optionally with its change title.
    #[must_use]
    pub fn from_jj_bookmark(
        repo_id: RepoId,
        bookmark: &Bookmark,
        change_title: Option<&str>,
        now: i64,
    ) -> Self {
        let title = change_title
            .filter(|title| !title.is_empty())
            .unwrap_or(&bookmark.name)
            .to_owned();
        let mut session = Self::new(SessionKind::JjChange, title.clone(), repo_id, now);
        session.vcs = VcsKind::Jj;
        session.target_branch = bookmark.remote.as_ref().map(|_| bookmark.name.clone());
        let mut lane = SessionLane::new(bookmark.name.clone(), title);
        lane.ref_name = Some(RefName(format!("refs/bookmarks/{}", bookmark.name)));
        lane.change_id = bookmark
            .target
            .as_ref()
            .map(|oid| ChangeId::new(oid.as_str()));
        session.lanes.push(lane);
        session
    }

    /// Creates a jj change-stack session with one lane per change, oldest first.
    #[must_use]
    pub fn from_jj_change_stack(
        repo_id: RepoId,
        changes: &[Change],
        title: impl Into<String>,
        now: i64,
    ) -> Self {
        let mut session = Self::new(SessionKind::JjChange, title, repo_id, now);
        session.vcs = VcsKind::Jj;
        session.lanes = changes
            .iter()
            .map(|change| {
                let lane_title = if change.title.is_empty() {
                    change.id.to_string()
                } else {
                    change.title.clone()
                };
                let mut lane = SessionLane::new(change.id.to_string(), lane_title);
                lane.change_id = Some(change.id.clone());
                lane
            })
            .collect();
        session.badges.conflicted = changes.iter().any(|change| change.has_conflicts);
        session.badges.dirty_worktree = changes.iter().any(|change| change.is_working_copy);
        session
    }

    /// Creates a jj workspace session mapping the mutable working-copy change and
    /// local bookmarks onto lanes, with `@` as the active lane (#129).
    ///
    /// The leading lane always points at `@`; each local bookmark becomes a second
    /// lane carrying its `refs/bookmarks/<name>` ref so the lane board never invents
    /// a Git staging area or branch index.
    #[must_use]
    pub fn from_jj_workspace(
        repo_id: RepoId,
        change_id: &str,
        description: &str,
        bookmarks: &[Bookmark],
        now: i64,
    ) -> Self {
        let short: String = change_id.chars().take(8).collect();
        let active_title = if description.is_empty() {
            if short.is_empty() {
                "@".to_owned()
            } else {
                format!("@ {short}")
            }
        } else {
            format!("@ {short} · {description}").trim_end().to_owned()
        };
        let mut session = Self::new(SessionKind::JjChange, active_title.clone(), repo_id, now);
        session.vcs = VcsKind::Jj;
        session.badges.dirty_worktree = true;
        let mut active = SessionLane::new("@".to_owned(), active_title);
        if !change_id.is_empty() {
            active.change_id = Some(ChangeId::new(change_id));
        }
        session.lanes.push(active);
        for bookmark in bookmarks.iter().filter(|bookmark| bookmark.remote.is_none()) {
            let mut lane = SessionLane::new(bookmark.name.clone(), bookmark.name.clone());
            lane.ref_name = Some(RefName(format!("refs/bookmarks/{}", bookmark.name)));
            lane.change_id = bookmark
                .target
                .as_ref()
                .map(|oid| ChangeId::new(oid.as_str()));
            session.lanes.push(lane);
        }
        session
    }

    /// Creates an agent task / linked worktree session.
    ///
    /// `worktree` is optional so an agent task can be registered before its worktree is created.
    #[must_use]
    pub fn from_agent_task(
        repo_id: RepoId,
        task: &str,
        agent: &str,
        worktree: Option<&Worktree>,
        now: i64,
    ) -> Self {
        let mut session = Self::new(SessionKind::WorktreeTask, task.to_owned(), repo_id, now);
        session.agent = Some(agent.to_owned());
        let mut lane = SessionLane::new(format!("{agent}:{task}"), task.to_owned());
        if let Some(worktree) = worktree {
            lane.worktree_id = Some(worktree.id.clone());
            lane.worktree_path = Some(worktree.path.clone());
            lane.ref_name = worktree.head.clone();
            session.badges.isolated = true;
        }
        session.lanes.push(lane);
        session
    }

    /// Creates a worktree task session from a real Git worktree or jj workspace.
    #[must_use]
    pub fn from_worktree(repo_id: RepoId, worktree: &Worktree, now: i64) -> Self {
        let name = worktree
            .head
            .as_ref()
            .map(|head| head.short_name().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| {
                Path::new(&worktree.path).file_name().map_or_else(
                    || worktree.path.clone(),
                    |os| os.to_string_lossy().into_owned(),
                )
            });
        let mut session = Self::new(SessionKind::WorktreeTask, name.clone(), repo_id, now);
        let mut lane = SessionLane::new(worktree.id.to_string(), name);
        lane.worktree_id = Some(worktree.id.clone());
        lane.worktree_path = Some(worktree.path.clone());
        lane.ref_name = worktree.head.clone();
        session.badges.isolated = true;
        session.lanes.push(lane);
        session
    }

    /// Selected lane of this session, if any.
    #[must_use]
    pub fn active_lane(&self) -> Option<&SessionLane> {
        self.lanes.get(self.selected_lane)
    }

    /// Adds a lane and returns its index. Does not change the selected lane.
    pub fn add_lane(&mut self, lane: SessionLane) -> usize {
        self.lanes.push(lane);
        self.refresh_isolated_badge();
        self.lanes.len() - 1
    }

    /// Selects a lane by index, returning whether it existed.
    pub fn select_lane(&mut self, index: usize) -> bool {
        if index < self.lanes.len() {
            self.selected_lane = index;
            true
        } else {
            false
        }
    }

    /// Marks a lane's isolated worktree dirty/clean and refreshes the badge.
    pub fn set_lane_dirty(&mut self, lane_id: &str, dirty: bool) -> bool {
        let Some(lane) = self.lanes.iter_mut().find(|lane| lane.id == lane_id) else {
            return false;
        };
        lane.dirty = dirty;
        self.refresh_isolated_badge();
        true
    }

    /// Attaches an isolated worktree to the named lane.
    pub fn attach_worktree(&mut self, lane_id: &str, worktree: &Worktree) -> bool {
        let Some(lane) = self.lanes.iter_mut().find(|lane| lane.id == lane_id) else {
            return false;
        };
        lane.worktree_id = Some(worktree.id.clone());
        lane.worktree_path = Some(worktree.path.clone());
        self.refresh_isolated_badge();
        true
    }

    /// Approves an isolated checkout for a PR session, unlocking local editing actions.
    pub fn approve_pr_checkout(&mut self) {
        self.pr_checkout_approved = true;
        self.refresh_isolated_badge();
    }

    fn refresh_isolated_badge(&mut self) {
        self.badges.isolated = self.lanes.iter().any(SessionLane::is_isolated);
    }

    /// Actions available for this session given the active backend/forge capability set.
    #[must_use]
    pub fn capabilities(&self, caps: CapabilitySet) -> SessionCapabilities {
        session_capabilities(self, caps)
    }

    /// Whether `action` is available for this session under `caps`.
    #[must_use]
    pub fn supports(&self, caps: CapabilitySet, action: SessionAction) -> bool {
        self.capabilities(caps).supports(action)
    }

    /// Available actions in stable declaration order.
    #[must_use]
    pub fn available_actions(&self, caps: CapabilitySet) -> Vec<SessionAction> {
        self.capabilities(caps).actions()
    }

    /// Describes what closing this session preserves and which isolated worktrees, if any,
    /// need explicit confirmation before any cleanup.
    ///
    /// Closing a session removes only the tab: no branch, commit, change or worktree is
    /// discarded. Confirmation is requested only when an isolated worktree has unsaved work.
    #[must_use]
    pub fn close_outcome(&self) -> CloseOutcome {
        let preserved_worktrees = self
            .lanes
            .iter()
            .filter_map(|lane| {
                lane.worktree_path.as_ref().map(|path| IsolatedWorktree {
                    lane_id: lane.id.clone(),
                    worktree_id: lane.worktree_id.clone(),
                    path: path.clone(),
                    dirty: lane.dirty,
                })
            })
            .collect::<Vec<_>>();
        let needs_confirmation = preserved_worktrees
            .iter()
            .filter(|worktree| worktree.dirty)
            .cloned()
            .collect();
        CloseOutcome {
            session_id: self.id.clone(),
            preserved_worktrees,
            needs_confirmation,
        }
    }
}

/// An isolated worktree preserved when a session tab is closed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IsolatedWorktree {
    pub lane_id: String,
    pub worktree_id: Option<WorktreeId>,
    /// Forward-slash separated path, safe for JSON fixtures on all platforms.
    pub path: String,
    pub dirty: bool,
}

/// Result of closing a session tab. Work is never discarded; dirty isolated worktrees
/// are reported so the UI can prompt before any optional worktree cleanup.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseOutcome {
    pub session_id: SessionId,
    /// Every isolated worktree still intact after the close.
    pub preserved_worktrees: Vec<IsolatedWorktree>,
    /// Isolated worktrees with unsaved changes that require confirmation.
    pub needs_confirmation: Vec<IsolatedWorktree>,
}

impl CloseOutcome {
    #[must_use]
    pub fn needs_confirmation(&self) -> bool {
        !self.needs_confirmation.is_empty()
    }

    #[must_use]
    pub fn is_clean(&self) -> bool {
        !self.needs_confirmation()
    }
}

/// UI action gated by a session's kind and backend/forge capabilities.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionAction {
    ViewDiff,
    StageFiles,
    StageHunks,
    Commit,
    Rebase,
    Squash,
    Split,
    Absorb,
    Undo,
    Push,
    Fetch,
    CreateWorktree,
    CheckoutPr,
    Comment,
    Approve,
    RequestChanges,
    ResolveThreads,
    Verify,
    Close,
}

impl SessionAction {
    /// All actions in stable declaration order.
    pub const fn all() -> &'static [Self] {
        &[
            Self::ViewDiff,
            Self::StageFiles,
            Self::StageHunks,
            Self::Commit,
            Self::Rebase,
            Self::Squash,
            Self::Split,
            Self::Absorb,
            Self::Undo,
            Self::Push,
            Self::Fetch,
            Self::CreateWorktree,
            Self::CheckoutPr,
            Self::Comment,
            Self::Approve,
            Self::RequestChanges,
            Self::ResolveThreads,
            Self::Verify,
            Self::Close,
        ]
    }

    /// Representative capability required for this action, for diagnostics.
    #[must_use]
    pub const fn required_capability(self) -> Capability {
        match self {
            Self::StageFiles | Self::Commit => Capability::Vcs(VcsCapability::StagingIndex),
            Self::StageHunks => Capability::Vcs(VcsCapability::PartialStaging),
            Self::Rebase => Capability::Vcs(VcsCapability::Rebase),
            Self::Squash => Capability::Vcs(VcsCapability::Squash),
            Self::Split => Capability::Vcs(VcsCapability::Split),
            Self::Absorb => Capability::Vcs(VcsCapability::Absorb),
            Self::Undo => Capability::Vcs(VcsCapability::Undo),
            Self::Push => Capability::Vcs(VcsCapability::Push),
            Self::Fetch => Capability::Vcs(VcsCapability::Fetch),
            Self::CreateWorktree => Capability::Vcs(VcsCapability::Worktrees),
            Self::CheckoutPr => Capability::Forge(ForgeCapability::WorktreeCheckout),
            Self::Comment => Capability::Forge(ForgeCapability::InlineComments),
            Self::Approve => Capability::Forge(ForgeCapability::Approvals),
            Self::RequestChanges => Capability::Forge(ForgeCapability::RequestChanges),
            Self::ResolveThreads => Capability::Forge(ForgeCapability::ResolveThreads),
            Self::ViewDiff | Self::Verify | Self::Close => Capability::Vcs(VcsCapability::Undo),
        }
    }
}

/// Explicit per-action capability gate for one session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionCapabilities {
    pub view_diff: bool,
    pub stage_files: bool,
    pub stage_hunks: bool,
    pub commit: bool,
    pub rebase: bool,
    pub squash: bool,
    pub split: bool,
    pub absorb: bool,
    pub undo: bool,
    pub push: bool,
    pub fetch: bool,
    pub create_worktree: bool,
    pub checkout_pr: bool,
    pub comment: bool,
    pub approve: bool,
    pub request_changes: bool,
    pub resolve_threads: bool,
    pub verify: bool,
    pub close: bool,
}

impl SessionCapabilities {
    #[must_use]
    pub fn supports(self, action: SessionAction) -> bool {
        match action {
            SessionAction::ViewDiff => self.view_diff,
            SessionAction::StageFiles => self.stage_files,
            SessionAction::StageHunks => self.stage_hunks,
            SessionAction::Commit => self.commit,
            SessionAction::Rebase => self.rebase,
            SessionAction::Squash => self.squash,
            SessionAction::Split => self.split,
            SessionAction::Absorb => self.absorb,
            SessionAction::Undo => self.undo,
            SessionAction::Push => self.push,
            SessionAction::Fetch => self.fetch,
            SessionAction::CreateWorktree => self.create_worktree,
            SessionAction::CheckoutPr => self.checkout_pr,
            SessionAction::Comment => self.comment,
            SessionAction::Approve => self.approve,
            SessionAction::RequestChanges => self.request_changes,
            SessionAction::ResolveThreads => self.resolve_threads,
            SessionAction::Verify => self.verify,
            SessionAction::Close => self.close,
        }
    }

    /// Enabled actions in [`SessionAction::all`] order.
    #[must_use]
    pub fn actions(self) -> Vec<SessionAction> {
        SessionAction::all()
            .iter()
            .copied()
            .filter(|&action| self.supports(action))
            .collect()
    }
}

fn vcs_profile(kind: VcsKind) -> VcsCapabilities {
    match kind {
        VcsKind::Git => VcsCapabilities::git(),
        VcsKind::Jj => VcsCapabilities::jj(),
    }
}

fn forge_profile(kind: ForgeKind) -> ForgeCapabilities {
    match kind {
        ForgeKind::GitHub => ForgeCapabilities::github(),
        ForgeKind::GitLab => ForgeCapabilities::gitlab(),
        ForgeKind::Forgejo => ForgeCapabilities::forgejo(),
        ForgeKind::Gitea => ForgeCapabilities::gitea(),
    }
}

/// VCS capability allowed by both the active `caps` and the session's backend profile.
///
/// Intersecting with the backend profile ensures a jj session never advertises staging or
/// an index even if a caller passes Git capabilities, and a Git session never advertises
/// op-log or bookmark-only operations.
#[must_use]
pub fn session_supports_vcs(session: &Session, caps: CapabilitySet, cap: VcsCapability) -> bool {
    caps.supports(cap) && vcs_profile(session.vcs).get(cap)
}

/// Forge capability allowed by both `caps` and the session's forge profile (when known).
#[must_use]
pub fn session_supports_forge(
    session: &Session,
    caps: CapabilitySet,
    cap: ForgeCapability,
) -> bool {
    caps.supports(cap)
        && session
            .forge
            .is_none_or(|kind| forge_profile(kind).get(cap))
}

/// Computes the explicit capability gate for `session` under `caps`.
///
/// jj sessions never have staging/index actions. PR sessions are read-mostly (diff, review
/// comments, approvals, checkout) until `pr_checkout_approved` is set.
#[must_use]
pub fn session_capabilities(session: &Session, caps: CapabilitySet) -> SessionCapabilities {
    let vcs = |cap| session_supports_vcs(session, caps, cap);
    let forge = |cap| session_supports_forge(session, caps, cap);
    let is_pr = session.kind == SessionKind::PullRequest;
    let editable = !is_pr || session.pr_checkout_approved;
    let pr_local_push = is_pr && session.pr_checkout_approved;

    SessionCapabilities {
        view_diff: true,
        stage_files: editable && vcs(VcsCapability::StagingIndex),
        stage_hunks: editable && vcs(VcsCapability::PartialStaging),
        // jj's working-copy change is always committable; Git needs an index.
        commit: editable && (vcs(VcsCapability::StagingIndex) || session.vcs == VcsKind::Jj),
        rebase: editable && vcs(VcsCapability::Rebase),
        squash: editable && vcs(VcsCapability::Squash),
        split: editable && vcs(VcsCapability::Split),
        absorb: editable && vcs(VcsCapability::Absorb),
        undo: editable && vcs(VcsCapability::Undo),
        push: editable
            && vcs(VcsCapability::Push)
            && (!pr_local_push || forge(ForgeCapability::WorktreeCheckout)),
        fetch: vcs(VcsCapability::Fetch),
        create_worktree: vcs(VcsCapability::Worktrees) && (!is_pr || session.pr_checkout_approved),
        checkout_pr: is_pr
            && !session.pr_checkout_approved
            && forge(ForgeCapability::WorktreeCheckout),
        comment: is_pr && forge(ForgeCapability::InlineComments),
        approve: is_pr && forge(ForgeCapability::Approvals),
        request_changes: is_pr && forge(ForgeCapability::RequestChanges),
        resolve_threads: is_pr && forge(ForgeCapability::ResolveThreads),
        verify: true,
        close: true,
    }
}

/// Builds a [`PrCheckoutSpec`] from [`GitHubProvider::pr_detail`] output.
///
/// Fork PRs fetch directly from the fork URL; same-repo PRs fetch the source branch from
/// `origin`. The checkout is read-only (`editable = false`) until maintainer permission is
/// confirmed by the caller.
#[must_use]
pub fn pr_checkout_spec(detail: &PrDetail, worktree_path: impl Into<PathBuf>) -> PrCheckoutSpec {
    let pr = &detail.pr;
    let head = match pr.source_repo.as_deref() {
        Some(url) if url.contains("://") || url.starts_with("git@") => {
            PrHeadSource::fork(url, pr.source_branch.clone())
        }
        _ if !pr.source_branch.is_empty() => PrHeadSource::remote_branch(pr.source_branch.clone()),
        _ => PrHeadSource::pull_ref(pr.number),
    };
    PrCheckoutSpec::new(pr.number, worktree_path)
        .head(head)
        .editable(false)
}

/// Checks out `detail` into an isolated worktree via [`PrCheckoutManager`] and returns the
/// resulting approved PR session. The main working tree is never modified.
pub async fn checkout_pr_session(
    manager: &PrCheckoutManager,
    root: &Path,
    repo_id: RepoId,
    detail: &PrDetail,
    worktree_path: impl Into<PathBuf>,
    now: i64,
) -> Result<Session, SessionError> {
    let spec = pr_checkout_spec(detail, worktree_path);
    let checkout = manager
        .checkout(root, &spec)
        .await
        .map_err(|err| SessionError::CheckoutFailed(err.to_string()))?;
    Ok(Session::from_pr_checkout(repo_id, detail, &checkout, now))
}

/// Errors from session registry transitions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionError {
    NotFound(SessionId),
    Duplicate(SessionId),
    Pinned(SessionId),
    InvalidLane {
        session_id: SessionId,
        index: usize,
        len: usize,
    },
    UnsupportedCapability {
        session_id: SessionId,
        capability: Capability,
    },
    CheckoutFailed(String),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "session {id} not found"),
            Self::Duplicate(id) => write!(f, "session {id} already exists"),
            Self::Pinned(id) => write!(f, "session {id} is pinned"),
            Self::InvalidLane {
                session_id,
                index,
                len,
            } => write!(
                f,
                "lane {index} out of range for session {session_id} ({len} lanes)"
            ),
            Self::UnsupportedCapability {
                session_id,
                capability,
            } => write!(
                f,
                "session {session_id} does not support capability {capability}"
            ),
            Self::CheckoutFailed(msg) => write!(f, "PR checkout failed: {msg}"),
        }
    }
}

impl std::error::Error for SessionError {}

/// Ordered, serde-safe registry of workspace sessions backing the tab strip.
///
/// Tab order is the `sessions` vector order. Closing a session removes only its tab and
/// returns a [`CloseOutcome`]; all underlying Git/jj refs, changes and worktrees stay intact.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionRegistry {
    sessions: Vec<Session>,
    active: Option<SessionId>,
    next_seq: u64,
}

impl SessionRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    /// Sessions in tab-strip order.
    #[must_use]
    pub fn sessions(&self) -> &[Session] {
        &self.sessions
    }

    /// Mutable sessions in tab-strip order, for path rebasing and store migration (#116).
    #[must_use]
    pub fn sessions_mut(&mut self) -> &mut [Session] {
        &mut self.sessions
    }

    /// Validates a deserialized registry, dropping duplicate/empty ids and repairing
    /// `active` and `selected_lane` references. Returns repair descriptions (#116).
    pub fn sanitize_in_place(&mut self) -> Vec<String> {
        let mut repairs = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        let before = self.sessions.len();
        self.sessions.retain(|session| {
            if session.id.as_str().is_empty() || !seen.insert(session.id.clone()) {
                repairs.push("dropped duplicate or empty session id".to_owned());
                false
            } else {
                true
            }
        });
        if self.sessions.len() != before {
            repairs.push(format!(
                "registry had {} invalid entries",
                before - self.sessions.len()
            ));
        }
        for session in &mut self.sessions {
            let max_lane = session.lanes.len().saturating_sub(1);
            if session.selected_lane > max_lane {
                session.selected_lane = max_lane;
                repairs.push(format!("clamped selected lane for {}", session.id));
            }
        }
        if let Some(active) = &self.active
            && self.find(active).is_none()
        {
            self.active = self.sessions.first().map(|session| session.id.clone());
            repairs.push("repaired active session id".to_owned());
        }
        if self.active.is_none() {
            self.active = self.sessions.first().map(|session| session.id.clone());
        }
        repairs
    }

    /// Currently active session, if any.
    #[must_use]
    pub fn active(&self) -> Option<&Session> {
        self.active.as_ref().and_then(|id| self.find(id))
    }

    #[must_use]
    pub fn active_id(&self) -> Option<&SessionId> {
        self.active.as_ref()
    }

    #[must_use]
    pub fn find(&self, id: &SessionId) -> Option<&Session> {
        self.sessions.iter().find(|session| session.id == *id)
    }

    #[must_use]
    pub fn find_mut(&mut self, id: &SessionId) -> Option<&mut Session> {
        self.sessions.iter_mut().find(|session| session.id == *id)
    }

    #[must_use]
    pub fn index_of(&self, id: &SessionId) -> Option<usize> {
        self.sessions.iter().position(|session| session.id == *id)
    }

    /// Adds a session and activates it. An empty [`SessionId`] is replaced by a generated one.
    pub fn add(&mut self, mut session: Session) -> Result<SessionId, SessionError> {
        if session.id.as_str().is_empty() {
            self.next_seq = self.next_seq.saturating_add(1);
            session.id = SessionId::new(format!("session-{}", self.next_seq));
        }
        if self.find(&session.id).is_some() {
            return Err(SessionError::Duplicate(session.id));
        }
        let id = session.id.clone();
        self.sessions.push(session);
        self.active = Some(id.clone());
        Ok(id)
    }

    /// Inspects the [`CloseOutcome`] for `id` without mutating the registry.
    pub fn close_outcome(&self, id: &SessionId) -> Result<CloseOutcome, SessionError> {
        self.find(id)
            .map(Session::close_outcome)
            .ok_or_else(|| SessionError::NotFound(id.clone()))
    }

    /// Closes a session tab, preserving all work and returning the close outcome.
    ///
    /// Pinned sessions must be unpinned first. When the active tab closes, focus moves to
    /// the neighbour at the same index (or the previous tab when closing the last one).
    pub fn close(&mut self, id: &SessionId) -> Result<CloseOutcome, SessionError> {
        let index = self
            .index_of(id)
            .ok_or_else(|| SessionError::NotFound(id.clone()))?;
        if self.sessions[index].pinned {
            return Err(SessionError::Pinned(id.clone()));
        }
        let outcome = self.sessions[index].close_outcome();
        self.sessions.remove(index);
        if self.active.as_ref() == Some(id) {
            let next = index.min(self.sessions.len().saturating_sub(1));
            self.active = self.sessions.get(next).map(|session| session.id.clone());
        }
        Ok(outcome)
    }

    /// Alias for [`Self::close`], preserving the registry's add/remove terminology.
    pub fn remove(&mut self, id: &SessionId) -> Result<CloseOutcome, SessionError> {
        self.close(id)
    }

    /// Activates `id` (no-op when it is already active).
    pub fn switch(&mut self, id: &SessionId) -> Result<&Session, SessionError> {
        if self.find(id).is_none() {
            return Err(SessionError::NotFound(id.clone()));
        }
        self.active = Some(id.clone());
        Ok(self.find(id).expect("checked above"))
    }

    /// Activates the next tab, wrapping around.
    pub fn activate_next(&mut self) -> Option<&Session> {
        if self.sessions.is_empty() {
            self.active = None;
            return None;
        }
        let index = self
            .active
            .as_ref()
            .and_then(|id| self.index_of(id))
            .unwrap_or(0);
        let next = (index + 1) % self.sessions.len();
        self.active = Some(self.sessions[next].id.clone());
        Some(&self.sessions[next])
    }

    /// Activates the previous tab, wrapping around.
    pub fn activate_previous(&mut self) -> Option<&Session> {
        if self.sessions.is_empty() {
            self.active = None;
            return None;
        }
        let index = self
            .active
            .as_ref()
            .and_then(|id| self.index_of(id))
            .unwrap_or(0);
        let previous = (index + self.sessions.len() - 1) % self.sessions.len();
        self.active = Some(self.sessions[previous].id.clone());
        Some(&self.sessions[previous])
    }

    /// Moves `id` to `to_index` (clamped), without moving pinned tabs out of their slots.
    ///
    /// Pinned sessions themselves cannot be reordered. For an unpinned session, the target
    /// range is bounded by the nearest pinned neighbours so pinned tab positions are stable.
    pub fn reorder(&mut self, id: &SessionId, to_index: usize) -> Result<(), SessionError> {
        let from = self
            .index_of(id)
            .ok_or_else(|| SessionError::NotFound(id.clone()))?;
        if self.sessions[from].pinned {
            return Err(SessionError::Pinned(id.clone()));
        }
        // Removing `from` and inserting at `target` leaves every pinned index unchanged only
        // when the target stays strictly between the nearest pinned neighbours (with an
        // off-by-one adjustment for pinned sessions after `from`, which shift left on removal).
        let mut low = 0;
        for (index, session) in self.sessions[..from].iter().enumerate().rev() {
            if session.pinned {
                low = index + 1;
                break;
            }
        }
        let mut high = self.sessions.len() - 1;
        for (offset, session) in self.sessions[from + 1..].iter().enumerate() {
            if session.pinned {
                high = from + offset;
                break;
            }
        }
        let target = to_index.clamp(low, high);
        let session = self.sessions.remove(from);
        self.sessions.insert(target, session);
        Ok(())
    }

    /// Pins or unpins `id`. Pinned tabs keep their slot and are protected from closing.
    pub fn pin(&mut self, id: &SessionId, pinned: bool) -> Result<(), SessionError> {
        let session = self
            .find_mut(id)
            .ok_or_else(|| SessionError::NotFound(id.clone()))?;
        session.pinned = pinned;
        session.updated_at = unix_now().max(session.updated_at);
        Ok(())
    }

    /// Replaces a session's badges and bumps `updated_at`.
    pub fn update_badges(
        &mut self,
        id: &SessionId,
        badges: SessionBadges,
    ) -> Result<(), SessionError> {
        let session = self
            .find_mut(id)
            .ok_or_else(|| SessionError::NotFound(id.clone()))?;
        session.badges = badges;
        session.updated_at = unix_now().max(session.updated_at);
        Ok(())
    }

    /// Selects a lane in `id`'s session.
    pub fn select_lane(&mut self, id: &SessionId, index: usize) -> Result<(), SessionError> {
        let session = self
            .find_mut(id)
            .ok_or_else(|| SessionError::NotFound(id.clone()))?;
        if index >= session.lanes.len() {
            return Err(SessionError::InvalidLane {
                session_id: id.clone(),
                index,
                len: session.lanes.len(),
            });
        }
        session.selected_lane = index;
        session.updated_at = unix_now().max(session.updated_at);
        Ok(())
    }

    /// Adds a lane to `id`'s session, returning its index.
    pub fn add_lane(&mut self, id: &SessionId, lane: SessionLane) -> Result<usize, SessionError> {
        let session = self
            .find_mut(id)
            .ok_or_else(|| SessionError::NotFound(id.clone()))?;
        let index = session.add_lane(lane);
        session.updated_at = unix_now().max(session.updated_at);
        Ok(index)
    }

    /// Marks a lane's isolated worktree as dirty/clean.
    pub fn set_lane_dirty(
        &mut self,
        id: &SessionId,
        lane_id: &str,
        dirty: bool,
    ) -> Result<(), SessionError> {
        let session = self
            .find_mut(id)
            .ok_or_else(|| SessionError::NotFound(id.clone()))?;
        if !session.set_lane_dirty(lane_id, dirty) {
            return Err(SessionError::NotFound(SessionId::new(lane_id)));
        }
        session.updated_at = unix_now().max(session.updated_at);
        Ok(())
    }

    /// Attaches an isolated worktree to a lane in `id`'s session.
    pub fn attach_worktree(
        &mut self,
        id: &SessionId,
        lane_id: &str,
        worktree: &Worktree,
    ) -> Result<(), SessionError> {
        let session = self
            .find_mut(id)
            .ok_or_else(|| SessionError::NotFound(id.clone()))?;
        if !session.attach_worktree(lane_id, worktree) {
            return Err(SessionError::NotFound(SessionId::new(lane_id)));
        }
        session.updated_at = unix_now().max(session.updated_at);
        Ok(())
    }

    /// Approves PR checkout for a session, unlocking local editing actions.
    pub fn approve_pr_checkout(&mut self, id: &SessionId) -> Result<(), SessionError> {
        let session = self
            .find_mut(id)
            .ok_or_else(|| SessionError::NotFound(id.clone()))?;
        session.approve_pr_checkout();
        session.updated_at = unix_now().max(session.updated_at);
        Ok(())
    }

    /// Capability gate for one session in the registry.
    pub fn capabilities(
        &self,
        id: &SessionId,
        caps: CapabilitySet,
    ) -> Result<SessionCapabilities, SessionError> {
        self.find(id)
            .map(|session| session.capabilities(caps))
            .ok_or_else(|| SessionError::NotFound(id.clone()))
    }

    /// Whether `action` is available for `id` under `caps`.
    pub fn supports(
        &self,
        id: &SessionId,
        caps: CapabilitySet,
        action: SessionAction,
    ) -> Result<bool, SessionError> {
        self.find(id)
            .map(|session| session.supports(caps, action))
            .ok_or_else(|| SessionError::NotFound(id.clone()))
    }

    /// Runtime guard returning the first missing capability when `action` is unavailable.
    pub fn require_action(
        &self,
        id: &SessionId,
        caps: CapabilitySet,
        action: SessionAction,
    ) -> Result<(), SessionError> {
        let session = self
            .find(id)
            .ok_or_else(|| SessionError::NotFound(id.clone()))?;
        if session.supports(caps, action) {
            Ok(())
        } else {
            Err(SessionError::UnsupportedCapability {
                session_id: id.clone(),
                capability: action.required_capability(),
            })
        }
    }
}

/// Current Unix time in seconds, or 0 when the clock predates the epoch.
#[must_use]
pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn unix_now_if_zero(now: i64) -> i64 {
    if now == 0 { unix_now() } else { now }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    use hallmark_core::{
        Author, CheckRun, Comment, CommitId, Diff, PullRequest, Reviewer, WorktreeStatus,
    };
    use proptest::prelude::*;

    const NOW: i64 = 1_700_000_000;

    fn git_caps() -> CapabilitySet {
        CapabilitySet::vcs(VcsCapabilities::git())
    }

    fn jj_caps() -> CapabilitySet {
        CapabilitySet::vcs(VcsCapabilities::jj())
    }

    fn pr_caps() -> CapabilitySet {
        CapabilitySet {
            vcs: VcsCapabilities::git(),
            forge: ForgeCapabilities::github(),
        }
    }

    fn branch(name: &str) -> Branch {
        Branch {
            name: name.to_owned(),
            ref_name: RefName(format!("refs/heads/{name}")),
            target: Some(CommitId::new("0123456789abcdef")),
            upstream: None,
            ahead: 0,
            behind: 0,
            is_head: false,
            protected: false,
        }
    }

    fn worktree(name: &str) -> Worktree {
        Worktree {
            id: WorktreeId::new(format!("wt-{name}")),
            path: format!("/repos/wt-{name}"),
            head: Some(RefName(format!("refs/heads/{name}"))),
            working_copy: None,
            status: WorktreeStatus::Active,
            is_main: false,
        }
    }

    fn jj_change(id: &str, title: &str) -> Change {
        Change {
            id: ChangeId::new(id),
            commit_id: None,
            parents: Vec::new(),
            kind: hallmark_core::ChangeKind::WorkingCopy,
            status: hallmark_core::ChangeStatus::Modified,
            title: title.to_owned(),
            description: title.to_owned(),
            author: None,
            timestamp: None,
            bookmarks: Vec::new(),
            branches: Vec::new(),
            diff: Diff::default(),
            is_working_copy: true,
            has_conflicts: false,
        }
    }

    fn vcs_from_bits(bits: u32) -> VcsCapabilities {
        let mut caps = VcsCapabilities::none();
        for (i, &cap) in VcsCapability::all().iter().enumerate() {
            if (bits >> i) & 1 == 1 {
                caps.set(cap, true);
            }
        }
        caps
    }

    fn forge_from_bits(bits: u32) -> ForgeCapabilities {
        let mut caps = ForgeCapabilities::none();
        for (i, &cap) in ForgeCapability::all().iter().enumerate() {
            if (bits >> i) & 1 == 1 {
                caps.set(cap, true);
            }
        }
        caps
    }

    fn pr_detail(number: u64, source_repo: Option<&str>) -> PrDetail {
        let author = Author {
            name: "Reviewer".to_owned(),
            email: "reviewer@example.invalid".to_owned(),
        };
        PrDetail {
            pr: PullRequest {
                id: format!("PR_{number}"),
                number,
                title: format!("Fix issue {number}"),
                body: String::new(),
                state: ReviewState::Open,
                author: author.clone(),
                source_branch: format!("feature/{number}"),
                target_branch: "main".to_owned(),
                source_repo: source_repo.map(str::to_owned),
                base_commit: CommitId::new("aaaa"),
                head_commit: CommitId::new("bbbb"),
                url: format!("https://example.invalid/pr/{number}"),
                draft: false,
                mergeable: Some(true),
                reviewers: vec![Reviewer {
                    login: "alice".to_owned(),
                    display_name: None,
                    state: ReviewState::Approved,
                }],
                comments: vec![Comment {
                    id: "c1".to_owned(),
                    author,
                    body: "nit".to_owned(),
                    created_at: NOW,
                    thread_id: None,
                    path: Some("src/lib.rs".to_owned()),
                    line: Some(3),
                    side: None,
                    suggestion: None,
                    resolved: None,
                }],
                checks: vec![CheckRun {
                    id: "check-1".to_owned(),
                    name: "ci".to_owned(),
                    status: CheckStatus::Success,
                    conclusion: None,
                    url: None,
                    started_at: None,
                    completed_at: None,
                }],
                updated_at: Some(NOW),
                diff: Diff::default(),
            },
            labels: Vec::new(),
            changed_files: Vec::new(),
            commits: Vec::new(),
            timeline: Vec::new(),
            anchors: Vec::new(),
        }
    }

    fn pr_checkout(number: u64) -> PrCheckout {
        let detail = pr_detail(number, None);
        PrCheckout {
            number,
            branch: format!("pr/{number}"),
            worktree: worktree(&format!("pr-{number}")),
            head: detail.pr.head_commit.clone(),
            fetched_ref: RefName(format!("refs/remotes/origin/pr/{number}")),
            tracking: hallmark_git::PrCheckoutTracking::LocalOnly,
            editable: false,
            added_remote: None,
            main_root: PathBuf::from("/repos/main"),
        }
    }

    fn session(id: &str, kind: SessionKind) -> Session {
        let mut session = Session::new(kind, format!("Session {id}"), RepoId::new("repo"), NOW);
        session.id = SessionId::new(id);
        session
    }

    #[test]
    fn session_json_round_trip_preserves_all_fields() {
        let mut detail_session = Session::from_pr_checkout(
            RepoId::new("repo"),
            &pr_detail(7, None),
            &pr_checkout(7),
            NOW,
        );
        detail_session.id = SessionId::new("pr-7");
        detail_session.pinned = true;
        let json = serde_json::to_string(&detail_session).expect("serialize session");
        let decoded: Session = serde_json::from_str(&json).expect("deserialize session");
        assert_eq!(decoded, detail_session);

        let mut registry = SessionRegistry::new();
        registry.add(decoded).expect("add session");
        let json = serde_json::to_string(&registry).expect("serialize registry");
        let decoded: SessionRegistry = serde_json::from_str(&json).expect("deserialize registry");
        assert_eq!(decoded, registry);
    }

    #[test]
    fn creates_sessions_from_all_five_sources() {
        // 1. Unassigned changes ("Commit to new branch").
        let unassigned = Session::from_unassigned_changes(
            RepoId::new("repo"),
            "main",
            "feature/unassigned",
            NOW,
        );
        assert_eq!(unassigned.kind, SessionKind::BranchLane);
        assert_eq!(unassigned.title, "feature/unassigned");
        assert_eq!(unassigned.target_branch.as_deref(), Some("main"));
        assert!(unassigned.badges.dirty_worktree);
        assert_eq!(unassigned.lanes.len(), 1);
        assert_eq!(unassigned.lanes[0].ref_name, None);

        // 2. Existing local and remote branches.
        let local = Session::from_branch(RepoId::new("repo"), &branch("feature/x"), NOW);
        assert_eq!(
            local.lanes[0].ref_name.as_ref().map(RefName::as_str),
            Some("refs/heads/feature/x")
        );
        assert_eq!(local.target_branch.as_deref(), Some("main"));
        let remote = Session::from_branch_ref(
            RepoId::new("repo"),
            "refs/remotes/origin/release",
            Some("main".to_owned()),
            NOW,
        );
        assert_eq!(
            remote.lanes[0].ref_name.as_ref().map(RefName::as_str),
            Some("refs/remotes/origin/release")
        );
        assert_eq!(remote.title, "origin/release");

        // 3. PR detail and checkout.
        let pr = Session::from_pr_detail(RepoId::new("repo"), &pr_detail(9, None), NOW);
        assert_eq!(pr.kind, SessionKind::PullRequest);
        assert_eq!(pr.pr_number, Some(9));
        assert_eq!(pr.badges.approvals, 1);
        assert_eq!(pr.badges.comments, 1);
        assert!(!pr.pr_checkout_approved);
        assert!(!pr.supports(pr_caps(), SessionAction::StageHunks));
        let checked_out = Session::from_pr_checkout(
            RepoId::new("repo"),
            &pr_detail(9, None),
            &pr_checkout(9),
            NOW,
        );
        assert!(checked_out.pr_checkout_approved);
        assert!(checked_out.badges.isolated);
        assert!(checked_out.supports(pr_caps(), SessionAction::StageHunks));

        // Fork PR checkout spec fetches from the fork URL.
        let fork_spec =
            pr_checkout_spec(&pr_detail(11, Some("https://example.invalid/fork")), "wt");
        assert_eq!(
            fork_spec.head,
            PrHeadSource::fork("https://example.invalid/fork", "feature/11")
        );

        // 4. jj bookmark and working-copy change.
        let change = jj_change("xyz", "jj: adjust parser");
        let jj = Session::from_jj_change(RepoId::new("repo"), &change, NOW);
        assert_eq!(jj.kind, SessionKind::JjChange);
        assert_eq!(jj.vcs, VcsKind::Jj);
        assert!(jj.badges.dirty_worktree);
        assert_eq!(
            jj.lanes[0].change_id.as_ref().map(ChangeId::as_str),
            Some("xyz")
        );
        let bookmark = Bookmark {
            name: "feature/jj".to_owned(),
            target: Some(CommitId::new("cccc")),
            remote: None,
            is_tracked: true,
        };
        let jj_bookmark = Session::from_jj_bookmark(
            RepoId::new("repo"),
            &bookmark,
            Some("jj: adjust parser"),
            NOW,
        );
        assert_eq!(jj_bookmark.title, "jj: adjust parser");
        assert_eq!(
            jj_bookmark.lanes[0].ref_name.as_ref().map(RefName::as_str),
            Some("refs/bookmarks/feature/jj")
        );

        // 5. Agent task / worktree.
        let wt = worktree("agent-fix");
        let agent = Session::from_agent_task(
            RepoId::new("repo"),
            "fix flaky test",
            "claude",
            Some(&wt),
            NOW,
        );
        assert_eq!(agent.kind, SessionKind::WorktreeTask);
        assert_eq!(agent.agent.as_deref(), Some("claude"));
        assert!(agent.badges.isolated);
        assert_eq!(
            agent.lanes[0].worktree_path.as_deref(),
            Some("/repos/wt-agent-fix")
        );
    }

    #[test]
    fn capability_gating_respects_jj_and_pr_checkout_approval() {
        let git = session("git", SessionKind::BranchLane);
        let git_actions: BTreeSet<_> = git.available_actions(git_caps()).into_iter().collect();
        assert!(git_actions.contains(&SessionAction::StageHunks));
        assert!(git_actions.contains(&SessionAction::StageFiles));
        assert!(git_actions.contains(&SessionAction::Commit));
        assert!(!git_actions.contains(&SessionAction::Split));

        let jj = Session::from_jj_change(RepoId::new("repo"), &jj_change("@", ""), NOW);
        // Even if Git caps are passed by mistake, a jj session never exposes staging.
        let jj_actions: BTreeSet<_> = jj.available_actions(git_caps()).into_iter().collect();
        assert!(!jj_actions.contains(&SessionAction::StageHunks));
        assert!(!jj_actions.contains(&SessionAction::StageFiles));
        assert!(jj_actions.contains(&SessionAction::Commit));
        // With real jj caps, jj-specific actions appear and Git-only actions stay hidden.
        let jj_real: BTreeSet<_> = jj.available_actions(jj_caps()).into_iter().collect();
        assert!(jj_real.contains(&SessionAction::Split));
        assert!(jj_real.contains(&SessionAction::Absorb));

        let mut pr = Session::from_pr_detail(RepoId::new("repo"), &pr_detail(3, None), NOW);
        let read_only: BTreeSet<_> = pr.available_actions(pr_caps()).into_iter().collect();
        assert!(read_only.contains(&SessionAction::ViewDiff));
        assert!(read_only.contains(&SessionAction::Comment));
        assert!(read_only.contains(&SessionAction::Approve));
        assert!(read_only.contains(&SessionAction::CheckoutPr));
        assert!(!read_only.contains(&SessionAction::StageFiles));
        assert!(!read_only.contains(&SessionAction::Commit));
        assert!(!read_only.contains(&SessionAction::Rebase));
        assert!(!read_only.contains(&SessionAction::Push));

        pr.approve_pr_checkout();
        let editable: BTreeSet<_> = pr.available_actions(pr_caps()).into_iter().collect();
        assert!(editable.contains(&SessionAction::Commit));
        assert!(editable.contains(&SessionAction::StageHunks));
        assert!(editable.contains(&SessionAction::Push));
        assert!(!editable.contains(&SessionAction::CheckoutPr));

        // Capability checks are driven by CapabilitySet, not hardcoded to a provider name.
        let mut reduced = pr_caps();
        reduced.forge.worktree_checkout = false;
        assert!(!pr.supports(reduced, SessionAction::CheckoutPr));
        assert!(!pr.supports(reduced, SessionAction::Push));
        let mut no_partial_staging = git_caps();
        no_partial_staging.vcs.partial_staging = false;
        assert!(!git.supports(no_partial_staging, SessionAction::StageHunks));
        assert!(git.supports(no_partial_staging, SessionAction::StageFiles));
    }

    #[test]
    fn registry_transitions_and_close_outcomes_never_lose_work() {
        let mut registry = SessionRegistry::new();
        let a = registry
            .add(session("a", SessionKind::BranchLane))
            .expect("add a");
        let b = registry
            .add(session("b", SessionKind::PullRequest))
            .expect("add b");
        let c = registry
            .add(session("c", SessionKind::WorktreeTask))
            .expect("add c");
        assert_eq!(registry.active_id(), Some(&c));
        assert_eq!(registry.len(), 3);
        assert_eq!(
            registry.add(session("a", SessionKind::BranchLane)),
            Err(SessionError::Duplicate(SessionId::new("a")))
        );

        registry.switch(&a).expect("switch to a");
        assert_eq!(registry.active_id(), Some(&a));
        registry.reorder(&a, 2).expect("reorder a");
        assert_eq!(registry.index_of(&a), Some(2));
        assert_eq!(registry.active_id(), Some(&a));

        registry.pin(&a, true).expect("pin a");
        assert_eq!(
            registry.reorder(&a, 0),
            Err(SessionError::Pinned(SessionId::new("a")))
        );
        assert_eq!(
            registry.close(&a),
            Err(SessionError::Pinned(SessionId::new("a")))
        );
        // Unpinned sessions cannot be reordered across a pinned neighbour.
        registry.reorder(&b, 2).expect("reorder b");
        assert_eq!(registry.index_of(&a), Some(2), "pinned slot stayed put");

        registry
            .update_badges(
                &b,
                SessionBadges {
                    unread: 4,
                    ..SessionBadges::default()
                },
            )
            .expect("badges");
        assert_eq!(registry.find(&b).unwrap().badges.unread, 4);

        let mut task = Session::from_agent_task(
            RepoId::new("repo"),
            "agent work",
            "claude",
            Some(&worktree("agent-dirty")),
            NOW,
        );
        task.id = SessionId::new("task");
        registry.add(task).expect("add task");
        assert!(
            registry
                .close_outcome(&SessionId::new("task"))
                .unwrap()
                .is_clean()
        );
        registry
            .set_lane_dirty(&SessionId::new("task"), "claude:agent work", true)
            .expect("mark dirty");
        let outcome = registry.close(&SessionId::new("task")).expect("close task");
        assert!(outcome.needs_confirmation());
        assert_eq!(outcome.needs_confirmation.len(), 1);
        assert_eq!(outcome.preserved_worktrees.len(), 1);
        assert_eq!(outcome.needs_confirmation[0].path, "/repos/wt-agent-dirty");
        assert!(registry.find(&SessionId::new("task")).is_none());
        assert_eq!(
            registry.close(&SessionId::new("task")),
            Err(SessionError::NotFound(SessionId::new("task")))
        );
        assert_eq!(
            registry.require_action(&b, pr_caps(), SessionAction::Commit),
            Err(SessionError::UnsupportedCapability {
                session_id: b,
                capability: Capability::Vcs(VcsCapability::StagingIndex),
            })
        );
    }

    #[test]
    fn closing_clean_session_or_branch_lane_never_prompts() {
        let mut registry = SessionRegistry::new();
        let branch = registry
            .add(Session::from_branch(
                RepoId::new("repo"),
                &branch("feature/clean"),
                NOW,
            ))
            .expect("add branch");
        let outcome = registry.close(&branch).expect("close branch");
        assert!(outcome.is_clean());
        assert!(outcome.preserved_worktrees.is_empty());
        assert!(registry.is_empty());
        assert_eq!(registry.active(), None);
    }

    proptest! {
        #[test]
        fn registry_json_round_trip_and_identity_invariants(
            entries in prop::collection::vec((
                "[a-z][a-z0-9]{0,6}",
                prop_oneof![
                    Just(SessionKind::BranchLane),
                    Just(SessionKind::Stack),
                    Just(SessionKind::PullRequest),
                    Just(SessionKind::JjChange),
                    Just(SessionKind::WorktreeTask),
                ],
                any::<bool>(),
            ), 0..8),
            idx in 0usize..8,
        ) {
            let mut registry = SessionRegistry::new();
            for (i, (title, kind, pinned)) in entries.iter().enumerate() {
                let mut s = session(&format!("s{i}"), *kind);
                s.title = title.clone();
                s.pinned = *pinned;
                registry.add(s).unwrap();
            }
            let json = serde_json::to_string(&registry).unwrap();
            let decoded: SessionRegistry = serde_json::from_str(&json).unwrap();
            prop_assert_eq!(&decoded, &registry);

            // Every unique id stays findable and active always points to a live session.
            for id in registry.sessions().iter().map(|s| &s.id) {
                prop_assert!(registry.find(id).is_some());
            }
            if let Some(active) = registry.active_id() {
                prop_assert!(registry.find(active).is_some());
            }
            let pinned_positions: Vec<Option<usize>> = registry
                .sessions()
                .iter()
                .enumerate()
                .map(|(i, s)| s.pinned.then_some(i))
                .filter(Option::is_some)
                .collect();
            // Reordering any session preserves pinned slots and the session set.
            let ids: Vec<SessionId> = registry.sessions().iter().map(|s| s.id.clone()).collect();
            for id in ids {
                let _ = registry.reorder(&id, idx);
                let after_pinned: Vec<Option<usize>> = registry
                    .sessions()
                    .iter()
                    .enumerate()
                    .map(|(i, s)| s.pinned.then_some(i))
                    .filter(Option::is_some)
                    .collect();
                prop_assert_eq!(after_pinned.as_slice(), pinned_positions.as_slice());
                prop_assert_eq!(registry.len(), entries.len());
            }
            prop_assert_eq!(serde_json::from_str::<SessionRegistry>(&serde_json::to_string(&registry).unwrap()).unwrap(), registry);
        }

        #[test]
        fn closing_never_discards_isolated_worktrees(
            dirty_flags in prop::collection::vec(any::<bool>(), 1..6),
            order in prop::collection::vec(0usize..6, 1..6),
        ) {
            let mut registry = SessionRegistry::new();
            for (i, dirty) in dirty_flags.iter().enumerate() {
                let mut s = Session::from_agent_task(
                    RepoId::new("repo"),
                    &format!("task{i}"),
                    "agent",
                    Some(&worktree(&i.to_string())),
                    NOW,
                );
                s.id = SessionId::new(format!("task{i}"));
                s.set_lane_dirty(&format!("agent:task{i}"), *dirty);
                registry.add(s).unwrap();
            }
            let expected_total = dirty_flags.len();
            let mut closed: BTreeSet<usize> = BTreeSet::new();
            let mut preserved = Vec::new();
            let mut confirmed = Vec::new();
            for idx in order {
                let i = idx % expected_total;
                let id = SessionId::new(format!("task{i}"));
                if let Ok(outcome) = registry.close(&id) {
                    prop_assert!(closed.insert(i));
                    prop_assert_eq!(outcome.preserved_worktrees.len(), 1);
                    prop_assert_eq!(
                        outcome.needs_confirmation().then_some(()),
                        outcome.preserved_worktrees[0].dirty.then_some(())
                    );
                    preserved.extend(outcome.preserved_worktrees.iter().map(|w| w.path.clone()));
                    confirmed.extend(outcome.needs_confirmation.iter().map(|w| w.path.clone()));
                }
            }
            preserved.sort();
            confirmed.sort();
            let expected_paths: Vec<String> = closed
                .iter()
                .map(|i| format!("/repos/wt-{i}"))
                .collect();
            let expected_confirmed: Vec<String> = closed
                .iter()
                .filter(|&&i| dirty_flags[i])
                .map(|i| format!("/repos/wt-{i}"))
                .collect();
            prop_assert_eq!(preserved, expected_paths);
            prop_assert_eq!(confirmed, expected_confirmed);
            prop_assert_eq!(registry.len(), expected_total - closed.len());
        }

        #[test]
        fn capability_gating_is_monotonic_in_enabled_flags(
            kind in prop_oneof![
                Just(SessionKind::BranchLane),
                Just(SessionKind::Stack),
                Just(SessionKind::PullRequest),
                Just(SessionKind::JjChange),
                Just(SessionKind::WorktreeTask),
            ],
            approved in any::<bool>(),
            vcs_bits in any::<u32>(),
            forge_bits in any::<u32>(),
        ) {
            let mut s = session("s", kind);
            s.vcs = if kind == SessionKind::JjChange { VcsKind::Jj } else { VcsKind::Git };
            s.forge = (kind == SessionKind::PullRequest).then_some(ForgeKind::GitHub);
            s.pr_checkout_approved = approved;
            let caps = CapabilitySet { vcs: vcs_from_bits(vcs_bits), forge: forge_from_bits(forge_bits) };
            let smaller = session_capabilities(&s, CapabilitySet::default());
            let full = session_capabilities(&s, caps);
            for action in SessionAction::all() {
                prop_assert!(!smaller.supports(*action) || full.supports(*action));
            }
            // jj sessions never expose staging/index actions under any CapabilitySet.
            if kind == SessionKind::JjChange {
                prop_assert!(!full.stage_files);
                prop_assert!(!full.stage_hunks);
            }
            // Unapproved PR sessions are read-mostly.
            if kind == SessionKind::PullRequest && !approved {
                prop_assert!(!full.stage_files);
                prop_assert!(!full.stage_hunks);
                prop_assert!(!full.commit);
                prop_assert!(!full.rebase);
                prop_assert!(!full.squash);
                prop_assert!(!full.push);
            }
        }
    }

    #[test]
    fn jj_workspace_maps_working_copy_and_bookmarks_to_lanes() {
        let bookmarks = vec![
            Bookmark {
                name: "feature".to_owned(),
                target: Some(hallmark_core::CommitId::new("aaaa1111")),
                remote: None,
                is_tracked: false,
            },
            Bookmark {
                name: "origin/main".to_owned(),
                target: Some(hallmark_core::CommitId::new("bbbb2222")),
                remote: Some("origin".to_owned()),
                is_tracked: true,
            },
        ];
        let session = Session::from_jj_workspace(
            RepoId::new("jj:workspace"),
            "abcdef1234567890",
            "working copy: two files",
            &bookmarks,
            1_700_000_000,
        );
        assert_eq!(session.kind, SessionKind::JjChange);
        assert_eq!(session.vcs, VcsKind::Jj);
        assert_eq!(session.lanes.len(), 2, "only local bookmarks become lanes");
        assert_eq!(session.lanes[0].id, "@");
        assert!(session.lanes[0].title.starts_with("@ abcdef12"));
        assert_eq!(
            session.lanes[0].change_id.as_ref().map(ChangeId::as_str),
            Some("abcdef1234567890")
        );
        assert_eq!(session.lanes[1].id, "feature");
        assert_eq!(
            session.lanes[1]
                .ref_name
                .as_ref()
                .map(RefName::as_str),
            Some("refs/bookmarks/feature")
        );

        // Capability gates never advertise a staging index for a jj session, even when
        // called with a Git capability profile.
        for caps in [
            CapabilitySet::vcs(VcsCapabilities::jj()),
            CapabilitySet::vcs(VcsCapabilities::git()),
            CapabilitySet::default(),
        ] {
            let gate = session_capabilities(&session, caps);
            assert!(!gate.stage_files);
            assert!(!gate.stage_hunks);
        }
        let gate = session_capabilities(&session, CapabilitySet::vcs(VcsCapabilities::jj()));
        assert!(gate.split && gate.absorb && gate.squash && gate.undo);
    }
}

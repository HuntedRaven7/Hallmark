//! Top session tab strip over [`State::sessions`] (M7, issue #113).
//!
//! Each tab represents one [`session::Session`] from [`session::SessionRegistry`]: a branch lane,
//! dependent stack, PR review, jj change stack or agent worktree task. The strip is rendered with
//! Rune's `scroll_x` + `virtual_cols` so 30+ tabs stay bounded, and each tab preserves its own
//! lane/selection, active diff anchor, hunk, filter and review marks across switches.
//!
//! No I/O happens here: row builders read in-memory `State` only. Drag payloads and their keyboard
//! equivalents (`alt+shift+left`/`right`) share the same [`SessionRegistry::reorder`] transition,
//! which respects pinned tab slots and never discards work on close.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::State;
use crate::badge_cues::{
    AgentApprovalData, AgentFindingsData, AgentPermissionData, BadgeJump, CiBadgeData,
    ReviewBadgeData, SinceLastReviewData, agent_approval_badge, agent_permission_badge, ci_badge,
    findings_badge, review_badges, since_last_review_badge,
};
pub use crate::badge_cues::{BadgeTone, TabBadge};
use crate::command::Command;
use crate::session::{self, Session, SessionId, SessionKind, SessionRegistry};
use crate::shell::ViewId;
use crate::theme::{self, PaintTokens};
use hallmark_core::{CapabilitySet, ForgeCapabilities, ForgeKind, RepoId, ReviewState};
use hallmark_forge::github::inbox::InboxReason;
use hallmark_review::verify::{VerificationStatus, VerifyTarget};
use rune::tok::{space, type_};
use rune::{
    Chord, ChordKey, ChordMod, Color, Cx, DragPayload, El, GrowthSpec, PayloadHoverPhase,
    ScrollPos, ScrollSpec, Tx, col, el, row, text,
};

/// Height of the tab strip row in logical points.
pub const TAB_STRIP_HEIGHT: f32 = 36.0;
/// Estimated width of one tab used by `virtual_cols` (room for status badges + title).
pub const TAB_WIDTH: f32 = 232.0;
/// Height of one tab.
pub const TAB_HEIGHT: f32 = 30.0;
/// Height of one overflow-menu row.
pub const OVERFLOW_ROW_HEIGHT: f32 = 28.0;
/// Horizontal overscan for the virtualized tab strip.
pub const TAB_OVERSCAN_VIEWPORTS: f32 = 0.5;
pub const TAB_OVERSCAN_EDGE: f32 = 2.0;
/// Number of tabs shown before the overflow menu button appears.
pub const OVERFLOW_VISIBLE_LIMIT: usize = 6;
/// Maximum number of badges painted inside one tab (all badges remain in its accessible label).
pub const MAX_VISIBLE_BADGES: usize = 4;
/// Maximum number of inactive tabs that may hold a full pre-push diff cache (#135).
pub const MAX_CACHED_INACTIVE_DIFFS: usize = 0;

fn mod_key(key: ChordKey) -> Chord {
    Chord::new(key).with(ChordMod::Primary)
}

fn mod_alt_key(key: ChordKey) -> Chord {
    Chord::new(key).with(ChordMod::Primary).with(ChordMod::Alt)
}

fn mod_shift_key(key: ChordKey) -> Chord {
    Chord::new(key)
        .with(ChordMod::Primary)
        .with(ChordMod::Shift)
}

fn alt_shift_key(key: ChordKey) -> Chord {
    Chord::new(key).with(ChordMod::Alt).with(ChordMod::Shift)
}

fn mod_alt_shift_key(key: ChordKey) -> Chord {
    Chord::new(key)
        .with(ChordMod::Primary)
        .with(ChordMod::Alt)
        .with(ChordMod::Shift)
}

/// Activity state of an agent-backed worktree task.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRunState {
    #[default]
    Idle,
    Running,
    Failed,
}

/// Compact verification status shown on a session tab before opening the review drawer (#126).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyBadge {
    #[default]
    NotRun,
    Passed,
    Failed,
    Stale,
    Cancelled,
}

impl VerifyBadge {
    /// Derives a badge from a session's verification history against its current outgoing diff.
    #[must_use]
    pub fn from_review(review: &crate::pre_push::PrePushState) -> Self {
        let target = VerifyTarget::from_diff(&review.diff);
        if let Some(verification) = review.verify_store.for_target(&target) {
            match verification.status {
                VerificationStatus::Passed => Self::Passed,
                VerificationStatus::Failed | VerificationStatus::Error => Self::Failed,
                VerificationStatus::Cancelled => Self::Cancelled,
            }
        } else if review.verify_store.latest().is_some() {
            Self::Stale
        } else {
            Self::NotRun
        }
    }

    fn badge_text(self) -> &'static str {
        match self {
            Self::NotRun => "V?",
            Self::Passed => "Vok",
            Self::Failed => "Vx",
            Self::Stale => "V~",
            Self::Cancelled => "V-",
        }
    }

    fn tone(self) -> BadgeTone {
        match self {
            Self::NotRun | Self::Stale | Self::Cancelled => BadgeTone::Warn,
            Self::Passed => BadgeTone::Success,
            Self::Failed => BadgeTone::Danger,
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::NotRun => "verification not run",
            Self::Passed => "verification passed",
            Self::Failed => "verification failed",
            Self::Stale => "verification stale for diff",
            Self::Cancelled => "verification cancelled",
        }
    }
}

/// Per-tab UI state preserved when switching sessions.
///
/// Everything here is serde-safe so tabs can be persisted with `.hallmark/sessions.json` (#116)
/// without storing `Diff` or `LineAnchor` structs that depend on the current diff snapshot.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TabState {
    /// Selected lane index within the session.
    pub selected_lane: usize,
    /// Selected file index in the Changes view.
    pub selected_file: usize,
    /// Active Changes section (`"staged"` or `"unstaged"`).
    pub active_section: String,
    /// Active hunk index in the shared diff viewer.
    pub selected_hunk: usize,
    /// Stable [`crate::diff_view::LineAnchor::key`] of the active diff line.
    pub active_anchor: Option<String>,
    /// Preserved vertical scroll offset of the diff viewport.
    pub diff_scroll: f32,
    /// Preserved vertical scroll offset of the lane commit rail.
    pub lane_scroll: f32,
    /// Active history / lane filter text.
    pub filter: String,
    /// Reviewed `(path, hunk_index)` marks from the pre-push review view.
    pub review_marks: BTreeSet<(String, usize)>,
    /// Number of active risk flags for this tab.
    pub risk_flags: usize,
    /// Verification badge for this tab's outgoing diff (#126).
    pub verify_badge: VerifyBadge,
    /// Number of unassigned/changed files last observed for this tab.
    pub changed_count: usize,
    /// Agent task state for running/failed badge rendering.
    pub agent_state: AgentRunState,
    /// Last view active while working in this tab (`"changes"`, `"review"`, ...).
    pub view: String,
    /// Capabilities of the session's VCS/forge backend, used to gate badge navigation (#127).
    pub capabilities: CapabilitySet,
    /// CI check summary projected from `ChecksReport`.
    pub ci: Option<CiBadgeData>,
    /// PR review summary projected from `InboxItem`.
    pub review: Option<ReviewBadgeData>,
    /// "New commits since my last review" projected from `ReviewAnchorStore` / `ReviewRange`.
    pub since_last_review: Option<SinceLastReviewData>,
    /// Open agent findings projected from `AgentReviewState`.
    pub agent_findings: Option<AgentFindingsData>,
    /// Whether the pre-push review drawer was open in this tab.
    pub review_drawer_open: bool,
    /// Per-repo agent permission policy projected from `permissions.json` (#131).
    pub agent_permissions: Option<AgentPermissionData>,
    /// Pending single-use agent approvals projected from `agent-approvals.json` (#131).
    pub agent_approvals: Option<AgentApprovalData>,
}

/// Per-repository tab group with its own target branch and upstream status (#132).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoGroup {
    /// Stable repository key (`RepoId::as_str()`).
    pub repo: String,
    /// Short repository label shown in the group bar.
    pub label: String,
    /// Target branch chosen for this group (e.g. `origin/main`).
    pub target_branch: Option<String>,
    /// Upstream commits not yet in the group's local work.
    pub upstream_commits: usize,
    /// Local commits ahead of the group's target.
    pub local_commits: usize,
    /// Last focused session in this group.
    pub last_active: Option<SessionId>,
    pub order: usize,
}

impl RepoGroup {
    /// Target branch text shown in the group bar.
    #[must_use]
    pub fn target_label(&self) -> String {
        self.target_branch
            .clone()
            .unwrap_or_else(|| "No target".to_owned())
    }

    /// Upstream status text shown in the group bar.
    #[must_use]
    pub fn upstream_label(&self) -> String {
        if self.upstream_commits == 0 {
            "up to date".to_owned()
        } else {
            format!("{} upstream", self.upstream_commits)
        }
    }
}

/// Ordered repository groups over [`SessionRegistry`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TabGroupsState {
    pub groups: BTreeMap<String, RepoGroup>,
    pub order: Vec<String>,
    pub active: Option<String>,
}

/// Live UI state of the tab strip.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TabsState {
    /// Preserved state keyed by [`SessionId`].
    pub states: BTreeMap<SessionId, TabState>,
    /// Whether the `+` session creation menu is open.
    pub new_menu: bool,
    /// Whether the overflow menu listing every tab is open.
    pub overflow_menu: bool,
    /// Index of the most recently focused tab, for keyboard navigation.
    pub focused: Option<usize>,
    /// Horizontal scroll offset of the tab strip viewport.
    pub strip_scroll: f32,
    /// Repository groups with per-group target branch and upstream status (#132).
    pub groups: TabGroupsState,
    /// Row currently highlighted by a dragged tab.
    #[serde(skip)]
    pub drop_hover: Option<usize>,
    /// Last duplicate-session guard rejection.
    #[serde(skip)]
    pub duplicate_error: Option<String>,
}

impl TabsState {
    /// Closes both tab-strip menus.
    pub fn close_menus(&mut self) {
        self.new_menu = false;
        self.overflow_menu = false;
    }

    /// Whether either tab-strip menu is open.
    #[must_use]
    pub fn menu_open(&self) -> bool {
        self.new_menu || self.overflow_menu
    }

    /// Returns the preserved state for `id`, inserting a default entry when absent.
    pub fn state_mut(&mut self, id: &SessionId) -> &mut TabState {
        self.states.entry(id.clone()).or_default()
    }
}

/// Stable key for a repository group.
#[must_use]
pub fn group_key(repo: &RepoId) -> String {
    repo.as_str().to_owned()
}

/// Stable element key for a repository group button (ASCII-safe for Rune keys).
#[must_use]
pub fn group_element_key(key: &str) -> String {
    let mut out = String::from("tab-group-");
    for ch in key.chars().take(32) {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out
}

/// Rebuilds group order, target branches and upstream status from in-memory sessions and the
/// active workspace bar. Never performs repository I/O; called on session transitions.
pub fn sync_groups(s: &mut State) {
    let mut present: Vec<String> = Vec::new();
    for session in s.sessions.sessions() {
        let key = group_key(&session.repo_id);
        if !present.contains(&key) {
            present.push(key);
        }
    }
    let mut order: Vec<String> = s
        .tabs
        .groups
        .order
        .iter()
        .filter(|key| present.contains(key))
        .cloned()
        .collect();
    for key in &present {
        if !order.contains(key) {
            order.push(key.clone());
        }
    }
    s.tabs.groups.order = order.clone();
    let active_repo = s
        .sessions
        .active()
        .map(|session| group_key(&session.repo_id));
    let bar_repo = s.repo_id.as_ref().map(group_key);
    for (position, key) in order.iter().enumerate() {
        let sessions: Vec<&Session> = s
            .sessions
            .sessions()
            .iter()
            .filter(|session| group_key(&session.repo_id) == *key)
            .collect();
        let mut group = s.tabs.groups.groups.get(key).cloned().unwrap_or_default();
        let is_new = group.repo.is_empty();
        group.repo = key.clone();
        group.label = short_repo(&RepoId::new(key));
        group.order = position;
        let active_in_group = sessions
            .iter()
            .find(|session| Some(&session.id) == s.sessions.active_id())
            .or_else(|| {
                group
                    .last_active
                    .as_ref()
                    .and_then(|id| sessions.iter().find(|session| &session.id == id))
            })
            .or_else(|| sessions.first())
            .copied();
        if let Some(session) = active_in_group {
            group.last_active = Some(session.id.clone());
        }
        if bar_repo.as_deref() == Some(key.as_str()) && s.workspace_bar.target_branch.is_some() {
            group.target_branch = s.workspace_bar.target_branch.clone();
            if s.workspace_bar.upstream_commits > 0 || s.workspace_bar.local_commits > 0 {
                group.upstream_commits = s.workspace_bar.upstream_commits;
                group.local_commits = s.workspace_bar.local_commits;
            }
        } else if is_new
            && group.target_branch.is_none()
            && let Some(target) = active_in_group.and_then(|session| session.target_branch.clone())
        {
            group.target_branch = Some(target);
        }
        let upstream_from_sessions = sessions
            .iter()
            .map(|session| session.badges.behind as usize)
            .max()
            .unwrap_or(0);
        let local_from_sessions = sessions
            .iter()
            .map(|session| session.badges.ahead as usize)
            .max()
            .unwrap_or(0);
        if bar_repo.as_deref() != Some(key.as_str()) {
            group.upstream_commits = upstream_from_sessions;
            group.local_commits = local_from_sessions;
        }
        s.tabs.groups.groups.insert(key.clone(), group);
    }
    s.tabs.groups.groups.retain(|key, _| present.contains(key));
    s.tabs.groups.active = active_repo;
}

/// Activates the last-focused (or first) session in `key`'s repository group.
pub fn activate_group(s: &mut State, tx: &mut Tx, key: &str) {
    sync_groups(s);
    let target = s
        .tabs
        .groups
        .groups
        .get(key)
        .and_then(|group| group.last_active.clone())
        .or_else(|| {
            s.sessions
                .sessions()
                .iter()
                .find(|session| group_key(&session.repo_id) == key)
                .map(|session| session.id.clone())
        });
    let Some(id) = target else {
        return;
    };
    activate(s, tx, &id);
    if let Some(group) = s.tabs.groups.groups.get_mut(key) {
        group.last_active = Some(id);
    }
    s.tabs.groups.active = Some(key.to_owned());
    let group = s.tabs.groups.groups.get(key).cloned().unwrap_or_default();
    s.set_status(format!(
        "Repository group: {} — {}, {}",
        group.label,
        group.target_label(),
        group.upstream_label()
    ));
}

/// Cycles to the next (`delta = 1`) or previous (`delta = -1`) repository group.
pub fn cycle_group(s: &mut State, tx: &mut Tx, delta: isize) {
    sync_groups(s);
    if s.tabs.groups.order.is_empty() {
        return;
    }
    let current = s
        .tabs
        .groups
        .active
        .as_deref()
        .and_then(|key| s.tabs.groups.order.iter().position(|item| item == key))
        .unwrap_or(0);
    let next = (current as isize + delta).rem_euclid(s.tabs.groups.order.len() as isize) as usize;
    let key = s.tabs.groups.order[next].clone();
    activate_group(s, tx, &key);
}

/// Activates the group at `index` (0-based), ignoring out-of-range indices.
pub fn activate_group_index(s: &mut State, tx: &mut Tx, index: usize) {
    sync_groups(s);
    if let Some(key) = s.tabs.groups.order.get(index).cloned() {
        activate_group(s, tx, &key);
    }
}

/// Cycles the target branch of `key` (or the active group) through known local/remote refs.
pub fn cycle_group_target(s: &mut State, _tx: &mut Tx, key: Option<&str>) {
    sync_groups(s);
    let key = key
        .map(str::to_owned)
        .or_else(|| s.tabs.groups.active.clone());
    let Some(key) = key else {
        s.set_status("No repository group for target branch");
        return;
    };
    let mut options: Vec<String> = Vec::new();
    if s.repo_id
        .as_ref()
        .is_some_and(|repo| group_key(repo) == key)
    {
        options.extend(s.workspace_bar.candidates.iter().cloned());
    }
    for session in s.sessions.sessions() {
        if group_key(&session.repo_id) == key
            && let Some(target) = &session.target_branch
            && !options.contains(target)
        {
            options.push(target.clone());
        }
    }
    options.insert(0, String::new());
    if let Some(group) = s.tabs.groups.groups.get(&key)
        && let Some(target) = &group.target_branch
        && let Some(position) = options.iter().position(|item| item == target)
    {
        let next = options[(position + 1) % options.len()].clone();
        set_group_target(s, &key, if next.is_empty() { None } else { Some(next) });
        return;
    }
    let first = options.get(1).cloned();
    set_group_target(s, &key, first);
}

fn set_group_target(s: &mut State, key: &str, target: Option<String>) {
    if let Some(group) = s.tabs.groups.groups.get_mut(key) {
        group.target_branch = target.clone();
    }
    if s.repo_id
        .as_ref()
        .is_some_and(|repo| group_key(repo) == key)
    {
        s.workspace_bar.target_branch = target.clone();
        if let Some((backend, repo)) = crate::shell::active_git_repo(s) {
            s.workspace_bar.refresh_upstream(&backend, &repo);
        }
        if let Some(group) = s.tabs.groups.groups.get_mut(key) {
            group.upstream_commits = s.workspace_bar.upstream_commits;
            group.local_commits = s.workspace_bar.local_commits;
        }
    }
    let group = s.tabs.groups.groups.get(key).cloned().unwrap_or_default();
    s.set_status(format!(
        "Group {} target branch: {} — {}",
        group.label,
        group.target_label(),
        group.upstream_label()
    ));
}

/// Typed in-app drag payload for reordering session tabs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabDrag {
    pub session_id: SessionId,
    pub from: usize,
}

/// Derived presentation of one tab: kind icon, repo indicator and status badges.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabBadges {
    pub kind_icon: &'static str,
    pub kind_label: &'static str,
    pub repo: String,
    pub vcs: &'static str,
    pub badges: Vec<TabBadge>,
}

impl TabBadges {
    /// Full accessible description of this tab's status.
    #[must_use]
    pub fn accessible_summary(&self) -> String {
        let mut out = format!("{} {} {} tab", self.kind_label, self.vcs, self.repo);
        for badge in &self.badges {
            out.push_str("; ");
            out.push_str(&badge.label);
        }
        out
    }
}

/// Compact, ASCII-safe kind icon guaranteed to render with Rune's embedded fonts.
#[must_use]
pub const fn kind_icon(kind: SessionKind) -> &'static str {
    match kind {
        SessionKind::BranchLane => "~",
        SessionKind::Stack => "=",
        SessionKind::PullRequest => "#",
        SessionKind::JjChange => "@",
        SessionKind::WorktreeTask => "*",
    }
}

fn vcs_label(vcs: hallmark_core::VcsKind) -> &'static str {
    match vcs {
        hallmark_core::VcsKind::Git => "git",
        hallmark_core::VcsKind::Jj => "jj",
    }
}

fn short_repo(repo: &RepoId) -> String {
    let raw = repo.as_str();
    let name = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let name = name.trim();
    if name.is_empty() {
        "workspace".to_owned()
    } else {
        name.chars().take(14).collect()
    }
}

/// Stable element key for a session's tab.
#[must_use]
pub fn tab_key(id: &SessionId) -> String {
    format!("session-tab-{id}")
}

/// Stable version token for `virtual_cols` keys, bumped on reorder/close/add.
#[must_use]
pub fn tab_order_version(registry: &SessionRegistry) -> String {
    registry
        .sessions()
        .iter()
        .map(|session| session.id.as_str())
        .collect::<Vec<_>>()
        .join("|")
}

/// Derives the badges for `session` from its [`session::SessionBadges`] and preserved `state`.
#[must_use]
pub fn badge_summary(session: &Session, state: &TabState) -> TabBadges {
    let b = &session.badges;
    let mut badges = Vec::new();

    // Review-critical badges first: they carry jump targets and capability skip reasons.
    if let Some(ci) = &state.ci
        && let Some(badge) = ci_badge(ci)
    {
        badges.push(badge);
    }
    if let Some(review) = &state.review {
        badges.extend(review_badges(review));
    }
    if let Some(findings) = &state.agent_findings
        && let Some(badge) = findings_badge(findings)
    {
        badges.push(badge);
    }
    if session.kind == SessionKind::WorktreeTask {
        if let Some(permissions) = &state.agent_permissions
            && let Some(badge) = agent_permission_badge(permissions)
        {
            badges.push(badge);
        }
        if let Some(approvals) = &state.agent_approvals
            && let Some(badge) = agent_approval_badge(approvals)
        {
            badges.push(badge);
        }
    }
    if let Some(since) = &state.since_last_review
        && let Some(badge) = since_last_review_badge(since)
    {
        badges.push(badge);
    }

    let mut push = |key: &'static str, text: String, tone: BadgeTone, label: String| {
        badges.push(TabBadge {
            key,
            text,
            tone,
            label,
            jump: None,
            skip_reason: None,
        });
    };

    let changed = state.changed_count.max(usize::from(b.dirty_worktree));
    if changed > 0 {
        push(
            "changed",
            format!("+{changed}"),
            BadgeTone::Warn,
            format!("{changed} changed or unassigned file(s)"),
        );
    }
    let risk = state.risk_flags + usize::from(b.conflicted);
    if risk > 0 {
        push(
            "risk",
            format!("!{risk}"),
            BadgeTone::Danger,
            format!("{risk} risk flag(s) or conflict(s)"),
        );
    }
    push(
        "verify",
        state.verify_badge.badge_text().to_owned(),
        state.verify_badge.tone(),
        state.verify_badge.description().to_owned(),
    );
    if state.ci.is_none() {
        if b.ci_failed {
            push(
                "ci",
                "CIx".to_owned(),
                BadgeTone::Danger,
                "CI failed".to_owned(),
            );
        } else if b.ci_running {
            push(
                "ci",
                "CI~".to_owned(),
                BadgeTone::Warn,
                "CI running".to_owned(),
            );
        } else if session.kind == SessionKind::PullRequest {
            push(
                "ci",
                "CIok".to_owned(),
                BadgeTone::Success,
                "CI passed".to_owned(),
            );
        }
    }
    if b.ahead > 0 || b.behind > 0 {
        push(
            "ahead_behind",
            format!("^{}v{}", b.ahead, b.behind),
            BadgeTone::Neutral,
            format!("{} ahead, {} behind", b.ahead, b.behind),
        );
    }
    if b.approvals > 0 {
        push(
            "approvals",
            format!("ok{}", b.approvals),
            BadgeTone::Success,
            format!("{} approval(s)", b.approvals),
        );
    } else if session.kind == SessionKind::PullRequest && session.pr_number.is_some() {
        push(
            "approvals",
            "review".to_owned(),
            BadgeTone::Accent,
            "approvals needed".to_owned(),
        );
    }
    match state.agent_state {
        AgentRunState::Running => push(
            "agent",
            "run".to_owned(),
            BadgeTone::Accent,
            "agent running".to_owned(),
        ),
        AgentRunState::Failed => push(
            "agent",
            "fail".to_owned(),
            BadgeTone::Danger,
            "agent failed".to_owned(),
        ),
        AgentRunState::Idle => {
            if let Some(agent) = &session.agent {
                let short: String = agent.chars().take(8).collect();
                push(
                    "agent",
                    short.clone(),
                    BadgeTone::Neutral,
                    format!("agent {agent} idle"),
                );
            }
        }
    }
    if b.isolated {
        push(
            "isolated",
            "wt".to_owned(),
            BadgeTone::Accent,
            "isolated worktree".to_owned(),
        );
    }
    if b.draft {
        push(
            "draft",
            "draft".to_owned(),
            BadgeTone::Neutral,
            "draft".to_owned(),
        );
    }
    let comments = b.unread.max(b.comments);
    if comments > 0 {
        push(
            "comments",
            format!("c{comments}"),
            BadgeTone::Neutral,
            format!("{comments} comment(s), {} unread", b.unread),
        );
    }

    TabBadges {
        kind_icon: kind_icon(session.kind),
        kind_label: session.kind.label(),
        repo: short_repo(&session.repo_id),
        vcs: vcs_label(session.vcs),
        badges,
    }
}

/// Navigates the focus pane to `badge`'s target after activating `session_id`.
///
/// Badges are built with capability gates in [`crate::badge_cues`]; a capability-skipped badge
/// reports its skip reason in the status bar instead of falsely claiming a jump.
pub fn jump_to_badge(s: &mut State, tx: &mut Tx, session_id: &SessionId, badge: &TabBadge) {
    activate(s, tx, session_id);
    let Some(jump) = &badge.jump else {
        let message = match badge.skip_reason {
            Some(reason) => format!("{}: {reason}", badge.label),
            None => badge.label.clone(),
        };
        s.set_status(message);
        return;
    };
    match jump {
        BadgeJump::FileHunk {
            path,
            hunk_index,
            line,
        } => {
            let located = select_diff_location(s, tx, path, *hunk_index, *line);
            let line_text = line.map_or_else(String::new, |n| format!(":{n}"));
            s.set_status(if located {
                format!("Jumped to {path}{line_text} hunk {hunk_index}")
            } else {
                format!("Jumped to {path}{line_text} (file not in current diff)")
            });
        }
        BadgeJump::CheckLog {
            check_id,
            name,
            url,
        } => {
            tx.focus(s.focus_pane.viewport_key(s), true);
            let url_text = url
                .as_deref()
                .map_or_else(String::new, |url| format!(" ({url})"));
            s.set_status(format!("Check log: {name} [{check_id}]{url_text}"));
        }
        BadgeJump::ReviewThread {
            thread_id,
            path,
            line,
        } => {
            let line_text = line.map_or_else(String::new, |n| format!(":{n}"));
            if let Some(path) = path {
                select_diff_location(s, tx, path, 0, *line);
            } else {
                tx.focus(s.focus_pane.viewport_key(s), true);
            }
            s.set_status(format!(
                "Review thread {thread_id}{}",
                path.as_ref()
                    .map_or_else(String::new, |p| format!(" at {p}{line_text}"))
            ));
        }
        BadgeJump::AgentFinding {
            finding_id,
            path,
            hunk_index,
            line,
        } => {
            s.agent_review.panel_open = true;
            s.agent_review.selected_finding = Some(finding_id.clone());
            if !path.is_empty() {
                select_diff_location(s, tx, path, *hunk_index, *line);
            }
            tx.focus("agent-findings", true);
            s.set_status(format!(
                "Agent finding {finding_id} at {}:{hunk_index}",
                if path.is_empty() {
                    "diff"
                } else {
                    path.as_str()
                }
            ));
        }
        BadgeJump::SinceLastReview {
            from,
            to,
            commits,
            path,
        } => {
            if let Some(path) = path {
                select_diff_location(s, tx, path, 0, None);
            } else {
                tx.focus(s.focus_pane.viewport_key(s), true);
            }
            s.set_status(format!(
                "{commits} new commit(s) since my last review ({}..{})",
                from.chars().take(7).collect::<String>(),
                to.chars().take(7).collect::<String>()
            ));
        }
        BadgeJump::AgentApproval {
            approval_id,
            tool,
            repo,
            digest,
        } => {
            crate::agent_task_tab::open_approvals(s, tx, Some(approval_id));
            s.set_status(format!(
                "Single-use approval {approval_id} for {tool} on {repo} (digest {}) — Grant or Deny",
                digest.chars().take(12).collect::<String>()
            ));
        }
        BadgeJump::AgentPermissions { repo } => {
            crate::agent_task_tab::open_permissions(s, tx, Some(repo));
        }
    }
}

fn select_diff_location(
    s: &mut State,
    tx: &mut Tx,
    path: &str,
    hunk_index: usize,
    line: Option<u64>,
) -> bool {
    if !matches!(
        s.view,
        ViewId::Changes | ViewId::Review | ViewId::Focus | ViewId::AgentTask
    ) {
        s.view = ViewId::Changes;
    }
    if s.view == ViewId::Focus {
        s.focus_pane.selected_hunk = hunk_index;
    }
    s.selected_hunk = hunk_index;
    s.diff_view.select_hunk(hunk_index);
    let mut matched = None;
    for i in 0..s.diff_view.row_count() {
        let Some(row) = s.diff_view.row(i) else {
            continue;
        };
        let anchor = row.anchor();
        if anchor.path != path {
            continue;
        }
        if line.is_some_and(|want| anchor.new_line == Some(want) || anchor.old_line == Some(want)) {
            matched = Some((i, anchor.clone()));
            break;
        }
        if matched.is_none() && anchor.hunk_index == hunk_index {
            matched = Some((i, anchor.clone()));
        }
    }
    let found = matched.is_some();
    let viewport = s.focus_pane.viewport_key(s);
    if let Some((row_index, anchor)) = matched {
        s.diff_view.select_anchor(anchor);
        tx.scroll_to_y(viewport, row_index as f32 * crate::diff_view::ROW_HEIGHT);
    }
    tx.focus(viewport, true);
    found
}

fn section_label(section: crate::changes::ChangeSection) -> &'static str {
    match section {
        crate::changes::ChangeSection::Staged => "staged",
        crate::changes::ChangeSection::Unstaged => "unstaged",
    }
}

fn view_label(view: ViewId) -> &'static str {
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

fn view_from_label(label: &str) -> Option<ViewId> {
    match label {
        "changes" => Some(ViewId::Changes),
        "review" => Some(ViewId::Review),
        "history" => Some(ViewId::History),
        "worktrees" => Some(ViewId::Worktrees),
        "keymap" => Some(ViewId::Keymap),
        "focus" => Some(ViewId::Focus),
        "pr_review" => Some(ViewId::PullRequest),
        "agent_task" => Some(ViewId::AgentTask),
        _ => None,
    }
}

/// Updates the active tab's risk/verify badges and preserves its in-memory pre-push state.
///
/// Called on repository snapshots, verification results and review command transitions so tab
/// badges stay current without switching tabs (#126).
pub fn sync_badges(s: &mut State) {
    let Some(id) = s.sessions.active_id().cloned() else {
        return;
    };
    if s.agent_task.loaded {
        crate::agent_task_tab::sync_badges(s);
    }
    // Active tab's expensive models were evicted and could not be rehydrated; keep the
    // lightweight badge projections rather than overwriting them with empty defaults (#135).
    if s.pre_push.diff_evicted {
        return;
    }
    let tab = s.tabs.state_mut(&id);
    tab.risk_flags = s.pre_push.risk_report.active().count();
    tab.verify_badge = VerifyBadge::from_review(&s.pre_push);
    s.pre_push_by_session.insert(id, s.pre_push.clone());
    sync_groups(s);
}

/// Evicts expensive diff/risk/verification models from inactive tabs (#135).
///
/// Lightweight [`TabState`] selection, marks, scroll offsets and badges stay in
/// [`TabsState::states`], so memory stays bounded with 30+ tabs and no per-tab `Diff` is retained.
pub fn evict_inactive_caches(s: &mut State) {
    let active = s.sessions.active_id().cloned();
    let mut inactive: Vec<SessionId> = Vec::new();
    for (id, state) in &mut s.pre_push_by_session {
        if active.as_ref() == Some(id) {
            continue;
        }
        if !state.diff_evicted {
            state.evict_expensive();
        }
        inactive.push(id.clone());
    }
    inactive.sort();
    for id in inactive.into_iter().skip(MAX_CACHED_INACTIVE_DIFFS) {
        s.pre_push_by_session.remove(&id);
    }
}

/// Approximate heap bytes of expensive diff models cached for inactive tabs (#135).
#[must_use]
pub fn inactive_diff_cache_bytes(s: &State) -> usize {
    let active = s.sessions.active_id();
    s.pre_push_by_session
        .iter()
        .filter(|(id, _)| active != Some(*id))
        .map(|(_, state)| state.cached_diff_bytes())
        .sum()
}

/// Rehydrates the active tab's evicted outgoing diff off the frame loop (#135).
///
/// The stored digest keeps review marks intact when the underlying diff has not changed.
pub fn ensure_active_diff(s: &mut State) {
    if !s.pre_push.diff_evicted {
        return;
    }
    let Some(repo) = s.repo_id.clone() else {
        return;
    };
    let Some(backend) = s.backend.clone() else {
        return;
    };
    if let Ok(snapshot) = crate::changes::load_snapshot(&backend, &repo, &s.pre_push.risk_config) {
        s.pre_push.apply_snapshot(&snapshot);
    }
}

/// Captures the active tab's selection, scroll offsets, filter and review marks into
/// [`TabsState::states`] before switching away.
pub fn save_active(s: &mut State) {
    let Some(id) = s.sessions.active_id().cloned() else {
        return;
    };
    crate::split_view::sync_from_active(s);
    sync_badges(s);
    evict_inactive_caches(s);
    let mut state = s.tabs.states.remove(&id).unwrap_or_default();
    state.selected_lane = if s.view == ViewId::Focus {
        s.focus_pane.selected_lane
    } else {
        s.sessions
            .active()
            .map_or(0, |session| session.selected_lane)
    };
    state.selected_file = s.changes.selected;
    state.active_section = section_label(s.changes.active_section).to_owned();
    state.selected_hunk = s.selected_hunk;
    state.active_anchor = s.diff_view.selected_anchor().map(|a| a.key());
    state.filter = s.history.message_query.text.clone();
    state.review_marks = s.pre_push.reviewed.clone();
    state.changed_count = s.changes.entries.len();
    state.view = view_label(s.view).to_owned();
    state.review_drawer_open = s.pre_push.drawer_open;
    s.tabs.states.insert(id, state);
}

/// Restores the target tab's preserved state into the live views.
pub fn load_active(s: &mut State, tx: &mut Tx) {
    let Some(id) = s.sessions.active_id().cloned() else {
        return;
    };
    let state = s.tabs.states.get(&id).cloned().unwrap_or_default();
    let _ = s.sessions.select_lane(&id, state.selected_lane);
    s.changes.selected = state.selected_file;
    s.changes.active_section = if state.active_section == "staged" {
        crate::changes::ChangeSection::Staged
    } else {
        crate::changes::ChangeSection::Unstaged
    };
    s.pre_push = s.pre_push_by_session.get(&id).cloned().unwrap_or_default();
    s.pre_push.drawer_open = state.review_drawer_open;
    ensure_active_diff(s);
    if s.pre_push.diff_evicted || !s.pre_push.loaded {
        // No diff model is available for this tab (evicted with no backend to rehydrate);
        // keep its lightweight badge projections intact (#135).
        s.pre_push.diff_evicted = true;
    }
    evict_inactive_caches(s);
    let is_agent_task = s
        .sessions
        .active()
        .is_some_and(|session| session.kind == SessionKind::WorktreeTask);
    s.view = view_from_label(&state.view).unwrap_or(if is_agent_task {
        ViewId::AgentTask
    } else {
        ViewId::Changes
    });
    if s.view == ViewId::AgentTask {
        s.agent_review.panel_open = true;
        crate::agent_task_tab::sync_badges(s);
    }
    if s.view == ViewId::Review || s.pre_push.drawer_open {
        crate::pre_push::sync_view(s);
    } else {
        crate::changes::sync_view(s);
    }
    s.selected_hunk = state.selected_hunk;
    s.diff_view.select_hunk(state.selected_hunk);
    if let Some(key) = &state.active_anchor
        && let Some(row) = (0..s.diff_view.row_count())
            .filter_map(|i| s.diff_view.row(i))
            .find(|row| row.anchor().key() == *key)
    {
        s.diff_view.select_anchor(row.anchor().clone());
    }
    s.pre_push.selected_hunk = state.selected_hunk;
    s.pre_push.reviewed = state.review_marks.clone();
    if s.view == ViewId::Focus {
        s.focus_pane.selected_lane = state.selected_lane;
        s.focus_pane.selected_hunk = state.selected_hunk;
        crate::focus_pane::sync_view(s);
    }
    s.history.message_query = rune::TextEdit::new(state.filter.as_str());
    s.history.sync_filters();
    tx.scroll_to_y(s.focus_pane.viewport_key(s), state.diff_scroll);
    crate::operations_timeline::on_session_change(s);
}

/// Activates `id`, saving the outgoing tab's state and restoring the incoming tab's state.
pub fn activate(s: &mut State, tx: &mut Tx, id: &SessionId) {
    if s.sessions.active_id() == Some(id) {
        tx.focus(tab_key(id), true);
        return;
    }
    if s.sessions.find(id).is_none() {
        return;
    }
    save_active(s);
    let Ok(session) = s.sessions.switch(id) else {
        return;
    };
    let title = session.title.clone();
    let key = tab_key(id);
    load_active(s, tx);
    sync_groups(s);
    crate::split_view::sync_from_active(s);
    s.tabs.close_menus();
    tx.focus(key, true);
    s.set_status(format!("Session tab: {title}"));
}

/// Activates the tab at `index` (0-based), ignoring out-of-range indices.
pub fn activate_index(s: &mut State, tx: &mut Tx, index: usize) {
    let Some(session) = s.sessions.sessions().get(index).cloned() else {
        return;
    };
    activate(s, tx, &session.id);
}

/// Activates the next tab, wrapping around.
pub fn activate_next(s: &mut State, tx: &mut Tx) {
    if s.sessions.is_empty() {
        return;
    }
    save_active(s);
    let Some(session) = s.sessions.activate_next() else {
        return;
    };
    let id = session.id.clone();
    let title = session.title.clone();
    load_active(s, tx);
    sync_groups(s);
    crate::split_view::sync_from_active(s);
    tx.focus(tab_key(&id), true);
    s.set_status(format!("Session tab: {title}"));
}

/// Activates the previous tab, wrapping around.
pub fn activate_previous(s: &mut State, tx: &mut Tx) {
    if s.sessions.is_empty() {
        return;
    }
    save_active(s);
    let Some(session) = s.sessions.activate_previous() else {
        return;
    };
    let id = session.id.clone();
    let title = session.title.clone();
    load_active(s, tx);
    sync_groups(s);
    crate::split_view::sync_from_active(s);
    tx.focus(tab_key(&id), true);
    s.set_status(format!("Session tab: {title}"));
}

/// Closes `id`, preserving all repository work and reporting dirty isolated worktrees.
pub fn close_by_id(s: &mut State, tx: &mut Tx, id: &SessionId) {
    let Some(session) = s.sessions.find(id).cloned() else {
        return;
    };
    // PR review tabs with an isolated worktree require explicit cleanup confirmation (#130).
    if session.kind == SessionKind::PullRequest
        && s.pr_review
            .tabs
            .get(id)
            .is_some_and(|tab| tab.checkout.is_some())
    {
        crate::pr_review::request_close(s, tx, id);
        return;
    }
    match s.sessions.close(id) {
        Ok(outcome) => {
            s.tabs.states.remove(id);
            s.pre_push_by_session.remove(id);
            evict_inactive_caches(s);
            let message = if outcome.needs_confirmation() {
                format!(
                    "Closed {} — {} dirty isolated worktree(s) preserved",
                    session.title,
                    outcome.needs_confirmation.len()
                )
            } else {
                format!("Closed {} — work preserved", session.title)
            };
            save_active(s);
            load_active(s, tx);
            sync_groups(s);
            if let Some(active) = s.sessions.active_id().cloned() {
                tx.focus(tab_key(&active), true);
            }
            s.set_status(message);
        }
        Err(err) => s.set_status(err.to_string()),
    }
}

/// Closes the active session tab.
pub fn close_active(s: &mut State, tx: &mut Tx) {
    let Some(id) = s.sessions.active_id().cloned() else {
        return;
    };
    close_by_id(s, tx, &id);
}

/// Pins or unpins `id`. Pinned tabs keep their slot and cannot be closed or dragged.
pub fn set_pinned(s: &mut State, tx: &mut Tx, id: &SessionId, pinned: bool) {
    match s.sessions.pin(id, pinned) {
        Ok(()) => {
            let title = s
                .sessions
                .find(id)
                .map_or_else(String::new, |s| s.title.clone());
            s.set_status(if pinned {
                format!("Pinned session tab: {title}")
            } else {
                format!("Unpinned session tab: {title}")
            });
        }
        Err(err) => s.set_status(err.to_string()),
    }
    tx.focus(tab_key(id), true);
}

/// Toggles the pin state of the active tab.
pub fn toggle_pin_active(s: &mut State, tx: &mut Tx) {
    let Some(id) = s.sessions.active_id().cloned() else {
        return;
    };
    let pinned = s.sessions.find(&id).is_some_and(|session| session.pinned);
    set_pinned(s, tx, &id, !pinned);
}

/// Moves the active tab by `delta` slots (negative left, positive right), respecting pins.
pub fn move_active(s: &mut State, tx: &mut Tx, delta: isize) {
    let Some(id) = s.sessions.active_id().cloned() else {
        return;
    };
    let Some(from) = s.sessions.index_of(&id) else {
        return;
    };
    let target = from.saturating_add_signed(delta).min(s.sessions.len() - 1);
    if target == from {
        return;
    }
    match s.sessions.reorder(&id, target) {
        Ok(()) => {
            let position = s.sessions.index_of(&id).unwrap_or(target) + 1;
            s.set_status(format!("Moved session tab to position {position}"));
            tx.focus(tab_key(&id), true);
        }
        Err(err) => s.set_status(err.to_string()),
    }
}

/// Applies a tab drag/drop onto `target_index`.
pub fn reorder_drop(s: &mut State, tx: &mut Tx, drag: &TabDrag, target_index: usize) {
    s.tabs.drop_hover = None;
    let Some(target) = s.sessions.sessions().get(target_index).cloned() else {
        return;
    };
    if drag.session_id == target.id {
        return;
    }
    match s.sessions.reorder(&drag.session_id, target_index) {
        Ok(()) => {
            let position = s
                .sessions
                .index_of(&drag.session_id)
                .unwrap_or(target_index)
                + 1;
            s.set_status(format!("Reordered session tab to position {position}"));
            tx.focus(tab_key(&drag.session_id), true);
        }
        Err(err) => s.set_status(err.to_string()),
    }
}

/// Detects a duplicate session by id, PR number or `(repo, kind, title)`.
///
/// Guards against opening two tabs for the same PR or branch lane while still allowing multiple
/// distinct new sessions of the same kind.
#[must_use]
pub fn duplicate_guard(registry: &SessionRegistry, candidate: &Session) -> Option<SessionId> {
    if let Some(existing) = registry.find(&candidate.id) {
        return Some(existing.id.clone());
    }
    registry
        .sessions()
        .iter()
        .find(|existing| {
            if existing.repo_id != candidate.repo_id {
                return false;
            }
            if existing.kind == SessionKind::PullRequest
                && candidate.kind == SessionKind::PullRequest
                && existing.pr_number.is_some()
                && existing.pr_number == candidate.pr_number
            {
                return true;
            }
            existing.kind == candidate.kind
                && !candidate.title.trim().is_empty()
                && existing
                    .title
                    .trim()
                    .eq_ignore_ascii_case(candidate.title.trim())
        })
        .map(|existing| existing.id.clone())
}

/// Opens an explicitly constructed [`Session`] with duplicate guard and state preservation.
pub fn open_session(
    s: &mut State,
    tx: &mut Tx,
    session: Session,
) -> Result<SessionId, session::SessionError> {
    if let Some(existing) = duplicate_guard(&s.sessions, &session) {
        s.tabs.duplicate_error = Some(format!("Session already open: {}", session.title));
        s.set_status(format!(
            "Duplicate session — already open: {}",
            session.title
        ));
        return Err(session::SessionError::Duplicate(existing));
    }
    save_active(s);
    let id = s.sessions.add(session)?;
    s.tabs.duplicate_error = None;
    s.tabs.close_menus();
    let title = s
        .sessions
        .find(&id)
        .map_or_else(String::new, |session| session.title.clone());
    load_active(s, tx);
    sync_groups(s);
    crate::split_view::sync_from_active(s);
    tx.focus(tab_key(&id), true);
    s.set_status(format!("Opened session tab: {title}"));
    Ok(id)
}

/// Creates a new session of `kind` from the `+` menu or command palette.
pub fn create_session(s: &mut State, tx: &mut Tx, kind: SessionKind) {
    let repo_id = s
        .repo_id
        .clone()
        .unwrap_or_else(|| RepoId::new("workspace"));
    let seq = s
        .sessions
        .sessions()
        .iter()
        .filter(|session| session.kind == kind)
        .count()
        + 1;
    let mut session = Session::new(kind, format!("{} {seq}", kind.label()), repo_id, 0);
    if kind == SessionKind::WorktreeTask {
        session.agent = Some("agent".to_owned());
    }
    if let Err(err) = open_session(s, tx, session) {
        s.set_status(err.to_string());
    }
}

/// Opens the `+` creation menu.
pub fn open_new_menu(s: &mut State, tx: &mut Tx) {
    if s.tabs.new_menu {
        close_menus(s, tx);
        return;
    }
    s.tabs.close_menus();
    s.tabs.new_menu = true;
    tx.focus("tabs-new-branch", true);
    s.set_status("New session");
}

/// Opens the overflow menu listing all sessions (bounded with `virtual_rows`).
pub fn open_overflow_menu(s: &mut State, tx: &mut Tx) {
    if s.tabs.overflow_menu {
        close_menus(s, tx);
        return;
    }
    if let Some(id) = s.sessions.active_id().cloned() {
        save_active(s);
        tx.focus(format!("tabs-overflow-row-{}", id.as_str()), true);
    }
    s.tabs.close_menus();
    s.tabs.overflow_menu = true;
    s.set_status(format!("{} session tabs", s.sessions.len()));
}

/// Dismisses any open tab-strip menu.
pub fn close_menus(s: &mut State, tx: &mut Tx) {
    let was_open = s.tabs.menu_open();
    s.tabs.close_menus();
    if was_open {
        if let Some(id) = s.sessions.active_id().cloned() {
            tx.focus(tab_key(&id), false);
        }
        s.status = format!("Session tab: {}", current_title(s));
    }
}

fn current_title(s: &State) -> String {
    s.sessions
        .active()
        .map_or_else(|| "No sessions".to_owned(), |session| session.title.clone())
}

/// Seeds `count` deterministic demo sessions for headless E2E captures (`--hallmark-tabs=N`).
///
/// No repository I/O is performed; badges are synthetic so 30+ tab virtualization and keyboard
/// navigation can be tested on any platform.
pub fn seed_demo_sessions(s: &mut State, count: usize) {
    let kinds = [
        SessionKind::BranchLane,
        SessionKind::Stack,
        SessionKind::PullRequest,
        SessionKind::JjChange,
        SessionKind::WorktreeTask,
    ];
    let repo = s
        .repo_id
        .clone()
        .unwrap_or_else(|| RepoId::new("workspace"));
    for i in 0..count {
        let kind = kinds[i % kinds.len()];
        let mut session = Session::new(
            kind,
            format!("Session {i:02} — {}", kind.label()),
            repo.clone(),
            1_700_000_000 + i as i64,
        );
        session.id = SessionId::new(format!("demo-{i:02}"));
        // Two lanes per demo session so headless E2E can exercise keyboard lane navigation.
        for lane in 0..2 {
            session.lanes.push(crate::session::SessionLane::new(
                format!("demo-lane-{i:02}-{lane}"),
                format!("Lane {i:02}.{lane}"),
            ));
        }
        if kind == SessionKind::JjChange {
            session.vcs = hallmark_core::VcsKind::Jj;
        }
        if kind == SessionKind::PullRequest {
            session.pr_number = Some((i + 1) as u64);
            session.forge = Some(ForgeKind::GitHub);
        }
        if kind == SessionKind::WorktreeTask {
            session.agent = Some("agent".to_owned());
        }
        session.badges.dirty_worktree = i % 3 == 0;
        session.badges.conflicted = i % 7 == 0;
        session.badges.ci_failed = i % 11 == 0;
        session.badges.ci_running = i % 5 == 0 && !session.badges.ci_failed;
        session.badges.ahead = (i % 4) as u64;
        session.badges.behind = (i % 3) as u64;
        session.badges.approvals = i % 2;
        session.badges.isolated =
            matches!(kind, SessionKind::PullRequest | SessionKind::WorktreeTask);
        session.pinned = i == 0;
        let _ = s.sessions.add(session);
    }
    // Seed per-tab states so running/failed agent, risk and verify badges render in captures.
    for (i, session) in s.sessions.sessions().iter().enumerate() {
        let state = s.tabs.state_mut(&session.id);
        state.verify_badge = match i % 4 {
            0 => VerifyBadge::Failed,
            1 => VerifyBadge::Passed,
            2 => VerifyBadge::Stale,
            _ => VerifyBadge::NotRun,
        };
        if session.kind == SessionKind::WorktreeTask {
            state.agent_state = if i % 2 == 0 {
                AgentRunState::Running
            } else {
                AgentRunState::Failed
            };
            state.changed_count = i % 3;
            state.risk_flags = usize::from(i % 5 == 0);
        }
    }
    // Rich review-critical badge fixtures for headless E2E captures (#127).
    if let Some(pr) = s.sessions.find(&SessionId::new("demo-01")) {
        let state = s.tabs.state_mut(&pr.id);
        state.capabilities = CapabilitySet::forge(ForgeCapabilities::github());
        state.ci = Some(CiBadgeData {
            total: 3,
            passed: 1,
            failed: 1,
            running: 1,
            pending: 0,
            required: 2,
            optional: 1,
            required_passed: false,
            duration_secs: Some(150),
            failing_check_id: Some("7001".to_owned()),
            failing_check_name: Some("unit (Linux)".to_owned()),
            check_url: Some("https://forge.invalid/runs/7001".to_owned()),
            annotation_path: Some("src/tabs.rs".to_owned()),
            annotation_line: Some(42),
            check_log_available: true,
        });
        state.review = Some(ReviewBadgeData {
            state: ReviewState::Open,
            reasons: vec![InboxReason::ReviewRequested],
            priority: 60,
            summary: "review requested".to_owned(),
            approvals: 1,
            changes_requested: 0,
            approvals_needed: 1,
            review_requested: true,
            thread_id: Some("thread-42".to_owned()),
            path: Some("src/tabs.rs".to_owned()),
            line: Some(42),
            review_threads_available: true,
        });
        state.since_last_review = Some(SinceLastReviewData {
            anchor_key: "acme/widget#2@alice".to_owned(),
            from: "aaa1111".to_owned(),
            to: "bbb2222".to_owned(),
            commits: 3,
            rebased: false,
            force_pushes: 0,
            anchor_in_store: true,
            source: "local_store".to_owned(),
            first_path: Some("src/tabs.rs".to_owned()),
            first_line: Some(42),
        });
    }
    if let Some(stack) = s.sessions.find(&SessionId::new("demo-02")) {
        // Gitea-family forge: CI logs and review threads are unavailable, with skip reasons.
        let state = s.tabs.state_mut(&stack.id);
        state.capabilities = CapabilitySet::forge(ForgeCapabilities::gitea());
        state.ci = Some(CiBadgeData {
            total: 2,
            passed: 1,
            failed: 1,
            running: 0,
            pending: 0,
            required: 1,
            optional: 1,
            required_passed: false,
            duration_secs: Some(75),
            failing_check_id: Some("7001".to_owned()),
            failing_check_name: Some("unit (Linux)".to_owned()),
            check_url: Some("https://forge.invalid/runs/7001".to_owned()),
            annotation_path: Some("src/tabs.rs".to_owned()),
            annotation_line: Some(42),
            check_log_available: false,
        });
        state.review = Some(ReviewBadgeData {
            state: ReviewState::ChangesRequested,
            reasons: vec![InboxReason::AuthoredChangesRequested],
            priority: 55,
            summary: "changes requested on your PR".to_owned(),
            approvals: 0,
            changes_requested: 1,
            approvals_needed: 0,
            review_requested: false,
            thread_id: Some("thread-42".to_owned()),
            path: Some("src/tabs.rs".to_owned()),
            line: Some(42),
            review_threads_available: false,
        });
    }
    if let Some(agent) = s.sessions.find(&SessionId::new("demo-04")) {
        let state = s.tabs.state_mut(&agent.id);
        state.agent_findings = Some(AgentFindingsData {
            open: 2,
            first_finding_id: Some("finding-1".to_owned()),
            first_path: Some("src/tabs.rs".to_owned()),
            first_hunk: 0,
            first_line: Some(42),
        });
        state.agent_approvals = Some(AgentApprovalData {
            pending: 1,
            first_approval_id: Some("approval-1".to_owned()),
            first_tool: Some("hallmark.comment".to_owned()),
            first_repo: Some("workspace".to_owned()),
            first_digest: Some("deadbeef".to_owned()),
        });
    }
    if let Some(agent) = s.sessions.find(&SessionId::new("demo-09")) {
        let state = s.tabs.state_mut(&agent.id);
        state.agent_permissions = Some(AgentPermissionData {
            repo: "workspace".to_owned(),
            grants: 2,
            grant_names: vec!["comment".to_owned(), "suggest_change".to_owned()],
            read_only: false,
            require_approval: true,
            protected_actions: Vec::new(),
        });
    }
    let _ = s.sessions.switch(&SessionId::new("demo-00"));
    s.set_status(format!("{} session tabs", s.sessions.len()));
    sync_groups(s);
}

/// Seeds deterministic sessions across `groups` repositories for headless E2E group scenarios
/// (`--hallmark-groups=N`). Each group gets its own target branch and upstream commit badge.
pub fn seed_demo_groups(s: &mut State, groups: usize, per_group: usize) {
    let names = ["alpha", "beta", "gamma", "delta", "epsilon", "zeta"];
    let targets = [
        Some("origin/main"),
        Some("origin/develop"),
        Some("origin/trunk"),
        Some("origin/release"),
        Some("origin/stable"),
        Some("origin/next"),
    ];
    for group in 0..groups.max(1) {
        let name = names.get(group).copied().unwrap_or("repo");
        let repo = RepoId::new(format!("/repos/{name}"));
        let target = targets.get(group).copied().flatten().map(str::to_owned);
        for i in 0..per_group.max(1) {
            let id = SessionId::new(format!("group-{group}-{i}"));
            let kind = [
                SessionKind::BranchLane,
                SessionKind::PullRequest,
                SessionKind::WorktreeTask,
            ][i % 3];
            let mut session = Session::new(
                kind,
                format!("{name} session {i:02} — {}", kind.label()),
                repo.clone(),
                1_700_000_000 + (group * 100 + i) as i64,
            );
            session.id = id;
            session.target_branch = target.clone();
            session.lanes.push(crate::session::SessionLane::new(
                format!("{name}-lane-{i}"),
                format!("{name} lane {i}"),
            ));
            session.lanes.push(crate::session::SessionLane::new(
                format!("{name}-lane-{i}-b"),
                format!("{name} lane {i}.b"),
            ));
            session.badges.behind = (group as u64 + 1) * (i as u64 + 1);
            session.badges.ahead = (i % 3) as u64;
            if kind == SessionKind::WorktreeTask {
                session.agent = Some(format!("agent-{group}"));
            }
            if kind == SessionKind::PullRequest {
                session.pr_number = Some((group * 10 + i + 1) as u64);
                session.forge = Some(ForgeKind::GitHub);
            }
            let _ = s.sessions.add(session);
        }
    }
    let first_id = s
        .sessions
        .sessions()
        .first()
        .map(|session| session.id.clone());
    if let Some(id) = first_id {
        let _ = s.sessions.switch(&id);
    }
    sync_groups(s);
    sync_badges(s);
    s.set_status(format!("{} repository group(s)", s.tabs.groups.order.len()));
}

/// Commands registered by the tab strip in `default_commands()`.
///
/// Direct numeric chords use `mod+alt+1..9` so they never conflict with the existing `view.*`
/// `mod+1..4` bindings on Linux, macOS or Windows. When two or more tabs are open, the shell's
/// key capture also accepts `mod+1..9` for direct activation.
#[must_use]
pub fn commands() -> Vec<Command> {
    let mut out = vec![
        Command {
            id: "tabs.new",
            title: "New session tab",
            category: "Session",
            chord: mod_key(ChordKey::Char('t')),
            run: |s, tx| open_new_menu(s, tx),
        },
        Command {
            id: "tabs.new_branch_lane",
            title: "Create branch lane session",
            category: "Session",
            chord: mod_alt_key(ChordKey::Char('n')),
            run: |s, tx| create_session(s, tx, SessionKind::BranchLane),
        },
        Command {
            id: "tabs.close",
            title: "Close active session tab",
            category: "Session",
            chord: mod_key(ChordKey::Char('w')),
            run: close_active,
        },
        Command {
            id: "tabs.toggle_pin",
            title: "Pin / unpin active tab",
            category: "Session",
            chord: mod_alt_key(ChordKey::Char('p')),
            run: toggle_pin_active,
        },
        Command {
            id: "tabs.next",
            title: "Next session tab",
            category: "Session",
            chord: mod_key(ChordKey::Tab),
            run: activate_next,
        },
        Command {
            id: "tabs.previous",
            title: "Previous session tab",
            category: "Session",
            chord: mod_shift_key(ChordKey::Tab),
            run: activate_previous,
        },
        Command {
            id: "tabs.move_left",
            title: "Move active tab left",
            category: "Session",
            chord: alt_shift_key(ChordKey::Left),
            run: |s, tx| move_active(s, tx, -1),
        },
        Command {
            id: "tabs.move_right",
            title: "Move active tab right",
            category: "Session",
            chord: alt_shift_key(ChordKey::Right),
            run: |s, tx| move_active(s, tx, 1),
        },
        Command {
            id: "tabs.overflow",
            title: "Show all session tabs",
            category: "Session",
            chord: mod_alt_key(ChordKey::Char('o')),
            run: open_overflow_menu,
        },
        Command {
            id: "tabs.close_menu",
            title: "Close tab menu",
            category: "Session",
            chord: mod_alt_key(ChordKey::Char('x')),
            run: close_menus,
        },
    ];
    out.extend([
        Command {
            id: "tabs.switch_1",
            title: "Switch to tab 1",
            category: "Session",
            chord: mod_alt_key(ChordKey::Char('1')),
            run: activate_1,
        },
        Command {
            id: "tabs.switch_2",
            title: "Switch to tab 2",
            category: "Session",
            chord: mod_alt_key(ChordKey::Char('2')),
            run: activate_2,
        },
        Command {
            id: "tabs.switch_3",
            title: "Switch to tab 3",
            category: "Session",
            chord: mod_alt_key(ChordKey::Char('3')),
            run: activate_3,
        },
        Command {
            id: "tabs.switch_4",
            title: "Switch to tab 4",
            category: "Session",
            chord: mod_alt_key(ChordKey::Char('4')),
            run: activate_4,
        },
        Command {
            id: "tabs.switch_5",
            title: "Switch to tab 5",
            category: "Session",
            chord: mod_alt_key(ChordKey::Char('5')),
            run: activate_5,
        },
        Command {
            id: "tabs.switch_6",
            title: "Switch to tab 6",
            category: "Session",
            chord: mod_alt_key(ChordKey::Char('6')),
            run: activate_6,
        },
        Command {
            id: "tabs.switch_7",
            title: "Switch to tab 7",
            category: "Session",
            chord: mod_alt_key(ChordKey::Char('7')),
            run: activate_7,
        },
        Command {
            id: "tabs.switch_8",
            title: "Switch to tab 8",
            category: "Session",
            chord: mod_alt_key(ChordKey::Char('8')),
            run: activate_8,
        },
        Command {
            id: "tabs.switch_9",
            title: "Switch to tab 9",
            category: "Session",
            chord: mod_alt_key(ChordKey::Char('9')),
            run: activate_9,
        },
    ]);
    out.extend([
        Command {
            id: "tabs.group_next",
            title: "Next repository group",
            category: "Session",
            chord: mod_alt_shift_key(ChordKey::Right),
            run: |s, tx| cycle_group(s, tx, 1),
        },
        Command {
            id: "tabs.group_previous",
            title: "Previous repository group",
            category: "Session",
            chord: mod_alt_shift_key(ChordKey::Left),
            run: |s, tx| cycle_group(s, tx, -1),
        },
        Command {
            id: "tabs.group_target",
            title: "Cycle target branch for active group",
            category: "Session",
            chord: mod_alt_shift_key(ChordKey::Char('0')),
            run: |s, tx| cycle_group_target(s, tx, None),
        },
        Command {
            id: "tabs.group_switch_1",
            title: "Switch to repository group 1",
            category: "Session",
            chord: mod_shift_key(ChordKey::Char('6')),
            run: |s, tx| activate_group_index(s, tx, 0),
        },
        Command {
            id: "tabs.group_switch_2",
            title: "Switch to repository group 2",
            category: "Session",
            chord: mod_shift_key(ChordKey::Char('7')),
            run: |s, tx| activate_group_index(s, tx, 1),
        },
        Command {
            id: "tabs.group_switch_3",
            title: "Switch to repository group 3",
            category: "Session",
            chord: mod_shift_key(ChordKey::Char('8')),
            run: |s, tx| activate_group_index(s, tx, 2),
        },
        Command {
            id: "tabs.group_switch_4",
            title: "Switch to repository group 4",
            category: "Session",
            chord: mod_shift_key(ChordKey::Char('9')),
            run: |s, tx| activate_group_index(s, tx, 3),
        },
    ]);
    out
}

macro_rules! activate_handlers {
    ($($name:ident => $index:expr),+ $(,)?) => {
        $(
            fn $name(s: &mut State, tx: &mut Tx) {
                activate_index(s, tx, $index);
            }
        )+
    };
}

activate_handlers!(
    activate_1 => 0,
    activate_2 => 1,
    activate_3 => 2,
    activate_4 => 3,
    activate_5 => 4,
    activate_6 => 5,
    activate_7 => 6,
    activate_8 => 7,
    activate_9 => 8,
);

/// Renders the top session tab strip, including `+` and overflow buttons.
pub fn view(s: &State, _cx: &mut Cx<State>) -> El {
    let p = s.theme.paint();
    let count = s.sessions.len();

    let mut strip = row()
        .key("session-tab-strip")
        .role("tablist")
        .label("Session tabs")
        .w_full()
        .h(TAB_STRIP_HEIGHT)
        .min_w(0.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.card_border)
        .child(
            row()
                .key("session-tabs-viewport")
                .role("region")
                .label("Session tab rows")
                .h_full()
                .grow(1.0)
                .min_w(0.0)
                .scroll_x()
                .on_scroll_offset_state(|st: &mut State, pos: ScrollPos, tx: &mut Tx| {
                    if (st.tabs.strip_scroll - pos.offset[0]).abs() > 0.5 {
                        st.tabs.strip_scroll = pos.offset[0];
                        tx.live_only();
                    }
                })
                .child(
                    row()
                        .key("session-tabs-columns")
                        .h_full()
                        .gap(2.0)
                        .virtual_overscan(TAB_OVERSCAN_VIEWPORTS, TAB_OVERSCAN_EDGE)
                        .virtual_rows_version(tab_order_version(&s.sessions))
                        .virtual_cols(
                            count,
                            TAB_WIDTH,
                            |s: &State, i| {
                                Cow::Owned(format!("tab-{}", s.sessions.sessions()[i].id.as_str()))
                            },
                            render_tab,
                        ),
                ),
        );

    if count == 0 {
        strip = strip.child(
            text("No open sessions")
                .key("tabs-empty")
                .font(type_::MONO_CAPTION)
                .color(p.header_text_secondary),
        );
    }
    if count > OVERFLOW_VISIBLE_LIMIT {
        strip = strip.child(theme::focus_ring(
            row()
                .key("tabs-overflow-button")
                .role("button")
                .label(format!("Show all {count} session tabs"))
                .h(24.0)
                .px(space::S2)
                .gap(space::S1)
                .center_y()
                .radius(p.radius_sm)
                .fill(p.control)
                .border(1.0, p.card_border)
                .child(
                    text(format!("+{count}"))
                        .font(type_::MONO_CAPTION)
                        .color(p.header_accent),
                )
                .on_press(open_overflow_menu),
            &p,
        ));
    }
    let strip = strip.child(theme::focus_ring(
        row()
            .key("tabs-new-button")
            .role("button")
            .label("New session tab")
            .h(24.0)
            .w(28.0)
            .center()
            .radius(p.radius_sm)
            .fill(p.control)
            .border(1.0, p.card_border)
            .child(text("+").font(type_::TITLE).color(p.header_text))
            .on_press(open_new_menu),
        &p,
    ));
    let mut layout = col()
        .key("tab-groups")
        .w_full()
        .min_w(0.0)
        .fill(p.header_bg);
    if s.tabs.groups.order.len() > 1 {
        layout = layout.child(group_bar(s, &p));
    }
    layout.child(strip)
}

const MAX_VISIBLE_GROUPS: usize = 8;

fn group_bar(s: &State, p: &PaintTokens) -> El {
    let mut bar = row()
        .key("tab-group-bar")
        .role("tablist")
        .label("Repository groups")
        .h(24.0)
        .w_full()
        .min_w(0.0)
        .px(space::S2)
        .gap(space::S1)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.separator)
        .scroll_x();
    let keys: Vec<String> = s
        .tabs
        .groups
        .order
        .iter()
        .take(MAX_VISIBLE_GROUPS)
        .cloned()
        .collect();
    for key in keys {
        let Some(group) = s.tabs.groups.groups.get(&key) else {
            continue;
        };
        let active = s.tabs.groups.active.as_deref() == Some(key.as_str());
        let element_key = group_element_key(&key);
        let press_key = key.clone();
        bar = bar.child(theme::focus_ring(
            row()
                .key(element_key.clone())
                .role("tab")
                .label(format!(
                    "Repository group {}: target {}, {}; {} session(s)",
                    group.label,
                    group.target_label(),
                    group.upstream_label(),
                    s.sessions
                        .sessions()
                        .iter()
                        .filter(|session| group_key(&session.repo_id) == key)
                        .count()
                ))
                .checked(active)
                .h(20.0)
                .px(space::S2)
                .gap(space::S1)
                .center_y()
                .radius(p.radius_sm)
                .fill(if active {
                    p.accent_selection_bg
                } else {
                    Color::TRANSPARENT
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
                    text(group.label.as_str())
                        .key(format!("{element_key}-name"))
                        .font(type_::LABEL)
                        .color(if active {
                            p.text_selected
                        } else {
                            p.header_text
                        })
                        .truncate(),
                )
                .child(
                    text(group.target_label())
                        .key(format!("{element_key}-target"))
                        .font(type_::MONO_CAPTION)
                        .color(p.header_accent)
                        .truncate(),
                )
                .child(
                    text(group.upstream_label())
                        .key(format!("{element_key}-upstream"))
                        .font(type_::MONO_CAPTION)
                        .color(if group.upstream_commits > 0 {
                            p.warning
                        } else {
                            p.header_text_secondary
                        })
                        .truncate(),
                )
                .on_press(move |st: &mut State, tx: &mut Tx| {
                    activate_group(st, tx, &press_key);
                }),
            p,
        ));
    }
    if s.tabs.groups.order.len() > MAX_VISIBLE_GROUPS {
        bar = bar.child(
            text(format!(
                "+{}",
                s.tabs.groups.order.len() - MAX_VISIBLE_GROUPS
            ))
            .font(type_::MONO_CAPTION)
            .color(p.header_text_secondary),
        );
    }
    bar
}

fn render_tab(s: &State, i: usize) -> El {
    let p = s.theme.paint();
    let high_contrast = s.theme.tokens().is_high_contrast();
    let Some(session) = s.sessions.sessions().get(i).cloned() else {
        return row().w(TAB_WIDTH).h(TAB_HEIGHT);
    };
    let id = session.id.clone();
    let active = s.sessions.active_id() == Some(&id);
    let hovered = s.tabs.drop_hover == Some(i);
    let state = s.tabs.states.get(&id).cloned().unwrap_or_default();
    let badges = badge_summary(&session, &state);
    let label = format!(
        "{} tab {}{} {}; drag handle; keyboard alternative: alt+shift+left / alt+shift+right to reorder",
        session.title,
        if session.pinned { "pinned " } else { "" },
        badges.accessible_summary(),
        if active { ", selected" } else { "" }
    );

    let mut inner = row()
        .key(tab_key(&id))
        .role("tab")
        .label(label)
        .checked(active)
        .h(TAB_HEIGHT)
        .w(TAB_WIDTH)
        .px(space::S2)
        .gap(space::S2)
        .center_y()
        .radius(p.radius_sm)
        .fill(if active {
            p.accent_selection_bg
        } else if hovered {
            p.success_bg
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(p.card_hover)
        .press_fill(p.card_active)
        .hover_border(p.accent_hover)
        .border(
            1.0,
            if active {
                p.accent_selection_border
            } else if hovered {
                p.success
            } else {
                p.separator
            },
        )
        .child(
            text(badges.kind_icon)
                .key(format!("session-tab-kind-{}", id.as_str()))
                .font(type_::MONO_CAPTION)
                .color(if active {
                    p.header_accent
                } else {
                    p.header_text_secondary
                }),
        );

    // Badges precede the truncating title so all jump targets stay inside the tab's hit bounds.
    for badge in badges.badges.iter().take(MAX_VISIBLE_BADGES) {
        let badge_label = match badge.skip_reason {
            Some(reason) => format!("{}; {reason}", badge.label),
            None => badge.label.clone(),
        };
        let badge_id = id.clone();
        let press_badge = badge.clone();
        let mut badge_el = text(badge.text.as_str())
            .key(format!("session-tab-badge-{}-{}", id.as_str(), badge.key))
            .role("button")
            .label(badge_label)
            .font(type_::MONO_CAPTION)
            .color(badge.tone.color(&p));
        if high_contrast {
            badge_el = badge_el.px(2.0).border(1.0, p.border_strong);
        }
        inner = inner.child(theme::focus_ring(
            badge_el.on_press(move |st: &mut State, tx: &mut Tx| {
                jump_to_badge(st, tx, &badge_id, &press_badge);
            }),
            &p,
        ));
    }
    if badges.badges.len() > MAX_VISIBLE_BADGES {
        inner = inner.child(
            text(format!("+{}", badges.badges.len() - MAX_VISIBLE_BADGES))
                .font(type_::MONO_CAPTION)
                .color(p.header_text_secondary),
        );
    }
    inner = inner
        .child(
            text(session.title.as_str())
                .key(format!("session-tab-title-{}", id.as_str()))
                .font(type_::LABEL)
                .color(if active {
                    p.text_selected
                } else {
                    p.header_text
                })
                .truncate_fade(),
        )
        .child(el().grow(1.0).min_w(0.0))
        .child(
            text(format!("{}:{}", badges.repo, badges.vcs))
                .key(format!("session-tab-repo-{}", id.as_str()))
                .font(type_::MONO_CAPTION)
                .color(p.header_text_secondary)
                .truncate_fade(),
        );
    if session.pinned {
        inner = inner.child(
            text("P")
                .key(format!("session-tab-pin-{}", id.as_str()))
                .font(type_::MONO_CAPTION)
                .color(p.header_accent),
        );
    }
    let press_id = id.clone();
    let inner = theme::focus_ring(inner, &p).on_press(move |st: &mut State, tx: &mut Tx| {
        activate(st, tx, &press_id);
    });

    let mut cell = row()
        .key(format!("tab-cell-{}", id.as_str()))
        .h(TAB_HEIGHT)
        .w(TAB_WIDTH)
        .items_center()
        .child(inner);

    if !session.pinned {
        let drag_id = id.clone();
        let drag_title = session.title.clone();
        cell = cell
            .on_drag_payload(move |st: &State| {
                st.sessions.index_of(&drag_id).map(|from| {
                    DragPayload::new(TabDrag {
                        session_id: drag_id.clone(),
                        from,
                    })
                })
            })
            .drag_preview_label(drag_title)
            .child(theme::focus_ring(
                row()
                    .key(format!("session-tab-close-{}", id.as_str()))
                    .role("button")
                    .label(format!("Close {} session tab (mod+w)", session.title))
                    .h(20.0)
                    .w(18.0)
                    .center()
                    .radius(p.radius_sm)
                    .fill(Color::TRANSPARENT)
                    .child(
                        text("x")
                            .font(type_::MONO_CAPTION)
                            .color(p.header_text_secondary),
                    )
                    .on_press(move |st: &mut State, tx: &mut Tx| {
                        close_by_id(st, tx, &id);
                    }),
                &p,
            ));
    }

    cell.accepts_payload(|_: &State, p: &DragPayload| p.is::<TabDrag>())
        .on_payload_hover(move |st: &mut State, hover, _tx| {
            if hover.entered() {
                st.tabs.drop_hover = Some(i);
            } else if matches!(hover.phase(), PayloadHoverPhase::Leave)
                && st.tabs.drop_hover == Some(i)
            {
                st.tabs.drop_hover = None;
            }
        })
        .on_payload_drop_as(move |st: &mut State, drag: &TabDrag, _point, tx| {
            reorder_drop(st, tx, drag, i);
        })
}

/// Builds the `+` creation menu or the overflow menu, when open.
pub fn overlay(s: &State, p: &PaintTokens) -> Option<El> {
    if s.tabs.new_menu {
        return Some(new_menu(s, p));
    }
    if s.tabs.overflow_menu {
        return Some(overflow_menu(s, p));
    }
    None
}

fn new_menu(s: &State, p: &PaintTokens) -> El {
    let mut menu = col()
        .key("tabs-new-menu")
        .role("menu")
        .label("New session menu")
        .modal(true, |st: &mut State| st.tabs.close_menus())
        .w(240.0)
        .padding(space::S2)
        .gap(2.0)
        .radius(p.radius_md)
        .fill(p.overlay_bg)
        .border(1.0, p.card_border);

    for (key, label, kind) in [
        (
            "tabs-new-branch",
            "New branch lane",
            SessionKind::BranchLane,
        ),
        ("tabs-new-stack", "New dependent stack", SessionKind::Stack),
        (
            "tabs-new-pr",
            "Review PR in session",
            SessionKind::PullRequest,
        ),
        ("tabs-new-jj", "New jj change", SessionKind::JjChange),
        (
            "tabs-new-agent",
            "New agent task",
            SessionKind::WorktreeTask,
        ),
    ] {
        menu = menu.child(theme::focus_ring(
            row()
                .key(key)
                .role("menuitem")
                .label(label)
                .h(28.0)
                .w_full()
                .px(space::S2)
                .gap(space::S2)
                .center_y()
                .radius(p.radius_sm)
                .child(
                    text(kind_icon(kind))
                        .font(type_::MONO_CAPTION)
                        .color(p.accent),
                )
                .child(text(label).font(type_::BODY).color(p.text))
                .on_press(move |st: &mut State, tx: &mut Tx| {
                    if kind == SessionKind::PullRequest {
                        crate::pr_review::open_in_session(st, tx);
                    } else {
                        create_session(st, tx, kind);
                    }
                }),
            p,
        ));
    }
    if let Some(error) = &s.tabs.duplicate_error {
        menu = menu.child(
            text(error.as_str())
                .key("tabs-duplicate-error")
                .font(type_::MONO_CAPTION)
                .color(p.danger),
        );
    }

    el().key("tabs-menu-scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(Color::TRANSPARENT)
        .on_press(close_menus)
        .child(menu.pin(Some(8.0), Some(TAB_STRIP_HEIGHT + 4.0), None, None))
}

fn overflow_menu(s: &State, p: &PaintTokens) -> El {
    let count = s.sessions.len();
    let viewport = col()
        .key("tabs-overflow-viewport")
        .role("listbox")
        .label("All session tabs")
        .w(300.0)
        .h(240.0)
        .scroll(ScrollSpec::default())
        .child(
            col()
                .key("tabs-overflow-rows")
                .w_full()
                .gap(2.0)
                .growth(GrowthSpec::default())
                .virtual_rows(
                    count,
                    OVERFLOW_ROW_HEIGHT,
                    |s: &State, i| {
                        Cow::Owned(format!(
                            "tabs-overflow-row-{}",
                            s.sessions.sessions()[i].id.as_str()
                        ))
                    },
                    |s: &State, i| render_overflow_row(s, i),
                ),
        );
    let menu = col()
        .key("tabs-overflow-menu")
        .role("dialog")
        .label("All session tabs")
        .modal(true, |st: &mut State| st.tabs.close_menus())
        .w(320.0)
        .padding(space::S2)
        .gap(space::S2)
        .radius(p.radius_md)
        .fill(p.overlay_bg)
        .border(1.0, p.card_border)
        .child(
            text(format!("{count} session tabs"))
                .key("tabs-overflow-count")
                .font(type_::SECTION)
                .color(p.text_secondary),
        )
        .child(viewport);

    el().key("tabs-overflow-scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(p.scrim)
        .on_press(close_menus)
        .child(menu.pin(Some(8.0), Some(TAB_STRIP_HEIGHT + 4.0), None, None))
}

fn render_overflow_row(s: &State, i: usize) -> El {
    let p = s.theme.paint();
    let Some(session) = s.sessions.sessions().get(i).cloned() else {
        return row().h(OVERFLOW_ROW_HEIGHT);
    };
    let id = session.id.clone();
    let active = s.sessions.active_id() == Some(&id);
    let state = s.tabs.states.get(&id).cloned().unwrap_or_default();
    let badges = badge_summary(&session, &state);
    theme::focus_ring(
        row()
            .key(format!("tabs-overflow-row-{}", id.as_str()))
            .role("option")
            .label(format!(
                "{} tab {}",
                session.title,
                badges.accessible_summary()
            ))
            .checked(active)
            .h(OVERFLOW_ROW_HEIGHT)
            .w_full()
            .px(space::S2)
            .gap(space::S2)
            .items_center()
            .radius(p.radius_sm)
            .fill(if active {
                p.accent_selection_bg
            } else {
                Color::TRANSPARENT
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
                text(badges.kind_icon)
                    .font(type_::MONO_CAPTION)
                    .color(p.accent),
            )
            .child(
                text(session.title.as_str())
                    .font(type_::LABEL)
                    .color(p.text)
                    .truncate_fade(),
            )
            .child(el().grow(1.0).min_w(0.0))
            .child(
                text(format!("{}:{}", badges.repo, badges.vcs))
                    .font(type_::MONO_CAPTION)
                    .color(p.text_secondary),
            )
            .on_press(move |st: &mut State, tx: &mut Tx| {
                activate(st, tx, &id);
            }),
        &p,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::CommandRegistry;
    use crate::diff_view::LineAnchor;
    use crate::shell::default_commands;
    use hallmark_core::ForgeKind;
    use rune::KeyPlatform;

    fn state_with(count: usize) -> State {
        let mut s = State::new(20);
        seed_demo_sessions(&mut s, count);
        s
    }

    fn noop_tx() -> Tx {
        Tx::default()
    }

    #[test]
    fn tab_commands_are_conflict_free_on_all_platforms() {
        let mut all = default_commands();
        all.extend(crate::theme::commands());
        let registry = CommandRegistry::new(all).expect("built-in and theme commands");
        for platform in [KeyPlatform::Linux, KeyPlatform::Mac, KeyPlatform::Windows] {
            assert!(
                registry.conflicts(platform).is_empty(),
                "{platform:?}: {:?}",
                registry.conflicts(platform)
            );
        }
        for command in commands() {
            assert_eq!(registry.get(command.id).unwrap().category, "Session");
            assert!(registry.keymap().binding(command.id).is_some());
        }
        assert_eq!(
            registry.get("tabs.next").unwrap().chord.to_string(),
            "mod+tab"
        );
        assert_eq!(
            registry.get("tabs.switch_1").unwrap().chord.to_string(),
            "mod+alt+1"
        );
    }

    #[test]
    fn badge_summary_includes_all_status_families() {
        let mut session = Session::new(
            SessionKind::PullRequest,
            "#42 Fix tabs",
            RepoId::new("/repos/hallmark"),
            1_700_000_000,
        );
        session.id = SessionId::new("pr-42");
        session.pr_number = Some(42);
        session.forge = Some(ForgeKind::GitHub);
        session.badges.dirty_worktree = true;
        session.badges.conflicted = true;
        session.badges.ci_failed = true;
        session.badges.ahead = 3;
        session.badges.behind = 2;
        session.badges.approvals = 1;
        session.badges.isolated = true;
        session.badges.unread = 4;
        let mut tab = TabState {
            changed_count: 5,
            risk_flags: 2,
            agent_state: AgentRunState::Running,
            ..TabState::default()
        };
        let badges = badge_summary(&session, &tab);
        let keys: Vec<&str> = badges.badges.iter().map(|b| b.key).collect();
        for expected in [
            "changed",
            "risk",
            "ci",
            "ahead_behind",
            "approvals",
            "agent",
            "isolated",
            "comments",
        ] {
            assert!(keys.contains(&expected), "missing {expected} in {keys:?}");
        }
        assert_eq!(badges.kind_icon, "#");
        assert_eq!(badges.repo, "hallmark");
        assert_eq!(badges.vcs, "git");
        assert!(badges.accessible_summary().contains("CI failed"));

        tab.agent_state = AgentRunState::Failed;
        let failed = badge_summary(&session, &tab);
        assert_eq!(
            failed
                .badges
                .iter()
                .find(|b| b.key == "agent")
                .unwrap()
                .text,
            "fail"
        );
        let mut agent_session = Session::new(
            SessionKind::WorktreeTask,
            "Agent task",
            RepoId::new("workspace"),
            0,
        );
        agent_session.agent = Some("claude".to_owned());
        agent_session.badges.ci_running = true;
        let agent_badges = badge_summary(&agent_session, &TabState::default());
        let ci = agent_badges.badges.iter().find(|b| b.key == "ci").unwrap();
        assert_eq!(ci.text, "CI~");
    }

    #[test]
    fn tab_state_survives_switching() {
        let mut s = state_with(3);
        let mut tx = noop_tx();
        let first = s.sessions.sessions()[0].id.clone();
        let second = s.sessions.sessions()[1].id.clone();
        assert_eq!(s.sessions.active_id(), Some(&first));

        // Mutate the active tab's selection, hunk, anchor, filter and review marks.
        s.changes.selected = 4;
        s.changes.active_section = crate::changes::ChangeSection::Staged;
        s.selected_hunk = 2;
        s.diff_view.select_hunk(2);
        let anchor = LineAnchor {
            path: "src/main.rs".to_owned(),
            side: crate::diff_view::DiffSide::New,
            old_line: None,
            new_line: Some(12),
            hunk_index: 2,
            line_index: 3,
        };
        s.diff_view.select_anchor(anchor.clone());
        s.history.message_query = rune::TextEdit::new("fix tab");
        s.pre_push.reviewed.insert(("src/main.rs".to_owned(), 2));
        s.view = ViewId::Review;

        activate(&mut s, &mut tx, &second);
        assert_eq!(s.sessions.active_id(), Some(&second));
        assert_eq!(s.changes.selected, 0);
        assert_eq!(s.view, ViewId::Changes);

        activate(&mut s, &mut tx, &first);
        assert_eq!(s.sessions.active_id(), Some(&first));
        assert_eq!(s.changes.selected, 4);
        assert_eq!(
            s.changes.active_section,
            crate::changes::ChangeSection::Staged
        );
        assert_eq!(s.selected_hunk, 2);
        assert_eq!(s.diff_view.selected_anchor(), Some(&anchor));
        assert_eq!(s.history.message_query.text.as_str(), "fix tab");
        assert!(s.pre_push.reviewed.contains(&("src/main.rs".to_owned(), 2)));
        assert_eq!(s.view, ViewId::Review);
        assert_eq!(s.tabs.states[&first].filter, "fix tab");
    }

    #[test]
    fn create_switch_close_pin_and_reorder_transitions() {
        let mut s = state_with(3);
        let mut tx = noop_tx();
        // First demo tab is pinned; closing it is rejected and work is preserved.
        let pinned = s.sessions.sessions()[0].id.clone();
        close_by_id(&mut s, &mut tx, &pinned);
        assert_eq!(s.sessions.len(), 3);
        assert!(s.status.contains("pinned"));

        let second = s.sessions.sessions()[1].id.clone();
        activate(&mut s, &mut tx, &second);
        assert_eq!(s.sessions.active_id(), Some(&second));
        activate_next(&mut s, &mut tx);
        assert_eq!(s.sessions.active_id(), Some(&s.sessions.sessions()[2].id));
        activate_previous(&mut s, &mut tx);
        assert_eq!(s.sessions.active_id(), Some(&second));

        toggle_pin_active(&mut s, &mut tx);
        assert!(s.sessions.find(&second).unwrap().pinned);
        move_active(&mut s, &mut tx, -1);
        assert_eq!(s.sessions.index_of(&second), Some(1));
        toggle_pin_active(&mut s, &mut tx);
        // The pinned first tab keeps its slot, so moving left stops at index 1.
        move_active(&mut s, &mut tx, -1);
        assert_eq!(s.sessions.index_of(&second), Some(1));

        create_session(&mut s, &mut tx, SessionKind::BranchLane);
        assert_eq!(s.sessions.len(), 4);
        let created = s.sessions.active_id().cloned().unwrap();
        close_by_id(&mut s, &mut tx, &created);
        assert_eq!(s.sessions.len(), 3);
        assert!(!s.tabs.states.contains_key(&created));
        assert!(s.status.contains("work preserved"));
    }

    #[test]
    fn duplicate_guard_rejects_same_id_pr_and_title() {
        let mut registry = SessionRegistry::new();
        let mut a = Session::new(SessionKind::PullRequest, "#7 Fix", RepoId::new("repo"), 0);
        a.id = SessionId::new("pr-7");
        a.pr_number = Some(7);
        registry.add(a.clone()).expect("add");
        assert_eq!(duplicate_guard(&registry, &a), Some(SessionId::new("pr-7")));

        let mut other_id = a.clone();
        other_id.id = SessionId::new("pr-7-copy");
        assert_eq!(
            duplicate_guard(&registry, &other_id),
            Some(SessionId::new("pr-7"))
        );

        let mut other_title = a.clone();
        other_title.id = SessionId::new("pr-8");
        other_title.title = "#8 Fix".to_owned();
        other_title.pr_number = Some(8);
        assert_eq!(duplicate_guard(&registry, &other_title), None);

        let mut s = State::new(0);
        let mut tx = noop_tx();
        s.sessions.add(a.clone()).expect("seed session");
        let mut duplicate = a.clone();
        duplicate.id = SessionId::new("pr-7-copy");
        assert!(open_session(&mut s, &mut tx, duplicate).is_err());
        assert_eq!(s.sessions.len(), 1);
        assert!(s.tabs.duplicate_error.is_some());
    }

    #[test]
    fn headless_frame_renders_strip_badges_and_virtualizes_many_tabs() {
        let mut s = state_with(36);
        s.tabs.strip_scroll = 12.0;
        let rt = crate::headless_runtime(s);
        let tree = rt.accessibility_json().to_string();
        assert!(tree.contains("session-tab-strip"), "tree: {tree}");
        assert!(tree.contains("session-tabs-viewport"), "tree: {tree}");
        assert!(tree.contains("tabs-overflow-button"), "tree: {tree}");
        assert!(tree.contains("tabs-new-button"), "tree: {tree}");
        assert!(tree.contains("\"tab-list\""), "tree: {tree}");
        assert!(tree.contains("session-tab-demo-00"), "tree: {tree}");
        let elements = rt.elements();
        let texts: Vec<&str> = elements.iter().filter_map(|e| e.text.as_deref()).collect();
        assert!(
            texts.contains(&"CIx"),
            "legacy CI badge text missing: {texts:?}"
        );
        assert!(
            texts.contains(&"[X]2m30s"),
            "rich CI badge cue missing: {texts:?}"
        );
        assert!(
            texts.contains(&"[F]2"),
            "agent findings badge cue missing: {texts:?}"
        );

        let mounted: Vec<String> = rt
            .elements()
            .into_iter()
            .filter_map(|e| e.key)
            .filter(|k| k.starts_with("session-tab-demo-"))
            .collect();
        assert!(
            mounted.len() < 20,
            "virtual_cols should mount a bounded window, got {} ({mounted:?})",
            mounted.len()
        );

        // Overflow menu also virtualizes its 36 rows.
        let mut overflow = state_with(36);
        overflow.tabs.overflow_menu = true;
        let rt = crate::headless_runtime(overflow);
        let mounted: Vec<String> = rt
            .elements()
            .into_iter()
            .filter_map(|e| e.key)
            .filter(|k| k.starts_with("tabs-overflow-row-"))
            .collect();
        assert!(
            mounted.len() < 30,
            "overflow menu should virtualize rows, got {} ({mounted:?})",
            mounted.len()
        );
    }

    #[test]
    fn rich_badges_expose_cues_jumps_and_capability_skip_reasons() {
        use crate::badge_cues::{SKIP_NO_CI_LOGS, SKIP_NO_REVIEW_THREADS};

        let s = state_with(6);
        let pr = s
            .sessions
            .find(&SessionId::new("demo-01"))
            .expect("pr session");
        let badges = badge_summary(pr, &s.tabs.states[&pr.id]);
        let by_key: BTreeMap<&str, &TabBadge> = badges.badges.iter().map(|b| (b.key, b)).collect();
        let ci = by_key["ci_report"];
        assert_eq!(ci.text, "[X]2m30s");
        assert!(ci.label.contains("2 required blocking"));
        assert!(ci.label.contains("1 optional"));
        assert!(ci.label.contains("duration 2m30s"));
        assert_eq!(
            ci.jump,
            Some(BadgeJump::CheckLog {
                check_id: "7001".to_owned(),
                name: "unit (Linux)".to_owned(),
                url: Some("https://forge.invalid/runs/7001".to_owned()),
            })
        );
        assert_eq!(by_key["review_state"].text, "[?]REV");
        assert_eq!(by_key["approvals_needed"].text, "[?]A1");
        assert_eq!(
            by_key["approvals_needed"].jump,
            Some(BadgeJump::ReviewThread {
                thread_id: "thread-42".to_owned(),
                path: Some("src/tabs.rs".to_owned()),
                line: Some(42),
            })
        );
        assert_eq!(by_key["since_last_review"].text, "[R]+3");
        assert!(
            by_key["since_last_review"]
                .label
                .contains("since my last review")
        );

        let agent = s
            .sessions
            .find(&SessionId::new("demo-04"))
            .expect("agent session");
        let agent_badges = badge_summary(agent, &s.tabs.states[&agent.id]);
        let findings = agent_badges
            .badges
            .iter()
            .find(|b| b.key == "agent_findings")
            .expect("agent findings badge");
        assert_eq!(findings.text, "[F]2");
        assert_eq!(
            findings.jump,
            Some(BadgeJump::AgentFinding {
                finding_id: "finding-1".to_owned(),
                path: "src/tabs.rs".to_owned(),
                hunk_index: 0,
                line: Some(42),
            })
        );

        // Gitea-family forge lacks ci_logs and review_threads: skip reasons are explicit.
        let gitea = s
            .sessions
            .find(&SessionId::new("demo-02"))
            .expect("gitea session");
        let gitea_badges = badge_summary(gitea, &s.tabs.states[&gitea.id]);
        let gitea_ci = gitea_badges
            .badges
            .iter()
            .find(|b| b.key == "ci_report")
            .expect("ci badge");
        let gitea_review = gitea_badges
            .badges
            .iter()
            .find(|b| b.key == "review_state")
            .expect("review badge");
        assert_eq!(gitea_ci.skip_reason, Some(SKIP_NO_CI_LOGS));
        assert!(gitea_ci.label.contains(SKIP_NO_CI_LOGS));
        assert_eq!(
            gitea_ci.jump,
            Some(BadgeJump::FileHunk {
                path: "src/tabs.rs".to_owned(),
                hunk_index: 0,
                line: Some(42),
            })
        );
        assert_eq!(gitea_review.skip_reason, Some(SKIP_NO_REVIEW_THREADS));
        assert_eq!(gitea_review.text, "[!]CHG");
        assert_eq!(
            gitea_review.jump,
            Some(BadgeJump::FileHunk {
                path: "src/tabs.rs".to_owned(),
                hunk_index: 0,
                line: Some(42),
            })
        );
        assert!(gitea_badges.accessible_summary().contains(SKIP_NO_CI_LOGS));
        assert!(
            gitea_badges
                .accessible_summary()
                .contains(SKIP_NO_REVIEW_THREADS)
        );
    }

    #[test]
    fn badge_clicks_jump_to_check_log_thread_finding_and_review_range() {
        let mut s = State::new(20);
        let mut tx = noop_tx();
        let id = SessionId::new("demo-01");
        s.tabs.state_mut(&id).capabilities = CapabilitySet::forge(ForgeCapabilities::github());

        let check_log = TabBadge {
            key: "ci_report",
            text: "[X]2m30s".to_owned(),
            tone: BadgeTone::Danger,
            label: "CI failed".to_owned(),
            jump: Some(BadgeJump::CheckLog {
                check_id: "7001".to_owned(),
                name: "unit (Linux)".to_owned(),
                url: None,
            }),
            skip_reason: None,
        };
        jump_to_badge(&mut s, &mut tx, &id, &check_log);
        assert!(s.status.contains("Check log: unit (Linux) [7001]"));

        let thread = TabBadge {
            key: "review_state",
            text: "[?]REV".to_owned(),
            tone: BadgeTone::Accent,
            label: "review requested".to_owned(),
            jump: Some(BadgeJump::ReviewThread {
                thread_id: "thread-42".to_owned(),
                path: Some("synthetic/diff.rs".to_owned()),
                line: None,
            }),
            skip_reason: None,
        };
        jump_to_badge(&mut s, &mut tx, &id, &thread);
        assert!(s.status.contains("Review thread thread-42"));
        assert!(s.diff_view.selected_anchor().is_some());

        let finding = TabBadge {
            key: "agent_findings",
            text: "[F]2".to_owned(),
            tone: BadgeTone::Warn,
            label: "2 open agent finding(s)".to_owned(),
            jump: Some(BadgeJump::AgentFinding {
                finding_id: "finding-1".to_owned(),
                path: "synthetic/diff.rs".to_owned(),
                hunk_index: 0,
                line: None,
            }),
            skip_reason: None,
        };
        jump_to_badge(&mut s, &mut tx, &id, &finding);
        assert!(s.agent_review.panel_open);
        assert_eq!(
            s.agent_review.selected_finding.as_deref(),
            Some("finding-1")
        );
        assert!(s.status.contains("Agent finding finding-1"));

        let since = TabBadge {
            key: "since_last_review",
            text: "[R]+3".to_owned(),
            tone: BadgeTone::Accent,
            label: "3 new commits since my last review".to_owned(),
            jump: Some(BadgeJump::SinceLastReview {
                from: "aaa1111".to_owned(),
                to: "bbb2222".to_owned(),
                commits: 3,
                path: Some("synthetic/diff.rs".to_owned()),
            }),
            skip_reason: None,
        };
        jump_to_badge(&mut s, &mut tx, &id, &since);
        assert!(s.status.contains("3 new commit(s) since my last review"));

        let skipped = TabBadge {
            key: "ci_report",
            text: "[X]CI".to_owned(),
            tone: BadgeTone::Danger,
            label: "CI failed".to_owned(),
            jump: None,
            skip_reason: Some(crate::badge_cues::SKIP_NO_CI_LOGS),
        };
        jump_to_badge(&mut s, &mut tx, &id, &skipped);
        assert!(s.status.contains(crate::badge_cues::SKIP_NO_CI_LOGS));
    }

    #[test]
    fn headless_frame_preserves_non_color_badge_cues_in_high_contrast() {
        use crate::theme::{ThemeMode, ThemeState};

        let mut s = state_with(6);
        s.theme = ThemeState::new();
        s.theme.set_mode(ThemeMode::HighContrast);
        assert!(s.theme.tokens().is_high_contrast());
        let rt = crate::headless_runtime(s);
        let elements = rt.elements();
        let texts: Vec<&str> = elements.iter().filter_map(|e| e.text.as_deref()).collect();
        let labels: Vec<&str> = elements.iter().filter_map(|e| e.label.as_deref()).collect();
        for cue in ["[X]2m30s", "[?]REV", "[?]A1", "[R]+3", "[F]2", "[!]CHG"] {
            assert!(
                texts.contains(&cue),
                "missing high-contrast cue {cue} in {texts:?}"
            );
        }
        assert!(labels.iter().any(|l| l.contains("check log unavailable")));
        assert!(
            labels
                .iter()
                .any(|l| l.contains("review thread unavailable"))
        );
        assert!(
            elements
                .iter()
                .any(|e| e.key.as_deref() == Some("session-tab-badge-demo-01-ci_report"))
        );
        assert!(
            elements
                .iter()
                .any(|e| e.key.as_deref() == Some("session-tab-badge-demo-04-agent_findings"))
        );
    }

    #[test]
    fn per_session_pre_push_review_and_badges_survive_switching() {
        use hallmark_review::risk::{Anchor, FlagKind, RiskFlag, Severity};
        use hallmark_review::verify::Verification;

        let mut s = state_with(2);
        let mut tx = noop_tx();
        let first = s.sessions.sessions()[0].id.clone();
        let second = s.sessions.sessions()[1].id.clone();

        s.pre_push.reviewed.insert(("src/lib.rs".to_owned(), 1));
        s.pre_push.drawer_open = true;
        s.pre_push.risk_report.flags.push(RiskFlag {
            id: "risk.deleted_test:tests/a.rs:1:0:0".into(),
            rule: "risk.deleted_test".into(),
            kind: FlagKind::DeletedTest,
            severity: Severity::High,
            message: "Test file deleted".into(),
            detail: None,
            anchors: vec![Anchor::new("tests/a.rs", Some(1), None)],
            suppression: None,
        });
        s.pre_push.verify_store.record(Verification {
            id: "verify-1".into(),
            target: VerifyTarget::from_diff(&s.pre_push.diff),
            root: ".".into(),
            results: vec![],
            status: VerificationStatus::Passed,
            started_at: 0,
            finished_at: 0,
            stale: false,
        });
        sync_badges(&mut s);

        let first_badges = badge_summary(s.sessions.find(&first).unwrap(), &s.tabs.states[&first]);
        let expected_risk = format!(
            "!{}",
            1 + usize::from(s.sessions.find(&first).unwrap().badges.conflicted)
        );
        assert!(
            first_badges
                .badges
                .iter()
                .any(|b| b.key == "risk" && b.text == expected_risk)
        );
        assert!(
            first_badges
                .badges
                .iter()
                .any(|b| b.key == "verify" && b.text == "Vok")
        );
        assert!(
            first_badges
                .accessible_summary()
                .contains("verification passed")
        );

        activate(&mut s, &mut tx, &second);
        assert!(!s.pre_push.drawer_open);
        assert!(s.pre_push.reviewed.is_empty());
        assert!(s.pre_push.risk_report.active().count() == 0);
        assert_eq!(s.tabs.states[&second].verify_badge, VerifyBadge::Passed);

        activate(&mut s, &mut tx, &first);
        assert!(s.pre_push.drawer_open);
        assert!(s.pre_push.reviewed.contains(&("src/lib.rs".to_owned(), 1)));
        // Inactive tabs evict the expensive risk/verification models while their lightweight
        // badge projections survive in `TabState` (#135).
        assert!(s.pre_push.diff.is_empty());
        assert_eq!(s.pre_push.risk_report.active().count(), 0);
        assert_eq!(s.tabs.states[&first].risk_flags, 1);
        assert_eq!(s.tabs.states[&first].verify_badge, VerifyBadge::Passed);
    }

    #[test]
    fn verify_badge_reflects_stale_and_failed_results() {
        use hallmark_review::verify::Verification;

        let mut review = crate::pre_push::PrePushState::new();
        assert_eq!(VerifyBadge::from_review(&review), VerifyBadge::NotRun);
        review.verify_store.record(Verification {
            id: "verify-1".into(),
            target: VerifyTarget::from_diff(&review.diff),
            root: ".".into(),
            results: vec![],
            status: VerificationStatus::Failed,
            started_at: 0,
            finished_at: 0,
            stale: false,
        });
        assert_eq!(VerifyBadge::from_review(&review), VerifyBadge::Failed);
        review.diff.truncated = true;
        review
            .verify_store
            .sync_target(&VerifyTarget::from_diff(&review.diff));
        assert_eq!(VerifyBadge::from_review(&review), VerifyBadge::Stale);
    }

    #[test]
    fn repository_groups_switch_with_keyboard_and_cycle_target() {
        let mut s = State::new(20);
        let mut tx = noop_tx();
        seed_demo_groups(&mut s, 3, 2);
        assert_eq!(s.tabs.groups.order.len(), 3);
        assert_eq!(s.tabs.groups.active.as_deref(), Some("/repos/alpha"));
        assert_eq!(
            s.tabs.groups.groups["/repos/alpha"]
                .target_branch
                .as_deref(),
            Some("origin/main")
        );
        assert_eq!(s.tabs.groups.groups["/repos/beta"].upstream_commits, 4);
        assert_eq!(
            s.tabs.groups.groups["/repos/beta"].upstream_label(),
            "4 upstream"
        );

        let first_group = s.sessions.active_id().cloned();
        crate::shell::execute(&mut s, &mut tx, "tabs.group_next");
        assert_eq!(s.tabs.groups.active.as_deref(), Some("/repos/beta"));
        assert_ne!(s.sessions.active_id(), first_group.as_ref());
        assert!(s.sessions.active().unwrap().repo_id.as_str() == "/repos/beta");

        crate::shell::execute(&mut s, &mut tx, "tabs.group_target");
        assert_eq!(
            s.tabs.groups.groups["/repos/beta"].target_branch.as_deref(),
            None
        );
        crate::shell::execute(&mut s, &mut tx, "tabs.group_target");
        assert_eq!(
            s.tabs.groups.groups["/repos/beta"].target_branch.as_deref(),
            Some("origin/develop")
        );

        crate::shell::execute(&mut s, &mut tx, "tabs.group_switch_3");
        assert_eq!(s.tabs.groups.active.as_deref(), Some("/repos/gamma"));
        crate::shell::execute(&mut s, &mut tx, "tabs.group_previous");
        assert_eq!(s.tabs.groups.active.as_deref(), Some("/repos/beta"));
    }

    #[test]
    fn group_bar_and_group_commands_render_in_headless_frame() {
        let mut s = State::new(20);
        seed_demo_groups(&mut s, 3, 2);
        let rt = crate::headless_runtime(s);
        let tree = rt.accessibility_json().to_string();
        for needle in [
            "tab-group-bar",
            "tab-group-_repos_alpha",
            "tab-group-_repos_beta",
            "tab-group-_repos_gamma",
            "Repository group alpha: target origin/main, 2 upstream",
            "Repository group beta: target origin/develop, 4 upstream",
            "origin/trunk",
            "6 upstream",
        ] {
            assert!(tree.contains(needle), "missing {needle} in {tree}");
        }
        let registry = CommandRegistry::new(default_commands()).expect("commands");
        for id in [
            "tabs.group_next",
            "tabs.group_previous",
            "tabs.group_target",
            "tabs.group_switch_1",
            "tabs.group_switch_4",
        ] {
            assert!(registry.get(id).is_some(), "missing command {id}");
        }
    }

    fn large_outgoing_snapshot() -> crate::changes::RepoSnapshot {
        use hallmark_core::{Diff, DiffLine, FileDiff, FileStatus, Hunk, LineKind, LineRange};
        use hallmark_review::risk::RiskReport;
        use hallmark_review::verify::VerificationStore;

        let lines = (0..2_000)
            .map(|i| DiffLine::new(LineKind::Added, format!("+ added line {i}")))
            .collect();
        let hunk = Hunk {
            old_range: LineRange::new(1, 0),
            new_range: LineRange::new(1, 2_000),
            header: Some("@@ -0,0 +1,2000 @@".to_owned()),
            lines,
        };
        let file = FileDiff {
            path: "src/huge.rs".to_owned(),
            status: FileStatus::Modified,
            old_mode: None,
            new_mode: None,
            rename: None,
            binary: None,
            hunks: vec![hunk],
            mode_change_only: false,
        };
        crate::changes::RepoSnapshot {
            status: hallmark_git::status::Status::default(),
            staged_diff: Diff::default(),
            unstaged_diff: Diff::default(),
            sync: None,
            outgoing_commits: Vec::new(),
            outgoing_diff: Diff {
                files: vec![file],
                truncated: false,
            },
            risk_report: RiskReport::default(),
            working_risk_report: RiskReport::default(),
            repo_state: hallmark_review::risk::RepoState::default(),
            verify_config: None,
            verify_store: VerificationStore::default(),
        }
    }

    #[test]
    fn inactive_tabs_evict_expensive_diffs_with_36_tabs() {
        use hallmark_review::risk::{Anchor, FlagKind, RiskFlag, Severity};
        use hallmark_review::verify::{Verification, VerificationStatus};

        let mut s = state_with(36);
        let mut tx = noop_tx();
        let ids: Vec<SessionId> = s
            .sessions
            .sessions()
            .iter()
            .map(|sess| sess.id.clone())
            .collect();
        let first = ids[0].clone();

        s.pre_push.apply_snapshot(&large_outgoing_snapshot());
        s.pre_push.reviewed.insert(("src/huge.rs".to_owned(), 0));
        for i in 0..2 {
            s.pre_push.risk_report.flags.push(RiskFlag {
                id: format!("risk.deleted_test:src/file-{i}.rs:1:0:0"),
                rule: "risk.deleted_test".into(),
                kind: FlagKind::DeletedTest,
                severity: Severity::High,
                message: "Test file deleted".into(),
                detail: None,
                anchors: vec![Anchor::new(format!("src/file-{i}.rs"), Some(1), None)],
                suppression: None,
            });
        }
        s.pre_push.verify_store.record(Verification {
            id: "verify-36".into(),
            target: VerifyTarget::from_diff(&s.pre_push.diff),
            root: ".".into(),
            results: vec![],
            status: VerificationStatus::Passed,
            started_at: 0,
            finished_at: 0,
            stale: false,
        });
        sync_badges(&mut s);
        assert_eq!(s.tabs.states[&first].verify_badge, VerifyBadge::Passed);
        assert_eq!(s.tabs.states[&first].risk_flags, 2);
        assert!(
            s.pre_push.cached_diff_bytes() > 100_000,
            "fixture diff must be expensive enough to matter"
        );

        for id in ids.iter().cycle().take(72) {
            activate(&mut s, &mut tx, id);
            assert_eq!(
                inactive_diff_cache_bytes(&s),
                0,
                "inactive tabs must not retain diff models"
            );
            assert!(
                s.pre_push_by_session
                    .iter()
                    .filter(|(key, _)| s.sessions.active_id() != Some(*key))
                    .all(|(_, state)| state.diff_evicted),
                "every inactive cache entry must be evicted"
            );
        }
        assert_eq!(s.tabs.states.len(), 36, "lightweight states preserved");
        assert_eq!(s.tabs.states[&first].verify_badge, VerifyBadge::Passed);
        assert_eq!(s.tabs.states[&first].risk_flags, 2);
        assert!(
            s.tabs.states[&first]
                .review_marks
                .contains(&("src/huge.rs".to_owned(), 0))
        );
    }
}

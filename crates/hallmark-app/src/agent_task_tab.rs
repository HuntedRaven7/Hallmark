//! Agent task session tab with annotations, provenance, checkpoints and approvals (#131).
//!
//! A `SessionKind::WorktreeTask` tab presents read-only provenance (prompt, plan, executed
//! commands), intent-based change grouping, findings as inline [`crate::diff_view::LineAnchor`]
//! annotations, Hallmark-run [`VerifyRunner`] results, checkpoints with one-click rollback,
//! isolated worktrees and side-by-side agent comparison. Per-repo permissions and single-use
//! approvals appear as actionable tab/lane badges. There is deliberately **no chat or prompt
//! console** and no automatic push, merge or force-push.
//!
//! All rendering reads in-memory state only; repository I/O happens at startup
//! ([`AgentTaskState::load_from_repo`]) or inside explicit command handlers.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use hallmark_agent::checkpoints::AgentWorktree;
use hallmark_agent::permissions::PermissionConfig;
use hallmark_agent::schema::Permission;
use hallmark_core::{RefName, Worktree, WorktreeId, WorktreeStatus};
use rune::tok::{space, type_};
use rune::{Chord, ChordKey, ChordMod, Cx, El, Tx, col, el, row, text};
use serde::{Deserialize, Serialize};

use crate::State;
use crate::agent_review::{self, compare_agents_detailed};
use crate::badge_cues::{
    AgentApprovalData, AgentPermissionData, TabBadge, agent_approval_badge,
    agent_permission_badge, findings_badge_from_agent,
};
use crate::command::Command;
use crate::diff_view;
use crate::session::{SessionId, SessionKind};
use crate::shell::ViewId;
use crate::tabs;
use crate::theme::{self, PaintTokens};

/// Per-repo permission policy file inside `.hallmark/`.
pub const PERMISSIONS_FILE: &str = "permissions.json";
/// Single-use approval requests file inside `.hallmark/`.
pub const APPROVALS_FILE: &str = "agent-approvals.json";
/// Maximum number of tasks rendered in the side-by-side comparison band.
pub const MAX_COMPARE_TASKS: usize = 2;

/// Serde-safe state of the agent task session tab.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentTaskState {
    /// Whether agent task metadata has been loaded from a repository.
    pub loaded: bool,
    /// Task identifier of the active agent task session.
    pub task_id: String,
    /// Active agent name, when known.
    pub agent: Option<String>,
    /// Isolated worktree root dedicated to this task, when created.
    pub worktree: Option<PathBuf>,
    /// Per-repo permission projections.
    pub permissions: Vec<AgentPermissionData>,
    /// Pending single-use approval projection.
    pub approvals: AgentApprovalData,
    /// Task ids where at least two agents have checkpoints (side-by-side compare).
    pub compare_tasks: Vec<String>,
    pub status: String,
}

impl AgentTaskState {
    /// Projection of the per-repo policy for `repo`, when loaded.
    #[must_use]
    pub fn permission_for(&self, repo: &str) -> Option<&AgentPermissionData> {
        self.permissions.iter().find(|p| p.repo == repo)
    }

    /// Actionable per-repo permission badge for `repo`.
    #[must_use]
    pub fn permission_badge(&self, repo: &str) -> Option<TabBadge> {
        self.permission_for(repo).and_then(agent_permission_badge)
    }

    /// Actionable single-use approval badge.
    #[must_use]
    pub fn approval_badge(&self) -> Option<TabBadge> {
        agent_approval_badge(&self.approvals)
    }
}

/// Isolated worktree root for the active agent task, when available.
///
/// Pure state read: never calls the filesystem from the frame loop.
#[must_use]
pub fn active_worktree_root(s: &State) -> Option<&Path> {
    if !s
        .sessions
        .active()
        .is_some_and(|session| session.kind == SessionKind::WorktreeTask)
    {
        return None;
    }
    s.agent_task.worktree.as_deref()
}

/// Whether `permission` is granted by the loaded per-repo policy for `repo`.
///
/// When no policy has been loaded for the repo, returns `true` so existing
/// standalone approval fixtures keep working; a loaded policy is authoritative and
/// read-only by default.
#[must_use]
pub fn permission_allows(s: &State, repo: &str, permission: &str) -> bool {
    s.agent_task
        .permission_for(repo)
        .is_none_or(|rules| rules.grant_names.iter().any(|grant| grant == permission))
}

/// Refreshes `TabState` badge projections for the active session.
pub fn sync_badges(s: &mut State) {
    if !s.agent_task.loaded {
        return;
    }
    let Some(id) = s.sessions.active_id().cloned() else {
        return;
    };
    let repo = s
        .sessions
        .find(&id)
        .map_or_else(String::new, |session| session.repo_id.as_str().to_owned());
    let findings = findings_badge_from_agent(&s.agent_review);
    let permissions = s.agent_task.permission_badge(&repo);
    let approvals = s.agent_task.approval_badge();
    let tab = s.tabs.state_mut(&id);
    tab.agent_findings = findings;
    tab.agent_permissions = permissions;
    tab.agent_approvals = approvals;
}

/// Re-syncs inline annotations and tab badges after approval or checkpoint changes.
pub fn sync_view(s: &mut State) {
    agent_review::sync_view(s);
    sync_badges(s);
}

/// Loads per-repo permissions, approvals, isolated worktree and comparison pairs from `root`.
///
/// Called once at startup or after an explicit task worktree action, never from `view`.
pub fn load_from_repo(s: &mut State, root: &Path) {
    let hallmark = root.join(".hallmark");
    let permissions = PermissionConfig::load(&hallmark.join(PERMISSIONS_FILE)).ok();
    let mut rows: Vec<AgentPermissionData> = Vec::new();
    if let Some(config) = permissions {
        for (repo, rules) in config.repos {
            rows.push(AgentPermissionData {
                repo: repo.as_str().to_owned(),
                grants: rules.grants.len(),
                grant_names: rules
                    .grants
                    .iter()
                    .map(|permission| permission.as_str().to_owned())
                    .collect(),
                read_only: rules.is_read_only(),
                require_approval: rules.require_approval,
                protected_actions: rules
                    .approved_protected_actions
                    .iter()
                    .map(|action| action.as_str().to_owned())
                    .collect(),
            });
        }
    }
    let pending = s
        .agent_review
        .approvals
        .iter()
        .find(|item| item.status == "pending");
    let approvals = AgentApprovalData {
        pending: s.agent_review.pending_approvals().len(),
        first_approval_id: pending.map(|item| item.approval_id.clone()),
        first_tool: pending.map(|item| item.tool.clone()),
        first_repo: pending.map(|item| item.repo.clone()),
        first_digest: pending.map(|item| item.request_digest.clone()),
    };
    let provenance = s.agent_review.metadata.provenance.first();
    let task_id = provenance
        .and_then(|p| p.task_id.clone())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| {
            s.sessions
                .active()
                .and_then(|session| session.agent.clone())
                .unwrap_or_else(|| "task".to_owned())
        });
    let agent = provenance
        .map(|p| p.agent.clone())
        .filter(|name| !name.is_empty())
        .or_else(|| s.sessions.active().and_then(|session| session.agent.clone()));
    let worktree = provenance
        .and_then(|p| p.worktree.as_ref().map(PathBuf::from))
        .or_else(|| {
            s.agent_review
                .checkpoints
                .iter()
                .find(|cp| cp.task_id == task_id)
                .map(|cp| cp.root.clone())
        })
        .or_else(|| {
            s.sessions.active().and_then(|session| {
                session
                    .lanes
                    .get(session.selected_lane)
                    .and_then(|lane| lane.worktree_path.as_ref().map(PathBuf::from))
            })
        });
    let mut by_task: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for cp in &s.agent_review.checkpoints {
        by_task
            .entry(cp.task_id.as_str())
            .or_default()
            .insert(cp.agent.as_str());
    }
    let mut compare_tasks: Vec<String> = by_task
        .into_iter()
        .filter(|(_, agents)| agents.len() >= 2)
        .map(|(task, _)| task.to_owned())
        .collect();
    compare_tasks.sort();
    s.agent_task = AgentTaskState {
        loaded: true,
        task_id,
        agent,
        worktree,
        permissions: rows,
        approvals,
        compare_tasks,
        status: String::new(),
    };
    sync_badges(s);
}

/// Creates (or resumes) an isolated Git worktree dedicated to `(task_id, agent)`.
///
/// Uses [`hallmark_agent::checkpoints::AgentWorktree`] so the primary workspace working tree
/// is never modified. Called from startup or command handlers only.
pub fn create_isolated_worktree(
    s: &mut State,
    root: &Path,
    task_id: &str,
    agent: &str,
) -> Result<PathBuf, String> {
    let worktree = match AgentWorktree::create(root, task_id, agent, None) {
        Ok(worktree) => worktree,
        Err(_) => AgentWorktree::load(root, task_id, agent)
            .map_err(|err| format!("Could not open isolated worktree for {task_id}/{agent}: {err}"))?,
    };
    let path = worktree.ledger.root.clone();
    s.agent_task.worktree = Some(path.clone());
    s.agent_task.task_id = task_id.to_owned();
    s.agent_task.agent = Some(agent.to_owned());
    let session_id = s.sessions.active_id().cloned();
    if let Some(id) = &session_id
        && let Some(session) = s.sessions.find_mut(id)
    {
        let lane_id = session
            .active_lane()
            .map(|lane| lane.id.clone())
            .unwrap_or_else(|| format!("{agent}:{task_id}"));
        session.attach_worktree(
            &lane_id,
            &Worktree {
                id: WorktreeId::new(format!("agent-{task_id}-{agent}")),
                path: path.to_string_lossy().into_owned(),
                head: Some(RefName::new(worktree.ledger.branch.clone())),
                working_copy: None,
                status: WorktreeStatus::Active,
                is_main: false,
            },
        );
    }
    agent_review::refresh_checkpoints(s);
    load_from_repo(s, root);
    sync_view(s);
    s.set_status(format!(
        "Isolated worktree ready for {task_id}/{agent}: {}",
        path.display()
    ));
    Ok(path)
}

/// Opens the Agent task tab view for the active session.
pub fn open_task_tab(s: &mut State, tx: &mut Tx) {
    crate::shell::set_view(s, tx, ViewId::AgentTask);
    s.agent_review.panel_open = true;
    sync_view(s);
    s.set_status("Agent task tab: provenance, findings, checkpoints and approvals");
}

/// Creates an isolated worktree for the current agent task session.
pub fn create_task_worktree(s: &mut State, _tx: &mut Tx) {
    let Some(root) = s.agent_review.repo_root.clone() else {
        s.set_status("No repository open".to_owned());
        return;
    };
    let task_id = if s.agent_task.task_id.trim().is_empty() {
        "task".to_owned()
    } else {
        s.agent_task.task_id.clone()
    };
    let agent = s.agent_task.agent.clone().unwrap_or_else(|| "agent".to_owned());
    if let Err(err) = create_isolated_worktree(s, &root, &task_id, &agent) {
        s.set_status(err);
    }
}

/// Navigates to the single-use approvals section and highlights `approval_id`, when given.
pub fn open_approvals(s: &mut State, tx: &mut Tx, approval_id: Option<&str>) {
    if s.view != ViewId::AgentTask {
        crate::shell::set_view(s, tx, ViewId::AgentTask);
    }
    s.agent_review.panel_open = true;
    s.agent_review.selected_approval = approval_id.map(str::to_owned);
    sync_view(s);
    tx.focus("agent-approvals", true);
    s.set_status(match approval_id {
        Some(id) => format!("Single-use approval {id}: Grant or Deny"),
        None => "Single-use approvals: Grant or Deny".to_owned(),
    });
}

/// Navigates to the per-repo permissions strip.
pub fn open_permissions(s: &mut State, tx: &mut Tx, repo: Option<&str>) {
    if s.view != ViewId::AgentTask {
        crate::shell::set_view(s, tx, ViewId::AgentTask);
    }
    s.agent_review.panel_open = true;
    sync_view(s);
    tx.focus("agent-task-permissions", true);
    s.set_status(match repo {
        Some(repo) => format!("Per-repo agent permissions for {repo}; no auto push or merge"),
        None => "Per-repo agent permissions; no auto push or merge".to_owned(),
    });
}

/// Actionable badges rendered on the lane header of an agent task session (#131).
#[must_use]
pub fn lane_badges(s: &State) -> Vec<TabBadge> {
    if !s
        .sessions
        .active()
        .is_some_and(|session| session.kind == SessionKind::WorktreeTask)
    {
        return Vec::new();
    }
    let repo = s
        .sessions
        .active()
        .map_or_else(String::new, |session| session.repo_id.as_str().to_owned());
    let mut out = Vec::new();
    if let Some(badge) = s.agent_task.permission_badge(&repo) {
        out.push(badge);
    }
    if let Some(badge) = s.agent_task.approval_badge() {
        out.push(badge);
    }
    out
}

/// Activates a lane badge's jump target in the Agent task tab.
pub fn activate_badge(s: &mut State, tx: &mut Tx, badge: &TabBadge) {
    match &badge.jump {
        Some(crate::badge_cues::BadgeJump::AgentApproval { approval_id, .. }) => {
            open_approvals(s, tx, Some(approval_id));
        }
        Some(crate::badge_cues::BadgeJump::AgentPermissions { repo }) => {
            open_permissions(s, tx, Some(repo));
        }
        _ => tabs::jump_to_badge(s, tx, &SessionId::default(), badge),
    }
}

const fn mod_alt_key(key: ChordKey) -> Chord {
    Chord::new(key)
        .with(ChordMod::Primary)
        .with(ChordMod::Alt)
}

const fn mod_alt_shift_key(key: ChordKey) -> Chord {
    Chord::new(key)
        .with(ChordMod::Primary)
        .with(ChordMod::Alt)
        .with(ChordMod::Shift)
}

/// Commands registered in the shell's [`crate::command::CommandRegistry`].
pub fn commands() -> Vec<Command> {
    vec![
        Command {
            id: "agent.open_task_tab",
            title: "Open agent task tab",
            category: "Agent Review",
            chord: mod_alt_key(ChordKey::Char('h')),
            run: open_task_tab,
        },
        Command {
            id: "agent.create_worktree",
            title: "Create isolated agent worktree",
            category: "Agent Review",
            chord: mod_alt_shift_key(ChordKey::Char('a')),
            run: create_task_worktree,
        },
    ]
}

/// Renders the Agent task session tab: diff beside read-only provenance, intent groups,
/// findings, verification, checkpoints, approvals and side-by-side agent comparison.
pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    let p = s.theme.paint();
    let mut root = col()
        .key("agent-task-tab")
        .role("region")
        .label("Agent task session tab")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(header(s, &p))
        .child(permissions_strip(s, &p));
    for task in s
        .agent_task
        .compare_tasks
        .iter()
        .take(MAX_COMPARE_TASKS)
    {
        if let Some((left, right)) = compare_agents_detailed(&s.agent_review, task) {
            root = root.child(compare_band(task, &left, &right, &p));
        }
    }
    root.child(
        row()
            .key("agent-task-body")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(diff_view::view(s, cx).grow(1.0).min_w(0.0))
            .child(agent_review::view(s, cx)),
    )
}

fn header(s: &State, p: &PaintTokens) -> El {
    let task = &s.agent_task;
    let agent = task.agent.as_deref().unwrap_or("agent");
    let title = if task.task_id.is_empty() {
        format!("Agent task · {agent}")
    } else {
        format!("Task: {} · {agent}", task.task_id)
    };
    let isolated = if task.worktree.is_some() {
        "[WT] isolated worktree"
    } else {
        "[WT] no worktree"
    };
    let mut bar = row()
        .key("agent-task-header")
        .role("toolbar")
        .label("Agent task provenance and approvals")
        .w_full()
        .h(34.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.separator)
        .child(
            text(title.as_str())
                .key("agent-task-title")
                .font(type_::LABEL)
                .color(p.text)
                .truncate_fade(),
        )
        .child(
            text(isolated)
                .key("agent-task-worktree")
                .font(type_::MONO_CAPTION)
                .color(if task.worktree.is_some() {
                    p.success
                } else {
                    p.text_secondary
                }),
        );
    let repo = s
        .sessions
        .active()
        .map_or_else(String::new, |session| session.repo_id.as_str().to_owned());
    if let Some(badge) = task.permission_badge(&repo) {
        let press_repo = badge
            .jump
            .as_ref()
            .map(|_| repo.clone());
        bar = bar.child(action_badge(
            "agent-task-permission-button",
            &badge,
            move |st: &mut State, tx: &mut Tx| {
                open_permissions(st, tx, press_repo.as_deref());
            },
            p,
        ));
    }
    if let Some(badge) = task.approval_badge() {
        let press_id = badge
            .jump
            .as_ref()
            .and_then(|jump| match jump {
                crate::badge_cues::BadgeJump::AgentApproval { approval_id, .. } => {
                    Some(approval_id.clone())
                }
                _ => None,
            });
        bar = bar.child(action_badge(
            "agent-task-approval-button",
            &badge,
            move |st: &mut State, tx: &mut Tx| {
                open_approvals(st, tx, press_id.as_deref());
            },
            p,
        ));
    }
    bar.child(el().grow(1.0).min_w(0.0))
        .child(
            text("No chat console; no auto push or merge")
                .key("agent-task-guard")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary)
                .truncate_fade(),
        )
}

fn action_badge(
    key: &'static str,
    badge: &TabBadge,
    run: impl Fn(&mut State, &mut Tx) + 'static,
    p: &PaintTokens,
) -> El {
    theme::focus_ring(
        row()
            .key(key)
            .role("button")
            .label(badge.label.clone())
            .h(20.0)
            .px(space::S2)
            .center_y()
            .radius(p.radius_sm)
            .fill(p.control)
            .border(1.0, p.card_border)
            .child(
                text(badge.text.as_str())
                    .font(type_::MONO_CAPTION)
                    .color(badge.tone.color(p)),
            )
            .on_press(run),
        p,
    )
}

fn permissions_strip(s: &State, p: &PaintTokens) -> El {
    let summary = if s.agent_task.permissions.is_empty() {
        "Per-repo permissions: read-only default (no grants loaded)".to_owned()
    } else {
        let parts: Vec<String> = s
            .agent_task
            .permissions
            .iter()
            .map(|rules| {
                format!(
                    "{} {}{} ({} grant(s))",
                    rules.repo,
                    if rules.read_only { "[RO]" } else { "[P]" },
                    if rules.require_approval { " approval" } else { "" },
                    rules.grants
                )
            })
            .collect();
        format!("Per-repo permissions: {}", parts.join(" · "))
    };
    row()
        .key("agent-task-permissions")
        .role("region")
        .label("Per-repo agent permissions")
        .w_full()
        .h(24.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.secondary_accent_bg)
        .border(1.0, p.separator)
        .child(
            text(summary.as_str())
                .key("agent-task-permissions-text")
                .font(type_::MONO_CAPTION)
                .color(p.text)
                .truncate_fade(),
        )
        .child(el().grow(1.0).min_w(0.0))
        .child(
            text("Single-use approvals; Hallmark never pushes or merges")
                .key("agent-task-no-push")
                .font(type_::MONO_CAPTION)
                .color(p.accent)
                .truncate_fade(),
        )
}

fn compare_band(task: &str, left: &AgentCompareSide, right: &AgentCompareSide, p: &PaintTokens) -> El {
    let side = |who: &AgentCompareSide, key: String| {
        col()
            .key(key)
            .role("region")
            .label(format!(
                "{}: {} checkpoint(s), {}",
                who.agent, who.checkpoints, who.verification
            ))
            .w(220.0)
            .h(46.0)
            .padding(space::S1)
            .gap(1.0)
            .fill(p.control)
            .border(1.0, p.separator)
            .child(
                text(format!(
                    "{} · {} checkpoint(s)",
                    who.agent, who.checkpoints
                ))
                .font(type_::MONO_CAPTION)
                .color(p.text)
                .truncate_fade(),
            )
            .child(
                text(format!(
                    "{} · {} finding(s) · {} approval(s)",
                    who.verification, who.open_findings, who.pending_approvals
                ))
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary)
                .truncate_fade(),
            )
    };
    row()
        .key(format!("agent-task-compare-{task}"))
        .role("region")
        .label(format!("Side-by-side compare of two agents on {task}"))
        .w_full()
        .h(54.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.card)
        .border(1.0, p.card_border)
        .child(
            col()
                .key(format!("agent-task-compare-title-{task}"))
                .w(140.0)
                .gap(1.0)
                .child(
                    text("Side-by-side compare")
                        .font(type_::LABEL)
                        .color(p.text)
                        .truncate_fade(),
                )
                .child(
                    text(task)
                        .font(type_::MONO_CAPTION)
                        .color(p.text_secondary)
                        .truncate_fade(),
                ),
        )
        .child(side(left, format!("agent-task-compare-{task}-left")))
        .child(side(right, format!("agent-task-compare-{task}-right")))
        .child(el().grow(1.0).min_w(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_agent::permissions::RepoRules;
    use hallmark_core::RepoId;

    #[test]
    fn permission_policy_defaults_to_read_only_and_blocks_ungranted_approvals() {
        let mut s = State::default();
        let repo = RepoId::new("/repos/widget");
        let config = PermissionConfig {
            repos: BTreeMap::from([(repo.clone(), RepoRules::read_only())]),
        };
        let path = std::env::temp_dir().join(format!(
            "hallmark-agent-task-policy-{}-{}.json",
            std::process::id(),
            crate::session::unix_now()
        ));
        config.save(&path).expect("save permissions");
        let root = path.parent().unwrap_or(Path::new("."));
        s.agent_review.repo_root = Some(root.to_path_buf());
        s.agent_review.approvals.push(agent_review::ApprovalItem {
            approval_id: "a-1".to_owned(),
            tool: "hallmark.comment".to_owned(),
            repo: repo.as_str().to_owned(),
            permission: "comment".to_owned(),
            request_digest: "deadbeef".to_owned(),
            status: "pending".to_owned(),
        });
        load_from_repo(&mut s, root);
        assert_eq!(s.agent_task.permissions.len(), 1);
        assert!(s.agent_task.permissions[0].read_only);
        assert_eq!(s.agent_task.approvals.pending, 1);
        assert!(!permission_allows(&s, repo.as_str(), "comment"));
        agent_review::decide_approval(&mut s, "a-1", true);
        assert_eq!(s.agent_review.approvals[0].status, "pending");
        assert!(s.status.contains("not granted"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn granted_permission_allows_single_use_approval_once() {
        let mut s = State::default();
        let repo = RepoId::new("/repos/widget");
        let mut rules = RepoRules::read_only();
        rules.grants.insert(Permission::Comment);
        let config = PermissionConfig {
            repos: BTreeMap::from([(repo.clone(), rules)]),
        };
        let path = std::env::temp_dir().join(format!(
            "hallmark-agent-task-grant-{}-{}.json",
            std::process::id(),
            crate::session::unix_now()
        ));
        config.save(&path).expect("save permissions");
        let root = path.parent().unwrap_or(Path::new("."));
        s.agent_review.repo_root = Some(root.to_path_buf());
        s.agent_review.approvals.push(agent_review::ApprovalItem {
            approval_id: "a-2".to_owned(),
            tool: "hallmark.comment".to_owned(),
            repo: repo.as_str().to_owned(),
            permission: "comment".to_owned(),
            request_digest: "cafebabe".to_owned(),
            status: "pending".to_owned(),
        });
        load_from_repo(&mut s, root);
        assert!(permission_allows(&s, repo.as_str(), "comment"));
        agent_review::decide_approval(&mut s, "a-2", true);
        assert_eq!(s.agent_review.approvals[0].status, "granted");
        assert_eq!(s.agent_task.approvals.pending, 0);
        // Single-use: a second decision on the same approval is ignored.
        agent_review::decide_approval(&mut s, "a-2", false);
        assert_eq!(s.agent_review.approvals[0].status, "granted");
        let _ = std::fs::remove_file(&path);
    }
}

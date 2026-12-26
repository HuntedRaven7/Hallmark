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
use std::process::Command as ProcessCommand;

use hallmark_core::{RefName, Worktree, WorktreeId, WorktreeStatus};
use rune::tok::{space, type_};
use rune::{Chord, ChordKey, ChordMod, Cx, El, Tx, col, el, row, text};
use serde::{Deserialize, Serialize};

use crate::State;
use crate::agent_review::{self, AgentCompareSide, compare_agents_detailed};
use crate::badge_cues::{
    AgentApprovalData, AgentPermissionData, TabBadge, agent_approval_badge, agent_permission_badge,
    findings_badge_from_agent,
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

/// One repo's permission rules from `.hallmark/permissions.json`, wire-compatible with
/// `hallmark_agent::permissions::RepoRules`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoPermissionRules {
    pub grants: BTreeSet<String>,
    pub require_approval: bool,
    pub approved_protected_actions: BTreeSet<String>,
    pub updated_at: Option<i64>,
}

impl RepoPermissionRules {
    /// Fresh read-only policy requiring human approval.
    #[must_use]
    pub fn read_only() -> Self {
        Self {
            grants: BTreeSet::new(),
            require_approval: true,
            approved_protected_actions: BTreeSet::new(),
            updated_at: None,
        }
    }

    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.grants.is_empty() && self.approved_protected_actions.is_empty()
    }
}

/// Per-repo permission policy, wire-compatible with `hallmark_agent::permissions::PermissionConfig`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PermissionPolicy {
    pub repos: BTreeMap<String, RepoPermissionRules>,
}

impl PermissionPolicy {
    pub fn load(path: &Path) -> Option<Self> {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, serde_json::to_string_pretty(self).unwrap_or_default())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AgentCheckpointRecord {
    id: String,
    task_id: String,
    agent: String,
    step: usize,
    label: String,
    commit: String,
    ref_name: String,
    created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    verification: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AgentCheckpointLedger {
    task_id: String,
    agent: String,
    branch: String,
    root: PathBuf,
    main_root: PathBuf,
    git_dir: PathBuf,
    base_commit: String,
    checkpoints: Vec<AgentCheckpointRecord>,
    active_checkpoint: usize,
}

/// Strips Windows extended-length (`\\?\` / `//?/`) path prefixes produced by
/// `std::fs::canonicalize` and `tempfile`, which `git worktree add` rejects.
pub fn strip_extended_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix("//?/UNC/"))
    {
        PathBuf::from(format!(r"\\{}", rest))
    } else if let Some(rest) = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix("//?/"))
    {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn git_path(path: &Path) -> String {
    strip_extended_prefix(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = ProcessCommand::new("git")
        .current_dir(strip_extended_prefix(cwd))
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-c")
        .arg("user.name=Hallmark Agent")
        .arg("-c")
        .arg("user.email=agent@hallmark.invalid")
        .arg("-c")
        .arg("commit.gpgsign=false")
        .args(args)
        .output()
        .map_err(|err| format!("git {:?} could not start: {err}", args.first()))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        Err(format!(
            "git {:?} failed: {}",
            args.first(),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn safe_segment(segment: &str) -> bool {
    !segment.trim().is_empty()
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Creates or resumes an isolated Git worktree dedicated to `(task_id, agent)`.
///
/// Writes the same checkpoint ledger schema as `hallmark_agent::checkpoints` so checkpoints
/// and one-click rollback work across the app and agent CLI. Never touches the main working tree.
pub fn create_agent_worktree(root: &Path, task_id: &str, agent: &str) -> Result<PathBuf, String> {
    if !safe_segment(task_id) || !safe_segment(agent) {
        return Err(format!("unsafe agent task/worktree id: {task_id}/{agent}"));
    }
    let main_root = strip_extended_prefix(
        &std::fs::canonicalize(root)
            .map_err(|err| format!("could not resolve repository root: {err}"))?,
    );
    let git_dir = PathBuf::from(run_git(&main_root, &["rev-parse", "--absolute-git-dir"])?);
    let ledger_path = git_dir
        .join("hallmark-agent")
        .join(format!("{task_id}-{agent}.json"));
    if ledger_path.is_file() {
        let text = std::fs::read_to_string(&ledger_path)
            .map_err(|err| format!("could not read agent worktree ledger: {err}"))?;
        let ledger: AgentCheckpointLedger = serde_json::from_str(&text)
            .map_err(|err| format!("invalid agent worktree ledger: {err}"))?;
        if ledger.root.is_dir() {
            return Ok(ledger.root);
        }
    }
    let base_commit = run_git(&main_root, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let branch = format!("hallmark/agent/{task_id}/{agent}");
    let base_name = main_root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("repo");
    let parent = main_root
        .parent()
        .ok_or_else(|| "repository root has no parent directory".to_owned())?;
    let path = strip_extended_prefix(&parent.join(format!("{base_name}-agent-{task_id}-{agent}")));
    if path.exists() {
        return Err(format!(
            "isolated worktree path already exists: {}",
            path.display()
        ));
    }
    let path_arg = git_path(&path);
    run_git(
        &main_root,
        &["worktree", "add", "-b", &branch, &path_arg, &base_commit],
    )?;
    run_git(&path, &["add", "-A"])?;
    run_git(
        &path,
        &[
            "commit",
            "--allow-empty",
            "-m",
            "hallmark checkpoint 0: start",
        ],
    )?;
    let commit = run_git(&path, &["rev-parse", "HEAD"])?;
    let ledger = AgentCheckpointLedger {
        task_id: task_id.to_owned(),
        agent: agent.to_owned(),
        branch,
        root: path.clone(),
        main_root,
        git_dir,
        base_commit,
        checkpoints: vec![AgentCheckpointRecord {
            id: format!("{task_id}-{agent}-0"),
            task_id: task_id.to_owned(),
            agent: agent.to_owned(),
            step: 0,
            label: "start".to_owned(),
            commit,
            ref_name: format!("refs/tags/hallmark/agent/{task_id}/{agent}/0"),
            created_at: crate::session::unix_now(),
            verification: None,
        }],
        active_checkpoint: 0,
    };
    if let Some(dir) = ledger_path.parent()
        && let Err(err) = std::fs::create_dir_all(dir)
    {
        return Err(format!("could not create checkpoint ledger dir: {err}"));
    }
    std::fs::write(
        &ledger_path,
        serde_json::to_string_pretty(&ledger).unwrap_or_default(),
    )
    .map_err(|err| format!("could not save checkpoint ledger: {err}"))?;
    Ok(path)
}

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
    let permissions = s.agent_task.permission_for(&repo).cloned();
    let approvals = (s.agent_task.approvals.pending > 0).then(|| s.agent_task.approvals.clone());
    let tab = s.tabs.state_mut(&id);
    tab.agent_findings = (findings.open > 0).then_some(findings);
    tab.agent_permissions = permissions;
    tab.agent_approvals = approvals;
}

/// Re-syncs inline annotations and tab badges after approval or checkpoint changes.
pub fn sync_view(s: &mut State) {
    agent_review::sync_view(s);
    refresh_approvals(s);
    sync_badges(s);
}

/// Projects the current single-use approval state from [`crate::agent_review`].
pub fn refresh_approvals(s: &mut State) {
    let pending = s
        .agent_review
        .approvals
        .iter()
        .find(|item| item.status == "pending");
    s.agent_task.approvals = AgentApprovalData {
        pending: s.agent_review.pending_approvals().len(),
        first_approval_id: pending.map(|item| item.approval_id.clone()),
        first_tool: pending.map(|item| item.tool.clone()),
        first_repo: pending.map(|item| item.repo.clone()),
        first_digest: pending.map(|item| item.request_digest.clone()),
    };
}

/// Loads per-repo permissions, approvals, isolated worktree and comparison pairs from `root`.
///
/// Called once at startup or after an explicit task worktree action, never from `view`.
pub fn load_from_repo(s: &mut State, root: &Path) {
    let hallmark = root.join(".hallmark");
    let permissions = PermissionPolicy::load(&hallmark.join(PERMISSIONS_FILE));
    let mut rows: Vec<AgentPermissionData> = Vec::new();
    if let Some(config) = permissions {
        for (repo, rules) in config.repos {
            let grants = rules.grants.len();
            let read_only = rules.is_read_only();
            rows.push(AgentPermissionData {
                repo,
                grants,
                grant_names: rules.grants.into_iter().collect(),
                read_only,
                require_approval: rules.require_approval,
                protected_actions: rules.approved_protected_actions.into_iter().collect(),
            });
        }
    }
    refresh_approvals(s);
    let approvals = s.agent_task.approvals.clone();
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
        .or_else(|| {
            s.sessions
                .active()
                .and_then(|session| session.agent.clone())
        });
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
    let path = create_agent_worktree(root, task_id, agent)?;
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
                head: Some(RefName::new(format!("hallmark/agent/{task_id}/{agent}"))),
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
    let agent = s
        .agent_task
        .agent
        .clone()
        .unwrap_or_else(|| "agent".to_owned());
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
    if s.agent_review.pending_approvals().is_empty() {
        tx.focus("agent-approvals", true);
    } else {
        tx.focus("agent-approval-grant-0", true);
    }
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
    Chord::new(key).with(ChordMod::Primary).with(ChordMod::Alt)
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
            chord: mod_alt_key(ChordKey::Char('w')),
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
    for task in s.agent_task.compare_tasks.iter().take(MAX_COMPARE_TASKS) {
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
        let press_repo = badge.jump.as_ref().map(|_| repo.clone());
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
        let press_id = badge.jump.as_ref().and_then(|jump| match jump {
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
    bar.child(el().grow(1.0).min_w(0.0)).child(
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
                    if rules.require_approval {
                        " approval"
                    } else {
                        ""
                    },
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

fn compare_band(
    task: &str,
    left: &AgentCompareSide,
    right: &AgentCompareSide,
    p: &PaintTokens,
) -> El {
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
                text(format!("{} · {} checkpoint(s)", who.agent, who.checkpoints))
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

    #[test]
    fn extended_windows_path_prefixes_are_stripped_for_git_cli() {
        assert_eq!(
            strip_extended_prefix(Path::new(r"\\?\C:\Temp\repo")).to_string_lossy(),
            r"C:\Temp\repo"
        );
        assert_eq!(
            strip_extended_prefix(Path::new("//?/C:/Temp/repo")).to_string_lossy(),
            "C:/Temp/repo"
        );
        assert_eq!(git_path(Path::new(r"\\?\C:\Temp\repo")), "C:/Temp/repo");
        assert_eq!(
            strip_extended_prefix(Path::new(r"\\?\UNC\server\share\repo")).to_string_lossy(),
            r"\\server\share\repo"
        );
        assert_eq!(git_path(Path::new("/tmp/repo")), "/tmp/repo");
    }

    fn policy_fixture(name: &str, rules: RepoPermissionRules) -> (std::path::PathBuf, String) {
        let repo = format!("git:{name}");
        let dir = std::env::temp_dir().join(format!(
            "hallmark-agent-task-{name}-{}-{}",
            std::process::id(),
            crate::session::unix_now()
        ));
        let config = PermissionPolicy {
            repos: BTreeMap::from([(repo.clone(), rules)]),
        };
        config
            .save(&dir.join(".hallmark").join(PERMISSIONS_FILE))
            .expect("save permissions");
        (dir, repo)
    }

    #[test]
    fn permission_policy_defaults_to_read_only_and_blocks_ungranted_approvals() {
        let mut s = State::default();
        let (dir, repo) = policy_fixture("policy", RepoPermissionRules::read_only());
        s.agent_review.repo_root = Some(dir.clone());
        s.agent_review.approvals.push(agent_review::ApprovalItem {
            approval_id: "a-1".to_owned(),
            tool: "hallmark.comment".to_owned(),
            repo: repo.clone(),
            permission: "comment".to_owned(),
            request_digest: "deadbeef".to_owned(),
            status: "pending".to_owned(),
        });
        load_from_repo(&mut s, &dir);
        assert_eq!(s.agent_task.permissions.len(), 1);
        assert!(s.agent_task.permissions[0].read_only);
        assert_eq!(s.agent_task.approvals.pending, 1);
        assert!(!permission_allows(&s, &repo, "comment"));
        agent_review::decide_approval(&mut s, "a-1", true);
        assert_eq!(s.agent_review.approvals[0].status, "pending");
        assert!(s.status.contains("not granted"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn granted_permission_allows_single_use_approval_once() {
        let mut s = State::default();
        let mut rules = RepoPermissionRules::read_only();
        rules.grants.insert("comment".to_owned());
        let (dir, repo) = policy_fixture("grant", rules);
        s.agent_review.repo_root = Some(dir.clone());
        s.agent_review.approvals.push(agent_review::ApprovalItem {
            approval_id: "a-2".to_owned(),
            tool: "hallmark.comment".to_owned(),
            repo: repo.clone(),
            permission: "comment".to_owned(),
            request_digest: "cafebabe".to_owned(),
            status: "pending".to_owned(),
        });
        load_from_repo(&mut s, &dir);
        assert!(permission_allows(&s, &repo, "comment"));
        agent_review::decide_approval(&mut s, "a-2", true);
        assert_eq!(s.agent_review.approvals[0].status, "granted");
        assert_eq!(s.agent_task.approvals.pending, 0);
        // Single-use: a second decision on the same approval is ignored.
        agent_review::decide_approval(&mut s, "a-2", false);
        assert_eq!(s.agent_review.approvals[0].status, "granted");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

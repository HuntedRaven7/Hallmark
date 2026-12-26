//! Agent review panel: findings as inline annotations, provenance and intent grouping,
//! checkpoints/rollback, Hallmark-run verification and approval review (issues #67-#70).
//!
//! Hallmark has no chat or prompt console. Agents submit structured findings; this module
//! renders them as [`diff_view::Annotation`]s on the shared diff view and presents optional
//! read-only provenance and intent groups beside the diff. Applying a suggested change always
//! goes through the Changes view with an explicit two-step confirmation, and verification is
//! run by Hallmark's own [`VerifyRunner`] so agent pass claims are never trusted.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Component, Path, PathBuf};

use hallmark_review::annotations::{
    AgentReviewMetadata, ChangeGroup, DiffSide as FindingDiffSide, Finding, FindingLocation,
    FindingVerification, GroupBy,
};
use hallmark_review::verify::{VerifyRequest, VerifyRunner, VerifyTarget, diff_digest};
use rune::tok::{space, type_};
use rune::{Chord, ChordKey, ChordMod, Cx, El, GrowthSpec, ScrollSpec, Tx, col, el, row, text};
use serde::{Deserialize, Serialize};

use crate::State;
use crate::changes;
use crate::command::Command;
use crate::diff_view::{self, Annotation, AnnotationKind, DiffSide, DiffViewerState, LineAnchor};
use crate::pre_push;
use crate::theme::PaintTokens;

/// Two-step confirmation before a suggested patch touches the working tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingSuggestion {
    pub finding_id: String,
    pub path: String,
    pub replacement: String,
    pub label: String,
}

/// Checkpoint summary loaded from an isolated agent worktree's git metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointSummary {
    pub id: String,
    pub task_id: String,
    pub agent: String,
    pub step: usize,
    pub label: String,
    pub commit: String,
    pub root: PathBuf,
    pub verification: Option<FindingVerification>,
}

/// Approval request surfaced in the review UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalItem {
    pub approval_id: String,
    pub tool: String,
    pub repo: String,
    pub permission: String,
    pub request_digest: String,
    pub status: String,
}

/// State of the agent review panel.
#[derive(Clone, Debug)]
pub struct AgentReviewState {
    pub loaded: bool,
    pub panel_open: bool,
    pub repo_root: Option<PathBuf>,
    /// Digest of the currently displayed diff; findings are persisted per diff.
    pub diff_key: String,
    pub metadata: AgentReviewMetadata,
    pub grouping: GroupBy,
    pub selected_finding: Option<String>,
    pub pending_suggestion: Option<PendingSuggestion>,
    pub checkpoints: Vec<CheckpointSummary>,
    pub approvals: Vec<ApprovalItem>,
    /// Approval highlighted when jumped to from a tab or lane badge.
    pub selected_approval: Option<String>,
    pub verification: Option<FindingVerification>,
    pub status: String,
}

impl Default for AgentReviewState {
    fn default() -> Self {
        Self {
            loaded: false,
            panel_open: false,
            repo_root: None,
            diff_key: String::new(),
            metadata: AgentReviewMetadata::default(),
            grouping: GroupBy::ByIntent,
            selected_finding: None,
            pending_suggestion: None,
            checkpoints: Vec::new(),
            approvals: Vec::new(),
            selected_approval: None,
            verification: None,
            status: String::new(),
        }
    }
}

impl AgentReviewState {
    /// Load optional agent review metadata, checkpoints and approval requests for `root`.
    pub fn load_from_repo(root: &Path) -> Self {
        let hallmark = root.join(".hallmark");
        let metadata =
            AgentReviewMetadata::load(&hallmark.join("agent-review.json")).unwrap_or_default();
        let checkpoints =
            load_json_vec::<CheckpointSummary>(&hallmark.join("agent-checkpoints.json"));
        let approvals = load_json_vec::<ApprovalItem>(&hallmark.join("agent-approvals.json"));
        Self {
            loaded: true,
            panel_open: false,
            repo_root: Some(root.to_path_buf()),
            diff_key: String::new(),
            metadata,
            grouping: GroupBy::ByIntent,
            selected_finding: None,
            pending_suggestion: None,
            checkpoints,
            approvals,
            selected_approval: None,
            verification: None,
            status: String::new(),
        }
    }

    /// Persist findings (per diff), approval decisions and checkpoint summaries.
    pub fn persist(&self) {
        let Some(root) = &self.repo_root else {
            return;
        };
        let hallmark = root.join(".hallmark");
        let _ = self.metadata.save(&hallmark.join("agent-review.json"));
        let _ = save_json_vec(&hallmark.join("agent-approvals.json"), &self.approvals);
        let _ = save_json_vec(&hallmark.join("agent-checkpoints.json"), &self.checkpoints);
    }

    /// A finding with diff key `"*"` is an explicit fixture/manual annotation that applies to
    /// any diff; agent findings use the exact [`diff_digest`] so dismissals persist per diff.
    #[must_use]
    pub fn matches_diff(&self, finding: &Finding) -> bool {
        finding.diff_key == "*" || finding.diff_key == self.diff_key
    }

    #[must_use]
    pub fn open_findings(&self) -> Vec<&Finding> {
        self.metadata
            .findings
            .findings
            .iter()
            .filter(|f| f.is_open() && self.matches_diff(f))
            .collect()
    }

    #[must_use]
    pub fn all_findings(&self) -> Vec<&Finding> {
        self.metadata
            .findings
            .findings
            .iter()
            .filter(|f| self.matches_diff(f))
            .collect()
    }

    #[must_use]
    pub fn grouped_changes(&self, diff: &diff_view::DiffViewerState) -> Vec<ChangeGroup> {
        let findings: Vec<Finding> = self.all_findings().into_iter().cloned().collect();
        hallmark_review::annotations::group_changes(
            &diff.diff,
            &self.metadata.intents,
            self.grouping,
            &findings,
        )
    }

    #[must_use]
    pub fn pending_approvals(&self) -> Vec<&ApprovalItem> {
        self.approvals
            .iter()
            .filter(|a| a.status == "pending")
            .collect()
    }
}

fn load_json_vec<T: for<'de> Deserialize<'de>>(path: &Path) -> Vec<T> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save_json_vec<T: Serialize>(path: &Path, values: &[T]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    std::fs::write(
        path,
        serde_json::to_string_pretty(values).unwrap_or_default(),
    )
}

/// Attach all open findings for the current diff as inline [`Annotation`]s.
///
/// Risk flag annotations are preserved; previous agent comment annotations are replaced
/// so dismissing or applying a finding removes its marker immediately.
pub fn sync_view(s: &mut State) {
    let diff_key = diff_digest(&s.diff_view.diff);
    if s.agent_review.diff_key != diff_key {
        s.agent_review.diff_key = diff_key;
        s.agent_review.pending_suggestion = None;
        if let Some(verification) = &mut s.agent_review.verification {
            verification.stale = true;
        }
    }
    s.diff_view
        .annotations
        .retain(|annotation| annotation.kind != AnnotationKind::Comment);
    let findings = s.agent_review.open_findings();
    for finding in findings {
        let anchor = anchor_for_finding(&s.diff_view, &finding.location);
        s.diff_view.annotate(Annotation {
            anchor,
            kind: AnnotationKind::Comment,
            label: finding.annotation_label(),
        });
    }
}

fn anchor_for_finding(viewer: &DiffViewerState, location: &FindingLocation) -> LineAnchor {
    let mut fallback: Option<LineAnchor> = None;
    for index in 0..viewer.row_count() {
        let Some(row) = viewer.row(index) else {
            continue;
        };
        let anchor = row.anchor();
        if anchor.path != location.path {
            continue;
        }
        if fallback.is_none() {
            fallback = Some(anchor.clone());
        }
        if location.is_file_level() && matches!(row, diff_view::DiffRow::FileHeader { .. }) {
            return anchor.clone();
        }
        if anchor.old_line == location.old_line && anchor.new_line == location.new_line {
            return anchor.clone();
        }
        if let (Some(target), Some(actual)) =
            (location.start_line(), anchor.new_line.or(anchor.old_line))
            && actual == target
        {
            return anchor.clone();
        }
    }
    fallback.unwrap_or(LineAnchor {
        path: location.path.clone(),
        side: match location.side {
            FindingDiffSide::Old => DiffSide::Old,
            FindingDiffSide::New => DiffSide::New,
        },
        old_line: location.old_line,
        new_line: location.new_line,
        hunk_index: location.hunk_index,
        line_index: 0,
    })
}

/// Record Hallmark's independently run verification next to agent findings.
pub fn record_verification(s: &mut State, verification: &hallmark_review::verify::Verification) {
    let summary = FindingVerification::from_verification(verification);
    let diff_key = s.agent_review.diff_key.clone();
    s.agent_review.verification = Some(summary.clone());
    for finding in &mut s.agent_review.metadata.findings.findings {
        if finding.diff_key == "*" || finding.diff_key == diff_key {
            finding.verification = Some(summary.clone());
        }
    }
    s.agent_review.persist();
    sync_view(s);
}

const fn alt_key(key: ChordKey) -> Chord {
    Chord::new(key).with(ChordMod::Alt)
}

/// Commands registered in the shell's [`crate::command::CommandRegistry`].
pub fn commands() -> Vec<Command> {
    vec![
        Command {
            id: "agent.toggle_panel",
            title: "Toggle agent review panel",
            category: "Agent Review",
            chord: alt_key(ChordKey::Char('v')),
            run: toggle_panel,
        },
        Command {
            id: "agent.group_by_intent",
            title: "Toggle grouping by intent",
            category: "Agent Review",
            chord: alt_key(ChordKey::Char('g')),
            run: toggle_grouping,
        },
        Command {
            id: "agent.dismiss_finding",
            title: "Dismiss selected agent finding",
            category: "Agent Review",
            chord: alt_key(ChordKey::Char('e')),
            run: dismiss_selected,
        },
        Command {
            id: "agent.confirm_suggestion",
            title: "Confirm applying suggested change",
            category: "Agent Review",
            chord: alt_key(ChordKey::Char('c')),
            run: confirm_suggestion,
        },
        Command {
            id: "agent.run_verify",
            title: "Re-run verification for agent findings",
            category: "Agent Review",
            chord: alt_key(ChordKey::Char('t')),
            run: run_verification,
        },
        Command {
            id: "agent.approve",
            title: "Approve selected permission request",
            category: "Agent Review",
            chord: alt_key(ChordKey::Char('q')),
            run: approve_selected,
        },
    ]
}

pub fn toggle_panel(s: &mut State, _: &mut Tx) {
    s.agent_review.panel_open = !s.agent_review.panel_open;
    sync_view(s);
    s.set_status(if s.agent_review.panel_open {
        "Agent review panel opened".to_owned()
    } else {
        "Agent review panel closed".to_owned()
    });
}

pub fn toggle_grouping(s: &mut State, _: &mut Tx) {
    s.agent_review.grouping = s.agent_review.grouping.toggle();
    s.set_status(format!("Grouping: {}", s.agent_review.grouping.label()));
}

pub fn select_finding(s: &mut State, id: &str) {
    s.agent_review.selected_finding = Some(id.to_owned());
    s.agent_review.pending_suggestion = None;
    let message = s
        .agent_review
        .metadata
        .findings
        .get(id)
        .map_or_else(|| format!("Selected {id}"), |f| f.annotation_label());
    s.set_status(message);
}

/// First step of applying a suggestion: ask for explicit confirmation in the Changes view.
pub fn request_apply(s: &mut State, id: &str) {
    let Some(finding) = s
        .agent_review
        .metadata
        .findings
        .get(id)
        .filter(|f| f.is_open())
    else {
        s.set_status(format!("Finding {id} is not open"));
        return;
    };
    let Some(patch) = &finding.suggestion else {
        s.set_status(format!("Finding {id} has no suggested change"));
        return;
    };
    s.agent_review.selected_finding = Some(id.to_owned());
    s.agent_review.pending_suggestion = Some(PendingSuggestion {
        finding_id: id.to_owned(),
        path: patch.path.clone(),
        replacement: patch.replacement.clone(),
        label: finding.annotation_label(),
    });
    s.set_status(format!(
        "Confirm apply suggestion to {} (alt+c to apply, Cancel to drop)",
        patch.path
    ));
}

pub fn cancel_suggestion(s: &mut State, _: &mut Tx) {
    if s.agent_review.pending_suggestion.take().is_some() {
        s.set_status("Suggestion cancelled".to_owned());
    }
}

/// Second step: write the confirmed patch and refresh the Changes view.
pub fn confirm_suggestion(s: &mut State, _: &mut Tx) {
    apply_confirmed(s);
}

/// Apply a confirmed suggestion (called only after the explicit confirmation step).
pub fn apply_confirmed(s: &mut State) {
    let Some(pending) = s.agent_review.pending_suggestion.take() else {
        s.set_status("No suggestion awaiting confirmation".to_owned());
        return;
    };
    let root = task_root(s);
    if root.as_os_str().is_empty() {
        s.set_status("No repository open".to_owned());
        return;
    }
    if !safe_relative_path(&pending.path) {
        s.set_status(format!("Unsafe suggestion path: {}", pending.path));
        return;
    }
    let target = root.join(&pending.path);
    if let Some(parent) = target.parent()
        && let Err(err) = std::fs::create_dir_all(parent)
    {
        s.set_status(format!("Could not prepare suggestion path: {err}"));
        return;
    }
    if let Err(err) = std::fs::write(&target, &pending.replacement) {
        s.set_status(format!("Could not apply suggestion: {err}"));
        return;
    }
    if let Err(err) = s
        .agent_review
        .metadata
        .findings
        .mark_applied(&pending.finding_id)
    {
        s.set_status(format!("Suggestion applied but could not record it: {err}"));
    }
    s.agent_review.persist();
    if s.headless {
        s.handle_event(changes::perform(
            s.backend.as_ref(),
            s.repo_id.as_ref(),
            &s.pre_push.risk_config,
            changes::RepoAction::Refresh,
        ));
    } else {
        s.dispatch(changes::RepoAction::Refresh);
    }
    s.set_status(format!("Applied suggested change to {}", pending.path));
    sync_view(s);
}

pub fn dismiss_finding(s: &mut State, id: &str) {
    if let Err(err) = s
        .agent_review
        .metadata
        .findings
        .dismiss(id, "dismissed in review")
    {
        s.set_status(format!("Could not dismiss finding: {err}"));
        return;
    }
    if s.agent_review.selected_finding.as_deref() == Some(id) {
        s.agent_review.selected_finding = None;
    }
    if s.agent_review
        .pending_suggestion
        .as_ref()
        .is_some_and(|p| p.finding_id == id)
    {
        s.agent_review.pending_suggestion = None;
    }
    s.agent_review.persist();
    sync_view(s);
    s.set_status(format!("Dismissed finding {id}"));
}

pub fn dismiss_selected(s: &mut State, _: &mut Tx) {
    let Some(id) = s.agent_review.selected_finding.clone() else {
        s.set_status("Select a finding to dismiss".to_owned());
        return;
    };
    dismiss_finding(s, &id);
}

/// Root whose files agent actions may touch: the isolated task worktree when present,
/// never the primary workspace working tree.
fn task_root(s: &State) -> PathBuf {
    crate::agent_task_tab::active_worktree_root(s)
        .map(Path::to_path_buf)
        .or_else(|| s.agent_review.repo_root.clone())
        .unwrap_or_default()
}

/// Run the repo's configured test command with Hallmark's own `VerifyRunner`.
pub fn run_verification(s: &mut State, _: &mut Tx) {
    let root = task_root(s);
    if root.as_os_str().is_empty() {
        s.set_status("No repository open".to_owned());
        return;
    }
    if !s.headless {
        s.dispatch(changes::RepoAction::RunVerify);
        s.set_status("Running configured verification".to_owned());
        return;
    }
    let Some(config) = pre_push::load_verify_config(&root) else {
        s.set_status("No verify command configured".to_owned());
        return;
    };
    let target = VerifyTarget::from_diff(&s.diff_view.diff);
    let request = VerifyRequest::new(&root, config, target);
    match VerifyRunner::new().run(request) {
        Ok(verification) => {
            let label = FindingVerification::from_verification(&verification).status_label();
            let recorded = verification.clone();
            pre_push::record_verification(s, verification);
            record_verification(s, &recorded);
            s.set_status(format!("{label} (Hallmark verify)"));
        }
        Err(err) => s.set_status(format!("Verify error: {err}")),
    }
}

pub fn approve_selected(s: &mut State, _: &mut Tx) {
    let Some(item) = s.agent_review.pending_approvals().first().cloned().cloned() else {
        s.set_status("No pending approvals".to_owned());
        return;
    };
    decide_approval(s, &item.approval_id, true);
}

pub fn deny_selected(s: &mut State, _: &mut Tx) {
    let Some(item) = s.agent_review.pending_approvals().first().cloned().cloned() else {
        s.set_status("No pending approvals".to_owned());
        return;
    };
    decide_approval(s, &item.approval_id, false);
}

pub fn decide_approval(s: &mut State, approval_id: &str, approve: bool) {
    let Some(index) = s
        .agent_review
        .approvals
        .iter()
        .position(|item| item.approval_id == approval_id)
    else {
        s.set_status(format!("Approval {approval_id} is not pending"));
        return;
    };
    let item = &s.agent_review.approvals[index];
    if item.status != "pending" {
        return;
    }
    let repo = item.repo.clone();
    let permission = item.permission.clone();
    let tool = item.tool.clone();
    if approve && !crate::agent_task_tab::permission_allows(s, &repo, &permission) {
        s.set_status(format!(
            "Per-repo permission '{permission}' not granted for {repo} — approval refused"
        ));
        return;
    }
    s.agent_review.approvals[index].status = if approve { "granted" } else { "denied" }.to_owned();
    if s.agent_review.selected_approval.as_deref() == Some(approval_id) {
        s.agent_review.selected_approval = None;
    }
    s.agent_review.persist();
    crate::agent_task_tab::refresh_approvals(s);
    crate::agent_task_tab::sync_badges(s);
    s.set_status(format!(
        "{} single-use approval {approval_id} for {tool}",
        if approve { "Granted" } else { "Denied" }
    ));
}

/// Load checkpoints recorded by [`hallmark_agent::checkpoints`] for the open repository.
pub fn refresh_checkpoints(s: &mut State) {
    let Some(root) = s.agent_review.repo_root.clone() else {
        return;
    };
    let mut checkpoints = Vec::new();
    if let Ok(out) = std::process::Command::new("git")
        .current_dir(&root)
        .args(["rev-parse", "--absolute-git-dir"])
        .output()
        && out.status.success()
    {
        let git_dir = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        let dir = git_dir.join("hallmark-agent");
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                if let Ok(text) = std::fs::read_to_string(&path)
                    && let Ok(ledger) = serde_json::from_str::<AgentCheckpointLedger>(&text)
                {
                    let active = ledger.active_checkpoint;
                    for (index, cp) in ledger.checkpoints.iter().enumerate() {
                        checkpoints.push(CheckpointSummary {
                            id: cp.id.clone(),
                            task_id: ledger.task_id.clone(),
                            agent: ledger.agent.clone(),
                            step: cp.step,
                            label: cp.label.clone(),
                            commit: cp.commit.clone(),
                            root: ledger.root.clone(),
                            verification: cp.verification.clone(),
                        });
                        if index == active {
                            s.agent_review.status =
                                format!("{}: {} @ {}", ledger.agent, cp.id, cp.label);
                        }
                    }
                }
            }
        }
    }
    checkpoints.sort_by(|a, b| (&a.task_id, &a.agent, a.step).cmp(&(&b.task_id, &b.agent, b.step)));
    s.agent_review.checkpoints = checkpoints;
}

/// Subset of `hallmark_agent::checkpoints::CheckpointLedger` written to
/// `<git-dir>/hallmark-agent/<task>-<agent>.json`. Unknown fields are ignored so ledgers
/// written by newer agent builds still load.
#[derive(Clone, Debug, Deserialize)]
struct AgentCheckpointLedger {
    task_id: String,
    agent: String,
    root: PathBuf,
    active_checkpoint: usize,
    checkpoints: Vec<AgentCheckpoint>,
}

#[derive(Clone, Debug, Deserialize)]
struct AgentCheckpoint {
    id: String,
    step: usize,
    label: String,
    commit: String,
    #[serde(default)]
    verification: Option<FindingVerification>,
}

/// One-click rollback of an isolated agent worktree to any checkpoint.
/// Never touches the main working tree.
pub fn rollback_to_checkpoint(s: &mut State, checkpoint_id: &str) {
    let Some(cp) = s
        .agent_review
        .checkpoints
        .iter()
        .find(|cp| cp.id == checkpoint_id)
        .cloned()
    else {
        s.set_status(format!("Unknown checkpoint {checkpoint_id}"));
        return;
    };
    if !cp.root.is_dir() {
        s.set_status(format!("Worktree for {} is no longer present", cp.agent));
        return;
    }
    let root = crate::agent_task_tab::strip_extended_prefix(&cp.root);
    let reset = std::process::Command::new("git")
        .current_dir(&root)
        .args(["reset", "--hard", &cp.commit])
        .output();
    let clean = std::process::Command::new("git")
        .current_dir(&root)
        .args(["clean", "-fd"])
        .output();
    match (reset, clean) {
        (Ok(reset), Ok(clean)) if reset.status.success() && clean.status.success() => {
            refresh_checkpoints(s);
            s.agent_review.status = format!("Rolled back {} to {}", cp.agent, cp.id);
            s.set_status(s.agent_review.status.clone());
        }
        (Ok(out), _) | (_, Ok(out)) => {
            s.set_status(format!(
                "Rollback failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        (Err(err), _) => s.set_status(format!("Rollback failed: {err}")),
    }
}

/// Remove an agent's isolated worktree, branch and checkpoint tags on request.
pub fn cleanup_worktree(s: &mut State, task: &str, agent: &str) {
    let Some(root) = s.agent_review.repo_root.clone() else {
        return;
    };
    let branch = format!("hallmark/agent/{task}/{agent}");
    let worktree = root.parent().zip(root.file_name()).map(|(parent, name)| {
        parent.join(format!(
            "{}-agent-{}-{}",
            name.to_string_lossy(),
            task,
            agent
        ))
    });
    let mut failure = None;
    if let Some(path) = worktree
        && let Err(err) = std::process::Command::new("git")
            .current_dir(&root)
            .args(["worktree", "remove", "--force"])
            .arg(&path)
            .output()
    {
        failure = Some(err.to_string());
    }
    if let Err(err) = std::process::Command::new("git")
        .current_dir(&root)
        .args(["branch", "-D", &branch])
        .output()
    {
        failure = Some(err.to_string());
    }
    s.agent_review
        .checkpoints
        .retain(|cp| !(cp.task_id == task && cp.agent == agent));
    match failure {
        None => s.set_status(format!("Cleaned up worktree for {task}/{agent}")),
        Some(err) => s.set_status(format!("Cleanup issue: {err}")),
    }
}

/// Side-by-side summary of two agents on the same task, from their checkpoint ledgers.
#[must_use]
pub fn compare_agents(agent: &AgentReviewState, task: &str) -> Option<String> {
    let mut agents: BTreeSet<&str> = BTreeSet::new();
    for cp in &agent.checkpoints {
        if cp.task_id == task {
            agents.insert(&cp.agent);
        }
    }
    let mut list: Vec<&str> = agents.into_iter().collect();
    if list.len() < 2 {
        return None;
    }
    let right = list.pop().unwrap_or_default();
    let left = list.pop().unwrap_or_default();
    let summary = |who: &str| {
        let cps: Vec<&CheckpointSummary> = agent
            .checkpoints
            .iter()
            .filter(|cp| cp.task_id == task && cp.agent == who)
            .collect();
        let verify = cps
            .iter()
            .rev()
            .find_map(|cp| cp.verification.as_ref())
            .map_or_else(
                || "not verified".to_owned(),
                FindingVerification::status_label,
            );
        format!("{}: {} checkpoint(s), {verify}", who, cps.len())
    };
    Some(format!("{} | {}", summary(left), summary(right)))
}

/// One agent's side of a side-by-side task comparison.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentCompareSide {
    pub agent: String,
    pub checkpoints: usize,
    pub verification: String,
    pub open_findings: usize,
    pub pending_approvals: usize,
    pub worktree: Option<PathBuf>,
}

/// Detailed side-by-side comparison of two agents on the same task, from checkpoint ledgers
/// and review metadata. Returns `None` when fewer than two agents participated.
#[must_use]
pub fn compare_agents_detailed(
    agent: &AgentReviewState,
    task: &str,
) -> Option<(AgentCompareSide, AgentCompareSide)> {
    let mut names: Vec<&str> = agent
        .checkpoints
        .iter()
        .filter(|cp| cp.task_id == task)
        .map(|cp| cp.agent.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if names.len() < 2 {
        return None;
    }
    let right = names.pop()?;
    let left = names.pop()?;
    let side = |who: &str| AgentCompareSide {
        agent: who.to_owned(),
        checkpoints: agent
            .checkpoints
            .iter()
            .filter(|cp| cp.task_id == task && cp.agent == who)
            .count(),
        verification: agent
            .checkpoints
            .iter()
            .filter(|cp| cp.task_id == task && cp.agent == who)
            .rev()
            .find_map(|cp| cp.verification.as_ref())
            .map_or_else(
                || "not verified".to_owned(),
                FindingVerification::status_label,
            ),
        open_findings: agent
            .metadata
            .findings
            .findings
            .iter()
            .filter(|f| f.is_open() && f.source_agent == who)
            .count(),
        pending_approvals: agent
            .approvals
            .iter()
            .filter(|a| a.status == "pending" && a.tool.contains(who))
            .count(),
        worktree: agent
            .checkpoints
            .iter()
            .find(|cp| cp.task_id == task && cp.agent == who)
            .map(|cp| cp.root.clone()),
    };
    Some((side(left), side(right)))
}

fn safe_relative_path(path: &str) -> bool {
    let candidate = Path::new(path);
    if path.is_empty() || candidate.is_absolute() || path.contains('\0') {
        return false;
    }
    candidate.components().all(|c| {
        matches!(c, Component::Normal(_))
            && c.as_os_str().to_str().is_some_and(|s| !s.contains(':'))
    })
}

/// Renders the agent review side panel beside the Changes view.
///
/// Provenance is explicitly read-only metadata; there is no prompt or chat input.
pub fn view(s: &State, _: &mut Cx<State>) -> El {
    let p = s.theme.paint();
    let agent = &s.agent_review;

    let button = |key: &'static str, label: &'static str, run: fn(&mut State, &mut Tx)| -> El {
        row()
            .key(key)
            .role("button")
            .label(label)
            .h(20.0)
            .px(space::S2)
            .center_y()
            .radius(p.radius_sm)
            .fill(p.control)
            .border(1.0, p.card_border)
            .child(text(label).font(type_::MONO_CAPTION).color(p.text))
            .on_press(run)
    };

    let controls = row()
        .key("agent-review-controls")
        .role("toolbar")
        .label("Agent review actions")
        .w_full()
        .h(30.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.separator)
        .child(button("agent-toggle-panel", "Close", toggle_panel))
        .child(button(
            "agent-toggle-grouping",
            agent.grouping.label(),
            toggle_grouping,
        ))
        .child(button("agent-run-verify", "Verify", run_verification))
        .child(el().grow(1.0).min_w(0.0))
        .child(
            text(format!("{} finding(s)", agent.open_findings().len()))
                .key("agent-finding-count")
                .font(type_::MONO_CAPTION)
                .color(p.accent),
        );

    let mut body = col()
        .key("agent-review-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .child(
            col()
                .w_full()
                .growth(GrowthSpec::default())
                .gap(space::S1)
                .padding(space::S2)
                .child(verification_row(agent, &p))
                .child(provenance_section(agent, &p))
                .child(groups_section(agent, s, &p))
                .child(findings_section(s, &p))
                .child(checkpoints_section(agent, &p))
                .child(approvals_section(agent, &p)),
        );

    if let Some(pending) = &agent.pending_suggestion {
        body = body.child(
            row()
                .key("agent-confirmation")
                .role("region")
                .label("Confirm suggested change")
                .w_full()
                .h(40.0)
                .px(space::S2)
                .gap(space::S2)
                .items_center()
                .fill(p.warning_bg)
                .border(1.0, p.card_border)
                .child(
                    text(format!("Apply suggestion to {}?", pending.path))
                        .key("agent-confirmation-text")
                        .font(type_::MONO_CAPTION)
                        .color(p.text)
                        .truncate_fade(),
                )
                .child(el().grow(1.0).min_w(0.0))
                .child(button("agent-confirm-apply", "Confirm", confirm_suggestion))
                .child(button("agent-cancel-apply", "Cancel", cancel_suggestion)),
        );
    }

    col()
        .key("agent-review-panel")
        .role("region")
        .label("Agent review metadata")
        .w(320.0)
        .h_full()
        .fill(p.card)
        .border(1.0, p.card_border)
        .child(controls)
        .child(body)
        .child(
            row()
                .key("agent-review-status")
                .w_full()
                .h(20.0)
                .px(space::S2)
                .items_center()
                .fill(p.control)
                .child(
                    text(if agent.status.is_empty() {
                        "Read-only agent metadata"
                    } else {
                        agent.status.as_str()
                    })
                    .font(type_::MONO_CAPTION)
                    .color(p.text_secondary)
                    .truncate_fade(),
                ),
        )
}

fn verification_row(agent: &AgentReviewState, p: &PaintTokens) -> El {
    let label = agent.verification.as_ref().map_or_else(
        || "Verify: not run by Hallmark".to_owned(),
        |v| format!("Verify: {}", v.status_label()),
    );
    let output = agent
        .verification
        .as_ref()
        .map(|v| v.output.trim().to_owned())
        .unwrap_or_default();
    let text_value = if output.is_empty() {
        label
    } else {
        format!("{label} · {}", output.lines().next().unwrap_or(""))
    };
    row()
        .key("agent-verification")
        .role("region")
        .label("Hallmark verification")
        .w_full()
        .h(24.0)
        .px(space::S2)
        .items_center()
        .fill(p.control)
        .child(
            text(text_value.as_str())
                .key("agent-verification-status")
                .font(type_::MONO_CAPTION)
                .color(p.text)
                .truncate_fade(),
        )
}

fn section(title: &str, key: &'static str, p: &PaintTokens) -> El {
    text(title)
        .key(key)
        .font(type_::LABEL)
        .color(p.text_secondary)
}

fn provenance_section(agent: &AgentReviewState, p: &PaintTokens) -> El {
    let mut entries = Vec::new();
    for provenance in &agent.metadata.provenance {
        if provenance.is_empty() {
            continue;
        }
        let label = format!(
            "{} ({})",
            provenance.agent,
            provenance.task_id.as_deref().unwrap_or("-")
        );
        entries.push(format!("Agent: {label}"));
        if let Some(prompt) = &provenance.prompt {
            entries.push(format!("Prompt: {prompt}"));
        }
        for (i, step) in provenance.plan.iter().enumerate() {
            entries.push(format!("Plan {}: {step}", i + 1));
        }
        for command in &provenance.commands {
            entries.push(command.display());
        }
        if let Some(usage) = provenance.usage_summary() {
            entries.push(format!("Usage: {usage}"));
        }
        if let (Some(worktree), Some(branch)) = (&provenance.worktree, &provenance.branch) {
            entries.push(format!("Worktree: {worktree} · {branch}"));
        }
    }
    let mut col = col()
        .key("agent-provenance")
        .role("region")
        .label("Read-only task provenance")
        .w_full()
        .padding(space::S1)
        .radius(p.radius_sm)
        .fill(p.secondary_accent_bg)
        .gap(space::S1)
        .child(section(
            "Provenance (read-only)",
            "agent-provenance-title",
            p,
        ));
    if entries.is_empty() {
        col = col.child(
            text("No provenance supplied")
                .key("agent-provenance-empty")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );
    } else {
        for (i, entry) in entries.iter().enumerate() {
            col = col.child(
                text(entry.as_str())
                    .key(format!("agent-provenance-row-{i}"))
                    .font(type_::MONO_CAPTION)
                    .color(if entry.starts_with("Prompt:") {
                        p.accent
                    } else {
                        p.text
                    })
                    .truncate_fade(),
            );
        }
    }
    col
}

fn groups_section(agent: &AgentReviewState, s: &State, p: &PaintTokens) -> El {
    let groups = agent.grouped_changes(&s.diff_view);
    let mut col = col()
        .key("agent-groups")
        .role("region")
        .label("Changes grouped by intent")
        .w_full()
        .gap(space::S1)
        .child(section(
            if agent.grouping == GroupBy::ByIntent {
                "Intent groups"
            } else {
                "File groups"
            },
            "agent-groups-title",
            p,
        ));
    if groups.is_empty() {
        col = col.child(
            text("No changes")
                .key("agent-groups-empty")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );
    }
    for (i, group) in groups.iter().enumerate() {
        let mut status = format!("{} path(s)", group.paths.len());
        if let Some(verification) = &group.verification {
            status.push_str(" · ");
            status.push_str(&verification.status_label());
        }
        if !group.risk_flags.is_empty() {
            status.push_str(&format!(" · {} risk", group.risk_flags.len()));
        }
        if group.open_findings > 0 {
            status.push_str(&format!(" · {} finding(s)", group.open_findings));
        }
        col = col.child(
            row()
                .key(format!("agent-group-{i}"))
                .role("row")
                .label(format!("{}: {}", group.title, status))
                .w_full()
                .px(space::S2)
                .gap(space::S2)
                .items_center()
                .fill(p.control)
                .border(1.0, p.separator)
                .child(
                    text(format!(
                        "{} · {}",
                        group.title,
                        group.agent.as_deref().unwrap_or("-")
                    ))
                    .font(type_::MONO_CAPTION)
                    .color(p.text)
                    .truncate_fade(),
                )
                .child(
                    text(status.as_str())
                        .key(format!("agent-group-status-{i}"))
                        .font(type_::MONO_CAPTION)
                        .color(p.accent)
                        .truncate_fade(),
                ),
        );
        for (flag_index, flag) in group.risk_flags.iter().take(3).enumerate() {
            col = col.child(
                text(format!("  ! {flag}"))
                    .key(format!("agent-group-flag-{i}-{flag_index}"))
                    .font(type_::MONO_CAPTION)
                    .color(p.risk_medium)
                    .truncate_fade(),
            );
        }
    }
    col
}

fn findings_section(s: &State, p: &PaintTokens) -> El {
    let agent = &s.agent_review;
    let mut col = col()
        .key("agent-findings")
        .role("region")
        .label("Agent findings")
        .w_full()
        .gap(space::S1)
        .child(section(
            &format!("Findings ({})", agent.all_findings().len()),
            "agent-findings-title",
            p,
        ));
    let findings = agent.all_findings();
    for (i, finding) in findings.iter().enumerate() {
        let finding_id = finding.id.clone();
        let selected = agent.selected_finding.as_deref() == Some(finding.id.as_str());
        col = col.child(
            row()
                .key(format!("agent-finding-{i}"))
                .role("button")
                .label(finding.annotation_label())
                .checked(selected)
                .w_full()
                .px(space::S2)
                .items_center()
                .fill(if selected {
                    p.accent_selection_bg
                } else {
                    p.control
                })
                .border(
                    1.0,
                    if selected {
                        p.accent_selection_border
                    } else {
                        p.separator
                    },
                )
                .child(
                    text(finding.annotation_label().as_str())
                        .font(type_::MONO_CAPTION)
                        .color(p.text)
                        .truncate_fade(),
                )
                .on_press(move |st: &mut State, _: &mut Tx| {
                    select_finding(st, &finding_id);
                }),
        );
        if let Some(verification) = &finding.verification {
            col = col.child(
                text(format!(
                    "  {} · {}",
                    verification.status_label(),
                    verification.output.trim().lines().next().unwrap_or("")
                ))
                .key(format!("agent-finding-verify-{i}"))
                .font(type_::MONO_CAPTION)
                .color(p.risk_high)
                .truncate_fade(),
            );
        }
        if finding.is_open() {
            let mut actions = row()
                .key(format!("agent-finding-actions-{i}"))
                .w_full()
                .gap(space::S1)
                .px(space::S2);
            if finding.suggestion.is_some() {
                let id = finding.id.clone();
                actions = actions.child(
                    row()
                        .key(format!("agent-apply-{i}"))
                        .role("button")
                        .label("Apply suggestion")
                        .h(18.0)
                        .px(space::S2)
                        .center_y()
                        .radius(p.radius_sm)
                        .fill(p.control)
                        .border(1.0, p.card_border)
                        .child(
                            text("Apply suggestion")
                                .font(type_::MONO_CAPTION)
                                .color(p.text),
                        )
                        .on_press(move |st: &mut State, _: &mut Tx| {
                            request_apply(st, &id);
                        }),
                );
            }
            let dismiss_id = finding.id.clone();
            actions = actions.child(
                row()
                    .key(format!("agent-dismiss-{i}"))
                    .role("button")
                    .label("Dismiss")
                    .h(18.0)
                    .px(space::S2)
                    .center_y()
                    .radius(p.radius_sm)
                    .fill(p.control)
                    .border(1.0, p.card_border)
                    .child(text("Dismiss").font(type_::MONO_CAPTION).color(p.danger))
                    .on_press(move |st: &mut State, _: &mut Tx| {
                        dismiss_finding(st, &dismiss_id);
                    }),
            );
            col = col.child(actions);
        }
    }
    col
}

fn checkpoints_section(agent: &AgentReviewState, p: &PaintTokens) -> El {
    let mut col = col()
        .key("agent-checkpoints")
        .role("region")
        .label("Isolated worktree checkpoints")
        .w_full()
        .gap(space::S1)
        .child(section(
            "Checkpoints & rollback",
            "agent-checkpoints-title",
            p,
        ));
    if agent.checkpoints.is_empty() {
        col = col.child(
            text("No agent worktrees")
                .key("agent-checkpoints-empty")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );
    }
    for (i, cp) in agent.checkpoints.iter().enumerate() {
        let verify = cp.verification.as_ref().map_or_else(
            || "unverified".to_owned(),
            FindingVerification::status_label,
        );
        col = col.child(
            row()
                .key(format!("agent-checkpoint-{i}"))
                .role("row")
                .label(format!("{} {} {}", cp.agent, cp.id, cp.label))
                .w_full()
                .px(space::S2)
                .gap(space::S2)
                .items_center()
                .fill(p.control)
                .border(1.0, p.separator)
                .child(
                    text(format!("{} {} · {}", cp.agent, cp.id, verify))
                        .font(type_::MONO_CAPTION)
                        .color(if cp.verification.is_some() && verify.contains("passed") {
                            p.ci_success
                        } else {
                            p.accent
                        })
                        .truncate_fade(),
                )
                .child(el().grow(1.0).min_w(0.0)),
        );
        let id = cp.id.clone();
        col = col.child(
            row()
                .key(format!("agent-rollback-{i}"))
                .role("button")
                .label(format!("Rollback {}", cp.id))
                .h(18.0)
                .px(space::S2)
                .center_y()
                .radius(p.radius_sm)
                .fill(p.control)
                .border(1.0, p.card_border)
                .child(
                    text(format!("Rollback {} ({} only)", cp.id, cp.agent))
                        .font(type_::MONO_CAPTION)
                        .color(p.text),
                )
                .on_press(move |st: &mut State, _: &mut Tx| {
                    rollback_to_checkpoint(st, &id);
                }),
        );
    }
    let tasks: BTreeSet<&str> = agent
        .checkpoints
        .iter()
        .map(|cp| cp.task_id.as_str())
        .collect();
    for task in tasks {
        if let Some(summary) = compare_agents(agent, task) {
            col = col.child(
                text(summary.as_str())
                    .key(format!("agent-compare-{task}"))
                    .font(type_::MONO_CAPTION)
                    .color(p.text_secondary)
                    .truncate_fade(),
            );
        }
    }
    col
}

fn approvals_section(agent: &AgentReviewState, p: &PaintTokens) -> El {
    let mut col = col()
        .key("agent-approvals")
        .role("region")
        .label("Permission approvals")
        .w_full()
        .gap(space::S1)
        .child(section(
            &format!(
                "Single-use approvals ({} pending)",
                agent.pending_approvals().len()
            ),
            "agent-approvals-title",
            p,
        ));
    if agent.approvals.is_empty() {
        col = col.child(
            text("No approval requests")
                .key("agent-approvals-empty")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );
    }
    for (i, item) in agent.approvals.iter().enumerate() {
        let selected = agent.selected_approval.as_deref() == Some(item.approval_id.as_str());
        col = col.child(
            row()
                .key(format!("agent-approval-{i}"))
                .role("row")
                .label(format!(
                    "{} {} {} (single-use, digest {})",
                    item.tool, item.permission, item.status, item.request_digest
                ))
                .checked(selected)
                .w_full()
                .px(space::S2)
                .gap(space::S2)
                .items_center()
                .fill(if selected {
                    p.accent_selection_bg
                } else {
                    p.control
                })
                .border(
                    1.0,
                    if selected {
                        p.accent_selection_border
                    } else {
                        p.separator
                    },
                )
                .child(
                    text(format!("{} · {}", item.tool, item.status))
                        .font(type_::MONO_CAPTION)
                        .color(if item.status == "pending" {
                            p.warning
                        } else {
                            p.text_secondary
                        })
                        .truncate_fade(),
                ),
        );
        if item.status == "pending" {
            let grant_id = item.approval_id.clone();
            let deny_id = grant_id.clone();
            let mut actions = row()
                .key(format!("agent-approval-actions-{i}"))
                .w_full()
                .gap(space::S1)
                .px(space::S2);
            actions = actions.child(
                row()
                    .key(format!("agent-approval-grant-{i}"))
                    .role("button")
                    .label("Grant")
                    .h(18.0)
                    .px(space::S2)
                    .center_y()
                    .radius(p.radius_sm)
                    .fill(p.control)
                    .border(1.0, p.card_border)
                    .child(text("Grant").font(type_::MONO_CAPTION).color(p.text))
                    .on_press(move |st: &mut State, _: &mut Tx| {
                        decide_approval(st, &grant_id, true);
                    }),
            );
            actions = actions.child(
                row()
                    .key(format!("agent-approval-deny-{i}"))
                    .role("button")
                    .label("Deny")
                    .h(18.0)
                    .px(space::S2)
                    .center_y()
                    .radius(p.radius_sm)
                    .fill(p.control)
                    .border(1.0, p.card_border)
                    .child(text("Deny").font(type_::MONO_CAPTION).color(p.danger))
                    .on_press(move |st: &mut State, _: &mut Tx| {
                        decide_approval(st, &deny_id, false);
                    }),
            );
            col = col.child(actions);
        }
    }
    col
}

impl fmt::Display for ApprovalItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} {} on {} ({})",
            self.approval_id, self.tool, self.permission, self.repo, self.status
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_review::annotations::{Finding, FindingLocation, FindingSeverity, SuggestedPatch};

    fn sample_state() -> State {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut state = State::default();
        let path = PathBuf::from(format!(
            "{}/hallmark-agent-review-unit-{}-{}",
            std::env::temp_dir().display(),
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        state.agent_review.repo_root = Some(path.clone());
        state.agent_review.loaded = true;
        state.agent_review.panel_open = true;
        state
    }

    #[test]
    fn suggestions_require_explicit_confirmation_before_writing() {
        let mut state = sample_state();
        let root = state.agent_review.repo_root.clone().unwrap();
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        let key = diff_digest(&state.diff_view.diff);
        state.agent_review.diff_key = key.clone();
        std::fs::write(root.join("src/lib.rs"), "old\n").unwrap();
        let finding = Finding::new(
            "f-1",
            "agent",
            FindingSeverity::Warning,
            FindingLocation::new("src/lib.rs", FindingDiffSide::New, 1),
            "replace",
            key,
        )
        .with_suggestion(SuggestedPatch::new("src/lib.rs", "new\n"));
        state
            .agent_review
            .metadata
            .findings
            .record(finding)
            .unwrap();
        sync_view(&mut state);

        request_apply(&mut state, "f-1");
        assert!(state.agent_review.pending_suggestion.is_some());
        assert_eq!(
            std::fs::read_to_string(root.join("src/lib.rs")).unwrap(),
            "old\n"
        );

        apply_confirmed(&mut state);
        assert!(state.agent_review.pending_suggestion.is_none());
        assert_eq!(
            std::fs::read_to_string(root.join("src/lib.rs")).unwrap(),
            "new\n"
        );
        assert_eq!(
            state
                .agent_review
                .metadata
                .findings
                .get("f-1")
                .unwrap()
                .status,
            hallmark_review::annotations::FindingStatus::Applied
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejecting_unsafe_suggestion_paths_prevents_traversal() {
        assert!(!safe_relative_path("../escape"));
        assert!(!safe_relative_path("/etc/passwd"));
        assert!(!safe_relative_path("a/../../b"));
        assert!(safe_relative_path("src/lib.rs"));
    }

    #[test]
    fn dismissing_a_finding_removes_its_inline_annotation() {
        let mut state = sample_state();
        let key = diff_digest(&state.diff_view.diff);
        state.agent_review.diff_key = key.clone();
        state
            .agent_review
            .metadata
            .findings
            .record(Finding::new(
                "f-dismiss",
                "agent",
                FindingSeverity::High,
                FindingLocation::new("src/lib.rs", FindingDiffSide::New, 1),
                "bug",
                key,
            ))
            .unwrap();
        sync_view(&mut state);
        assert_eq!(state.diff_view.annotations.len(), 1);
        assert!(
            state
                .diff_view
                .annotation_marker(&state.diff_view.annotations[0].anchor)
                .is_some()
        );
        dismiss_finding(&mut state, "f-dismiss");
        assert!(state.diff_view.annotations.is_empty());
        let root = state.agent_review.repo_root.clone().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn approval_decisions_are_surfaced_in_the_panel_state() {
        let mut state = sample_state();
        state.agent_review.approvals.push(ApprovalItem {
            approval_id: "a-1".to_owned(),
            tool: "hallmark.comment".to_owned(),
            repo: "r1".to_owned(),
            permission: "comment".to_owned(),
            request_digest: "deadbeef".to_owned(),
            status: "pending".to_owned(),
        });
        decide_approval(&mut state, "a-1", true);
        assert_eq!(state.agent_review.pending_approvals().len(), 0);
        assert_eq!(state.agent_review.approvals[0].status, "granted");
        let root = state.agent_review.repo_root.clone().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }
}

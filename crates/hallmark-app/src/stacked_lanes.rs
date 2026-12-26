//! M7 stacked lanes and dependent branches UI (issue #121).
//!
//! Builds on [`hallmark_git::stacked`] for local branch topology and safe restacking and on
//! [`hallmark_forge::github::stacked`] for PR stack badges. A `+` button on a lane header
//! requests a child branch whose base is the current tip; dragging a branch between stacks or
//! reordering within one plans a `restack_branch` / `restack_stack` operation. Every mutation is
//! gated by an explicit approval preview: `RestackApproval::RequireConfirmation` is probed first,
//! and `RestackApproval::Confirmed` is only passed after the user confirms. `StackOps` writes a
//! `refs/stack-backup/<branch>/<old-tip>` ref before any rebase, and the backup ref is surfaced
//! in the status bar and Operations Timeline. This module never pushes or creates a PR.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use hallmark_forge::github::stacked::{StackCiState, StackPrNode, StackView};
use hallmark_git::process::block_on;
use hallmark_git::{
    LocalStackGraph, RestackApproval, RestackOutcome, RestackReport, StackBranch,
    StackBranchSnapshot, StackError, StackLink, StackTopology, build_local_stack_graph,
};
use serde::{Deserialize, Serialize};

use crate::State;
use crate::operations_timeline::{self, SessionMetadataSnapshot};
use crate::session::{Session, SessionKind, SessionLane, unix_now};
use rune::Waker;

/// UI state for stacked lanes, approval previews and stack PR badges.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StackedLanesState {
    /// Local stack topology inferred from branch ancestry and explicit links.
    pub local_graph: Option<LocalStackGraph>,
    /// PR stack views from `hallmark_forge::github::stacked` (loaded from a fixture in E2E).
    pub pr_views: Vec<StackView>,
    /// Explicit base→head links created through this UI, also used for demo sessions.
    pub explicit_links: Vec<StackLink>,
    /// Mutation awaiting explicit user confirmation.
    pub pending: Option<PendingStackAction>,
    /// Plain-language outcome of the last stack operation, including backup refs.
    pub notice: Option<String>,
    /// Index of the stack selected for full-stack restack commands.
    pub selected_stack: usize,
}

/// One stack mutation waiting for explicit approval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PendingStackAction {
    /// Create a dependent child branch at the parent's tip.
    CreateChild { parent: String, name: String },
    /// Replay one branch onto a new base with `restack_branch`.
    RestackBranch {
        branch: String,
        old_base: Option<String>,
        new_base: String,
    },
    /// Replay an ordered stack onto its trunk with `restack_stack`.
    RestackStack {
        branches: Vec<String>,
        trunk: String,
    },
}

impl PendingStackAction {
    /// Plain-language description shown in the approval bar and status line.
    #[must_use]
    pub fn description(&self) -> String {
        match self {
            Self::CreateChild { parent, name } => {
                format!("Create dependent branch {name} with base = tip of {parent}")
            }
            Self::RestackBranch {
                branch,
                old_base,
                new_base,
            } => format!(
                "Restack {branch} from {} onto {new_base} (backup ref before rewrite)",
                old_base.as_deref().unwrap_or("merge base")
            ),
            Self::RestackStack { branches, trunk } => {
                format!(
                    "Restack {} from {trunk} (backup refs before rewrite)",
                    branches.join(" → ")
                )
            }
        }
    }

    /// Short label for the approval bar.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::CreateChild { .. } => "Create dependent branch",
            Self::RestackBranch { .. } => "Restack branch",
            Self::RestackStack { .. } => "Restack stack",
        }
    }
}

/// Visual place of one branch in its stack (all indices are 1-based).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StackPosition {
    pub stack_index: usize,
    pub stack_count: usize,
    pub stack_size: usize,
    pub position: usize,
    pub depth: usize,
}

impl StackPosition {
    /// Compact badge text, e.g. `stack 1/2 · #3/4 · depth 2`.
    #[must_use]
    pub fn badge(&self) -> String {
        format!(
            "stack {}/{} · #{}/{} · depth {}",
            self.stack_index, self.stack_count, self.position, self.stack_size, self.depth
        )
    }
}

/// Stack PR status derived from [`hallmark_forge::github::stacked`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackPrBadge {
    pub number: u64,
    pub base_pr: Option<u64>,
    pub child_prs: Vec<u64>,
    pub ci: StackCiState,
    pub needs_restack: bool,
    pub base_merged: bool,
    /// Badge text with base/target PR numbers, CI state and restack/base-merged hints.
    pub text: String,
}

impl StackPrBadge {
    /// Builds a badge for `branch` from one [`StackView`], if the branch has a PR in it.
    #[must_use]
    pub fn from_view(view: &StackView, branch: &str) -> Option<Self> {
        let node = view.prs.iter().find(|node| {
            node.branch == branch || node.branch.strip_prefix("refs/heads/") == Some(branch)
        })?;
        Self::from_node(view, node)
    }

    /// Builds a badge for one PR node, resolving its parent and children in `view`.
    #[must_use]
    pub fn from_node(view: &StackView, node: &StackPrNode) -> Option<Self> {
        let base_pr = view
            .prs
            .iter()
            .find(|parent| {
                parent.children.contains(&node.number)
                    || parent.branch == node.base
                    || parent.branch == format!("refs/heads/{}", node.base)
            })
            .map(|parent| parent.number)
            .filter(|&number| number != node.number);
        let status = &node.status;
        let base_label = base_pr.map_or_else(|| node.base.clone(), |number| format!("#{number}"));
        let mut parts = vec![format!(
            "#{} (base {base_label} → #{})",
            node.number, node.number
        )];
        if !node.children.is_empty() {
            parts.push(format!(
                "child {}",
                node.children
                    .iter()
                    .map(|number| format!("#{number}"))
                    .collect::<Vec<_>>()
                    .join(",")
            ));
        }
        match status.ci {
            StackCiState::Passing => parts.push("CI passing".to_owned()),
            StackCiState::Failing => parts.push("CI failing".to_owned()),
            StackCiState::Pending => parts.push("CI pending".to_owned()),
            StackCiState::Running => parts.push("CI running".to_owned()),
            StackCiState::Unknown => {}
        }
        if status.needs_rebase {
            parts.push("needs restack".to_owned());
        }
        if status.base_merged {
            parts.push("base merged".to_owned());
        }
        if status.conflicts {
            parts.push("conflicts".to_owned());
        }
        Some(Self {
            number: node.number,
            base_pr,
            child_prs: node.children.clone(),
            ci: status.ci,
            needs_restack: status.needs_rebase,
            base_merged: status.base_merged,
            text: parts.join(" · "),
        })
    }
}

/// Pure plan for moving `branch` onto `target`'s tip in `graph`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StackMovePlan {
    Noop,
    /// Replay one branch onto its new parent with `restack_branch`.
    MoveToStack {
        branch: String,
        old_base: Option<String>,
        new_base: String,
    },
}

/// Typed drag payload for moving a branch between stacks or within one stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackBranchDrag {
    pub branch: String,
    pub from_stack: String,
    pub from_index: usize,
}

/// Off-thread stack operation queued by [`State::dispatch_stacked`].
#[derive(Clone, Debug)]
pub enum StackedAction {
    Refresh,
    CreateChild {
        parent: String,
        name: String,
        before: Option<SessionMetadataSnapshot>,
    },
    RestackBranch {
        branch: String,
        old_base: Option<String>,
        new_base: String,
        before: Option<SessionMetadataSnapshot>,
    },
    RestackStack {
        branches: Vec<String>,
        trunk: String,
        before: Option<SessionMetadataSnapshot>,
    },
}

/// Result of an off-thread stack operation.
#[derive(Clone, Debug)]
pub enum StackedEvent {
    Refreshed(LocalStackGraph),
    CreatedChild {
        branch: StackBranch,
        parent: String,
        notice: String,
        before: Option<SessionMetadataSnapshot>,
    },
    Restacked {
        report: RestackReport,
        notice: String,
        before: Option<SessionMetadataSnapshot>,
    },
    Error(String),
}

/// Trunk branch used as the root of local stack inference.
#[must_use]
pub fn trunk_name(s: &State) -> String {
    s.workspace_bar
        .target_branch
        .clone()
        .filter(|name| !name.is_empty() && name != "No target")
        .unwrap_or_else(|| "main".to_owned())
}

/// Seeds one Stack session from the loaded local stack graph (opt-in for headless E2E).
///
/// Existing M7 scenarios seed their own demo tabs, so this is only called when
/// `HALLMARK_STACK_LANES=1`.
pub fn seed_stack_session(s: &mut State) -> bool {
    let Some(graph) = s.stacked_lanes.local_graph.clone() else {
        return false;
    };
    let Some(root) = graph.stacks.first().map(|stack| stack.root.clone()) else {
        return false;
    };
    let mut branches: Vec<&StackBranch> = graph.branches.iter().collect();
    branches.sort_by(|a, b| (a.depth, a.name.as_str()).cmp(&(b.depth, b.name.as_str())));
    let repo = s
        .repo_id
        .clone()
        .unwrap_or_else(|| hallmark_core::RepoId::new("workspace"));
    let mut session = Session::new(
        SessionKind::Stack,
        format!("Stack: {root}"),
        repo,
        unix_now(),
    );
    session.target_branch = Some(root);
    for branch in branches {
        let mut lane = SessionLane::new(branch.name.clone(), branch.name.clone());
        lane.change_id = Some(hallmark_core::ChangeId::new(branch.target.as_str()));
        session.lanes.push(lane);
    }
    let _ = s.sessions.add(session);
    true
}

/// Visual position of `branch` in the inferred local graph or the UI's explicit links.
#[must_use]
pub fn stack_position(s: &State, branch: &str) -> Option<StackPosition> {
    if let Some(graph) = &s.stacked_lanes.local_graph {
        let stack_index = graph
            .stacks
            .iter()
            .position(|stack| stack.branches.iter().any(|b| b.name == branch))?;
        let stack = &graph.stacks[stack_index];
        let position = stack.branches.iter().position(|b| b.name == branch)? + 1;
        let depth = graph.branch(branch).map_or(position - 1, |b| b.depth);
        return Some(StackPosition {
            stack_index: stack_index + 1,
            stack_count: graph.stacks.len(),
            stack_size: stack.branches.len(),
            position,
            depth,
        });
    }
    let links = &s.stacked_lanes.explicit_links;
    if !links
        .iter()
        .any(|link| link.base == branch || link.head == branch)
    {
        return None;
    }
    let parent_of: BTreeMap<&str, &str> = links
        .iter()
        .map(|link| (link.head.as_str(), link.base.as_str()))
        .collect();
    let mut chain = vec![branch.to_owned()];
    let mut current = branch;
    while let Some(parent) = parent_of.get(current) {
        if chain.iter().any(|name| name == *parent) {
            break;
        }
        chain.push((*parent).to_owned());
        current = parent;
    }
    chain.reverse();
    let position = chain.len();
    let mut descendants = vec![branch.to_owned()];
    let mut max_depth = position;
    loop {
        let mut next: Vec<String> = links
            .iter()
            .filter(|link| descendants.iter().any(|name| name == &link.base))
            .map(|link| link.head.clone())
            .collect();
        if next.is_empty() || max_depth > links.len() + 1 {
            break;
        }
        max_depth += 1;
        descendants.append(&mut next);
    }
    Some(StackPosition {
        stack_index: 1,
        stack_count: 1,
        stack_size: max_depth,
        position,
        depth: position.saturating_sub(1),
    })
}

/// Stack PR badge for `branch`, when a loaded [`StackView`] contains its PR.
#[must_use]
pub fn stack_pr_badge(s: &State, branch: &str) -> Option<StackPrBadge> {
    for view in &s.stacked_lanes.pr_views {
        if let Some(badge) = StackPrBadge::from_view(view, branch) {
            return Some(badge);
        }
    }
    None
}

/// Loads serialized `Vec<StackView>` from `HALLMARK_STACK_VIEWS` when provided (headless E2E).
#[must_use]
pub fn load_pr_views_from_env() -> Vec<StackView> {
    let Ok(path) = std::env::var("HALLMARK_STACK_VIEWS") else {
        return Vec::new();
    };
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Vec<StackView>>(&text).ok())
        .unwrap_or_default()
}

/// Generates the next unused child branch name below `parent`.
#[must_use]
pub fn next_child_name(s: &State, parent: &str) -> String {
    let mut used: BTreeSet<String> =
        s.stacked_lanes
            .local_graph
            .as_ref()
            .map_or_else(BTreeSet::new, |graph| {
                graph
                    .branches
                    .iter()
                    .map(|branch| branch.name.clone())
                    .collect()
            });
    used.extend(
        s.stacked_lanes
            .explicit_links
            .iter()
            .map(|link| link.head.clone()),
    );
    for session in s.sessions.sessions() {
        used.extend(session.lanes.iter().map(|lane| lane.id.clone()));
    }
    // Flatten slashes so `refs/heads/stack/a-child-1` never collides with the existing
    // `refs/heads/stack/a` ref (Git forbids directory/file ref conflicts).
    let prefix = parent.replace('/', "-");
    for seq in 1..=999 {
        let name = format!("{prefix}-child-{seq}");
        if !used.contains(&name) {
            return name;
        }
    }
    format!("{prefix}-child-{}", unix_now())
}

/// Computes a deterministic, acyclic plan for moving `branch` relative to `target`.
///
/// A branch can never be moved into one of its own descendants, and trunk roots stay anchored.
pub fn plan_move(
    graph: &LocalStackGraph,
    branch: &str,
    target: &str,
) -> Result<StackMovePlan, String> {
    if branch == target {
        return Ok(StackMovePlan::Noop);
    }
    let Some(branch_node) = graph.branch(branch) else {
        return Err(format!("Branch not found: {branch}"));
    };
    if graph.branch(target).is_none() {
        return Err(format!("Target branch not found: {target}"));
    }
    let parent_of: BTreeMap<&str, &str> = graph
        .links
        .iter()
        .map(|link| (link.head.as_str(), link.base.as_str()))
        .collect();
    let mut cursor = target;
    for _ in 0..=graph.links.len() {
        if cursor == branch {
            return Err(format!(
                "Cannot move {branch} into its own descendant {target}"
            ));
        }
        match parent_of.get(cursor) {
            Some(parent) => cursor = parent,
            None => break,
        }
    }
    if branch_node.base.is_none() {
        return Err(format!("Stack root {branch} is anchored"));
    }
    // Validate that the resulting parent pointers stay acyclic before proposing a rebase.
    links_after_move(graph, branch, target)?;
    Ok(StackMovePlan::MoveToStack {
        branch: branch.to_owned(),
        old_base: branch_node.base.clone(),
        new_base: target.to_owned(),
    })
}

/// Resulting base→head links after applying [`plan_move`], validated for acyclicity.
pub fn links_after_move(
    graph: &LocalStackGraph,
    branch: &str,
    target: &str,
) -> Result<Vec<StackLink>, String> {
    if branch == target {
        return Ok(graph.links.clone());
    }
    if graph.branch(branch).is_none() {
        return Err(format!("Branch not found: {branch}"));
    }
    if graph.branch(target).is_none() {
        return Err(format!("Target branch not found: {target}"));
    }
    let mut links: Vec<StackLink> = graph
        .links
        .iter()
        .filter(|link| link.head != branch)
        .cloned()
        .collect();
    links.push(StackLink {
        base: target.to_owned(),
        head: branch.to_owned(),
    });
    let snapshots = graph
        .branches
        .iter()
        .map(|b| StackBranchSnapshot {
            name: b.name.clone(),
            target: b.target.clone(),
            is_head: b.is_head,
        })
        .collect();
    let trunk = graph
        .stacks
        .iter()
        .find(|stack| stack.root == "main" || stack.root == "master")
        .map(|stack| stack.root.clone())
        .or_else(|| graph.stacks.first().map(|stack| stack.root.clone()));
    let validated = build_local_stack_graph(&StackTopology {
        branches: snapshots,
        ancestry: Vec::new(),
        explicit_links: links.clone(),
        trunk,
    })
    .map_err(|err| err.to_string())?;
    if validated.links.len() != links.len() {
        return Err("move introduced conflicting stack links".to_owned());
    }
    Ok(links)
}

/// Requests creation of a dependent branch at `parent`'s current tip, awaiting approval.
pub fn request_create_child(s: &mut State, parent: &str) {
    let name = next_child_name(s, parent);
    if let Err(err) = check_approval_gate(
        s,
        &PendingStackAction::CreateChild {
            parent: parent.to_owned(),
            name: name.clone(),
        },
    ) {
        s.set_status(err);
        return;
    }
    s.stacked_lanes.pending = Some(PendingStackAction::CreateChild {
        parent: parent.to_owned(),
        name,
    });
    s.set_status(format!(
        "Dependent branch pending approval: {} (confirm with mod+shift+enter)",
        s.stacked_lanes
            .pending
            .as_ref()
            .expect("pending set")
            .description()
    ));
}

/// Requests a stack move for a drag or keyboard action, awaiting approval.
pub fn request_stack_move(s: &mut State, branch: &str, target: &str) {
    let Some(graph) = s.stacked_lanes.local_graph.clone() else {
        // Demo sessions have no Git backend: still require an explicit confirmation step.
        if branch == target {
            s.set_status("Drop onto a different lane to move a branch");
            return;
        }
        s.stacked_lanes.pending = Some(PendingStackAction::RestackBranch {
            branch: branch.to_owned(),
            old_base: None,
            new_base: target.to_owned(),
        });
        s.set_status(format!(
            "Dependent branch move pending approval: {} (confirm with mod+shift+enter)",
            s.stacked_lanes
                .pending
                .as_ref()
                .expect("pending set")
                .description()
        ));
        return;
    };
    let action = match plan_move(&graph, branch, target) {
        Ok(StackMovePlan::Noop) => {
            s.set_status("Branch is already at that position");
            return;
        }
        Ok(StackMovePlan::MoveToStack {
            branch,
            old_base,
            new_base,
        }) => PendingStackAction::RestackBranch {
            branch,
            old_base,
            new_base,
        },
        Err(err) => {
            s.set_status(err);
            return;
        }
    };
    if let Err(err) = check_approval_gate(s, &action) {
        s.set_status(err);
        return;
    }
    s.set_status(format!(
        "Restack pending approval: {} (confirm with mod+shift+enter)",
        action.description()
    ));
    s.stacked_lanes.pending = Some(action);
}

/// Requests moving the active branch one position up/down in its stack (keyboard alternative).
pub fn request_stack_shift(s: &mut State, delta: isize) {
    let Some(graph) = s.stacked_lanes.local_graph.clone() else {
        s.set_status("Stack reorder requires an open Git repository with local stacks");
        return;
    };
    let Some(branch) = active_branch(s) else {
        s.set_status("No active branch selected for stack reorder");
        return;
    };
    let Some(stack) = graph.stack_for(&branch) else {
        s.set_status(format!("Branch {branch} is not in a local stack"));
        return;
    };
    let current = stack
        .branches
        .iter()
        .position(|b| b.name == branch)
        .unwrap_or(0);
    let next = current as isize + delta;
    if next < 1 || next >= stack.branches.len() as isize {
        s.set_status(format!("No stack neighbour for {branch} in that direction"));
        return;
    }
    request_stack_move(s, &branch, &stack.branches[next as usize].name);
}

/// Requests moving the active branch onto the tip of the next stack (keyboard alternative).
pub fn request_stack_move_next_stack(s: &mut State) {
    let Some(graph) = s.stacked_lanes.local_graph.clone() else {
        s.set_status("Moving between stacks requires an open Git repository");
        return;
    };
    if graph.stacks.len() < 2 {
        s.set_status("Need at least two stacks to move a branch between them");
        return;
    }
    let Some(branch) = active_branch(s) else {
        s.set_status("No active branch selected for stack move");
        return;
    };
    let current_stack = graph
        .stacks
        .iter()
        .position(|stack| stack.branches.iter().any(|b| b.name == branch));
    let next_stack = (current_stack.map_or(0, |index| index + 1)) % graph.stacks.len();
    let target = graph.stacks[next_stack]
        .branches
        .last()
        .map(|b| b.name.clone())
        .expect("stack has at least two branches");
    request_stack_move(s, &branch, &target);
}

fn active_branch(s: &State) -> Option<String> {
    s.sessions
        .active()
        .and_then(|session| session.active_lane())
        .map(|lane| lane.id.clone())
        .filter(|id| !id.is_empty() && id != "@")
}

/// Requests a full restack of the active stack, awaiting approval.
pub fn request_restack_active(s: &mut State) {
    let Some(graph) = s.stacked_lanes.local_graph.clone() else {
        s.set_status("Restack requires an open Git repository with local stacks");
        return;
    };
    let stack = graph
        .stacks
        .get(
            s.stacked_lanes
                .selected_stack
                .min(graph.stacks.len().saturating_sub(1)),
        )
        .or_else(|| graph.stacks.first())
        .cloned();
    let Some(stack) = stack else {
        s.set_status("No stack to restack");
        return;
    };
    let branches: Vec<String> = stack
        .branches
        .iter()
        .filter(|branch| branch.name != stack.root)
        .map(|branch| branch.name.clone())
        .collect();
    if branches.is_empty() {
        s.set_status(format!("Stack {} is empty", stack.root));
        return;
    }
    let action = PendingStackAction::RestackStack {
        branches,
        trunk: stack.root,
    };
    if let Err(err) = check_approval_gate(s, &action) {
        s.set_status(err);
        return;
    }
    s.set_status(format!(
        "Restack pending approval: {} (confirm with mod+shift+enter)",
        action.description()
    ));
    s.stacked_lanes.pending = Some(action);
}

/// Proves the `hallmark_git::stacked` approval gate before any mutation is queued.
fn check_approval_gate(s: &State, action: &PendingStackAction) -> Result<(), String> {
    let Some((backend, _repo, root)) = repo_paths(s) else {
        return Ok(());
    };
    let ops = backend.stack_ops();
    let result = match action {
        PendingStackAction::CreateChild { parent, name } => block_on(ops.create_child_branch(
            &root,
            parent,
            name,
            RestackApproval::RequireConfirmation,
        ))
        .map(|_| ()),
        PendingStackAction::RestackBranch {
            branch,
            old_base,
            new_base,
        } => block_on(ops.restack_branch(
            &root,
            branch,
            old_base.as_deref(),
            new_base,
            RestackApproval::RequireConfirmation,
        ))
        .map(|_| ()),
        PendingStackAction::RestackStack { branches, trunk } => block_on(ops.restack_stack(
            &root,
            branches,
            trunk,
            RestackApproval::RequireConfirmation,
        ))
        .map(|_| ()),
    };
    match result {
        Err(StackError::ApprovalRequired { .. }) => Ok(()),
        Ok(()) => Err("Approval gate did not block unconfirmed stack mutation".to_owned()),
        Err(err) => Err(format!("Stack operation blocked: {err}")),
    }
}

/// Confirms the pending stack action, dispatching the approved Git operation.
pub fn confirm_pending(s: &mut State, _tx: &mut rune::Tx) {
    let Some(action) = s.stacked_lanes.pending.take() else {
        s.set_status("No stack operation awaiting approval");
        return;
    };
    let before = operations_timeline::capture_active_session_metadata(s);
    let description = action.description();
    if repo_paths(s).is_none() {
        apply_demo_action(s, &action, before);
        s.set_status(format!("Confirmed (demo): {description}"));
        return;
    }
    s.set_status(format!(
        "Confirmed: {description} (backup refs are recorded before rewriting)"
    ));
    s.dispatch_stacked(match action {
        PendingStackAction::CreateChild { parent, name } => StackedAction::CreateChild {
            parent,
            name,
            before,
        },
        PendingStackAction::RestackBranch {
            branch,
            old_base,
            new_base,
        } => StackedAction::RestackBranch {
            branch,
            old_base,
            new_base,
            before,
        },
        PendingStackAction::RestackStack { branches, trunk } => StackedAction::RestackStack {
            branches,
            trunk,
            before,
        },
    });
}

/// Cancels the pending approval gate without touching Git refs.
pub fn cancel_pending(s: &mut State, _tx: &mut rune::Tx) {
    if s.stacked_lanes.pending.take().is_some() {
        s.set_status("Cancelled stack operation — no branches were changed");
    } else {
        s.set_status("No stack operation awaiting approval");
    }
}

fn apply_demo_action(
    s: &mut State,
    action: &PendingStackAction,
    before: Option<SessionMetadataSnapshot>,
) {
    match action {
        PendingStackAction::CreateChild { parent, name } => {
            s.stacked_lanes.explicit_links.push(StackLink {
                base: parent.clone(),
                head: name.clone(),
            });
            if let Some(id) = s.sessions.active_id().cloned() {
                let index = s
                    .sessions
                    .add_lane(&id, SessionLane::new(name.clone(), name.clone()))
                    .ok();
                if let Some(index) = index {
                    let _ = s.sessions.select_lane(&id, index);
                }
            }
            s.stacked_lanes.notice = Some(format!(
                "Created dependent branch {name} at tip of {parent}"
            ));
            operations_timeline::record_session_operation(
                s,
                format!("Created dependent branch {name}"),
                format!("Base: {parent}; no push or PR created"),
                Vec::new(),
                before,
            );
        }
        PendingStackAction::RestackBranch {
            branch, new_base, ..
        } => {
            s.stacked_lanes.notice = Some(format!("Restacked {branch} onto {new_base} (demo)"));
        }
        PendingStackAction::RestackStack { branches, trunk } => {
            s.stacked_lanes.notice = Some(format!(
                "Restacked {} onto {trunk} (demo)",
                branches.join(" → ")
            ));
        }
    }
}

fn repo_paths(
    s: &State,
) -> Option<(
    Arc<hallmark_git::GitBackend>,
    hallmark_core::RepoId,
    PathBuf,
)> {
    let backend = Arc::clone(s.backend.as_ref()?);
    let repo = s.repo_id.clone()?;
    let (root, _) = backend.repo_paths(&repo).ok()?;
    Some((backend, repo, root))
}

/// Performs one approved stack operation on the real repository.
#[must_use]
pub fn perform_stacked(
    backend: Option<&Arc<hallmark_git::GitBackend>>,
    repo: Option<&hallmark_core::RepoId>,
    action: StackedAction,
) -> StackedEvent {
    let Some(backend) = backend else {
        return StackedEvent::Error("No repository open for stack operation".to_owned());
    };
    let Some(repo) = repo else {
        return StackedEvent::Error("No repository id for stack operation".to_owned());
    };
    let Ok((root, _)) = backend.repo_paths(repo) else {
        return StackedEvent::Error("Could not resolve repository path".to_owned());
    };
    let ops = backend.stack_ops();
    let trunk = "main";
    let explicit: Vec<StackLink> = Vec::new();
    let result: Result<String, StackError> = match action {
        StackedAction::Refresh => {
            return match block_on(ops.local_stack(&root, Some(trunk), &explicit)) {
                Ok(graph) => StackedEvent::Refreshed(graph),
                Err(err) => StackedEvent::Error(err.to_string()),
            };
        }
        StackedAction::CreateChild {
            parent,
            name,
            before,
        } => match block_on(ops.create_child_branch(
            &root,
            &parent,
            &name,
            RestackApproval::Confirmed,
        )) {
            Ok(branch) => {
                let notice = format!("Created dependent branch {name} at tip of {parent}");
                return StackedEvent::CreatedChild {
                    branch,
                    parent,
                    notice,
                    before,
                };
            }
            Err(err) => Err(err),
        },
        StackedAction::RestackBranch {
            branch,
            old_base,
            new_base,
            before,
        } => match block_on(ops.restack_branch(
            &root,
            &branch,
            old_base.as_deref(),
            &new_base,
            RestackApproval::Confirmed,
        )) {
            Ok(outcome) => {
                let report = RestackReport {
                    completed: vec![outcome],
                    ..RestackReport::default()
                };
                let notice = format_restack_notice(&report);
                return StackedEvent::Restacked {
                    report,
                    notice,
                    before,
                };
            }
            Err(err) => Err(err),
        },
        StackedAction::RestackStack {
            branches,
            trunk,
            before,
        } => {
            match block_on(ops.restack_stack(&root, &branches, &trunk, RestackApproval::Confirmed))
            {
                Ok(report) => {
                    let notice = format_restack_notice(&report);
                    return StackedEvent::Restacked {
                        report,
                        notice,
                        before,
                    };
                }
                Err(err) => Err(err),
            }
        }
    };
    StackedEvent::Error(result.unwrap_err().to_string())
}

fn format_restack_notice(report: &RestackReport) -> String {
    let backups: Vec<&str> = report
        .completed
        .iter()
        .filter(|outcome| outcome.rewritten)
        .map(|RestackOutcome { backup_ref, .. }| backup_ref.as_str())
        .collect();
    if let Some(failed) = &report.failed {
        format!(
            "Restack stopped at {} ({}); completed {} branch(es); backup refs: {}",
            failed.branch,
            failed.message.lines().next().unwrap_or("conflict"),
            report.completed.len(),
            if backups.is_empty() {
                "none".to_owned()
            } else {
                backups.join(", ")
            }
        )
    } else {
        format!(
            "Restacked {} branch(es); backup refs: {}",
            report.completed.len(),
            if backups.is_empty() {
                "none needed (no commits rewritten)".to_owned()
            } else {
                backups.join(", ")
            }
        )
    }
}

/// Applies one off-thread stack event to UI state, session lanes and the timeline.
pub fn handle_stacked_event(s: &mut State, event: StackedEvent) {
    match event {
        StackedEvent::Refreshed(graph) => {
            s.stacked_lanes.local_graph = Some(graph);
        }
        StackedEvent::CreatedChild {
            branch,
            parent,
            notice,
            before,
        } => {
            s.stacked_lanes.explicit_links.push(StackLink {
                base: parent.clone(),
                head: branch.name.clone(),
            });
            if let Some(id) = s.sessions.active_id().cloned()
                && s.sessions
                    .find(&id)
                    .is_some_and(|session| !session.lanes.iter().any(|lane| lane.id == branch.name))
            {
                let index = s
                    .sessions
                    .add_lane(
                        &id,
                        SessionLane::new(branch.name.clone(), branch.name.clone()),
                    )
                    .unwrap_or(0);
                let _ = s.sessions.select_lane(&id, index);
            }
            s.stacked_lanes.notice = Some(notice.clone());
            s.set_status(format!("{notice}; no push or PR created"));
            operations_timeline::record_session_operation(
                s,
                format!("Created dependent branch {}", branch.name),
                format!("Base: {parent}; no push or PR created"),
                Vec::new(),
                before,
            );
            refresh_local_graph(s);
        }
        StackedEvent::Restacked {
            report,
            notice,
            before,
        } => {
            s.stacked_lanes.notice = Some(notice.clone());
            s.set_status(notice.clone());
            let detail = if report.failed.is_some() {
                format!("{notice}; resolved branches remain available at their backup refs")
            } else {
                notice.clone()
            };
            operations_timeline::record_session_operation(
                s,
                "Restacked dependent branches".to_owned(),
                detail,
                Vec::new(),
                before,
            );
            refresh_local_graph(s);
        }
        StackedEvent::Error(err) => {
            s.stacked_lanes.notice = Some(err.clone());
            s.set_status(format!("Stack operation failed: {err}"));
        }
    }
}

fn refresh_local_graph(s: &mut State) {
    let Some((backend, repo, _)) = repo_paths(s) else {
        return;
    };
    let trunk = trunk_name(s);
    match block_on(backend.local_stack(&repo, Some(&trunk), &[])) {
        Ok(graph) => s.stacked_lanes.local_graph = Some(graph),
        Err(err) => s.set_status(format!("Could not refresh stack graph: {err}")),
    }
}

/// Dispatches a stack action on Rune's task pool, or synchronously in headless mode.
impl State {
    /// Queues an approved stack operation off thread (synchronously for headless E2E).
    pub fn dispatch_stacked(&mut self, action: StackedAction) {
        if self.headless {
            let event = perform_stacked(self.backend.as_ref(), self.repo_id.as_ref(), action);
            self.handle_stacked_event(event);
            return;
        }
        let Some(backend) = self.backend.clone() else {
            self.handle_stacked_event(StackedEvent::Error(
                "No repository open for stack operation".to_owned(),
            ));
            return;
        };
        let repo = self.repo_id.clone();
        let sink = Arc::clone(&self.stacked_events);
        let waker: Option<Waker> = self.waker.clone();
        let spawned = rune::task::spawn("hallmark-stacked", move || {
            let event = perform_stacked(Some(&backend), repo.as_ref(), action);
            sink.lock().unwrap_or_else(|e| e.into_inner()).push(event);
            if let Some(waker) = &waker {
                waker();
            }
        });
        if spawned.is_err() {
            self.handle_stacked_event(StackedEvent::Error(
                "Could not start stack operation task".to_owned(),
            ));
        }
    }

    /// Drains events emitted by off-thread stack tasks.
    pub fn take_stacked_events(&mut self) -> Vec<StackedEvent> {
        let mut events = self
            .stacked_events
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *events)
    }

    /// Applies one off-thread stack event.
    pub fn handle_stacked_event(&mut self, event: StackedEvent) {
        handle_stacked_event(self, event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_core::{
        CheckRun, CheckStatus, CommitId, ForgeKind, PullRequest, Remote, ReviewState, VcsBackend,
    };
    use hallmark_forge::github::detect_stacks;
    use hallmark_test::git::GitFixture;
    use proptest::prelude::*;

    fn remote() -> Remote {
        Remote {
            name: "origin".to_owned(),
            url: "https://github.com/acme/widget.git".to_owned(),
            forge: Some(ForgeKind::GitHub),
        }
    }

    fn pr(number: u64, head: &str, base: &str, state: ReviewState, ci: CheckStatus) -> PullRequest {
        PullRequest {
            id: number.to_string(),
            number,
            title: format!("PR {number}"),
            body: String::new(),
            state,
            author: hallmark_core::Author {
                name: "alice".to_owned(),
                email: String::new(),
            },
            source_branch: head.to_owned(),
            target_branch: base.to_owned(),
            source_repo: None,
            base_commit: CommitId(format!("base_{number}")),
            head_commit: CommitId(format!("head_{number}")),
            url: format!("https://github.com/acme/widget/pull/{number}"),
            draft: false,
            mergeable: None,
            reviewers: Vec::new(),
            comments: Vec::new(),
            checks: vec![CheckRun {
                id: "1".to_owned(),
                name: "ci".to_owned(),
                status: ci,
                conclusion: None,
                url: None,
                started_at: None,
                completed_at: None,
            }],
            updated_at: None,
            diff: hallmark_core::Diff::default(),
        }
    }

    #[test]
    fn stack_pr_badge_exposes_base_target_numbers_ci_and_hints() {
        let prs = vec![
            pr(
                11,
                "stack/a",
                "main",
                ReviewState::Merged,
                CheckStatus::Success,
            ),
            pr(
                12,
                "stack/b",
                "stack/a",
                ReviewState::Open,
                CheckStatus::Failure,
            ),
            pr(
                13,
                "stack/c",
                "stack/b",
                ReviewState::Open,
                CheckStatus::Pending,
            ),
        ];
        let views = detect_stacks(&prs, &remote());
        let view = &views[0];
        let badge = StackPrBadge::from_view(view, "stack/b").expect("badge");
        assert_eq!(badge.number, 12);
        assert_eq!(badge.base_pr, Some(11));
        assert_eq!(badge.child_prs, vec![13]);
        assert_eq!(badge.ci, StackCiState::Failing);
        assert!(badge.base_merged);
        assert!(badge.needs_restack);
        assert!(badge.text.contains("#12 (base #11 → #12)"));
        assert!(badge.text.contains("child #13"));
        assert!(badge.text.contains("CI failing"));
        assert!(badge.text.contains("needs restack"));
        assert!(badge.text.contains("base merged"));

        let mut state = State::new(0);
        state.stacked_lanes.pr_views = views;
        assert_eq!(stack_pr_badge(&state, "stack/b"), Some(badge));
        assert_eq!(stack_pr_badge(&state, "main"), None);
    }

    #[test]
    fn create_child_and_move_require_approval_before_git_mutation() {
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("stacked-ui").expect("init");
        repo.write_text("base.txt", "base\n").expect("write base");
        repo.commit_all("base").expect("commit base");
        repo.git(["checkout", "-q", "-b", "stack/a"])
            .expect("branch a");
        repo.write_text("a.txt", "a\n").expect("write a");
        repo.commit_all("a").expect("commit a");
        repo.git(["checkout", "-q", "-b", "stack/b"])
            .expect("branch b");
        repo.write_text("b.txt", "b\n").expect("write b");
        repo.commit_all("b").expect("commit b");
        repo.git(["checkout", "-q", "main"]).expect("checkout main");

        let backend = Arc::new(hallmark_git::GitBackend::new());
        let opened = block_on(backend.open(repo.path())).expect("open");
        let graph = block_on(backend.local_stack(&opened.id, Some("main"), &[])).expect("graph");
        assert_eq!(
            graph.stacks[0]
                .branches
                .iter()
                .map(|b| b.name.as_str())
                .collect::<Vec<_>>(),
            vec!["main", "stack/a", "stack/b"]
        );

        let mut s = State::new(0);
        s.headless = true;
        s.backend = Some(Arc::clone(&backend));
        s.repo_id = Some(opened.id.clone());
        s.stacked_lanes.local_graph = Some(graph);

        request_create_child(&mut s, "stack/b");
        assert_eq!(
            s.stacked_lanes.pending,
            Some(PendingStackAction::CreateChild {
                parent: "stack/b".to_owned(),
                name: "stack-b-child-1".to_owned(),
            })
        );
        let refs_before = repo
            .git(["branch", "--format=%(refname:short)"])
            .expect("refs");
        assert!(
            !refs_before.stdout.contains("child-1"),
            "created before approval"
        );

        let mut tx = rune::Tx::default();
        confirm_pending(&mut s, &mut tx);
        assert!(s.stacked_lanes.pending.is_none());
        let refs_after = repo
            .git(["branch", "--format=%(refname:short)"])
            .expect("refs");
        assert!(refs_after.stdout.contains("stack-b-child-1"));
        assert!(
            s.stacked_lanes
                .local_graph
                .as_ref()
                .expect("refreshed graph")
                .branch("stack-b-child-1")
                .is_some()
        );
    }

    #[test]
    fn restack_branch_records_backup_ref_only_after_confirmation() {
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("restack-ui").expect("init");
        repo.write_text("base.txt", "base\n").expect("write base");
        repo.commit_all("base").expect("commit base");
        repo.git(["checkout", "-q", "-b", "stack/a"])
            .expect("branch a");
        repo.write_text("a.txt", "a\n").expect("write a");
        repo.commit_all("a").expect("commit a");
        repo.git(["checkout", "-q", "-b", "stack/b", "main"])
            .expect("branch b");
        repo.write_text("b.txt", "b\n").expect("write b");
        repo.commit_all("b").expect("commit b");
        repo.git(["checkout", "-q", "main"]).expect("checkout main");

        let backend = Arc::new(hallmark_git::GitBackend::new());
        let opened = block_on(backend.open(repo.path())).expect("open");
        let graph = block_on(backend.local_stack(&opened.id, Some("main"), &[])).expect("graph");
        let mut s = State::new(0);
        s.headless = true;
        s.backend = Some(Arc::clone(&backend));
        s.repo_id = Some(opened.id.clone());
        s.stacked_lanes.local_graph = Some(graph);

        request_stack_move(&mut s, "stack/b", "stack/a");
        assert!(matches!(
            s.stacked_lanes.pending,
            Some(PendingStackAction::RestackBranch { .. })
        ));
        assert!(
            repo.git(["for-each-ref", "refs/stack-backup"])
                .expect("backup refs")
                .stdout
                .trim()
                .is_empty()
        );

        let mut tx = rune::Tx::default();
        confirm_pending(&mut s, &mut tx);
        let backups = repo
            .git(["for-each-ref", "--format=%(refname)", "refs/stack-backup"])
            .expect("backup refs");
        assert!(backups.stdout.contains("refs/stack-backup/stack/b/"));
        assert!(
            s.stacked_lanes
                .notice
                .as_deref()
                .expect("notice")
                .contains("refs/stack-backup/stack/b/")
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn arbitrary_moves_keep_stack_topology_acyclic(
            parent_picks in proptest::collection::vec(0usize..6, 1..7),
            from in 0usize..7,
            to in 0usize..7,
        ) {
            let mut names = vec!["main".to_owned()];
            let mut links = Vec::new();
            for (index, pick) in parent_picks.iter().enumerate() {
                let parent = if *pick == 0 || index == 0 {
                    "main".to_owned()
                } else {
                    format!("b{}", (*pick - 1) % index)
                };
                let name = format!("b{index}");
                links.push(StackLink { base: parent, head: name.clone() });
                names.push(name);
            }
            let refs: Vec<&str> = names.iter().map(String::as_str).collect();
            let graph = build_local_stack_graph(&StackTopology {
                branches: refs.iter().enumerate().map(|(i, name)| StackBranchSnapshot {
                    name: (*name).to_owned(),
                    target: CommitId(format!("c{i}")),
                    is_head: false,
                }).collect(),
                ancestry: Vec::new(),
                explicit_links: links.clone(),
                trunk: Some("main".to_owned()),
            }).expect("generated acyclic forest");

            let branch = &refs[from.min(refs.len() - 1)];
            let target = &refs[to.min(refs.len() - 1)];
            match links_after_move(&graph, branch, target) {
                Ok(moved) => {
                    let parent_count = moved.len();
                    prop_assert_eq!(parent_count, links.len());
                    let validated = build_local_stack_graph(&StackTopology {
                        branches: graph.branches.iter().map(|b| StackBranchSnapshot {
                            name: b.name.clone(),
                            target: b.target.clone(),
                            is_head: b.is_head,
                        }).collect(),
                        ancestry: Vec::new(),
                        explicit_links: moved.clone(),
                        trunk: Some("main".to_owned()),
                    }).expect("move preserved acyclicity");
                    prop_assert_eq!(validated.links.len(), links.len());
                    let mut seen = BTreeSet::new();
                    for link in &validated.links {
                        prop_assert!(seen.insert(link.head.clone()), "each branch has one parent");
                    }
                }
                Err(err) => {
                    prop_assert!(
                        err.contains("descendant") || err.contains("anchored") || err.contains("conflicting") || err.contains("Cycle") || err.contains("cycle"),
                        "unexpected move rejection: {err}"
                    );
                }
            }
        }
    }
}

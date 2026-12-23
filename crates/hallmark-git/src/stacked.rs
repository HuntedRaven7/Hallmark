//! Stacked branch topology and safe restacking through the `git` CLI process pool.
//!
//! A stack is a linear chain of dependent branches where each branch starts at the
//! tip of the previous one (`main` → `stack/a` → `stack/b` → …). This module
//!
//! - infers that topology from local branch ancestry, optionally anchored by explicit
//!   base→head links coming from forge PRs ([`build_local_stack_graph`]);
//! - produces an ordered, structured [`LocalStackGraph`] with a text rendering for
//!   the history view ([`LocalStackGraph::render`]);
//! - creates child branches at a parent's tip ([`StackOps::create_child_branch`]);
//! - replays a branch or a whole stack onto a new base with [`StackOps::restack_branch`]
//!   and [`StackOps::restack_stack`], using `git rebase --onto` through [`ProcessPool`].
//!
//! ## No-work-loss guarantees
//!
//! Restacking refuses to run on a dirty working tree or while another rebase is in
//! progress, records a `refs/stack-backup/<branch>/<old-tip>` ref before rewriting any
//! commit, and aborts the rebase on conflicts while surfacing the conflicting paths
//! and the backup ref. Every mutating operation is gated by [`RestackApproval`]; no
//! push, force-push or merge is ever performed here.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use hallmark_core::{CommitId, CoreError};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::backend::GitBackend;
use crate::branch::safe_rev;
use crate::detect::safe_name;
use crate::error::GitError;
use crate::process::{CommandOutput, CommandSpec, ProcessPool};

/// Explicit approval gate for local stack mutations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestackApproval {
    /// Return [`StackError::ApprovalRequired`] instead of rewriting local history.
    #[default]
    RequireConfirmation,
    /// The user confirmed rewriting the stack branches.
    Confirmed,
}

/// A branch and its commit pointer as read from the local repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackBranchSnapshot {
    pub name: String,
    pub target: CommitId,
    pub is_head: bool,
}

/// An ancestor relationship measured in commits (`base` is an ancestor of `head`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AncestryEdge {
    pub base: String,
    pub head: String,
    pub commits_ahead: u64,
}

/// Explicit base→head link, e.g. derived from a PR's base and head ref names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackLink {
    pub base: String,
    pub head: String,
}

/// Pure input to [`build_local_stack_graph`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StackTopology {
    pub branches: Vec<StackBranchSnapshot>,
    /// Ancestry pairs with commit distance; only ancestor pairs belong here.
    pub ancestry: Vec<AncestryEdge>,
    /// Links known from forge PRs or user configuration; take precedence over ancestry.
    pub explicit_links: Vec<StackLink>,
    /// Trunk branch that is always treated as a stack root (usually `main`).
    pub trunk: Option<String>,
}

/// A branch placed in a stack, with its parent, distance and depth from the root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackBranch {
    pub name: String,
    pub target: CommitId,
    /// Direct parent branch (`None` for the root of a chain).
    pub base: Option<String>,
    /// Commits on this branch since `base` (0 for roots).
    pub commits_ahead: u64,
    /// Distance from the chain root (0 for roots).
    pub depth: usize,
    pub is_head: bool,
    /// Whether a descendant of this branch changed and it should be restacked.
    pub needs_restack: bool,
}

/// One linear chain of dependent branches, ordered root first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalStack {
    /// Stable identifier derived from the root branch.
    pub id: String,
    pub root: String,
    pub branches: Vec<StackBranch>,
    /// Branch names that need restacking after lower branches changed.
    pub needs_restack: Vec<String>,
}

/// Structured stack graph ready for the history and inbox views.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalStackGraph {
    /// All local branches, sorted by name.
    pub branches: Vec<StackBranch>,
    /// Selected parent→child edges, sorted deterministically.
    pub links: Vec<StackLink>,
    /// Linear chains with at least two branches, ordered by root name (trunk first).
    pub stacks: Vec<LocalStack>,
    /// Indented tree lines, one per branch across all stacks.
    pub rendering: Vec<String>,
}

impl LocalStackGraph {
    /// Look up a branch by short name.
    #[must_use]
    pub fn branch(&self, name: &str) -> Option<&StackBranch> {
        self.branches.iter().find(|b| b.name == name)
    }

    /// Look up the stack containing `name`, if any.
    #[must_use]
    pub fn stack_for(&self, name: &str) -> Option<&LocalStack> {
        self.stacks
            .iter()
            .find(|s| s.branches.iter().any(|b| b.name == name))
    }

    /// Render the stack tree as a single newline-separated string.
    #[must_use]
    pub fn render(&self) -> String {
        self.rendering.join("\n")
    }
}

/// Outcome of one safe `git rebase --onto` operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestackOutcome {
    pub branch: String,
    pub old_tip: CommitId,
    pub new_tip: CommitId,
    pub new_base: String,
    /// Ref pointing to `old_tip` so the pre-restack history is always recoverable.
    pub backup_ref: String,
    pub rewritten: bool,
}

/// Conflict details surfaced when a restack cannot be completed cleanly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestackFailure {
    pub branch: String,
    pub base: String,
    pub files: Vec<String>,
    /// Ref to recover the branch's original tip.
    pub backup_ref: Option<String>,
    pub message: String,
}

/// Result of restacking an ordered stack, stopping at the first conflicting branch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestackReport {
    pub completed: Vec<RestackOutcome>,
    pub failed: Option<RestackFailure>,
    /// Branches that were not restacked because the operation stopped early.
    pub remaining: Vec<String>,
}

impl RestackReport {
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.failed.is_none()
    }
}

/// Errors produced by stack topology detection and restacking.
#[derive(Debug, Error)]
pub enum StackError {
    #[error("stack mutation '{action}' requires explicit confirmation")]
    ApprovalRequired { action: String },

    #[error("working tree has uncommitted changes; commit or stash before restacking")]
    DirtyWorktree,

    #[error("a rebase is already in progress; finish or abort it before restacking")]
    RebaseInProgress,

    #[error(
        "restack of {branch} onto {base} hit conflicts in {files:?}; the rebase was aborted \
         and original commits remain available at {backup_ref}"
    )]
    Conflicts {
        branch: String,
        base: String,
        files: Vec<String>,
        backup_ref: String,
        output: String,
    },

    #[error("restack of {branch} failed:\n{output}")]
    RebaseFailed { branch: String, output: String },

    #[error("branch not found: {0}")]
    BranchNotFound(String),

    #[error("branch already exists: {0}")]
    BranchExists(String),

    #[error("cycle detected in stack topology involving {0}")]
    Cycle(String),

    #[error("invalid stack topology or operation: {0}")]
    Invalid(String),

    #[error(transparent)]
    Git(#[from] GitError),

    #[error(transparent)]
    Core(#[from] CoreError),
}

impl From<StackError> for GitError {
    fn from(err: StackError) -> Self {
        GitError::backend(err.to_string())
    }
}

/// Strip the `refs/heads/` prefix from a local branch name.
#[must_use]
pub fn short_branch_name(name: &str) -> String {
    name.strip_prefix("refs/heads/")
        .unwrap_or(name)
        .trim_end_matches('/')
        .to_owned()
}

/// Validate a local branch name, returning a normalized short name.
pub fn validate_branch_name(name: &str) -> Result<String, StackError> {
    let short = short_branch_name(name);
    safe_name(&short).map_err(|err| StackError::Invalid(err.to_string()))?;
    Ok(short)
}

/// Normalize a revision (branch or OID) used as a rebase argument.
pub fn validate_base_rev(rev: &str) -> Result<String, StackError> {
    if rev.is_empty() {
        return Err(StackError::Invalid("empty base revision".to_owned()));
    }
    safe_rev(rev).map_err(|err| StackError::Invalid(err.to_string()))?;
    Ok(rev.to_owned())
}

/// Build a deterministic, acyclic [`LocalStackGraph`] from branch snapshots, ancestry
/// distances and optional explicit links.
///
/// Each branch gets at most one parent: explicit links win over inferred ancestry;
/// otherwise the closest ancestor wins, preferring the configured trunk and then
/// lexicographic order on ties. Candidate cycles are rejected rather than silently
/// reordered.
pub fn build_local_stack_graph(input: &StackTopology) -> Result<LocalStackGraph, StackError> {
    let mut names = BTreeSet::new();
    let mut snapshots = BTreeMap::new();
    for branch in &input.branches {
        let name = validate_branch_name(&branch.name)?;
        if !names.insert(name.clone()) {
            return Err(StackError::Invalid(format!("duplicate branch: {name}")));
        }
        snapshots.insert(name, branch.clone());
    }
    let trunk = input
        .trunk
        .as_deref()
        .map(validate_branch_name)
        .transpose()?;
    if let Some(trunk) = &trunk
        && !names.contains(trunk)
    {
        return Err(StackError::BranchNotFound(trunk.clone()));
    }

    // Validate explicit links first so stale forge references are surfaced.
    let mut explicit: BTreeMap<String, String> = BTreeMap::new();
    for link in &input.explicit_links {
        let base = validate_branch_name(&link.base)?;
        let head = validate_branch_name(&link.head)?;
        if base == head {
            return Err(StackError::Cycle(head));
        }
        if !names.contains(&base) {
            return Err(StackError::BranchNotFound(base));
        }
        if !names.contains(&head) {
            return Err(StackError::BranchNotFound(head));
        }
        if let Some(previous) = explicit.insert(head.clone(), base.clone())
            && previous != base
        {
            return Err(StackError::Invalid(format!(
                "conflicting explicit parents for {head}: {previous} and {base}"
            )));
        }
    }

    // Reject cycles introduced by explicit links, even when one endpoint is the trunk.
    for start in explicit.keys() {
        let mut seen = BTreeSet::new();
        let mut current = start.clone();
        while let Some(parent) = explicit.get(&current) {
            if !seen.insert(current.clone()) {
                return Err(StackError::Cycle(current));
            }
            current = parent.clone();
        }
    }

    // Closest ancestor by commit distance, deterministic tie-breaking.
    let mut candidates: BTreeMap<String, Vec<AncestryEdge>> = BTreeMap::new();
    for edge in &input.ancestry {
        let base = validate_branch_name(&edge.base)?;
        let head = validate_branch_name(&edge.head)?;
        if base == head
            || !names.contains(&base)
            || !names.contains(&head)
            || edge.commits_ahead == 0
        {
            continue;
        }
        candidates
            .entry(head.clone())
            .or_default()
            .push(AncestryEdge {
                base,
                head,
                commits_ahead: edge.commits_ahead,
            });
    }

    let trunk_rank = |name: &str| -> u8 {
        if trunk.as_deref() == Some(name) {
            0
        } else if matches!(name, "main" | "master" | "develop") {
            1
        } else {
            2
        }
    };

    let mut parent_of: BTreeMap<String, String> = BTreeMap::new();
    for head in &names {
        // An explicit link into the trunk overrides the default trunk-as-root rule,
        // letting the cycle detector surface contradictory topologies.
        if trunk.as_deref() == Some(head.as_str()) && !explicit.contains_key(head) {
            continue;
        }
        if let Some(base) = explicit.get(head) {
            parent_of.insert(head.clone(), base.clone());
            continue;
        }
        let Some(edges) = candidates.get(head) else {
            continue;
        };
        let best = edges
            .iter()
            .min_by_key(|e| (e.commits_ahead, trunk_rank(&e.base), e.base.as_str()))
            .expect("candidates is non-empty");
        parent_of.insert(head.clone(), best.base.clone());
    }

    // Detect cycles by walking parent pointers from every branch.
    for start in &names {
        let mut path = Vec::new();
        let mut seen = BTreeSet::new();
        let mut current = start.clone();
        while let Some(parent) = parent_of.get(&current) {
            if !seen.insert(current.clone()) {
                return Err(StackError::Cycle(path.join(" -> ")));
            }
            path.push(current.clone());
            current = parent.clone();
            if path.len() > names.len() {
                return Err(StackError::Cycle(path.join(" -> ")));
            }
        }
    }
    let mut depth_of: BTreeMap<String, usize> = BTreeMap::new();
    fn compute_depth(
        node: &str,
        parent_of: &BTreeMap<String, String>,
        depth_of: &mut BTreeMap<String, usize>,
    ) -> usize {
        if let Some(depth) = depth_of.get(node) {
            return *depth;
        }
        let depth = parent_of
            .get(node)
            .map(|parent| compute_depth(parent, parent_of, depth_of) + 1)
            .unwrap_or(0);
        depth_of.insert(node.to_owned(), depth);
        depth
    }
    for name in &names {
        compute_depth(name, &parent_of, &mut depth_of);
    }

    let ahead_of: BTreeMap<(String, String), u64> = candidates
        .values()
        .flatten()
        .map(|e| ((e.base.clone(), e.head.clone()), e.commits_ahead))
        .chain(
            explicit
                .iter()
                .map(|(head, base)| ((base.clone(), head.clone()), 1)),
        )
        .collect();

    let mut branches: Vec<StackBranch> = names
        .iter()
        .map(|name| {
            let snapshot = &snapshots[name];
            let base = parent_of.get(name).cloned();
            StackBranch {
                name: name.clone(),
                target: snapshot.target.clone(),
                commits_ahead: base
                    .as_ref()
                    .and_then(|parent| ahead_of.get(&(parent.clone(), name.clone())).copied())
                    .unwrap_or(0),
                depth: depth_of[name],
                base,
                is_head: snapshot.is_head,
                needs_restack: false,
            }
        })
        .collect();
    branches.sort_by(|a, b| a.name.cmp(&b.name));

    let links: Vec<StackLink> = parent_of
        .iter()
        .map(|(head, base)| StackLink {
            base: base.clone(),
            head: head.clone(),
        })
        .collect();

    let children_of: BTreeMap<String, Vec<String>> = {
        let mut children: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (head, base) in &parent_of {
            children.entry(base.clone()).or_default().push(head.clone());
        }
        children
    };
    let mut roots: Vec<String> = names
        .iter()
        .filter(|name| !parent_of.contains_key(*name))
        .cloned()
        .collect();
    roots.sort_by_key(|root| (trunk_rank(root), root.clone()));

    let mut stacks = Vec::new();
    for root in &roots {
        let mut ordered = Vec::new();
        let mut queue = vec![root.clone()];
        while let Some(name) = queue.pop() {
            let branch = branches
                .iter()
                .find(|b| b.name == name)
                .expect("branch exists")
                .clone();
            ordered.push(branch);
            if let Some(mut children) = children_of.get(&name).cloned() {
                children.sort();
                queue.extend(children);
            }
        }
        ordered.sort_by(|a, b| a.depth.cmp(&b.depth).then_with(|| a.name.cmp(&b.name)));
        if ordered.len() > 1 {
            stacks.push(LocalStack {
                id: root.clone(),
                root: root.clone(),
                needs_restack: Vec::new(),
                branches: ordered,
            });
        }
    }

    let mut graph = LocalStackGraph {
        branches,
        links,
        stacks,
        rendering: Vec::new(),
    };
    render_into(&mut graph);
    Ok(graph)
}

fn render_into(graph: &mut LocalStackGraph) {
    let mut lines = Vec::new();
    for stack in &graph.stacks {
        for branch in &stack.branches {
            let indent = "  ".repeat(branch.depth.saturating_sub(1));
            let marker = if branch.depth == 0 {
                String::new()
            } else {
                "└─ ".to_owned()
            };
            let flag = if branch.needs_restack {
                " [needs rebase]"
            } else {
                ""
            };
            lines.push(format!("{indent}{marker}{}{flag}", branch.name));
        }
    }
    graph.rendering = lines;
}

/// Mark every descendant of `changed` branches as needing a restack.
pub fn mark_needs_restack(graph: &mut LocalStackGraph, changed: &[String]) {
    let changed: BTreeSet<&str> = changed.iter().map(String::as_str).collect();
    let parent_of: BTreeMap<&str, &str> = graph
        .links
        .iter()
        .map(|link| (link.head.as_str(), link.base.as_str()))
        .collect();
    let max_steps = graph.branches.len();
    let mut flags: BTreeMap<String, bool> = BTreeMap::new();
    for branch in &mut graph.branches {
        let mut current = branch.name.as_str();
        let mut needed = false;
        for _ in 0..=max_steps {
            if changed.contains(current) {
                needed = true;
                break;
            }
            match parent_of.get(current) {
                Some(parent) => current = parent,
                None => break,
            }
        }
        branch.needs_restack = needed;
        flags.insert(branch.name.clone(), needed);
    }
    for stack in &mut graph.stacks {
        stack.needs_restack.clear();
        for branch in &mut stack.branches {
            branch.needs_restack = flags.get(&branch.name).copied().unwrap_or(false);
            if branch.needs_restack {
                stack.needs_restack.push(branch.name.clone());
            }
        }
    }
    render_into(graph);
}

/// Local stack operations backed by a [`ProcessPool`].
#[derive(Clone, Debug)]
pub struct StackOps {
    pool: Arc<ProcessPool>,
}

impl StackOps {
    #[must_use]
    pub fn new(pool: Arc<ProcessPool>) -> Self {
        Self { pool }
    }

    /// Read the local branch topology and infer stack chains.
    pub async fn local_stack(
        &self,
        root: &Path,
        trunk: Option<&str>,
        explicit_links: &[StackLink],
    ) -> Result<LocalStackGraph, StackError> {
        let head = git_output(&self.pool, root, &["symbolic-ref", "--short", "HEAD"])
            .await
            .ok()
            .map(|out| out.stdout_trimmed())
            .filter(|s| !s.is_empty());
        let out = self
            .pool
            .git(
                [
                    "for-each-ref",
                    "--format=%(refname:short)%00%(objectname)",
                    "refs/heads",
                ],
                root,
            )
            .await?;
        let mut branches = Vec::new();
        for line in out.stdout_utf8().lines() {
            let mut parts = line.split('\0');
            let (Some(name), Some(oid)) = (parts.next(), parts.next()) else {
                continue;
            };
            if name.is_empty() || oid.is_empty() {
                continue;
            }
            branches.push(StackBranchSnapshot {
                name: name.to_owned(),
                target: CommitId(oid.to_owned()),
                is_head: head.as_deref() == Some(name),
            });
        }
        branches.sort_by(|a, b| a.name.cmp(&b.name));

        // Ancestry is O(n^2) in git calls; cap automatic inference to keep the UI responsive.
        const MAX_AUTO_ANCESTRY_BRANCHES: usize = 24;
        let mut ancestry = Vec::new();
        if branches.len() <= MAX_AUTO_ANCESTRY_BRANCHES {
            for head in &branches {
                for base in &branches {
                    if head.name == base.name {
                        continue;
                    }
                    if !is_ancestor(&self.pool, root, &base.name, &head.name).await {
                        continue;
                    }
                    let count = git_output(
                        &self.pool,
                        root,
                        &[
                            "rev-list",
                            "--count",
                            &format!("{}..{}", base.name, head.name),
                        ],
                    )
                    .await?
                    .stdout_trimmed()
                    .parse::<u64>()
                    .unwrap_or(0);
                    if count > 0 {
                        ancestry.push(AncestryEdge {
                            base: base.name.clone(),
                            head: head.name.clone(),
                            commits_ahead: count,
                        });
                    }
                }
            }
        }

        build_local_stack_graph(&StackTopology {
            branches,
            ancestry,
            explicit_links: explicit_links.to_vec(),
            trunk: trunk.map(str::to_owned),
        })
    }

    /// Create a child branch at `parent`'s tip without checking it out or pushing it.
    pub async fn create_child_branch(
        &self,
        root: &Path,
        parent: &str,
        name: &str,
        approval: RestackApproval,
    ) -> Result<StackBranch, StackError> {
        require_approval(approval, &format!("create child branch {name}"))?;
        let parent = validate_branch_name(parent)?;
        let name = validate_branch_name(name)?;
        if parent == name {
            return Err(StackError::Invalid(
                "child branch must differ from its parent".to_owned(),
            ));
        }
        let _ = self
            .rev_parse(root, &parent)
            .await
            .ok_or_else(|| StackError::BranchNotFound(parent.clone()))?;
        if self.rev_parse(root, &name).await.is_some() {
            return Err(StackError::BranchExists(name));
        }
        self.pool
            .git(["branch", "--no-track", &name, &parent], root)
            .await?;
        let target = self
            .rev_parse(root, &name)
            .await
            .ok_or_else(|| StackError::BranchNotFound(name.clone()))?;
        Ok(StackBranch {
            name,
            target,
            base: Some(parent),
            commits_ahead: 0,
            depth: 0,
            is_head: false,
            needs_restack: false,
        })
    }

    /// Replay `branch`'s own commits onto `new_base` with `git rebase --onto`.
    ///
    /// `old_base` is the previous parent's tip before it was rewritten; when omitted,
    /// the merge-base of `branch` and `new_base` is used. A backup ref is created
    /// before the rebase, and conflicts abort the rebase without losing commits.
    pub async fn restack_branch(
        &self,
        root: &Path,
        branch: &str,
        old_base: Option<&str>,
        new_base: &str,
        approval: RestackApproval,
    ) -> Result<RestackOutcome, StackError> {
        require_approval(approval, &format!("restack {branch} onto {new_base}"))?;
        let branch = validate_branch_name(branch)?;
        let new_base = validate_base_rev(new_base)?;
        if branch == new_base {
            return Err(StackError::Invalid(
                "cannot restack a branch onto itself".to_owned(),
            ));
        }
        self.ensure_safe_to_rebase(root).await?;

        let original_head = git_output(&self.pool, root, &["symbolic-ref", "--short", "HEAD"])
            .await
            .ok()
            .map(|out| out.stdout_trimmed())
            .filter(|s| !s.is_empty());

        let old_tip = self
            .rev_parse(root, &branch)
            .await
            .ok_or_else(|| StackError::BranchNotFound(branch.clone()))?;
        let new_base_oid = self
            .rev_parse(root, &new_base)
            .await
            .ok_or_else(|| StackError::BranchNotFound(new_base.clone()))?;

        let old_base_oid = match old_base {
            Some(rev) => {
                let oid = self
                    .rev_parse(root, &validate_base_rev(rev)?)
                    .await
                    .ok_or_else(|| StackError::BranchNotFound(rev.to_owned()))?;
                if !is_ancestor(&self.pool, root, &oid.0, &old_tip.0).await {
                    return Err(StackError::Invalid(format!(
                        "old base {rev} is not an ancestor of {branch}"
                    )));
                }
                oid
            }
            None => {
                let out = match git_output(
                    &self.pool,
                    root,
                    &["merge-base", &old_tip.0, &new_base_oid.0],
                )
                .await
                {
                    Ok(out) => out,
                    Err(_) => {
                        return Err(StackError::Invalid(format!(
                            "{branch} and {new_base} have no common ancestor"
                        )));
                    }
                };
                CommitId(out.stdout_trimmed())
            }
        };
        if old_base_oid.0.is_empty() {
            return Err(StackError::Invalid(format!(
                "{branch} and {new_base} have no common ancestor"
            )));
        }

        let backup_ref = format!("refs/stack-backup/{branch}/{}", old_tip.0);
        self.pool
            .git(["update-ref", &backup_ref, &old_tip.0], root)
            .await?;

        if old_base_oid == new_base_oid {
            return Ok(RestackOutcome {
                branch,
                old_tip: old_tip.clone(),
                new_tip: old_tip,
                new_base,
                backup_ref,
                rewritten: false,
            });
        }

        // Pass the branch ref (not a detached OID) so the rebase advances the branch.
        let result = self
            .pool
            .submit(CommandSpec::git(
                [
                    "rebase",
                    "--onto",
                    &new_base_oid.0,
                    &old_base_oid.0,
                    &branch,
                ],
                root,
            )?)?
            .await;

        match result {
            Ok(_) => {
                let new_tip = self
                    .rev_parse(root, &branch)
                    .await
                    .ok_or_else(|| StackError::BranchNotFound(branch.clone()))?;
                self.restore_head(root, original_head.as_deref()).await;
                let rewritten = new_tip != old_tip;
                Ok(RestackOutcome {
                    branch,
                    old_tip,
                    new_tip,
                    new_base,
                    backup_ref,
                    rewritten,
                })
            }
            Err(GitError::CommandFailed { stdout, stderr, .. }) => {
                let output = crate::commit::combine_output(&stdout, &stderr);
                // Read unmerged paths before aborting the rebase; `--abort` clears them.
                let mut files = self.conflicted_files(root).await;
                let _ = self.pool.git(["rebase", "--abort"], root).await;
                self.restore_head(root, original_head.as_deref()).await;
                for path in conflict_paths_from_output(&output) {
                    if !files.contains(&path) {
                        files.push(path);
                    }
                }
                let err = if !files.is_empty() || output.to_ascii_lowercase().contains("conflict") {
                    StackError::Conflicts {
                        branch,
                        base: new_base,
                        files,
                        backup_ref,
                        output: output.clone(),
                    }
                } else {
                    StackError::RebaseFailed {
                        branch,
                        output: output.clone(),
                    }
                };
                Err(err)
            }
            Err(err) => {
                let _ = self.pool.git(["rebase", "--abort"], root).await;
                self.restore_head(root, original_head.as_deref()).await;
                Err(StackError::Git(err))
            }
        }
    }

    /// Restack an ordered chain of dependent branches (`branches[0]` based on `trunk`,
    /// `branches[i]` based on `branches[i - 1]`).
    ///
    /// Branch tips are snapshotted before the first rebase so each step knows the exact
    /// old parent commit to exclude from `--onto`. Stops at the first conflict and
    /// returns a [`RestackReport`] with all completed steps and the failure details.
    pub async fn restack_stack(
        &self,
        root: &Path,
        branches: &[String],
        trunk: &str,
        approval: RestackApproval,
    ) -> Result<RestackReport, StackError> {
        require_approval(approval, "restack stack")?;
        let trunk = validate_base_rev(trunk)?;
        let mut validated = Vec::with_capacity(branches.len());
        for branch in branches {
            validated.push(validate_branch_name(branch)?);
        }
        self.ensure_safe_to_rebase(root).await?;

        let original_head = git_output(&self.pool, root, &["symbolic-ref", "--short", "HEAD"])
            .await
            .ok()
            .map(|out| out.stdout_trimmed())
            .filter(|s| !s.is_empty());
        let mut tips: BTreeMap<String, CommitId> = BTreeMap::new();
        for branch in &validated {
            let tip = self
                .rev_parse(root, branch)
                .await
                .ok_or_else(|| StackError::BranchNotFound(branch.clone()))?;
            tips.insert(branch.clone(), tip);
        }
        let _ = self
            .rev_parse(root, &trunk)
            .await
            .ok_or_else(|| StackError::BranchNotFound(trunk.clone()))?;

        let mut report = RestackReport::default();
        for (index, branch) in validated.iter().enumerate() {
            let parent = if index == 0 {
                trunk.clone()
            } else {
                validated[index - 1].clone()
            };
            let old_base = (index > 0).then(|| tips[&parent].0.clone());
            match self
                .restack_branch(
                    root,
                    branch,
                    old_base.as_deref(),
                    &parent,
                    RestackApproval::Confirmed,
                )
                .await
            {
                Ok(outcome) => report.completed.push(outcome),
                Err(StackError::Conflicts {
                    branch,
                    base,
                    files,
                    backup_ref,
                    output,
                }) => {
                    report.failed = Some(RestackFailure {
                        branch,
                        base,
                        files,
                        backup_ref: Some(backup_ref),
                        message: output,
                    });
                    report.remaining = validated[index + 1..].to_vec();
                    break;
                }
                Err(err) => {
                    report.failed = Some(RestackFailure {
                        branch: branch.clone(),
                        base: parent,
                        files: Vec::new(),
                        backup_ref: None,
                        message: err.to_string(),
                    });
                    report.remaining = validated[index + 1..].to_vec();
                    break;
                }
            }
        }
        self.restore_head(root, original_head.as_deref()).await;
        Ok(report)
    }

    async fn ensure_safe_to_rebase(&self, root: &Path) -> Result<(), StackError> {
        let git_dir = git_output(&self.pool, root, &["rev-parse", "--absolute-git-dir"]).await?;
        let git_dir = git_dir.stdout_trimmed();
        let dir = Path::new(&git_dir);
        if dir.join("rebase-merge").exists() || dir.join("rebase-apply").exists() {
            return Err(StackError::RebaseInProgress);
        }
        let status = git_output(&self.pool, root, &["status", "--porcelain"]).await?;
        if !status.stdout_trimmed().is_empty() {
            return Err(StackError::DirtyWorktree);
        }
        Ok(())
    }

    async fn restore_head(&self, root: &Path, original_head: Option<&str>) {
        if let Some(head) = original_head {
            let current = git_output(&self.pool, root, &["symbolic-ref", "--short", "HEAD"])
                .await
                .ok()
                .map(|out| out.stdout_trimmed());
            if current.as_deref() != Some(head) {
                let _ = self.pool.git(["checkout", "-q", head], root).await;
            }
        }
    }

    async fn rev_parse(&self, root: &Path, rev: &str) -> Option<CommitId> {
        let out = self
            .pool
            .git(
                ["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
                root,
            )
            .await
            .ok()?;
        let sha = out.stdout_trimmed();
        (!sha.is_empty()).then_some(CommitId(sha))
    }

    async fn conflicted_files(&self, root: &Path) -> Vec<String> {
        git_output(
            &self.pool,
            root,
            &["diff", "--name-only", "--diff-filter=U"],
        )
        .await
        .map(|out| {
            out.stdout_utf8()
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
    }
}

fn require_approval(approval: RestackApproval, action: &str) -> Result<(), StackError> {
    if approval == RestackApproval::Confirmed {
        Ok(())
    } else {
        Err(StackError::ApprovalRequired {
            action: action.to_owned(),
        })
    }
}

fn conflict_paths_from_output(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| {
            let rest = line.split_once("Merge conflict in ")?.1;
            let path = rest.trim();
            (!path.is_empty()).then(|| path.to_owned())
        })
        .collect()
}

async fn git_output(
    pool: &ProcessPool,
    root: &Path,
    args: &[&str],
) -> Result<CommandOutput, GitError> {
    let spec = CommandSpec::git(args.iter().copied(), root)?;
    pool.submit(spec)?.await
}

async fn is_ancestor(pool: &ProcessPool, root: &Path, base: &str, head: &str) -> bool {
    match git_output(pool, root, &["merge-base", "--is-ancestor", base, head]).await {
        Ok(_) => true,
        Err(GitError::CommandFailed {
            status: Some(1), ..
        }) => false,
        Err(_) => false,
    }
}

impl GitBackend {
    /// Bounded process-pool operations for stacked branches.
    #[must_use]
    pub fn stack_ops(&self) -> StackOps {
        StackOps::new(Arc::clone(self.pool()))
    }

    /// Detect local stacks for a registered repository.
    pub async fn local_stack(
        &self,
        repo: &hallmark_core::RepoId,
        trunk: Option<&str>,
        explicit_links: &[StackLink],
    ) -> Result<LocalStackGraph, StackError> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        self.stack_ops()
            .local_stack(&root, trunk, explicit_links)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::block_on;
    use hallmark_test::git::GitFixture;
    use proptest::prelude::*;

    fn snapshot(name: &str, oid: &str, is_head: bool) -> StackBranchSnapshot {
        StackBranchSnapshot {
            name: name.to_owned(),
            target: CommitId(oid.to_owned()),
            is_head,
        }
    }

    fn linear_topology(branch_count: usize, trunk: Option<&str>) -> StackTopology {
        let mut branches = vec![snapshot(trunk.unwrap_or("main"), "c0", true)];
        let mut ancestry = Vec::new();
        let mut previous = trunk.unwrap_or("main").to_owned();
        for index in 0..branch_count {
            let name = format!("stack/{index}");
            branches.push(snapshot(&name, &format!("c{}", index + 1), false));
            ancestry.push(AncestryEdge {
                base: previous.clone(),
                head: name.clone(),
                commits_ahead: 2,
            });
            previous = name;
        }
        StackTopology {
            branches,
            ancestry,
            explicit_links: Vec::new(),
            trunk: trunk.map(str::to_owned),
        }
    }

    #[test]
    fn linear_topology_produces_ordered_stack_and_rendering() {
        let graph = build_local_stack_graph(&linear_topology(3, Some("main"))).expect("graph");
        assert_eq!(graph.stacks.len(), 1);
        let stack = &graph.stacks[0];
        assert_eq!(
            stack
                .branches
                .iter()
                .map(|b| b.name.as_str())
                .collect::<Vec<_>>(),
            vec!["main", "stack/0", "stack/1", "stack/2"]
        );
        assert_eq!(stack.branches[2].depth, 2);
        assert_eq!(stack.branches[3].base.as_deref(), Some("stack/1"));
        assert_eq!(graph.links.len(), 3);
        assert_eq!(graph.render().lines().count(), 4);
        assert!(graph.render().contains("└─ stack/2"));

        let mut marked = graph;
        mark_needs_restack(&mut marked, &["stack/0".to_owned()]);
        assert_eq!(
            marked.stacks[0].needs_restack,
            vec!["stack/0", "stack/1", "stack/2"]
        );
        assert!(marked.render().contains("stack/2 [needs rebase]"));
    }

    #[test]
    fn explicit_links_override_ancestry_and_cycles_are_rejected() {
        let mut topology = linear_topology(2, Some("main"));
        topology.explicit_links.push(StackLink {
            base: "main".to_owned(),
            head: "stack/1".to_owned(),
        });
        let graph = build_local_stack_graph(&topology).expect("override");
        assert_eq!(
            graph.branch("stack/1").and_then(|b| b.base.as_deref()),
            Some("main")
        );

        let mut cyclic = linear_topology(2, Some("main"));
        cyclic.explicit_links.push(StackLink {
            base: "stack/1".to_owned(),
            head: "main".to_owned(),
        });
        assert!(matches!(
            build_local_stack_graph(&cyclic),
            Err(StackError::Cycle(_))
        ));
    }

    #[test]
    fn conflict_paths_are_parsed_from_rebase_output() {
        let output = "Auto-merging shared.txt\nCONFLICT (content): Merge conflict in shared.txt\nerror: could not apply abc123\n";
        assert_eq!(
            conflict_paths_from_output(output),
            vec!["shared.txt".to_owned()]
        );
    }

    #[test]
    fn branch_and_rev_validation_rejects_injection() {
        assert_eq!(
            validate_branch_name("refs/heads/stack/a").unwrap(),
            "stack/a"
        );
        assert!(validate_branch_name("-u").is_err());
        assert!(validate_branch_name("bad name").is_err());
        assert!(validate_base_rev("origin/main").is_ok());
        assert!(validate_base_rev("--exec").is_err());
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn generated_forest_topology_satisfies_invariants(
            parent_indices in proptest::collection::vec(0usize..6, 1..7),
            use_explicit in any::<bool>(),
            changed_index in 0usize..7,
        ) {
            // Branch i's parent is always an earlier branch or trunk: guaranteed acyclic.
            let mut branches = vec![snapshot("main", "c0", true)];
            let mut ancestry = Vec::new();
            let mut explicit_links = Vec::new();
            let mut expected_parent: BTreeMap<String, String> = BTreeMap::new();
            for (index, pick) in parent_indices.iter().enumerate() {
                let parent = if *pick == 0 || index == 0 {
                    "main".to_owned()
                } else {
                    format!("b{}", (*pick - 1) % index)
                };
                let name = format!("b{index}");
                let mut ancestor = parent.clone();
                let mut distance = 1u64;
                while let Some(grand) = expected_parent.get(&ancestor) {
                    ancestry.push(AncestryEdge {
                        base: grand.clone(),
                        head: name.clone(),
                        commits_ahead: distance + 1,
                    });
                    ancestor = grand.clone();
                    distance += 1;
                }
                ancestry.push(AncestryEdge {
                    base: parent.clone(),
                    head: name.clone(),
                    commits_ahead: 1,
                });
                if use_explicit {
                    explicit_links.push(StackLink {
                        base: parent.clone(),
                        head: name.clone(),
                    });
                }
                expected_parent.insert(name.clone(), parent);
                branches.push(snapshot(&name, &format!("c{}", index + 1), false));
            }

            let graph = build_local_stack_graph(&StackTopology {
                branches: branches.clone(),
                ancestry,
                explicit_links,
                trunk: Some("main".to_owned()),
            }).expect("valid forest");

            prop_assert_eq!(graph.branches.len(), branches.len());
            let names: BTreeSet<&str> = graph.branches.iter().map(|b| b.name.as_str()).collect();
            prop_assert_eq!(names.len(), branches.len());
            for link in &graph.links {
                let base = graph.branch(&link.base).expect("base exists");
                let head = graph.branch(&link.head).expect("head exists");
                prop_assert_eq!(head.depth, base.depth + 1);
                prop_assert_eq!(expected_parent.get(&link.head).map(String::as_str), Some(link.base.as_str()));
                prop_assert!(head.depth <= branches.len());
            }
            for stack in &graph.stacks {
                for pair in stack.branches.windows(2) {
                    prop_assert!(pair[0].depth <= pair[1].depth);
                }
            }
            prop_assert_eq!(graph.render().lines().count(), branches.len());

            let mut marked = graph;
            let candidate = if changed_index == 0 {
                "main".to_owned()
            } else {
                format!("b{}", (changed_index - 1).min(parent_indices.len().saturating_sub(1)))
            };
            mark_needs_restack(&mut marked, std::slice::from_ref(&candidate));
            for branch in &marked.branches {
                let mut current = branch.name.as_str();
                let mut expected = current == candidate;
                while let Some(link) = marked.links.iter().find(|l| l.head == current) {
                    current = &link.base;
                    if current == candidate {
                        expected = true;
                        break;
                    }
                }
                prop_assert_eq!(branch.needs_restack, expected);
            }
            let json = serde_json::to_string(&marked).expect("serialize");
            let roundtrip: LocalStackGraph = serde_json::from_str(&json).expect("deserialize");
            prop_assert_eq!(roundtrip, marked);
        }
    }

    // Property test: restacking after a change lower in the stack preserves every
    // committed file on every branch while replaying the new lower commit.
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(6))]

        #[test]
        fn restack_preserves_content(
            branch_count in 1usize..=3,
            commits_per_branch in 1usize..=2,
            tokens in proptest::collection::vec("[a-z]{2,6}", 6..12),
        ) {
            block_on(async {
                let fixture = GitFixture::new().expect("fixture");
                let repo = fixture.init("stack").expect("init");
                repo.write_text("base.txt", "base\n").expect("write base");
                repo.commit_all("base").expect("commit base");

                let branches: Vec<String> = (0..branch_count).map(|i| format!("stack/{i}")).collect();
                let mut expected: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
                let mut parent = "main".to_owned();
                let mut token_index = 0usize;
                for (level, branch) in branches.iter().enumerate() {
                    repo.git(["checkout", "-q", "-b", branch.as_str(), parent.as_str()])
                        .expect("branch");
                    let mut files = expected.get(&parent).cloned().unwrap_or_default();
                    for commit in 0..commits_per_branch {
                        let path = format!("files/level-{level}-commit-{commit}.txt");
                        let content = format!("{}\n", tokens[token_index % tokens.len()]);
                        token_index += 1;
                        repo.write_text(&path, &content).expect("write");
                        repo.commit_all(&format!("{branch}: {commit}")).expect("commit");
                        files.insert(path, content);
                    }
                    expected.insert(branch.clone(), files);
                    parent = branch.clone();
                }

                // A change lower in the stack: trunk advances.
                repo.git(["checkout", "-q", "main"]).expect("checkout main");
                repo.write_text("trunk.txt", "trunk update\n").expect("write trunk");
                repo.commit_all("trunk: update").expect("commit trunk");

                let pool = Arc::new(ProcessPool::default());
                let report = StackOps::new(pool)
                    .restack_stack(repo.path(), &branches, "main", RestackApproval::Confirmed)
                    .await
                    .expect("restack");
                prop_assert!(report.is_complete(), "restack failed: {:?}", report.failed);
                prop_assert_eq!(report.completed.len(), branches.len());

                for branch in &branches {
                    let tree = repo.git(["ls-tree", "-r", "--name-only", branch.as_str()])
                        .expect("ls-tree").stdout;
                    let actual_files: BTreeSet<String> = tree.lines().map(str::to_owned).collect();
                    let expected_files = &expected[branch];
                    for (path, content) in expected_files {
                        prop_assert!(actual_files.contains(path));
                        let spec = format!("{branch}:{path}");
                        let got = repo.git(["show", spec.as_str()])
                            .expect("blob").stdout;
                        prop_assert_eq!(&got, content);
                    }
                    let trunk_content = repo.git(["show", "main:trunk.txt"])
                        .expect("trunk blob").stdout;
                    let spec = format!("{branch}:trunk.txt");
                    let got_trunk = repo.git(["show", spec.as_str()])
                        .expect("branch trunk blob").stdout;
                    prop_assert_eq!(got_trunk, trunk_content);
                }
                Ok::<(), proptest::test_runner::TestCaseError>(())
            }).expect("restack property");
        }
    }
}

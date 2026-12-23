//! Stacked PR detection, status, visualization and mutations for GitHub (issue #61).
//!
//! A PR stack is a linear chain of dependent PRs where each PR's `base.ref` is the
//! previous PR's `head.ref`. Both same-repo PRs and fork PRs are supported: a branch
//! is identified by the pair `(repository slug, branch name)`, so a fork's head
//! never collides with a same-named branch in the upstream repository.
//!
//! - [`detect_stacks`] is a pure function from normalized [`PullRequest`] values to
//!   ordered [`StackView`] values for the inbox and history views.
//! - [`GitHubProvider::stack_views`], [`GitHubProvider::stack_view_for_pr`],
//!   [`GitHubProvider::update_pr_base`] and [`GitHubProvider::create_stacked_pr`]
//!   add the authenticated GitHub REST operations. All mutations are gated by
//!   [`StackApproval`]: no base update or PR creation happens without explicit
//!   confirmation, and no push or merge is ever performed automatically.
//!
//! Local branch topology and safe rebase live in `hallmark_git::stacked`; the two
//! representations share the same branch names and badge vocabulary.

use std::collections::{BTreeMap, BTreeSet};

use hallmark_core::{
    CheckStatus, CommitId, CoreError, Diff, ForgeProvider, PullRequest, PullRequestFilter, Remote,
    ReviewState,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::http::{CacheMode, HttpResponse};

use super::provider::GitHubProvider;
use super::rest::{PrWire, parse_pr};
use super::{authenticated_request, map_http_error, parse_repo};

/// Explicit approval gate for GitHub stack mutations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StackApproval {
    /// Return [`StackError::ApprovalRequired`] without calling a mutating endpoint.
    #[default]
    RequireConfirmation,
    /// The user explicitly approved the mutation.
    Confirmed,
}

/// Aggregated CI state for one PR in a stack.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StackCiState {
    #[default]
    Unknown,
    Pending,
    Running,
    Passing,
    Failing,
}

/// A branch in either the base repository or a fork, used to link PR heads to bases.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct BranchRef {
    /// `owner/name` slug or `None` for the primary repository.
    pub repo: Option<String>,
    pub branch: String,
}

impl BranchRef {
    #[must_use]
    pub fn new(repo: Option<impl Into<String>>, branch: impl Into<String>) -> Self {
        Self {
            repo: repo.map(Into::into),
            branch: branch.into(),
        }
    }

    /// Case-insensitive key of the form `owner/name:branch`.
    #[must_use]
    pub fn key(&self, default_repo: &str) -> String {
        let repo = self
            .repo
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(default_repo);
        format!(
            "{}:{}",
            repo.trim_end_matches('/').to_ascii_lowercase(),
            self.branch
        )
    }

    /// Head ref of a normalized PR, preserving fork ownership.
    #[must_use]
    pub fn from_pr_head(pr: &PullRequest) -> Self {
        if let Some(repo) = pr.source_repo.as_ref().filter(|s| !s.is_empty()) {
            return Self {
                repo: Some(repo.clone()),
                branch: pr.source_branch.clone(),
            };
        }
        // Some REST payloads encode forks in `head.ref` as `owner:branch`.
        if let Some((owner, branch)) = pr.source_branch.split_once(':')
            && !owner.is_empty()
            && !owner.contains('/')
            && !owner.contains('.')
        {
            return Self {
                repo: Some(owner.to_owned()),
                branch: branch.to_owned(),
            };
        }
        Self {
            repo: None,
            branch: pr.source_branch.clone(),
        }
    }

    /// Base ref of a normalized PR. GitHub PR bases normally live in the target repo,
    /// but `owner:branch` / `owner/name:branch` forms are accepted for fork stacks.
    #[must_use]
    pub fn from_pr_base(pr: &PullRequest, default_repo: &str) -> Self {
        if let Some((repo_part, branch)) = pr.target_branch.split_once(':')
            && !repo_part.is_empty()
        {
            let repo = if repo_part.contains('/') {
                repo_part.to_owned()
            } else {
                let owner = default_repo.split('/').next().unwrap_or(default_repo);
                format!("{owner}/{repo_part}")
            };
            return Self {
                repo: Some(repo),
                branch: branch.to_owned(),
            };
        }
        Self {
            repo: Some(default_repo.to_owned()),
            branch: pr.target_branch.clone(),
        }
    }
}

/// Per-PR status inside a stack, surfaced in the inbox and history views.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackPrStatus {
    pub number: u64,
    pub branch: String,
    pub base: String,
    pub state: ReviewState,
    /// The parent branch moved, merged or the PR no longer merges cleanly.
    pub needs_rebase: bool,
    /// The parent PR has already merged.
    pub base_merged: bool,
    /// GitHub reported `mergeable: false` (merge conflicts).
    pub conflicts: bool,
    pub ci: StackCiState,
    /// Whether the head branch comes from a fork.
    pub is_fork: bool,
    /// 0-based depth from the root PR of the stack.
    pub depth: usize,
    /// 1-based position within the stack.
    pub position: usize,
    pub size: usize,
}

impl StackPrStatus {
    /// Short badge labels for inbox rows and history entries.
    #[must_use]
    pub fn badges(&self) -> Vec<&'static str> {
        let mut badges = Vec::new();
        if self.needs_rebase {
            badges.push("needs rebase");
        }
        if self.base_merged {
            badges.push("base merged");
        }
        if self.conflicts {
            badges.push("conflicts");
        }
        match self.ci {
            StackCiState::Failing => badges.push("CI failing"),
            StackCiState::Pending => badges.push("CI pending"),
            StackCiState::Running => badges.push("CI running"),
            StackCiState::Passing | StackCiState::Unknown => {}
        }
        if self.is_fork {
            badges.push("fork");
        }
        badges
    }

    /// One-line badge for an inbox row, e.g. `#12 · 2/3 · needs rebase · CI failing`.
    #[must_use]
    pub fn badge(&self) -> String {
        let mut parts = vec![format!(
            "#{} · {}/{}",
            self.number, self.position, self.size
        )];
        parts.extend(self.badges().into_iter().map(str::to_owned));
        parts.join(" · ")
    }
}

/// One PR node in a stack view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackPrNode {
    pub number: u64,
    pub title: String,
    pub branch: String,
    pub base: String,
    pub head_repo: Option<String>,
    pub base_repo: String,
    pub head_commit: CommitId,
    pub base_commit: CommitId,
    pub state: ReviewState,
    pub url: String,
    pub depth: usize,
    pub children: Vec<u64>,
    pub status: StackPrStatus,
}

/// Structured stack representation for the history and inbox views.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackView {
    /// Stable identifier: `<base repo>:<root branch>`.
    pub id: String,
    pub root_branch: String,
    pub repo_slug: String,
    /// PRs in topological order, root PR first.
    pub prs: Vec<StackPrNode>,
    /// Non-fatal issues encountered while detecting the stack (cycles, ambiguous links).
    pub warnings: Vec<String>,
    /// Indented tree lines for a compact history / inbox rendering.
    pub rendering: Vec<String>,
}

impl StackView {
    /// Status of one PR in this stack.
    #[must_use]
    pub fn status(&self, number: u64) -> Option<&StackPrStatus> {
        self.prs
            .iter()
            .find(|node| node.number == number)
            .map(|node| &node.status)
    }

    /// Inbox badge for one PR, e.g. `#12 · 2/3 · needs rebase`.
    #[must_use]
    pub fn badge(&self, number: u64) -> Option<String> {
        self.status(number).map(StackPrStatus::badge)
    }

    /// Whether any PR in the stack needs a restack or has failing CI/conflicts.
    #[must_use]
    pub fn needs_attention(&self) -> bool {
        self.prs.iter().any(|node| {
            node.status.needs_rebase
                || node.status.conflicts
                || node.status.ci == StackCiState::Failing
        })
    }

    /// Render the stack as a newline-separated tree.
    #[must_use]
    pub fn render_text(&self) -> String {
        self.rendering.join("\n")
    }
}

/// Errors produced by GitHub stack detection and mutations.
#[derive(Debug, Error)]
pub enum StackError {
    #[error("updating PR #{number} base requires explicit approval")]
    ApprovalRequired { number: u64 },

    #[error("creating a stacked PR requires explicit approval")]
    CreateApprovalRequired,

    #[error("invalid branch or PR ref: {0}")]
    InvalidRef(String),

    #[error(transparent)]
    Core(#[from] CoreError),
}

/// Payload for [`GitHubProvider::create_stacked_pr`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateStackedPr {
    /// Base branch in the target repository (e.g. `stack/a`).
    pub base: String,
    /// Head branch to propose (already pushed by the caller).
    pub head: String,
    /// Optional fork slug owning `head` (e.g. `alice/widget`).
    pub head_repo: Option<String>,
    pub title: String,
    pub body: String,
    pub draft: bool,
}

impl CreateStackedPr {
    /// Build a child PR request from a parent PR node, using the parent's branch as
    /// the base for same-repo stacks. For fork PRs, GitHub requires a base branch in
    /// the target repository, so the parent's base is used instead.
    #[must_use]
    pub fn from_parent(
        parent: &StackPrNode,
        head: impl Into<String>,
        title: impl Into<String>,
    ) -> Self {
        let (base, head_repo) = if parent.status.is_fork {
            (parent.base.clone(), parent.head_repo.clone())
        } else {
            (parent.branch.clone(), None)
        };
        Self {
            base,
            head: head.into(),
            head_repo,
            title: title.into(),
            body: String::new(),
            draft: false,
        }
    }

    /// GitHub `head` field (`fork_owner:branch` for fork PRs, plain `branch` otherwise).
    #[must_use]
    pub fn github_head(&self, default_repo: &str) -> String {
        match &self.head_repo {
            Some(owner_or_slug)
                if !owner_or_slug.is_empty()
                    && !owner_or_slug.eq_ignore_ascii_case(default_repo) =>
            {
                let owner = owner_or_slug.split('/').next().unwrap_or(owner_or_slug);
                format!("{owner}:{}", self.head)
            }
            _ => self.head.clone(),
        }
    }
}

/// Derive ordered [`StackView`] values from normalized PRs.
///
/// PRs are linked when a PR's base `BranchRef` equals another PR's head `BranchRef`.
/// Fork ownership is part of the key, so same-named branches in a fork and the base
/// repository never get conflated. Cycles are broken deterministically and recorded
/// in [`StackView::warnings`]. Only chains with two or more PRs become stack views.
#[must_use]
pub fn detect_stacks(prs: &[PullRequest], repo: &Remote) -> Vec<StackView> {
    let repo_slug = parse_repo(repo)
        .map(|r| r.slug())
        .unwrap_or_else(|_| "unknown/repo".to_owned());
    let candidates: Vec<&PullRequest> = prs
        .iter()
        .filter(|pr| pr.state != ReviewState::Closed)
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }

    let mut by_head: BTreeMap<String, usize> = BTreeMap::new();
    for (index, pr) in candidates.iter().enumerate() {
        let key = BranchRef::from_pr_head(pr).key(&repo_slug);
        let replace = match by_head.get(&key) {
            None => true,
            Some(&existing) => {
                let current_rank = pr_rank(candidates[existing]);
                pr_rank(pr) > current_rank
            }
        };
        if replace {
            by_head.insert(key, index);
        }
    }

    let mut parent_of: Vec<Option<usize>> = vec![None; candidates.len()];
    let mut warnings: Vec<String> = Vec::new();
    for (index, pr) in candidates.iter().enumerate() {
        let key = BranchRef::from_pr_base(pr, &repo_slug).key(&repo_slug);
        if let Some(&parent) = by_head.get(&key)
            && parent != index
        {
            parent_of[index] = Some(parent);
        }
    }
    // Break cycles deterministically: walk from each node and clear the first back edge.
    for start in 0..candidates.len() {
        let mut seen = BTreeSet::new();
        let mut current = start;
        while let Some(parent) = parent_of[current] {
            if !seen.insert(current) {
                warnings.push(format!(
                    "cycle detected in PR stack involving #{}",
                    candidates[current].number
                ));
                parent_of[current] = None;
                break;
            }
            current = parent;
        }
    }

    let mut roots: Vec<usize> = (0..candidates.len())
        .filter(|i| parent_of[*i].is_none())
        .collect();
    roots.sort_by_key(|&i| candidates[i].number);

    let mut children_of: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (index, parent) in parent_of.iter().enumerate() {
        if let Some(parent) = parent {
            children_of.entry(*parent).or_default().push(index);
        }
    }

    let mut views = Vec::new();
    for root in roots {
        let mut order = Vec::new();
        let mut queue = vec![root];
        while let Some(index) = queue.pop() {
            order.push(index);
            if let Some(mut children) = children_of.get(&index).cloned() {
                children.sort_by_key(|&i| candidates[i].number);
                queue.extend(children);
            }
        }
        order.sort_by_key(|&i| (depth_of(i, &parent_of), candidates[i].number));
        if order.len() < 2 {
            continue;
        }
        let size = order.len();
        let mut nodes = Vec::with_capacity(size);
        let mut rendering = Vec::with_capacity(size);
        for (position, &index) in order.iter().enumerate() {
            let pr = candidates[index];
            let parent = parent_of[index].map(|p| candidates[p]);
            let depth = depth_of(index, &parent_of);
            let base_merged = parent.is_some_and(|p| p.state == ReviewState::Merged);
            let conflicts = matches!(pr.state, ReviewState::Open | ReviewState::Draft)
                && pr.mergeable == Some(false);
            let parent_head_moved = parent.is_some_and(|p| {
                !p.head_commit.0.is_empty()
                    && !pr.base_commit.0.is_empty()
                    && pr.base_commit != p.head_commit
            });
            let needs_rebase = matches!(pr.state, ReviewState::Open | ReviewState::Draft)
                && (base_merged || parent_head_moved || conflicts);
            let head_ref = BranchRef::from_pr_head(pr);
            let is_fork = head_ref
                .repo
                .as_deref()
                .is_some_and(|slug| !slug.eq_ignore_ascii_case(&repo_slug));
            let status = StackPrStatus {
                number: pr.number,
                branch: pr.source_branch.clone(),
                base: pr.target_branch.clone(),
                state: pr.state,
                needs_rebase,
                base_merged,
                conflicts,
                ci: classify_ci(&pr.checks),
                is_fork,
                depth,
                position: position + 1,
                size,
            };
            let indent = "  ".repeat(depth.saturating_sub(1));
            let marker = if depth == 0 {
                String::new()
            } else {
                "└─ ".to_owned()
            };
            let badges = status.badges().join(", ");
            let suffix = if badges.is_empty() {
                String::new()
            } else {
                format!(" [{badges}]")
            };
            rendering.push(format!(
                "{indent}{marker}#{} {}{suffix}",
                pr.number, pr.source_branch
            ));
            nodes.push(StackPrNode {
                number: pr.number,
                title: pr.title.clone(),
                branch: pr.source_branch.clone(),
                base: pr.target_branch.clone(),
                head_repo: head_ref.repo.clone(),
                base_repo: repo_slug.clone(),
                head_commit: pr.head_commit.clone(),
                base_commit: pr.base_commit.clone(),
                state: pr.state,
                url: pr.url.clone(),
                depth,
                children: children_of
                    .get(&index)
                    .map(|kids| kids.iter().map(|&i| candidates[i].number).collect())
                    .unwrap_or_default(),
                status,
            });
        }
        views.push(StackView {
            id: format!("{repo_slug}:{}", candidates[root].source_branch),
            root_branch: candidates[root].source_branch.clone(),
            repo_slug: repo_slug.clone(),
            prs: nodes,
            warnings: warnings.clone(),
            rendering,
        });
    }
    views
}

fn depth_of(index: usize, parent_of: &[Option<usize>]) -> usize {
    let mut depth = 0;
    let mut current = index;
    while let Some(parent) = parent_of[current] {
        depth += 1;
        current = parent;
        if depth > parent_of.len() {
            break;
        }
    }
    depth
}

fn pr_rank(pr: &PullRequest) -> u8 {
    match pr.state {
        ReviewState::Open | ReviewState::Draft => 2,
        ReviewState::Merged => 1,
        _ => 0,
    }
}

fn classify_ci(checks: &[hallmark_core::CheckRun]) -> StackCiState {
    if checks.is_empty() {
        return StackCiState::Unknown;
    }
    if checks.iter().any(|c| {
        matches!(
            c.status,
            CheckStatus::Failure | CheckStatus::TimedOut | CheckStatus::Cancelled
        )
    }) {
        return StackCiState::Failing;
    }
    if checks.iter().any(|c| c.status == CheckStatus::Running) {
        return StackCiState::Running;
    }
    if checks.iter().any(|c| c.status == CheckStatus::Pending) {
        return StackCiState::Pending;
    }
    StackCiState::Passing
}

fn validate_branch_ref(what: &str, value: &str) -> Result<String, StackError> {
    if value.is_empty()
        || value.starts_with('-')
        || value.contains("..")
        || value.contains("//")
        || value.contains('\\')
        || value.contains('\0')
        || value
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, ':' | '?' | '*' | '['))
    {
        return Err(StackError::InvalidRef(format!("{what}: {value}")));
    }
    Ok(value.to_owned())
}

impl GitHubProvider {
    /// Detect all PR stacks in a repository, including recently merged parents needed
    /// to compute `base_merged` and `needs_rebase`.
    pub async fn stack_views(&self, repo: &Remote) -> Result<Vec<StackView>, StackError> {
        let mut prs: BTreeMap<u64, PullRequest> = BTreeMap::new();
        for state in [ReviewState::Open, ReviewState::Draft, ReviewState::Merged] {
            let filter = PullRequestFilter {
                state: Some(state),
                ..PullRequestFilter::default()
            };
            for pr in self.list_pull_requests(repo, filter).await? {
                prs.insert(pr.number, pr);
            }
        }
        Ok(detect_stacks(&prs.into_values().collect::<Vec<_>>(), repo))
    }

    /// Find the stack containing PR `number`, if any.
    pub async fn stack_view_for_pr(
        &self,
        repo: &Remote,
        number: u64,
    ) -> Result<Option<StackView>, StackError> {
        Ok(self
            .stack_views(repo)
            .await?
            .into_iter()
            .find(|view| view.prs.iter().any(|node| node.number == number)))
    }

    /// Update a PR's base branch on GitHub (`PATCH /repos/{owner}/{repo}/pulls/{n}`).
    ///
    /// Used after restacking a parent branch or after a parent PR merges. Requires
    /// [`StackApproval::Confirmed`]; an unapproved call never sends a request.
    pub async fn update_pr_base(
        &self,
        repo: &Remote,
        number: u64,
        new_base: &str,
        approval: StackApproval,
    ) -> Result<PullRequest, StackError> {
        if approval != StackApproval::Confirmed {
            return Err(StackError::ApprovalRequired { number });
        }
        let new_base = validate_branch_ref("base branch", new_base)?;
        let gh_repo = parse_repo(repo)?;
        let token = self.token().await?;
        let path = gh_repo.api_path(&format!("pulls/{number}"));
        let request = authenticated_request(
            reqwest::Method::PATCH,
            self.config().api_url(&path),
            &token,
            self.account(),
            CacheMode::Bypass,
        )
        .json(&serde_json::json!({ "base": new_base }))
        .map_err(map_http_error)?;
        let response: HttpResponse<PrWire> =
            self.http().send(request).await.map_err(map_http_error)?;
        self.invalidate_stack_cache(&gh_repo, number);
        Ok(parse_pr(
            &response.body,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Diff::default(),
        ))
    }

    /// Create a PR for a child branch with the correct base, after the branch has been
    /// pushed to the origin or fork. Requires [`StackApproval::Confirmed`].
    pub async fn create_stacked_pr(
        &self,
        repo: &Remote,
        request: CreateStackedPr,
        approval: StackApproval,
    ) -> Result<PullRequest, StackError> {
        if approval != StackApproval::Confirmed {
            return Err(StackError::CreateApprovalRequired);
        }
        let gh_repo = parse_repo(repo)?;
        let base = validate_branch_ref("base branch", &request.base)?;
        let _ = validate_branch_ref("head branch", &request.head)?;
        if let Some(head_repo) = &request.head_repo {
            validate_branch_ref("head repository", head_repo)?;
        }
        let head_ref = request.github_head(&gh_repo.slug());
        let token = self.token().await?;
        let payload = serde_json::json!({
            "title": request.title,
            "head": head_ref,
            "base": base,
            "body": request.body,
            "draft": request.draft,
        });
        let http_request = authenticated_request(
            reqwest::Method::POST,
            self.config().api_url(&gh_repo.api_path("pulls")),
            &token,
            self.account(),
            CacheMode::Bypass,
        )
        .json(&payload)
        .map_err(map_http_error)?;
        let response: HttpResponse<PrWire> = self
            .http()
            .send(http_request)
            .await
            .map_err(map_http_error)?;
        self.invalidate_stack_cache(&gh_repo, response.body.number);
        Ok(parse_pr(
            &response.body,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Diff::default(),
        ))
    }

    fn invalidate_stack_cache(&self, repo: &super::GitHubRepo, number: u64) {
        for path in [
            repo.api_path("pulls"),
            repo.api_path(&format!("pulls/{number}")),
            repo.api_path(&format!("issues/{number}")),
        ] {
            self.http()
                .invalidate_cache_url(&self.config().api_url(&path));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_core::{Author, CheckRun, Remote};

    #[derive(Default)]
    struct PrSpec {
        number: u64,
        head: &'static str,
        base: &'static str,
        state: ReviewState,
        mergeable: Option<bool>,
        head_sha: Option<&'static str>,
        base_sha: Option<&'static str>,
        source_repo: Option<&'static str>,
        checks: Vec<CheckRun>,
    }

    fn remote() -> Remote {
        Remote {
            name: "origin".to_owned(),
            url: "https://github.com/acme/widget.git".to_owned(),
            forge: Some(hallmark_core::ForgeKind::GitHub),
        }
    }

    fn pr(spec: PrSpec) -> PullRequest {
        PullRequest {
            id: spec.number.to_string(),
            number: spec.number,
            title: format!("PR {}", spec.number),
            body: String::new(),
            state: spec.state,
            author: Author {
                name: "alice".to_owned(),
                email: String::new(),
            },
            source_branch: spec.head.to_owned(),
            target_branch: spec.base.to_owned(),
            source_repo: spec.source_repo.map(str::to_owned),
            base_commit: CommitId(
                spec.base_sha
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("sha_{}", spec.base)),
            ),
            head_commit: CommitId(
                spec.head_sha
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("sha_{}", spec.head)),
            ),
            url: format!("https://github.com/acme/widget/pull/{}", spec.number),
            draft: false,
            mergeable: spec.mergeable,
            reviewers: Vec::new(),
            comments: Vec::new(),
            checks: spec.checks,
            updated_at: None,
            diff: Diff::default(),
        }
    }

    fn check(status: CheckStatus) -> CheckRun {
        CheckRun {
            id: "1".to_owned(),
            name: "test".to_owned(),
            status,
            conclusion: None,
            url: None,
            started_at: None,
            completed_at: None,
        }
    }

    fn stack_prs() -> Vec<PullRequest> {
        vec![
            pr(PrSpec {
                number: 11,
                head: "stack/a",
                base: "main",
                state: ReviewState::Merged,
                checks: vec![check(CheckStatus::Success)],
                ..PrSpec::default()
            }),
            pr(PrSpec {
                number: 12,
                head: "stack/b",
                base: "stack/a",
                state: ReviewState::Open,
                mergeable: Some(false),
                base_sha: Some("sha_stack_a_old"),
                checks: vec![check(CheckStatus::Failure)],
                ..PrSpec::default()
            }),
            pr(PrSpec {
                number: 13,
                head: "stack/c",
                base: "stack/b",
                state: ReviewState::Open,
                checks: vec![check(CheckStatus::Pending)],
                ..PrSpec::default()
            }),
            pr(PrSpec {
                number: 20,
                head: "unrelated",
                base: "main",
                state: ReviewState::Open,
                ..PrSpec::default()
            }),
        ]
    }

    #[test]
    fn detects_ordered_stack_and_per_pr_status() {
        let views = detect_stacks(&stack_prs(), &remote());
        assert_eq!(views.len(), 1);
        let view = &views[0];
        assert_eq!(view.id, "acme/widget:stack/a");
        assert_eq!(
            view.prs.iter().map(|p| p.number).collect::<Vec<_>>(),
            vec![11, 12, 13]
        );
        assert_eq!(view.prs[1].depth, 1);
        assert_eq!(
            view.prs[1].status.badges(),
            vec!["needs rebase", "base merged", "conflicts", "CI failing"]
        );
        assert!(view.prs[1].status.base_merged);
        assert!(view.prs[1].status.conflicts);
        assert_eq!(view.prs[1].status.ci, StackCiState::Failing);
        assert_eq!(view.prs[2].status.ci, StackCiState::Pending);
        assert!(view.needs_attention());
        assert_eq!(
            view.badge(12).as_deref(),
            Some("#12 · 2/3 · needs rebase · base merged · conflicts · CI failing")
        );
        assert_eq!(view.render_text().lines().count(), 3);
        assert!(view.render_text().contains("└─ #13 stack/c"));
        assert_eq!(view.prs[0].children, vec![12]);
        assert_eq!(view.prs[1].children, vec![13]);
    }

    #[test]
    fn detects_fork_prs_without_colliding_with_upstream_branches() {
        let prs = vec![
            pr(PrSpec {
                number: 30,
                head: "feature",
                base: "main",
                state: ReviewState::Open,
                source_repo: Some("alice/widget"),
                checks: vec![check(CheckStatus::Success)],
                ..PrSpec::default()
            }),
            pr(PrSpec {
                number: 31,
                head: "feature",
                base: "main",
                state: ReviewState::Open,
                ..PrSpec::default()
            }),
            // A downstream PR in the base repo targets a branch pushed from the parent stack.
            pr(PrSpec {
                number: 32,
                head: "child",
                base: "feature",
                state: ReviewState::Open,
                base_sha: Some("sha_feature"),
                ..PrSpec::default()
            }),
        ];
        let views = detect_stacks(&prs, &remote());
        assert_eq!(views.len(), 1);
        let view = &views[0];
        assert_eq!(
            view.prs.iter().map(|p| p.number).collect::<Vec<_>>(),
            vec![31, 32]
        );
        assert!(!view.prs[0].status.is_fork);

        // Same-named fork head links to a fork-aware base ref.
        let fork_chain = vec![
            pr(PrSpec {
                number: 40,
                head: "base",
                base: "main",
                state: ReviewState::Open,
                source_repo: Some("alice/widget"),
                ..PrSpec::default()
            }),
            pr(PrSpec {
                number: 41,
                head: "topic",
                base: "alice/widget:base",
                state: ReviewState::Open,
                source_repo: Some("alice/widget"),
                base_sha: Some("sha_base"),
                ..PrSpec::default()
            }),
        ];
        let fork_views = detect_stacks(&fork_chain, &remote());
        assert_eq!(fork_views.len(), 1);
        assert_eq!(
            fork_views[0]
                .prs
                .iter()
                .map(|p| p.number)
                .collect::<Vec<_>>(),
            vec![40, 41]
        );
        assert!(fork_views[0].prs[0].status.is_fork);
    }

    #[test]
    fn fork_child_pr_request_formats_fork_head_and_same_repo_base() {
        let parent = &detect_stacks(&stack_prs(), &remote())[0].prs[1];
        let req = CreateStackedPr::from_parent(parent, "stack/d", "D");
        assert_eq!(req.base, "stack/b");
        assert_eq!(req.github_head("acme/widget"), "stack/d");

        let fork_pr = pr(PrSpec {
            number: 50,
            head: "base",
            base: "main",
            state: ReviewState::Open,
            source_repo: Some("alice/widget"),
            ..PrSpec::default()
        });
        let fork_view = &detect_stacks(
            &[
                fork_pr.clone(),
                pr(PrSpec {
                    number: 51,
                    head: "child",
                    base: "alice/widget:base",
                    state: ReviewState::Open,
                    source_repo: Some("alice/widget"),
                    base_sha: Some("sha_base"),
                    ..PrSpec::default()
                }),
            ],
            &remote(),
        )[0];
        let fork_req = CreateStackedPr::from_parent(&fork_view.prs[0], "child", "Child");
        assert_eq!(fork_req.base, "main");
        assert_eq!(fork_req.github_head("acme/widget"), "alice:child");
    }

    #[test]
    fn cycles_are_broken_with_warnings_and_ci_states_are_classified() {
        let cyclic = vec![
            pr(PrSpec {
                number: 1,
                head: "a",
                base: "b",
                state: ReviewState::Open,
                checks: vec![check(CheckStatus::Running)],
                ..PrSpec::default()
            }),
            pr(PrSpec {
                number: 2,
                head: "b",
                base: "a",
                state: ReviewState::Open,
                checks: vec![check(CheckStatus::Success)],
                ..PrSpec::default()
            }),
        ];
        let views = detect_stacks(&cyclic, &remote());
        assert_eq!(views.len(), 1);
        assert!(!views[0].warnings.is_empty());
        assert_eq!(views[0].prs[0].status.ci, StackCiState::Running);
        assert_eq!(views[0].prs[1].status.ci, StackCiState::Passing);
    }

    #[test]
    fn ref_validation_rejects_injection_and_approval_defaults_to_require_confirmation() {
        assert_eq!(StackApproval::default(), StackApproval::RequireConfirmation);
        assert_eq!(validate_branch_ref("base", "stack/a").unwrap(), "stack/a");
        assert!(validate_branch_ref("base", "main -u").is_err());
        assert!(validate_branch_ref("base", "--force").is_err());
        assert!(validate_branch_ref("base", "a..b").is_err());
    }
}

//! Review context shared by MCP tools, the loopback socket and the CLI.
//!
//! [`InMemoryReviewContext`] projects `hallmark_core` and `hallmark_review` types
//! into a serializable [`ReviewSnapshot`] that the desktop app or a fixture
//! supplies. Risk flags come from [`hallmark_review::risk::RiskEngine`] and
//! verification status from [`hallmark_review::verify::VerificationStore`].
//! No forge credentials or network calls live here; mutations only record
//! structured review findings and worktree requests after approval.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use hallmark_core::{
    Author, CapabilitySet, Change, ChangeId, CheckRun, Comment, Diff, DiffSide, FileDiff,
    PullRequest, RefName, Repo, RepoId, Worktree, WorktreeId, WorktreeStatus,
};
use hallmark_review::risk::{RepoState, RiskConfig, RiskEngine, RiskReport};
use hallmark_review::verify::{Verification, VerificationStore, VerifyTarget};
use serde::{Deserialize, Serialize};

use crate::error::{AgentError, Result};

/// Arguments selecting a repository.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoArgs {
    pub repo: String,
}

/// Arguments selecting a diff by change or pull request.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffArgs {
    pub repo: String,
    #[serde(default)]
    pub change: Option<String>,
    #[serde(default)]
    pub pr: Option<u64>,
}

/// Arguments for `hallmark.risk_flags` / `hallmark.review_flags`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskFlagsArgs {
    pub repo: String,
    #[serde(default)]
    pub change: Option<String>,
    #[serde(default)]
    pub pr: Option<u64>,
    #[serde(default)]
    pub include_suppressed: Option<bool>,
}

/// Arguments for `hallmark.verify_status`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyStatusArgs {
    pub repo: String,
    #[serde(default)]
    pub change: Option<String>,
    #[serde(default)]
    pub fresh_only: Option<bool>,
}

/// Arguments for `hallmark.ci_status`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CiStatusArgs {
    pub repo: String,
    #[serde(default)]
    pub pr: Option<u64>,
}

/// Arguments for `hallmark.what_changed_since_review`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SinceReviewArgs {
    pub repo: String,
    #[serde(default)]
    pub since_review_id: Option<String>,
    #[serde(default)]
    pub change: Option<String>,
}

/// Arguments for `hallmark.comment` and `hallmark.suggest_change`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommentArgs {
    pub repo: String,
    pub body: String,
    #[serde(default)]
    pub change: Option<String>,
    #[serde(default)]
    pub pr: Option<u64>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub line: Option<u64>,
    #[serde(default)]
    pub side: Option<DiffSide>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub suggestion: Option<String>,
    /// Single-use approval id; validated by the approval gate before execution.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Arguments for `hallmark.worktree_checkout` / `hallmark.checkout_pr_in_worktree`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeCheckoutArgs {
    pub repo: String,
    #[serde(default)]
    pub pr: Option<u64>,
    #[serde(default)]
    pub change: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Host-side arguments for recording a review checkpoint (used by `what_changed_since_review`).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordReviewArgs {
    pub repo: String,
    #[serde(default)]
    pub change: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

/// A recorded human or agent review of a diff snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRecord {
    pub id: String,
    pub repo: RepoId,
    pub change: Option<ChangeId>,
    /// Unix seconds.
    pub recorded_at: i64,
    pub note: Option<String>,
    /// Diff that was reviewed, used to compute "what changed since review".
    pub diff: Diff,
}

/// Structured "what changed since my last review" result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChangesSinceReview {
    pub repo: RepoId,
    pub since_review_id: Option<String>,
    pub since_recorded_at: Option<i64>,
    pub current_change: Option<ChangeId>,
    /// Only files added or modified since the recorded review.
    pub diff: Diff,
    pub risk_flags: RiskReport,
    pub verification: Option<Verification>,
}

/// Which kind of review mutation is being submitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutationKind {
    Comment,
    SuggestChange,
}

/// Selector for resolving a diff from a repository snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffSelector {
    pub repo: RepoId,
    pub change: Option<ChangeId>,
    pub pr: Option<u64>,
}

impl DiffSelector {
    /// Build a selector from tool arguments.
    #[must_use]
    pub fn from_args(repo: &str, change: Option<&str>, pr: Option<u64>) -> Self {
        Self {
            repo: RepoId(repo.to_owned()),
            change: change.map(|id| ChangeId(id.to_owned())),
            pr,
        }
    }
}

/// Review-context contract implemented by the desktop app and by fixtures.
#[async_trait]
pub trait ReviewContext: fmt::Debug + Send + Sync {
    /// Capability names advertised by `tools/list` for capability scoping.
    async fn capabilities(&self) -> BTreeSet<String> {
        BTreeSet::new()
    }

    async fn list_repos(&self) -> Result<Vec<Repo>>;
    async fn list_changes(&self, repo: &RepoId) -> Result<Vec<Change>>;
    async fn diff(&self, selector: &DiffSelector) -> Result<Diff>;
    async fn risk_flags(
        &self,
        selector: &DiffSelector,
        include_suppressed: bool,
    ) -> Result<RiskReport>;
    async fn verify_status(
        &self,
        selector: &DiffSelector,
        fresh_only: bool,
    ) -> Result<Option<Verification>>;
    async fn ci_status(&self, repo: &RepoId, pr: Option<u64>) -> Result<Vec<CheckRun>>;
    async fn what_changed_since_review(&self, args: &SinceReviewArgs)
    -> Result<ChangesSinceReview>;
    async fn submit_comment(&self, args: &CommentArgs, kind: MutationKind) -> Result<Comment>;
    async fn checkout_in_worktree(&self, args: &WorktreeCheckoutArgs) -> Result<Worktree>;
}

/// Serializable snapshot of everything the review tools expose.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReviewSnapshot {
    pub repos: Vec<Repo>,
    /// Capability sets by repo id, used by `tools/list` capability scoping.
    pub capabilities: BTreeMap<String, CapabilitySet>,
    /// Changes by repo id.
    pub changes: BTreeMap<String, Vec<Change>>,
    /// Pull requests by repo id.
    pub pull_requests: BTreeMap<String, Vec<PullRequest>>,
    /// Risk engine config by repo id.
    pub risk_configs: BTreeMap<String, RiskConfig>,
    /// Additional repo state (published refs, rewrites) by repo id.
    pub repo_states: BTreeMap<String, RepoState>,
    /// Verification history by repo id.
    pub verifications: BTreeMap<String, VerificationStore>,
    /// Review checkpoints by repo id.
    pub reviews: BTreeMap<String, Vec<ReviewRecord>>,
    /// Review findings submitted by agents.
    pub comments: Vec<Comment>,
    /// Review worktrees created by agents.
    pub worktrees: Vec<Worktree>,
}

impl ReviewSnapshot {
    /// Parse a JSON fixture into a review snapshot.
    pub fn from_json(input: &str) -> Result<Self> {
        serde_json::from_str(input).map_err(AgentError::from)
    }

    /// Serialize this snapshot to pretty JSON.
    pub fn to_json(&self) -> Result<String> {
        serde_json::to_string_pretty(self).map_err(AgentError::from)
    }

    /// Union of required capability names declared by all repos in this snapshot.
    #[must_use]
    pub fn enabled_capabilities(&self) -> BTreeSet<String> {
        let mut caps = BTreeSet::new();
        for set in self.capabilities.values() {
            if set.vcs.worktrees {
                caps.insert("vcs.worktrees".to_owned());
            }
            if set.forge.ci_status {
                caps.insert("forge.ci_status".to_owned());
            }
        }
        caps
    }
}

/// In-memory [`ReviewContext`] backed by a [`ReviewSnapshot`].
#[derive(Debug)]
pub struct InMemoryReviewContext {
    snapshot: Mutex<ReviewSnapshot>,
    next_id: AtomicU64,
    risk_engine: RiskEngine,
}

impl Default for InMemoryReviewContext {
    fn default() -> Self {
        Self::new(ReviewSnapshot::default())
    }
}

impl InMemoryReviewContext {
    /// Create a context from a snapshot.
    #[must_use]
    pub fn new(snapshot: ReviewSnapshot) -> Self {
        Self {
            snapshot: Mutex::new(snapshot),
            next_id: AtomicU64::new(1),
            risk_engine: RiskEngine::default(),
        }
    }

    /// Attach a custom risk engine (e.g. with repo-specific rules).
    #[must_use]
    pub fn with_risk_engine(mut self, engine: RiskEngine) -> Self {
        self.risk_engine = engine;
        self
    }

    /// Clone the current snapshot.
    #[must_use]
    pub fn snapshot(&self) -> ReviewSnapshot {
        self.lock().clone()
    }

    /// Replace the snapshot atomically.
    pub fn replace_snapshot(&self, snapshot: ReviewSnapshot) {
        *self.lock() = snapshot;
    }

    /// Capability names enabled by the current snapshot.
    #[must_use]
    pub fn enabled_capabilities(&self) -> BTreeSet<String> {
        self.lock().enabled_capabilities()
    }

    /// Record a review checkpoint over the diff currently selected for `repo`.
    pub fn record_review(&self, args: &RecordReviewArgs) -> Result<ReviewRecord> {
        let mut snapshot = self.lock();
        let selector = DiffSelector::from_args(&args.repo, args.change.as_deref(), None);
        let (diff, change) = resolve_diff(&snapshot, &selector)?;
        let id = format!("review-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let record = ReviewRecord {
            id,
            repo: selector.repo,
            change,
            recorded_at: now_secs(),
            note: args.note.clone(),
            diff,
        };
        snapshot
            .reviews
            .entry(record.repo.0.clone())
            .or_default()
            .push(record.clone());
        Ok(record)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ReviewSnapshot> {
        self.snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn resolve_diff_locked(
        &self,
        snapshot: &ReviewSnapshot,
        selector: &DiffSelector,
    ) -> Result<(Diff, Option<ChangeId>)> {
        resolve_diff(snapshot, selector)
    }

    fn risk_report(
        &self,
        snapshot: &ReviewSnapshot,
        selector: &DiffSelector,
        include_suppressed: bool,
    ) -> Result<RiskReport> {
        let (diff, _) = resolve_diff(snapshot, selector)?;
        let repo = snapshot
            .repos
            .iter()
            .find(|r| r.id == selector.repo)
            .cloned();
        let mut state = snapshot
            .repo_states
            .get(&selector.repo.0)
            .cloned()
            .unwrap_or_default();
        state.repo = repo;
        let config = snapshot
            .risk_configs
            .get(&selector.repo.0)
            .cloned()
            .unwrap_or_default();
        let mut report = self.risk_engine.analyze(&diff, &state, &config);
        if !include_suppressed {
            report.flags.retain(|flag| flag.is_active());
        }
        Ok(report)
    }

    fn verify_for(
        &self,
        snapshot: &ReviewSnapshot,
        selector: &DiffSelector,
        fresh_only: bool,
    ) -> Result<Option<Verification>> {
        let store = snapshot.verifications.get(&selector.repo.0);
        if fresh_only {
            let (diff, _) = resolve_diff(snapshot, selector)?;
            let target = VerifyTarget::from_diff(&diff);
            Ok(store.and_then(|s| s.for_target(&target)).cloned())
        } else {
            Ok(store.and_then(VerificationStore::latest).cloned())
        }
    }
}

#[async_trait]
impl ReviewContext for InMemoryReviewContext {
    async fn capabilities(&self) -> BTreeSet<String> {
        self.enabled_capabilities()
    }

    async fn list_repos(&self) -> Result<Vec<Repo>> {
        let mut repos = self.lock().repos.clone();
        repos.sort_by(|a, b| a.id.0.cmp(&b.id.0));
        Ok(repos)
    }

    async fn list_changes(&self, repo: &RepoId) -> Result<Vec<Change>> {
        let snapshot = self.lock();
        ensure_repo(&snapshot, repo)?;
        Ok(snapshot.changes.get(&repo.0).cloned().unwrap_or_default())
    }

    async fn diff(&self, selector: &DiffSelector) -> Result<Diff> {
        let snapshot = self.lock();
        Ok(self.resolve_diff_locked(&snapshot, selector)?.0)
    }

    async fn risk_flags(
        &self,
        selector: &DiffSelector,
        include_suppressed: bool,
    ) -> Result<RiskReport> {
        let snapshot = self.lock();
        self.risk_report(&snapshot, selector, include_suppressed)
    }

    async fn verify_status(
        &self,
        selector: &DiffSelector,
        fresh_only: bool,
    ) -> Result<Option<Verification>> {
        let snapshot = self.lock();
        self.verify_for(&snapshot, selector, fresh_only)
    }

    async fn ci_status(&self, repo: &RepoId, pr: Option<u64>) -> Result<Vec<CheckRun>> {
        let snapshot = self.lock();
        ensure_repo(&snapshot, repo)?;
        let prs = snapshot
            .pull_requests
            .get(&repo.0)
            .map_or(&[][..], Vec::as_slice);
        let mut checks = if let Some(number) = pr {
            prs.iter()
                .find(|p| p.number == number)
                .ok_or(AgentError::UnknownPullRequest(number))?
                .checks
                .clone()
        } else {
            prs.iter().flat_map(|p| p.checks.iter().cloned()).collect()
        };
        checks.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
        Ok(checks)
    }

    async fn what_changed_since_review(
        &self,
        args: &SinceReviewArgs,
    ) -> Result<ChangesSinceReview> {
        let snapshot = self.lock();
        let selector = DiffSelector::from_args(&args.repo, args.change.as_deref(), None);
        let (diff, current_change) = resolve_diff(&snapshot, &selector)?;
        let reviews = snapshot
            .reviews
            .get(&args.repo)
            .map_or(&[][..], Vec::as_slice);
        let since = if let Some(id) = &args.since_review_id {
            reviews.iter().find(|r| &r.id == id)
        } else {
            reviews.last()
        };
        let prior_files: BTreeMap<&str, &FileDiff> = since
            .map(|record| {
                record
                    .diff
                    .files
                    .iter()
                    .map(|file| (file.path.as_str(), file))
                    .collect()
            })
            .unwrap_or_default();
        let changed_files: Vec<FileDiff> = diff
            .files
            .iter()
            .filter(|file| prior_files.get(file.path.as_str()) != Some(file))
            .cloned()
            .collect();
        let delta = Diff {
            files: changed_files,
            truncated: diff.truncated,
        };
        let risk_flags = self.risk_engine.analyze(
            &delta,
            &snapshot
                .repo_states
                .get(&args.repo)
                .cloned()
                .unwrap_or_default(),
            &snapshot
                .risk_configs
                .get(&args.repo)
                .cloned()
                .unwrap_or_default(),
        );
        let target = VerifyTarget::from_diff(&diff);
        let verification = snapshot
            .verifications
            .get(&args.repo)
            .and_then(|store| store.for_target(&target))
            .cloned();
        Ok(ChangesSinceReview {
            repo: selector.repo,
            since_review_id: since.map(|r| r.id.clone()),
            since_recorded_at: since.map(|r| r.recorded_at),
            current_change,
            diff: delta,
            risk_flags,
            verification,
        })
    }

    async fn submit_comment(&self, args: &CommentArgs, kind: MutationKind) -> Result<Comment> {
        validate_comment_args(args, kind)?;
        let mut snapshot = self.lock();
        ensure_repo(&snapshot, &RepoId(args.repo.clone()))?;
        if kind == MutationKind::SuggestChange
            && args.suggestion.as_deref().is_none_or(str::is_empty)
        {
            return Err(AgentError::InvalidRequest(
                "suggest_change requires a non-empty suggestion".to_owned(),
            ));
        }
        let id = format!(
            "agent-comment-{}",
            self.next_id.fetch_add(1, Ordering::Relaxed)
        );
        let comment = Comment {
            id: id.clone(),
            author: Author {
                name: "hallmark-agent".to_owned(),
                email: String::new(),
            },
            body: args.body.clone(),
            created_at: now_secs(),
            thread_id: args.thread_id.clone(),
            path: args.path.clone(),
            line: args.line,
            side: args.side,
            suggestion: if kind == MutationKind::SuggestChange {
                args.suggestion.clone()
            } else {
                None
            },
            resolved: Some(false),
        };
        snapshot.comments.push(comment.clone());
        if let Some(number) = args.pr {
            let pr = snapshot
                .pull_requests
                .entry(args.repo.clone())
                .or_default()
                .iter_mut()
                .find(|p| p.number == number)
                .ok_or(AgentError::UnknownPullRequest(number))?;
            pr.comments.push(comment.clone());
        }
        Ok(comment)
    }

    async fn checkout_in_worktree(&self, args: &WorktreeCheckoutArgs) -> Result<Worktree> {
        if args.pr.is_none() && args.change.is_none() && args.branch.is_none() {
            return Err(AgentError::InvalidRequest(
                "worktree_checkout requires pr, change or branch".to_owned(),
            ));
        }
        if let Some(branch) = &args.branch
            && (branch.trim().is_empty() || branch.contains('\0') || branch.starts_with('-'))
        {
            return Err(AgentError::InvalidRequest(format!(
                "invalid branch name: {branch}"
            )));
        }
        let mut snapshot = self.lock();
        ensure_repo(&snapshot, &RepoId(args.repo.clone()))?;
        let number = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = WorktreeId(format!("agent-worktree-{number}"));
        let head = if let Some(pr_number) = args.pr {
            let pr = snapshot
                .pull_requests
                .get(&args.repo)
                .and_then(|prs| prs.iter().find(|p| p.number == pr_number))
                .ok_or(AgentError::UnknownPullRequest(pr_number))?;
            RefName(format!("refs/review/pr-{pr_number}-{}", pr.head_commit.0))
        } else if let Some(branch) = &args.branch {
            RefName(branch.clone())
        } else {
            RefName(format!("refs/review/agent/{id}"))
        };
        let path = format!(".hallmark/worktrees/{}", id.0);
        let worktree = Worktree {
            id,
            path,
            head: Some(head),
            working_copy: args.change.as_deref().map(|c| ChangeId(c.to_owned())),
            status: WorktreeStatus::Active,
            is_main: false,
        };
        snapshot.worktrees.push(worktree.clone());
        Ok(worktree)
    }
}

fn ensure_repo(snapshot: &ReviewSnapshot, repo: &RepoId) -> Result<()> {
    if snapshot.repos.iter().any(|r| &r.id == repo) {
        Ok(())
    } else {
        Err(AgentError::UnknownRepo(repo.0.clone()))
    }
}

fn resolve_diff(
    snapshot: &ReviewSnapshot,
    selector: &DiffSelector,
) -> Result<(Diff, Option<ChangeId>)> {
    ensure_repo(snapshot, &selector.repo)?;
    if let Some(number) = selector.pr {
        let pr = snapshot
            .pull_requests
            .get(&selector.repo.0)
            .and_then(|prs| prs.iter().find(|p| p.number == number))
            .ok_or(AgentError::UnknownPullRequest(number))?;
        return Ok((pr.diff.clone(), Some(ChangeId(pr.head_commit.0.clone()))));
    }
    if let Some(change) = &selector.change {
        let found = snapshot
            .changes
            .get(&selector.repo.0)
            .and_then(|changes| changes.iter().find(|c| &c.id == change));
        return found
            .map(|c| (c.diff.clone(), Some(c.id.clone())))
            .ok_or_else(|| AgentError::UnknownChange(change.0.clone()));
    }
    match snapshot
        .changes
        .get(&selector.repo.0)
        .and_then(|c| c.last())
    {
        Some(change) => Ok((change.diff.clone(), Some(change.id.clone()))),
        None => Ok((Diff::default(), None)),
    }
}

fn validate_comment_args(args: &CommentArgs, kind: MutationKind) -> Result<()> {
    if args.body.trim().is_empty() {
        return Err(AgentError::InvalidRequest(
            "comment body must not be empty".to_owned(),
        ));
    }
    match (&args.path, args.line) {
        (Some(path), Some(line)) if line > 0 && is_safe_rel_path(path) => Ok(()),
        (None, None) => Ok(()),
        _ => Err(AgentError::InvalidRequest(
            "inline findings require a repo-relative path and a positive line number".to_owned(),
        )),
    }?;
    if kind == MutationKind::SuggestChange && args.suggestion.as_deref().is_none_or(str::is_empty) {
        return Err(AgentError::InvalidRequest(
            "suggest_change requires a non-empty suggestion".to_owned(),
        ));
    }
    Ok(())
}

fn is_safe_rel_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with(['/', '\\'])
        && !path.contains('\0')
        && !path.split(['/', '\\']).any(|part| part == "..")
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_core::{
        ChangeKind, ChangeStatus, CheckStatus, CommitId, DiffStats, FileStatus, LineKind,
    };
    use hallmark_review::verify::{CommandOutcome, CommandResult, VerificationStatus};

    fn test_diff() -> Diff {
        Diff {
            files: vec![FileDiff {
                path: "src/lib.rs".to_owned(),
                status: FileStatus::Modified,
                old_mode: None,
                new_mode: None,
                rename: None,
                binary: None,
                hunks: vec![hallmark_core::Hunk::from_parts(
                    1,
                    1,
                    None,
                    &[(
                        LineKind::Added,
                        "let secret = \"wJ9mK2pQ7xR4tL8vN3bC6zF1hD5sA0eY\";",
                    )],
                )],
                mode_change_only: false,
            }],
            truncated: false,
        }
    }

    fn test_snapshot() -> ReviewSnapshot {
        let diff = test_diff();
        let repo = Repo {
            id: RepoId("repo-1".to_owned()),
            name: "demo".to_owned(),
            root: "/tmp/demo".to_owned(),
            kind: hallmark_core::VcsKind::Git,
            remotes: Vec::new(),
            head: None,
            colocated: false,
            worktree: None,
        };
        let change = Change {
            id: ChangeId("change-1".to_owned()),
            commit_id: None,
            parents: Vec::new(),
            kind: ChangeKind::Unstaged,
            status: ChangeStatus::Modified,
            title: "working copy".to_owned(),
            description: String::new(),
            author: None,
            timestamp: None,
            bookmarks: Vec::new(),
            branches: Vec::new(),
            diff: diff.clone(),
            is_working_copy: true,
            has_conflicts: false,
        };
        let pr = PullRequest {
            id: "pr-1".to_owned(),
            number: 7,
            title: "Review me".to_owned(),
            body: String::new(),
            state: hallmark_core::ReviewState::Open,
            author: Author::default(),
            source_branch: "agent/work".to_owned(),
            target_branch: "main".to_owned(),
            source_repo: None,
            base_commit: CommitId("aaa".to_owned()),
            head_commit: CommitId("bbb".to_owned()),
            url: "https://example.invalid/pr/7".to_owned(),
            draft: false,
            mergeable: None,
            reviewers: Vec::new(),
            comments: Vec::new(),
            checks: vec![CheckRun {
                id: "check-1".to_owned(),
                name: "tests".to_owned(),
                status: CheckStatus::Success,
                conclusion: None,
                url: None,
                started_at: None,
                completed_at: None,
            }],
            updated_at: None,
            diff: diff.clone(),
        };
        let mut verifications = VerificationStore::default();
        verifications.record(Verification {
            id: "verify-0".to_owned(),
            target: VerifyTarget::from_diff(&diff),
            root: "demo".to_owned(),
            results: vec![CommandResult {
                command_name: "cargo test".to_owned(),
                program: "cargo".to_owned(),
                args: vec!["test".to_owned()],
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
                outcome: CommandOutcome::Passed,
                started_at: 1,
                finished_at: 2,
            }],
            status: VerificationStatus::Passed,
            started_at: 1,
            finished_at: 2,
            stale: false,
        });
        let mut capabilities = BTreeMap::new();
        capabilities.insert(
            "repo-1".to_owned(),
            CapabilitySet {
                vcs: hallmark_core::VcsCapabilities::git(),
                forge: hallmark_core::ForgeCapabilities::github(),
            },
        );
        ReviewSnapshot {
            repos: vec![repo],
            capabilities,
            changes: BTreeMap::from([("repo-1".to_owned(), vec![change])]),
            pull_requests: BTreeMap::from([("repo-1".to_owned(), vec![pr])]),
            risk_configs: BTreeMap::new(),
            repo_states: BTreeMap::new(),
            verifications: BTreeMap::from([("repo-1".to_owned(), verifications)]),
            reviews: BTreeMap::new(),
            comments: Vec::new(),
            worktrees: Vec::new(),
        }
    }

    #[tokio::test]
    async fn read_tools_project_domain_types() {
        let ctx = InMemoryReviewContext::new(test_snapshot());
        assert_eq!(ctx.list_repos().await.unwrap().len(), 1);
        assert_eq!(
            ctx.list_changes(&RepoId("repo-1".into()))
                .await
                .unwrap()
                .len(),
            1
        );
        let selector = DiffSelector::from_args("repo-1", None, None);
        assert_eq!(
            ctx.diff(&selector).await.unwrap().stats(),
            DiffStats {
                files_changed: 1,
                additions: 1,
                deletions: 0,
                binary_files: 0,
            }
        );
        assert_eq!(
            ctx.risk_flags(&selector, true).await.unwrap().flags.len(),
            1
        );
        let verify = ctx.verify_status(&selector, true).await.unwrap().unwrap();
        assert!(!verify.stale);
        assert_eq!(
            ctx.ci_status(&RepoId("repo-1".into()), Some(7))
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(ctx.enabled_capabilities().contains("vcs.worktrees"));
    }

    #[tokio::test]
    async fn what_changed_since_review_only_returns_new_files() {
        let ctx = InMemoryReviewContext::new(test_snapshot());
        let record = ctx
            .record_review(&RecordReviewArgs {
                repo: "repo-1".into(),
                change: None,
                note: Some("reviewed".into()),
            })
            .unwrap();
        let since = ctx
            .what_changed_since_review(&SinceReviewArgs {
                repo: "repo-1".into(),
                since_review_id: Some(record.id.clone()),
                change: None,
            })
            .await
            .unwrap();
        assert_eq!(since.since_review_id, Some(record.id));
        assert!(since.diff.files.is_empty());
        assert!(since.verification.is_some());
    }

    #[tokio::test]
    async fn mutations_record_structured_findings_and_worktrees() {
        let ctx = InMemoryReviewContext::new(test_snapshot());
        let comment = ctx
            .submit_comment(
                &CommentArgs {
                    repo: "repo-1".into(),
                    body: "check this".into(),
                    change: None,
                    pr: None,
                    path: Some("src/lib.rs".into()),
                    line: Some(1),
                    side: Some(DiffSide::New),
                    thread_id: None,
                    suggestion: None,
                    approval_id: None,
                },
                MutationKind::Comment,
            )
            .await
            .unwrap();
        assert_eq!(comment.author.name, "hallmark-agent");
        assert_eq!(comment.suggestion, None);

        let suggestion = ctx
            .submit_comment(
                &CommentArgs {
                    repo: "repo-1".into(),
                    body: "prefer explicit".into(),
                    change: None,
                    pr: Some(7),
                    path: Some("src/lib.rs".into()),
                    line: Some(1),
                    side: Some(DiffSide::New),
                    thread_id: None,
                    suggestion: Some("let secret = false;".into()),
                    approval_id: None,
                },
                MutationKind::SuggestChange,
            )
            .await
            .unwrap();
        assert_eq!(
            suggestion.suggestion.as_deref(),
            Some("let secret = false;")
        );

        let wt = ctx
            .checkout_in_worktree(&WorktreeCheckoutArgs {
                repo: "repo-1".into(),
                pr: Some(7),
                change: None,
                branch: None,
                approval_id: None,
            })
            .await
            .unwrap();
        assert_eq!(wt.status, WorktreeStatus::Active);
        assert!(wt.head.unwrap().0.contains("pr-7"));
        assert_eq!(ctx.snapshot().comments.len(), 2);
        assert_eq!(ctx.snapshot().worktrees.len(), 1);
    }

    #[tokio::test]
    async fn unknown_repo_and_invalid_inline_args_are_rejected() {
        let ctx = InMemoryReviewContext::new(test_snapshot());
        assert!(matches!(
            ctx.list_changes(&RepoId("missing".into())).await,
            Err(AgentError::UnknownRepo(_))
        ));
        assert!(
            ctx.submit_comment(
                &CommentArgs {
                    repo: "repo-1".into(),
                    body: "x".into(),
                    change: None,
                    pr: None,
                    path: Some("/etc/passwd".into()),
                    line: Some(1),
                    side: None,
                    thread_id: None,
                    suggestion: None,
                    approval_id: None,
                },
                MutationKind::Comment,
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn snapshot_json_round_trips() {
        let snapshot = test_snapshot();
        let json = snapshot.to_json().unwrap();
        assert_eq!(ReviewSnapshot::from_json(&json).unwrap(), snapshot);
    }
}

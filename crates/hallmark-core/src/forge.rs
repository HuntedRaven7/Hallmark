//! Normalized forge review model shared by GitHub, GitLab, Forgejo and Gitea.
//!
//! Providers translate their native APIs into these types so `hallmark-review`,
//! the UI and recorded fixtures consume one contract. All timestamps are Unix
//! seconds and identifiers are opaque strings; no credentials are stored here.

use serde::{Deserialize, Serialize};

use crate::{Author, CommitId, Diff};

/// Which side of a diff an inline comment is anchored to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffSide {
    Old,
    New,
}

/// State of a review, PR or MR (normalized across forges).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    #[default]
    None,
    Draft,
    Open,
    Approved,
    ChangesRequested,
    Merged,
    Closed,
}

/// A review participant and their latest review decision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reviewer {
    pub login: String,
    pub display_name: Option<String>,
    pub state: ReviewState,
}

/// State of a CI check run or pipeline job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pending,
    Running,
    Success,
    Failure,
    Cancelled,
    Skipped,
    TimedOut,
}

/// A CI status check, GitHub check run, GitLab pipeline job, or Forgejo/Gitea status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRun {
    pub id: String,
    pub name: String,
    pub status: CheckStatus,
    /// Provider-specific conclusion text (e.g. `action_required`).
    pub conclusion: Option<String>,
    pub url: Option<String>,
    /// Unix seconds.
    pub started_at: Option<i64>,
    pub completed_at: Option<i64>,
}

/// An inline or top-level review comment. `suggestion` carries a fenced
/// suggested-change block when the forge supports suggestions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    pub id: String,
    pub author: Author,
    pub body: String,
    pub created_at: i64,
    /// Thread identifier for grouped replies (GitHub review threads, GitLab discussions).
    pub thread_id: Option<String>,
    /// Repo-relative `/`-separated path for inline comments.
    pub path: Option<String>,
    /// 1-based line number for inline comments.
    pub line: Option<u64>,
    pub side: Option<DiffSide>,
    pub suggestion: Option<String>,
    /// Whether a review thread is resolved, when the forge supports it.
    pub resolved: Option<bool>,
}

/// A normalized pull request (GitHub / Forgejo / Gitea) or merge request (GitLab).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    pub id: String,
    /// Display number (e.g. `#12`).
    pub number: u64,
    pub title: String,
    pub body: String,
    pub state: ReviewState,
    pub author: Author,
    pub source_branch: String,
    pub target_branch: String,
    /// Source namespace for cross-repo PRs (GitHub forks, Forgejo/Gitea forks).
    pub source_repo: Option<String>,
    pub base_commit: CommitId,
    pub head_commit: CommitId,
    pub url: String,
    pub draft: bool,
    pub mergeable: Option<bool>,
    pub reviewers: Vec<Reviewer>,
    pub comments: Vec<Comment>,
    pub checks: Vec<CheckRun>,
    pub updated_at: Option<i64>,
    /// Normalized review diff from base to head.
    pub diff: Diff,
}

/// Filter passed to [`crate::ForgeProvider::list_pull_requests`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestFilter {
    pub state: Option<ReviewState>,
    /// Filter to PRs/MRs authored by this login.
    pub author: Option<String>,
    /// Filter to PRs/MRs where this login is a reviewer or assignee.
    pub assigned_to: Option<String>,
    /// Maximum number of items to return; `None` uses the provider default.
    pub limit: Option<usize>,
}

/// Payload for creating a comment or review suggestion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewComment {
    pub body: String,
    /// Repo-relative path for an inline comment.
    pub path: Option<String>,
    /// 1-based line number for an inline comment.
    pub line: Option<u64>,
    pub side: Option<DiffSide>,
    /// Reply to an existing thread, if supported.
    pub thread_id: Option<String>,
    /// Suggested replacement for the commented line range.
    pub suggestion: Option<String>,
}

/// Review decision submitted via [`crate::ForgeProvider::submit_review`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewEvent {
    Comment,
    Approve,
    RequestChanges,
}

//! Async-friendly, dynamically dispatchable backend and forge traits.
//!
//! Both traits use `#[async_trait]`, have no generic methods and return owned
//! domain values, so `&dyn VcsBackend` and `&dyn ForgeProvider` work directly in
//! `hallmark-app`, `hallmark-cli` and `hallmark-agent`. Every action whose
//! availability differs between implementations has a flag in
//! [`crate::CapabilitySet`]; methods that cannot be supported must return
//! [`crate::CoreError::UnsupportedCapability`].

use std::{fmt, path::Path};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{
    Bookmark, Branch, CapabilitySet, Change, ChangeId, Comment, Conflict, Diff, ForgeCapabilities,
    ForgeKind, NewComment, Operation, OperationId, PullRequest, PullRequestFilter, RefName, Remote,
    Repo, RepoId, Result, ReviewEvent, VcsCapabilities, Worktree, capabilities::Capability,
    forge::CheckRun, model::ConflictSide,
};

/// Selection of one hunk (or specific lines within it) for staging or unstaging.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HunkSelection {
    /// Repo-relative `/`-separated path.
    pub path: String,
    /// 0-based index into [`crate::FileDiff::hunks`].
    pub hunk_index: usize,
    /// `None` selects the entire hunk; `Some` holds 0-based indices into
    /// [`crate::Hunk::lines`].
    pub line_indices: Option<Vec<usize>>,
}

/// How to resolve a [`Conflict`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictResolution {
    Ours,
    Theirs,
    Base,
    Both,
    /// Caller-supplied resolved file contents.
    Custom(String),
}

impl From<ConflictSide> for ConflictResolution {
    fn from(side: ConflictSide) -> Self {
        match side {
            ConflictSide::Ours => Self::Ours,
            ConflictSide::Theirs => Self::Theirs,
            ConflictSide::Base => Self::Base,
            ConflictSide::Both => Self::Both,
        }
    }
}

/// Guard used by backend implementations: returns `Err(UnsupportedCapability)`
/// listing the first missing flag when a capability is required.
pub fn require_vcs(backend: &str, caps: CapabilitySet, required: &[VcsCapability]) -> Result<()> {
    match caps.missing_vcs(required).first() {
        Some(missing) => Err(crate::CoreError::unsupported(
            backend,
            Capability::Vcs(*missing),
        )),
        None => Ok(()),
    }
}

/// Guard used by forge implementations for forge-side capability checks.
pub fn require_forge(
    provider: &str,
    caps: CapabilitySet,
    required: &[ForgeCapability],
) -> Result<()> {
    match caps.missing_forge(required).first() {
        Some(missing) => Err(crate::CoreError::unsupported(
            provider,
            Capability::Forge(*missing),
        )),
        None => Ok(()),
    }
}

/// A local version-control backend (Git, jj, or a future backend).
///
/// Method notes:
/// - `detect` never creates or modifies a repository.
/// - `init` is called only with explicit user consent (jj never creates `.jj/`
///   implicitly, and never without opt-in).
/// - `change` accepts [`ChangeId`] values such as `@` for the jj working-copy
///   change or synthetic ids for Git's staged/unstaged buckets.
/// - `stage_hunks` / `unstage_hunks` require `VcsCapability::PartialStaging`;
///   jj returns `UnsupportedCapability`.
/// - `bookmarks` requires `VcsCapability::Bookmarks`; Git returns an empty list
///   for `branches` in a jj-only repo.
#[async_trait]
pub trait VcsBackend: Send + Sync + fmt::Debug {
    /// Short backend name for UI labels and errors, e.g. `"git"` or `"jj"`.
    fn name(&self) -> &'static str;

    /// Capability flags read by the UI.
    fn capabilities(&self) -> CapabilitySet;

    /// Whether every required VCS capability is present.
    fn supports(&self, required: &[VcsCapability]) -> bool {
        self.capabilities().missing_vcs(required).is_empty()
    }

    /// Detect an existing repository at or above `path`, without creating one.
    async fn detect(&self, path: &Path) -> Result<Option<Repo>>;

    /// Open an existing repository.
    async fn open(&self, path: &Path) -> Result<Repo>;

    /// Initialize a new repository at `path` (requires user consent).
    async fn init(&self, path: &Path) -> Result<Repo>;

    /// Re-read repository metadata (HEAD, remotes, worktrees).
    async fn refresh(&self, repo: &RepoId) -> Result<Repo>;

    /// List working trees / workspaces.
    async fn worktrees(&self, repo: &RepoId) -> Result<Vec<Worktree>>;

    /// Resolve a change, including working-copy changes.
    async fn change(&self, repo: &RepoId, id: &ChangeId) -> Result<Change>;

    /// Compute the normalized diff for a change.
    async fn diff(&self, repo: &RepoId, id: &ChangeId) -> Result<Diff>;

    /// List branches (Git) or an empty list when `branches` is unsupported.
    async fn branches(&self, repo: &RepoId) -> Result<Vec<Branch>>;

    /// List bookmarks (jj); requires `VcsCapability::Bookmarks`.
    async fn bookmarks(&self, repo: &RepoId) -> Result<Vec<Bookmark>>;

    /// List recent operations (jj op log or Git reflog), newest first.
    async fn operations(&self, repo: &RepoId, limit: usize) -> Result<Vec<Operation>>;

    /// List conflicts in a change or the working copy.
    async fn conflicts(&self, repo: &RepoId, id: &ChangeId) -> Result<Vec<Conflict>>;

    /// Stage selected hunks or lines into the index; requires `PartialStaging`.
    async fn stage_hunks(&self, repo: &RepoId, hunks: &[HunkSelection]) -> Result<()>;

    /// Remove selected hunks or lines from the index; requires `PartialStaging`.
    async fn unstage_hunks(&self, repo: &RepoId, hunks: &[HunkSelection]) -> Result<()>;

    /// Commit staged changes (Git) or record the working-copy change (jj).
    async fn commit(&self, repo: &RepoId, message: &str) -> Result<Change>;

    /// Undo the last operation, or restore to a specific operation id.
    async fn undo(&self, repo: &RepoId, op: Option<&OperationId>) -> Result<Operation>;

    /// Apply a conflict resolution to a file.
    async fn resolve_conflict(
        &self,
        repo: &RepoId,
        conflict: &Conflict,
        resolution: ConflictResolution,
    ) -> Result<()>;

    /// Push a branch or bookmark to a remote.
    async fn push(&self, repo: &RepoId, target: &RefName, remote: &str) -> Result<()>;

    /// Fetch refs from a remote.
    async fn fetch(&self, repo: &RepoId, remote: &str) -> Result<()>;
}

/// A remote forge API (GitHub, GitLab, Forgejo, Gitea).
///
/// `Remote` carries the repository URL and optional [`ForgeKind`]; provider
/// implementations parse the namespace/repo from it and map native responses
/// onto [`PullRequest`], [`Comment`] and [`CheckRun`]. Credentials are managed
/// by the OS keyring and injected into concrete providers, never placed in the
/// domain model or serialized fixtures.
#[async_trait]
pub trait ForgeProvider: Send + Sync + fmt::Debug {
    /// Short provider name for UI labels and errors.
    fn name(&self) -> &'static str;

    /// Provider kind, used for badges and URL formatting.
    fn kind(&self) -> ForgeKind;

    /// Capability flags read by the UI.
    fn capabilities(&self) -> CapabilitySet;

    /// Whether every required forge capability is present.
    fn supports(&self, required: &[ForgeCapability]) -> bool {
        self.capabilities().missing_forge(required).is_empty()
    }

    /// Login of the authenticated account, for "waiting on you" filtering.
    async fn current_user(&self) -> Result<String>;

    /// List pull/merge requests for a remote repository.
    async fn list_pull_requests(
        &self,
        repo: &Remote,
        filter: PullRequestFilter,
    ) -> Result<Vec<PullRequest>>;

    /// Fetch one PR/MR with its normalized diff, comments and checks.
    async fn pull_request(&self, repo: &Remote, number: u64) -> Result<PullRequest>;

    /// Fetch review comments; requires `ForgeCapability::InlineComments`.
    async fn comments(&self, repo: &Remote, number: u64) -> Result<Vec<Comment>>;

    /// Post an inline or top-level comment; requires `InlineComments`.
    async fn post_comment(
        &self,
        repo: &Remote,
        number: u64,
        comment: &NewComment,
    ) -> Result<Comment>;

    /// Submit a review decision; requires `Approvals` for `ReviewEvent::Approve`
    /// or `RequestChanges` for `ReviewEvent::RequestChanges`.
    async fn submit_review(
        &self,
        repo: &Remote,
        number: u64,
        event: ReviewEvent,
        body: Option<&str>,
    ) -> Result<()>;

    /// Fetch CI status / check runs; requires `ForgeCapability::CiStatus`.
    async fn check_runs(&self, repo: &Remote, number: u64) -> Result<Vec<CheckRun>>;

    /// Fetch logs for one check run; requires `ForgeCapability::CiLogs`.
    async fn check_logs(&self, repo: &Remote, number: u64, check_id: &str) -> Result<String>;
}

/// Compile-time assertion that both traits remain object-safe.
#[cfg(test)]
const _: Option<(&dyn VcsBackend, &dyn ForgeProvider)> = None;

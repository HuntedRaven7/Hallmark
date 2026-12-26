//! `VcsBackend` implementation for `GitBackend`, plus first-class APIs for status,
//! watching, cloning and index operations used by `hallmark-app` and `hallmark-cli`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

use async_trait::async_trait;
use hallmark_core::{
    Bookmark, Branch, CapabilitySet, Change, ChangeId, ChangeKind, ChangeStatus, CommitId,
    Conflict, ConflictResolution, CoreError, Diff, HunkSelection, Operation, OperationId, RefName,
    Repo, RepoId, Result, VcsBackend, VcsCapability, Worktree,
};

use crate::detect::{detect_git, git_capabilities, require_git_capability};
use crate::error::Result as GitResult;
use crate::paths::slash_string;
use crate::process::{CancelToken, CommandSpec, ProcessPool, ProcessPoolConfig};
use crate::repos::{CloneOptions, CloneProgress, RecentRepo, RepoMatch, RepoRegistry};
use crate::staging::{DiscardApproval, Staging, UndoKind, UndoSnapshot};
use crate::status::Status;
use crate::watch::{RepoWatcher, WatchConfig};

/// Configuration for constructing a [`GitBackend`].
#[derive(Clone, Debug)]
pub struct GitBackendConfig {
    pub pool: ProcessPoolConfig,
    pub recent_file: Option<PathBuf>,
    pub recent_limit: usize,
    pub watch: WatchConfig,
}

impl Default for GitBackendConfig {
    fn default() -> Self {
        Self {
            pool: ProcessPoolConfig::default(),
            recent_file: None,
            recent_limit: crate::repos::DEFAULT_RECENT_LIMIT,
            watch: WatchConfig::default(),
        }
    }
}

/// The Git backend: `gix` reads + bounded `git` CLI writes.
#[derive(Clone, Debug)]
pub struct GitBackend {
    pool: Arc<ProcessPool>,
    registry: Arc<RepoRegistry>,
    staging: Staging,
}

impl Default for GitBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl GitBackend {
    /// Construct a backend with default bounded pool and in-memory recent list.
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(GitBackendConfig::default())
    }

    /// Construct a backend with custom process pool, recent-store and watcher settings.
    #[must_use]
    pub fn with_config(config: GitBackendConfig) -> Self {
        let pool = Arc::new(ProcessPool::new(config.pool));
        Self::with_pool_and_options(pool, config.recent_file, config.recent_limit, config.watch)
    }

    /// Construct a backend sharing an existing process pool.
    #[must_use]
    pub fn with_pool(pool: Arc<ProcessPool>) -> Self {
        Self::with_pool_and_options(
            pool,
            None,
            crate::repos::DEFAULT_RECENT_LIMIT,
            WatchConfig::default(),
        )
    }

    fn with_pool_and_options(
        pool: Arc<ProcessPool>,
        recent_file: Option<PathBuf>,
        recent_limit: usize,
        watch: WatchConfig,
    ) -> Self {
        let registry = Arc::new(RepoRegistry::with_options(
            Arc::clone(&pool),
            recent_file,
            recent_limit,
            watch,
        ));
        Self {
            staging: Staging::new(Arc::clone(&pool)),
            pool,
            registry,
        }
    }

    /// Bounded process pool used for all Git writes.
    #[must_use]
    pub fn pool(&self) -> &Arc<ProcessPool> {
        &self.pool
    }

    /// Repository registry (open, clone, recent, quick switcher, worktrees).
    #[must_use]
    pub fn registry(&self) -> &Arc<RepoRegistry> {
        &self.registry
    }

    /// Whole-file staging and undo snapshots.
    #[must_use]
    pub fn staging(&self) -> &Staging {
        &self.staging
    }

    /// Recent repositories, most recently opened first.
    #[must_use]
    pub fn recent_repos(&self) -> Vec<RecentRepo> {
        self.registry.recent()
    }

    /// Ranked quick-switcher results for `query`.
    #[must_use]
    pub fn quick_switcher(&self, query: &str) -> Vec<RepoMatch> {
        self.registry.quick_switcher(query)
    }

    /// Switch the active repository.
    pub fn switch(&self, id: &RepoId) -> GitResult<Repo> {
        self.registry.switch(id)
    }

    /// Clone a repository with progress updates and cancellation.
    pub async fn clone(
        &self,
        url: &str,
        dest: &Path,
        options: CloneOptions,
        progress: Option<mpsc::Sender<CloneProgress>>,
        cancel: CancelToken,
    ) -> GitResult<Repo> {
        self.registry
            .clone_with_progress(url, dest, options, progress, cancel)
            .await
    }

    /// Compute fast `gix` status for a registered repository.
    pub async fn status(&self, repo: &RepoId) -> GitResult<Status> {
        let (root, _) = self.repo_paths(repo)?;
        crate::status::status_at(&root)
    }

    /// Compute fast `gix` status for an arbitrary path without registering it.
    pub async fn status_at(&self, path: &Path) -> GitResult<Status> {
        crate::status::status_at(path)
    }

    /// Start or reuse the debounced filesystem watcher for a registered repository.
    pub fn watcher(&self, repo: &RepoId) -> GitResult<Arc<RepoWatcher>> {
        self.registry.watcher(repo)
    }

    /// Stage one whole file.
    pub async fn stage_file(&self, repo: &RepoId, path: &str) -> GitResult<()> {
        let (root, _) = self.repo_paths(repo)?;
        self.staging.stage_file(&root, path).await
    }

    /// Unstage one whole file.
    pub async fn unstage_file(&self, repo: &RepoId, path: &str) -> GitResult<()> {
        let (root, _) = self.repo_paths(repo)?;
        self.staging.unstage_file(&root, path).await
    }

    /// Stage all working-tree changes.
    pub async fn stage_all(&self, repo: &RepoId) -> GitResult<()> {
        let (root, _) = self.repo_paths(repo)?;
        self.staging.stage_all(&root).await
    }

    /// Discard all changes to a file, requiring explicit confirmation and creating
    /// a recoverable undo snapshot first.
    pub async fn discard_file(
        &self,
        repo: &RepoId,
        path: &str,
        approval: DiscardApproval,
    ) -> GitResult<UndoSnapshot> {
        let (root, git_dir) = self.repo_paths(repo)?;
        self.staging
            .discard_file(repo, &root, &git_dir, path, approval)
            .await
    }

    /// Undo the latest (or a specific) discard snapshot.
    pub async fn undo_discard(
        &self,
        repo: &RepoId,
        op: Option<&OperationId>,
    ) -> GitResult<UndoSnapshot> {
        let (root, git_dir) = self.repo_paths(repo)?;
        self.staging.undo(&root, &git_dir, op).await
    }

    /// Capture an exact index and working-tree snapshot before a lane apply/unapply (#124).
    pub async fn snapshot_paths(
        &self,
        repo: &RepoId,
        kind: UndoKind,
        description: Option<String>,
        affected: &[String],
    ) -> GitResult<UndoSnapshot> {
        let (root, git_dir) = self.repo_paths(repo)?;
        self.staging
            .snapshot_paths(repo, &root, &git_dir, kind, description, affected)
            .await
    }

    /// Restore a saved snapshot's exact bytes without consuming its Operations Timeline entry.
    pub async fn restore_lane_snapshot(
        &self,
        repo: &RepoId,
        op: &OperationId,
    ) -> GitResult<UndoSnapshot> {
        let (root, git_dir) = self.repo_paths(repo)?;
        let raw = op.0.strip_prefix("hallmark-undo:").unwrap_or(&op.0);
        let target = self
            .staging
            .snapshots(&git_dir)
            .into_iter()
            .find(|snapshot| snapshot.id == raw)
            .ok_or_else(|| crate::error::GitError::SnapshotNotFound(op.0.clone()))?;
        self.staging.restore_exact(&root, &git_dir, &target).await
    }

    /// Resolve the working-tree root and git dir of a registered repository.
    pub fn repo_paths(&self, repo: &RepoId) -> GitResult<(PathBuf, PathBuf)> {
        let managed = self
            .registry
            .managed(repo)
            .ok_or_else(|| CoreError::NotFound {
                kind: "repository",
                id: repo.0.clone(),
            })?;
        let root = PathBuf::from(&managed.repo.root);
        let git_dir = managed
            .detection
            .git_dir
            .clone()
            .unwrap_or_else(|| root.join(".git"));
        Ok((root, git_dir))
    }
}

#[async_trait]
impl VcsBackend for GitBackend {
    fn name(&self) -> &'static str {
        "git"
    }

    fn capabilities(&self) -> CapabilitySet {
        git_capabilities()
    }

    async fn detect(&self, path: &Path) -> Result<Option<Repo>> {
        if detect_git(path)?.is_none() {
            return Ok(None);
        }
        self.registry
            .repo_from_path(path)
            .await
            .map_err(CoreError::from)
    }

    async fn open(&self, path: &Path) -> Result<Repo> {
        self.registry.open(path).await.map_err(CoreError::from)
    }

    async fn init(&self, path: &Path) -> Result<Repo> {
        self.registry.init(path).await.map_err(CoreError::from)
    }

    async fn refresh(&self, repo: &RepoId) -> Result<Repo> {
        let root = self
            .registry
            .get(repo)
            .ok_or_else(|| CoreError::NotFound {
                kind: "repository",
                id: repo.0.clone(),
            })?
            .root;
        self.registry
            .open(Path::new(&root))
            .await
            .map_err(CoreError::from)
    }

    async fn worktrees(&self, repo: &RepoId) -> Result<Vec<Worktree>> {
        self.registry.worktrees(repo).await.map_err(CoreError::from)
    }

    async fn change(&self, _repo: &RepoId, _id: &ChangeId) -> Result<Change> {
        Err(CoreError::Backend(
            "commit and working-copy change resolution will land with the Changes view (#18/#21)"
                .to_owned(),
        ))
    }

    async fn diff(&self, _repo: &RepoId, _id: &ChangeId) -> Result<Diff> {
        Err(CoreError::Backend(
            "diff computation will land with the Changes view (#18)".to_owned(),
        ))
    }

    async fn branches(&self, _repo: &RepoId) -> Result<Vec<Branch>> {
        Err(CoreError::Backend(
            "branch listing will land with branch management (#19)".to_owned(),
        ))
    }

    async fn bookmarks(&self, _repo: &RepoId) -> Result<Vec<Bookmark>> {
        require_git_capability(VcsCapability::Bookmarks).map_err(CoreError::from)?;
        Ok(Vec::new())
    }

    async fn operations(&self, repo: &RepoId, limit: usize) -> Result<Vec<Operation>> {
        let (root, git_dir) = self.repo_paths(repo)?;
        crate::undo::UndoManager::new(Arc::clone(&self.pool))
            .history(&root, &git_dir, repo, limit)
            .await
            .map_err(CoreError::from)
    }

    async fn conflicts(&self, repo: &RepoId, id: &ChangeId) -> Result<Vec<Conflict>> {
        let session = self.conflict_session(repo).await.map_err(CoreError::from)?;
        let mut views = session.conflicts;
        let (root, _) = self.repo_paths(repo)?;
        let resolver = crate::conflict_resolve::ConflictResolver::new(Arc::clone(&self.pool));
        for view in resolver
            .marker_conflicts(&root, Some(&id.0))
            .await
            .map_err(CoreError::from)?
        {
            if !views.iter().any(|v| v.path == view.path) {
                views.push(view);
            }
        }
        Ok(views.into_iter().map(|c| c.to_core()).collect())
    }

    async fn stage_hunks(&self, repo: &RepoId, hunks: &[HunkSelection]) -> Result<()> {
        require_git_capability(VcsCapability::PartialStaging).map_err(CoreError::from)?;
        let (root, _) = self.repo_paths(repo)?;
        crate::partial_stage::stage_selections(&root, self.pool(), hunks)
            .await
            .map_err(CoreError::from)
    }

    async fn unstage_hunks(&self, repo: &RepoId, hunks: &[HunkSelection]) -> Result<()> {
        require_git_capability(VcsCapability::PartialStaging).map_err(CoreError::from)?;
        let (root, _) = self.repo_paths(repo)?;
        crate::partial_stage::unstage_selections(&root, self.pool(), hunks)
            .await
            .map_err(CoreError::from)
    }

    async fn commit(&self, repo: &RepoId, message: &str) -> Result<Change> {
        require_git_capability(VcsCapability::StagingIndex).map_err(CoreError::from)?;
        let (root, _) = self.repo_paths(repo).map_err(CoreError::from)?;
        let out = self
            .pool
            .submit(CommandSpec::git(
                ["commit", "-q", "-m", message],
                root.as_path(),
            )?)?
            .await
            .map_err(CoreError::from)?;
        let _ = out;
        let meta = self
            .pool
            .submit(CommandSpec::git(
                ["log", "-1", "--format=%H%n%P%n%an%n%ae%n%ct%n%s%n%B"],
                root.as_path(),
            )?)?
            .await
            .map_err(CoreError::from)?;
        let lines: Vec<String> = meta.stdout_utf8().lines().map(str::to_owned).collect();
        let oid = lines.first().cloned().unwrap_or_default();
        let parents = lines
            .get(1)
            .map(|s| {
                s.split_whitespace()
                    .map(|p| CommitId(p.to_owned()))
                    .collect()
            })
            .unwrap_or_default();
        let title = lines.get(5).cloned().unwrap_or_else(|| message.to_owned());
        let description = lines.get(6).cloned().unwrap_or_else(|| message.to_owned());
        let timestamp = lines.get(4).and_then(|s| s.parse::<i64>().ok());
        let author = match (lines.get(2), lines.get(3)) {
            (Some(name), Some(email)) => Some(hallmark_core::Author {
                name: name.clone(),
                email: email.clone(),
            }),
            _ => None,
        };
        Ok(Change {
            id: ChangeId(oid.clone()),
            commit_id: Some(CommitId(oid)),
            parents,
            kind: ChangeKind::Commit,
            status: ChangeStatus::Clean,
            title,
            description,
            author,
            timestamp,
            bookmarks: Vec::new(),
            branches: Vec::new(),
            diff: Diff::default(),
            is_working_copy: false,
            has_conflicts: false,
        })
    }

    async fn undo(&self, repo: &RepoId, op: Option<&OperationId>) -> Result<Operation> {
        let outcome = self
            .undo_operation(repo, op)
            .await
            .map_err(CoreError::from)?;
        Ok(outcome.entry.to_operation())
    }

    async fn resolve_conflict(
        &self,
        repo: &RepoId,
        conflict: &Conflict,
        resolution: ConflictResolution,
    ) -> Result<()> {
        self.resolve_conflict_view(repo, &conflict.path, resolution)
            .await
            .map_err(CoreError::from)?;
        Ok(())
    }

    async fn push(&self, repo: &RepoId, target: &RefName, remote: &str) -> Result<()> {
        require_git_capability(VcsCapability::Push).map_err(CoreError::from)?;
        crate::detect::safe_name(remote)?;
        let (root, _) = self.repo_paths(repo).map_err(CoreError::from)?;
        self.pool
            .submit(CommandSpec::git(
                ["push", remote, &target.0],
                root.as_path(),
            )?)?
            .await
            .map_err(CoreError::from)?;
        Ok(())
    }

    async fn fetch(&self, repo: &RepoId, remote: &str) -> Result<()> {
        require_git_capability(VcsCapability::Fetch).map_err(CoreError::from)?;
        crate::detect::safe_name(remote)?;
        let (root, _) = self.repo_paths(repo).map_err(CoreError::from)?;
        self.pool
            .submit(CommandSpec::git(["fetch", remote], root.as_path())?)?
            .await
            .map_err(CoreError::from)?;
        Ok(())
    }
}

/// Slash-separated root path for diagnostics.
pub fn root_label(repo: &Repo) -> String {
    slash_string(Path::new(&repo.root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_advertises_git_capabilities() {
        let backend = GitBackend::new();
        assert_eq!(backend.name(), "git");
        assert!(backend.supports(&[VcsCapability::StagingIndex, VcsCapability::Worktrees]));
        assert!(!backend.supports(&[VcsCapability::Bookmarks]));
    }

    #[test]
    fn dynamic_dispatch_through_trait_object() {
        let backend: &dyn VcsBackend = &GitBackend::new();
        assert_eq!(backend.name(), "git");
    }
}

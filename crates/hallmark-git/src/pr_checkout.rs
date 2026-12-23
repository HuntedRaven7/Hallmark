//! One-click PR checkout into a linked worktree (#44).
//!
//! Reviewing a pull request must never disturb the main working tree, even when it has
//! uncommitted edits. [`PrCheckoutManager`] fetches the PR head into a dedicated ref,
//! creates a linked worktree with its own local branch, and records the upstream/push
//! target according to whether the user has maintainer edit permission on the PR head.
//!
//! Supported head sources:
//! - GitHub-style `refs/pull/<n>/head` on the base remote;
//! - a branch on the base remote (same-repo PRs, and local bare-remote fixtures);
//! - a fork branch fetched directly by URL (no remote configuration changes unless the
//!   user is allowed to push to the fork).
//!
//! All mutations run through [`ProcessPool`]. Before and after every operation the main
//! worktree's `HEAD` and `git status --porcelain` are checked; a checkout or cleanup that
//! changed either is rejected.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use hallmark_core::{CommitId, CoreError, RefName, RepoId, Worktree, WorktreeId, WorktreeStatus};
use serde::{Deserialize, Serialize};

use crate::backend::GitBackend;
use crate::error::{GitError, Result};
use crate::paths::{canonical, repo_key, slash_string};
use crate::process::{CommandOutput, CommandSpec, ProcessPool};
use crate::repos::parse_worktree_list;

/// Prefix of GitHub's per-PR head refs.
pub const PR_REF_PREFIX: &str = "refs/pull/";

/// Where to fetch a PR head from and how to address it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PrHeadSource {
    /// `refs/pull/<number>/head` on the base remote.
    PullRef { number: u64 },
    /// A branch on the base remote (same-repo PR or fallback ref).
    RemoteBranch { branch: String },
    /// A branch in a fork repository, fetched by URL.
    Fork { url: String, branch: String },
}

impl PrHeadSource {
    /// GitHub-style `refs/pull/<n>/head`.
    #[must_use]
    pub fn pull_ref(number: u64) -> Self {
        Self::PullRef { number }
    }

    /// A named branch on the base remote.
    #[must_use]
    pub fn remote_branch(branch: impl Into<String>) -> Self {
        Self::RemoteBranch {
            branch: branch.into(),
        }
    }

    /// A named branch in a fork repository.
    #[must_use]
    pub fn fork(url: impl Into<String>, branch: impl Into<String>) -> Self {
        Self::Fork {
            url: url.into(),
            branch: branch.into(),
        }
    }

    /// Git refspec destination used to keep the fetched head out of the main worktree.
    #[must_use]
    pub fn fetch_destination(&self, remote: &str, number: u64) -> String {
        format!("+{}:refs/remotes/{remote}/pr/{number}", self.fetch_source())
    }

    /// Source ref passed to `git fetch`.
    #[must_use]
    pub fn fetch_source(&self) -> String {
        match self {
            Self::PullRef { number } => format!("{PR_REF_PREFIX}{number}/head"),
            Self::RemoteBranch { branch } | Self::Fork { branch, .. } => {
                format!("refs/heads/{branch}")
            }
        }
    }

    /// Repository URL or remote name to fetch from.
    #[must_use]
    pub fn fetch_from<'a>(&'a self, remote: &'a str) -> &'a str {
        match self {
            Self::Fork { url, .. } => url,
            _ => remote,
        }
    }

    /// Branch that receives pushes when maintainer edit permission is available.
    #[must_use]
    pub fn editable_branch(&self) -> Option<&str> {
        match self {
            Self::PullRef { .. } => None,
            Self::RemoteBranch { branch } | Self::Fork { branch, .. } => Some(branch.as_str()),
        }
    }
}

/// Description of one PR checkout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrCheckoutSpec {
    /// PR number, used for the default branch name (`pr/<number>`) and fetched ref.
    pub number: u64,
    /// Worktree directory, absolute or relative to the repository root.
    pub worktree_path: PathBuf,
    /// Local branch to create in the new worktree.
    pub branch: String,
    /// Name of the base repository remote (`origin` by default).
    pub remote: String,
    /// Where the PR head should be fetched from.
    pub head: PrHeadSource,
    /// Whether the user has permission to push to the PR's head branch.
    pub editable: bool,
}

impl PrCheckoutSpec {
    /// Default checkout spec for PR `number` using `refs/pull/<n>/head` and branch `pr/<n>`.
    #[must_use]
    pub fn new(number: u64, worktree_path: impl Into<PathBuf>) -> Self {
        Self {
            number,
            worktree_path: worktree_path.into(),
            branch: format!("pr/{number}"),
            remote: "origin".to_owned(),
            head: PrHeadSource::pull_ref(number),
            editable: false,
        }
    }

    /// Override the local branch name.
    #[must_use]
    pub fn branch(mut self, branch: impl Into<String>) -> Self {
        self.branch = branch.into();
        self
    }

    /// Override the base remote name.
    #[must_use]
    pub fn remote(mut self, remote: impl Into<String>) -> Self {
        self.remote = remote.into();
        self
    }

    /// Override the PR head source.
    #[must_use]
    pub fn head(mut self, head: PrHeadSource) -> Self {
        self.head = head;
        self
    }

    /// Grant maintainer edit permission (enables upstream tracking of the PR head branch).
    #[must_use]
    pub fn editable(mut self, editable: bool) -> Self {
        self.editable = editable;
        self
    }
}

/// How the created local branch is connected to the PR head.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PrCheckoutTracking {
    /// No upstream is set; the branch is local-only so `git push` cannot hit the PR head.
    LocalOnly,
    /// The branch tracks a remote branch so `git push` updates the PR head directly.
    Upstream { remote: String, branch: String },
}

/// Result of a successful one-click PR checkout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrCheckout {
    pub number: u64,
    pub branch: String,
    /// Linked worktree created by this checkout.
    pub worktree: Worktree,
    pub head: CommitId,
    /// Ref holding the fetched PR head (e.g. `refs/remotes/origin/pr/7`).
    pub fetched_ref: RefName,
    pub tracking: PrCheckoutTracking,
    /// Whether the user may push edits to the PR head.
    pub editable: bool,
    /// Remote added solely for this checkout, to be removed on cleanup.
    pub added_remote: Option<String>,
    /// Main working tree root (never modified by checkout or cleanup).
    pub main_root: PathBuf,
}

impl PrCheckout {
    /// Upstream ref name, when the local branch tracks the PR head.
    #[must_use]
    pub fn upstream(&self) -> Option<RefName> {
        match &self.tracking {
            PrCheckoutTracking::LocalOnly => None,
            PrCheckoutTracking::Upstream { remote, branch } => {
                Some(RefName(format!("refs/remotes/{remote}/{branch}")))
            }
        }
    }
}

/// Snapshot of the main working tree used to prove checkouts never disturb it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct MainTreeSnapshot {
    root: PathBuf,
    head: String,
    status: String,
}

/// Create and remove PR review worktrees via the bounded `git` process pool.
#[derive(Clone, Debug)]
pub struct PrCheckoutManager {
    pool: Arc<ProcessPool>,
}

impl PrCheckoutManager {
    /// Construct a checkout manager sharing `pool`.
    #[must_use]
    pub fn new(pool: Arc<ProcessPool>) -> Self {
        Self { pool }
    }

    /// Fetch PR `spec` and create a linked worktree with its own local branch.
    ///
    /// Returns [`GitError::Backend`] when the resolved path would overlap the main tree,
    /// when the branch is already checked out elsewhere, or if the main tree changed.
    pub async fn checkout(&self, root: &Path, spec: &PrCheckoutSpec) -> Result<PrCheckout> {
        validate_branch_name(&spec.branch)?;
        if spec.remote.is_empty() || spec.remote.starts_with('-') {
            return Err(GitError::backend("invalid remote name for PR checkout"));
        }
        match &spec.head {
            PrHeadSource::Fork { url, branch } => {
                if url.is_empty() || branch.is_empty() {
                    return Err(GitError::backend(
                        "fork PR checkout needs a fork URL and branch name",
                    ));
                }
            }
            PrHeadSource::RemoteBranch { branch } if branch.is_empty() => {
                return Err(GitError::backend("PR head branch name is empty"));
            }
            _ => {}
        }

        let before = self.main_snapshot(root).await?;
        let worktree_path = resolve_worktree_path(&before.root, &spec.worktree_path)?;
        let worktrees = self.worktree_records(&before.root).await?;

        if worktrees
            .iter()
            .any(|(path, _)| same_path(path, &worktree_path))
        {
            return Err(GitError::backend(format!(
                "worktree already exists at {}",
                worktree_path.display()
            )));
        }
        let branch_ref = format!("refs/heads/{}", spec.branch);
        if worktrees
            .iter()
            .any(|(_, head)| head.as_deref() == Some(branch_ref.as_str()))
        {
            return Err(GitError::backend(format!(
                "branch {} is already checked out in another worktree",
                spec.branch
            )));
        }
        if self.ref_exists(&before.root, &branch_ref).await? {
            return Err(GitError::backend(format!(
                "local branch {} already exists",
                spec.branch
            )));
        }

        let fetched_ref = format!("refs/remotes/{}/pr/{}", spec.remote, spec.number);
        self.fetch_head(&before.root, spec).await?;
        let head = self.rev_parse(&before.root, &fetched_ref).await?;

        let (tracking, added_remote) = if spec.editable {
            self.editable_tracking(&before.root, spec, &head).await?
        } else {
            (PrCheckoutTracking::LocalOnly, None)
        };

        let add_result = self
            .pool
            .git(
                [
                    "worktree",
                    "add",
                    "--no-track",
                    "-b",
                    spec.branch.as_str(),
                    &slash_string(&worktree_path),
                    &head,
                ],
                &before.root,
            )
            .await;
        if let Err(err) = add_result {
            if let Some(remote) = &added_remote {
                self.remove_remote(&before.root, Some(remote)).await?;
            }
            return Err(err);
        }

        if let PrCheckoutTracking::Upstream {
            remote,
            branch: upstream_branch,
        } = &tracking
        {
            let upstream = format!("refs/remotes/{remote}/{upstream_branch}");
            let result = self
                .pool
                .git(
                    [
                        "branch",
                        &format!("--set-upstream-to={upstream}"),
                        &spec.branch,
                    ],
                    &before.root,
                )
                .await;
            if let Err(err) = result {
                let _ = self
                    .pool
                    .git(
                        [
                            "worktree",
                            "remove",
                            "--force",
                            &slash_string(&worktree_path),
                        ],
                        &before.root,
                    )
                    .await;
                if let Some(remote) = &added_remote {
                    self.remove_remote(&before.root, Some(remote)).await?;
                }
                return Err(err);
            }
        }

        let records = self.worktree_records(&before.root).await?;
        let (_, worktree_head) = records
            .iter()
            .find(|(path, _)| same_path(path, &worktree_path))
            .cloned()
            .ok_or_else(|| GitError::backend("git did not register the new worktree"))?;
        let worktree = Worktree {
            id: WorktreeId(repo_key(&worktree_path)),
            path: slash_string(&worktree_path),
            head: worktree_head.map(RefName),
            working_copy: None,
            status: WorktreeStatus::Active,
            is_main: false,
        };

        let checkout = PrCheckout {
            number: spec.number,
            branch: spec.branch.clone(),
            worktree,
            head: CommitId(head),
            fetched_ref: RefName(fetched_ref),
            tracking,
            editable: spec.editable,
            added_remote,
            main_root: before.root.clone(),
        };
        self.assert_unchanged(&before).await?;
        Ok(checkout)
    }

    /// Remove a PR checkout's linked worktree and local branch without touching the main tree.
    ///
    /// Refuses to remove the main working tree even if a malformed [`PrCheckout`] points at it,
    /// and matches worktree paths canonically so macOS symlinks and Windows casing do not
    /// prevent cleanup.
    pub async fn cleanup(&self, root: &Path, checkout: &PrCheckout) -> Result<()> {
        let before = self.main_snapshot(root).await?;
        let target = resolve_worktree_path(&before.root, Path::new(&checkout.worktree.path))?;
        if same_path(&target, &before.root) {
            return Err(GitError::backend(
                "refusing to clean up the main working tree",
            ));
        }

        let records = self.worktree_records(&before.root).await?;
        let branch_ref = format!("refs/heads/{}", checkout.branch);
        let registered = records
            .iter()
            .find(|(path, _)| same_path(path, &target))
            .map(|(path, head)| (path.clone(), head.clone()));
        if let Some((registered_path, head)) = registered
            && (head.as_deref() == Some(branch_ref.as_str())
                || !same_path(&registered_path, &before.root))
        {
            // Remove the linked worktree using the path git itself reported, which
            // avoids symlink/casing mismatches on macOS and Windows.
            self.pool
                .git(
                    [
                        "worktree",
                        "remove",
                        "--force",
                        &slash_string(&registered_path),
                    ],
                    &before.root,
                )
                .await?;
        }

        if self.ref_exists(&before.root, &branch_ref).await? {
            self.pool
                .git(["branch", "-D", &checkout.branch], &before.root)
                .await?;
        }
        if let Some(remote) = &checkout.added_remote {
            self.remove_remote(&before.root, Some(remote)).await?;
        }
        let _ = self.pool.git(["worktree", "prune"], &before.root).await;
        self.assert_unchanged(&before).await
    }

    /// Remove a worktree and branch by PR number and path, if a matching checkout exists.
    pub async fn cleanup_by_path(&self, root: &Path, worktree_path: &Path) -> Result<()> {
        let before = self.main_snapshot(root).await?;
        let target = resolve_worktree_path(&before.root, worktree_path)?;
        if target == before.root || target.starts_with(&before.root) {
            return Err(GitError::backend(
                "refusing to clean up the main working tree",
            ));
        }
        let records = self.worktree_records(&before.root).await?;
        let Some((registered_path, head)) = records
            .iter()
            .find(|(path, _)| same_path(path, &target))
            .cloned()
        else {
            return Err(GitError::backend(format!(
                "no registered worktree at {}",
                target.display()
            )));
        };
        let branch = head
            .as_deref()
            .and_then(|r| r.strip_prefix("refs/heads/"))
            .map(str::to_owned);
        self.pool
            .git(
                [
                    "worktree",
                    "remove",
                    "--force",
                    &slash_string(&registered_path),
                ],
                &before.root,
            )
            .await?;
        if let Some(branch) = branch
            && self
                .ref_exists(&before.root, &format!("refs/heads/{branch}"))
                .await?
        {
            self.pool
                .git(["branch", "-D", &branch], &before.root)
                .await?;
        }
        self.assert_unchanged(&before).await
    }

    /// List `(path, branch)` for every registered worktree of `root`.
    pub async fn worktrees(&self, root: &Path) -> Result<Vec<(PathBuf, Option<String>)>> {
        let before = self.main_snapshot(root).await?;
        self.worktree_records(&before.root).await
    }

    async fn main_snapshot(&self, root: &Path) -> Result<MainTreeSnapshot> {
        let main_root_bytes = self
            .pool
            .git(["rev-parse", "--show-toplevel"], root)
            .await?
            .stdout;
        let main_root = PathBuf::from(String::from_utf8_lossy(&main_root_bytes).trim());
        let main_root = canonical(&main_root);
        let head = self.rev_parse(&main_root, "HEAD").await?;
        let status = self
            .pool
            .git(["status", "--porcelain", "-uall"], &main_root)
            .await?
            .stdout_utf8();
        Ok(MainTreeSnapshot {
            root: main_root,
            head,
            status,
        })
    }

    async fn assert_unchanged(&self, before: &MainTreeSnapshot) -> Result<()> {
        let after = self.main_snapshot(&before.root).await?;
        if after.head != before.head || after.status != before.status {
            return Err(GitError::backend(
                "PR checkout modified the main working tree; refusing to continue",
            ));
        }
        Ok(())
    }

    async fn worktree_records(&self, root: &Path) -> Result<Vec<(PathBuf, Option<String>)>> {
        let out = self
            .pool
            .git(["worktree", "list", "--porcelain"], root)
            .await?;
        let git_dir = PathBuf::from(
            self.pool
                .git(["rev-parse", "--absolute-git-dir"], root)
                .await?
                .stdout_trimmed(),
        );
        Ok(parse_worktree_list(&out, &git_dir)
            .into_iter()
            .map(|w| (PathBuf::from(w.path), w.head.map(|r| r.0)))
            .collect())
    }

    async fn ref_exists(&self, root: &Path, ref_name: &str) -> Result<bool> {
        Ok(self
            .try_git(root, ["show-ref", "--verify", "--quiet", ref_name])
            .await?
            .is_some())
    }

    async fn rev_parse(&self, root: &Path, rev: &str) -> Result<String> {
        Ok(self
            .pool
            .git(["rev-parse", "--verify", rev], root)
            .await?
            .stdout_trimmed())
    }

    async fn try_git<I, S>(&self, root: &Path, args: I) -> Result<Option<CommandOutput>>
    where
        I: IntoIterator<Item = S>,
        I::Item: Into<std::ffi::OsString>,
    {
        let spec = CommandSpec::git(args, root.to_path_buf())?;
        let result = self.pool.submit(spec)?.await;
        match result {
            Ok(out) => Ok(Some(out)),
            Err(GitError::CommandFailed { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    async fn fetch_head(&self, root: &Path, spec: &PrCheckoutSpec) -> Result<()> {
        let spec_args = [
            "fetch".to_owned(),
            "--no-tags".to_owned(),
            "--quiet".to_owned(),
            spec.head.fetch_from(&spec.remote).to_owned(),
            spec.head.fetch_destination(&spec.remote, spec.number),
        ];
        self.pool.git(spec_args, root).await?;
        Ok(())
    }

    async fn editable_tracking(
        &self,
        root: &Path,
        spec: &PrCheckoutSpec,
        head: &str,
    ) -> Result<(PrCheckoutTracking, Option<String>)> {
        let Some(branch) = spec.head.editable_branch() else {
            // `refs/pull/<n>/head` is read-only: without an explicit source branch the
            // local review branch stays local-only even with maintainer edit permission.
            return Ok((PrCheckoutTracking::LocalOnly, None));
        };
        match &spec.head {
            PrHeadSource::Fork { url, .. } => {
                let remote = format!("hallmark-pr-{}", spec.number);
                self.add_remote(root, &remote, url).await?;
                let upstream = format!("refs/remotes/{remote}/{branch}");
                if let Err(err) = self
                    .pool
                    .git(
                        [
                            "fetch",
                            "--no-tags",
                            "--quiet",
                            &remote,
                            &format!("+refs/heads/{branch}:{upstream}"),
                        ],
                        root,
                    )
                    .await
                {
                    self.remove_remote(root, Some(&remote)).await?;
                    return Err(err);
                }
                let added_remote = remote.clone();
                Ok((
                    PrCheckoutTracking::Upstream {
                        remote,
                        branch: branch.to_owned(),
                    },
                    Some(added_remote),
                ))
            }
            _ => {
                let upstream = format!("refs/remotes/{}/{branch}", spec.remote);
                if !self.ref_exists(root, &upstream).await? {
                    // Maintainers can edit same-repo PR heads; fetch the branch so an
                    // upstream can be attached for `git push`.
                    self.pool
                        .git(
                            [
                                "fetch",
                                "--no-tags",
                                "--quiet",
                                &spec.remote,
                                &format!("+refs/heads/{branch}:{upstream}"),
                            ],
                            root,
                        )
                        .await?;
                }
                if self.rev_parse(root, &upstream).await.ok().as_deref() != Some(head) {
                    return Err(GitError::backend(format!(
                        "PR head {head} does not match editable branch {upstream}"
                    )));
                }
                Ok((
                    PrCheckoutTracking::Upstream {
                        remote: spec.remote.clone(),
                        branch: branch.to_owned(),
                    },
                    None,
                ))
            }
        }
    }

    async fn add_remote(&self, root: &Path, name: &str, url: &str) -> Result<()> {
        self.pool
            .git(["remote", "add", "--", name, url], root)
            .await?;
        Ok(())
    }

    async fn remove_remote(&self, root: &Path, name: Option<&str>) -> Result<()> {
        if let Some(name) = name {
            let _ = self.pool.git(["remote", "remove", name], root).await;
        }
        Ok(())
    }
}

impl GitBackend {
    /// Checkout PR `spec` into a linked worktree of registered repository `repo`.
    pub async fn checkout_pr(&self, repo: &RepoId, spec: &PrCheckoutSpec) -> Result<PrCheckout> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        PrCheckoutManager::new(Arc::clone(self.pool()))
            .checkout(&root, spec)
            .await
    }

    /// Clean up a PR checkout previously created for registered repository `repo`.
    pub async fn cleanup_pr_checkout(&self, repo: &RepoId, checkout: &PrCheckout) -> Result<()> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        PrCheckoutManager::new(Arc::clone(self.pool()))
            .cleanup(&root, checkout)
            .await
    }

    /// Access the PR worktree checkout manager sharing this backend's process pool.
    #[must_use]
    pub fn pr_checkouts(&self) -> PrCheckoutManager {
        PrCheckoutManager::new(Arc::clone(self.pool()))
    }
}

/// Validate a local branch name without accepting path traversal or git-ref metacharacters.
pub fn validate_branch_name(name: &str) -> Result<()> {
    let invalid = name.is_empty()
        || name.starts_with('-')
        || name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name.ends_with(".lock")
        || name.contains("..")
        || name.contains("@{")
        || name.contains("//")
        || name.contains('\\')
        || name.contains('\0')
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '['));
    if invalid
        || name
            .split('/')
            .any(|part| part.is_empty() || part.starts_with('.') || part.ends_with(".lock"))
    {
        return Err(GitError::backend(format!(
            "invalid local branch name for PR checkout: {name}"
        )));
    }
    Ok(())
}

/// Resolve `target` (relative to `main_root`) and reject paths overlapping the main tree.
///
/// `..` segments are resolved lexically so a sibling path such as `../pr-7` is accepted,
/// while any target inside or enclosing the main working tree is rejected to guarantee the
/// main working tree is never dirtied or removed.
pub fn resolve_worktree_path(main_root: &Path, target: &Path) -> Result<PathBuf> {
    let main_root = lexical_normalize(main_root);
    let absolute = lexical_normalize(&if target.is_absolute() {
        target.to_path_buf()
    } else {
        main_root.join(target)
    });
    if absolute == main_root || absolute.starts_with(&main_root) || main_root.starts_with(&absolute)
    {
        return Err(GitError::backend(format!(
            "PR worktree path {} overlaps the main working tree {}",
            absolute.display(),
            main_root.display()
        )));
    }
    Ok(absolute)
}

fn same_path(a: &Path, b: &Path) -> bool {
    canonical(a) == canonical(b)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Verify an OID is a full 40-character hex SHA (or 64 for SHA-256 repositories).
#[must_use]
pub fn is_full_oid(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Build a [`CoreError::NotFound`] for a missing PR checkout.
#[must_use]
pub fn checkout_not_found(path: &Path) -> CoreError {
    CoreError::NotFound {
        kind: "PR worktree checkout",
        id: slash_string(path),
    }
}

/// Deduplicate a list of worktree paths while preserving order.
#[must_use]
pub fn unique_paths(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    paths
        .into_iter()
        .filter(|p| seen.insert(p.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_branch_names() {
        assert!(validate_branch_name("pr/42").is_ok());
        assert!(validate_branch_name("review/fix-cache").is_ok());
        for bad in [
            "",
            "-bad",
            "pr//42",
            "pr/../main",
            "pr/.hidden",
            "a b",
            "a~1",
            "a:b",
            "a.lock",
            "a\\b",
            "a@{0}",
        ] {
            assert!(
                validate_branch_name(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn resolves_paths_and_rejects_main_tree_overlap() {
        let main = Path::new("/tmp/opencode/work/main");
        assert_eq!(
            resolve_worktree_path(main, Path::new("../pr-7")).unwrap(),
            PathBuf::from("/tmp/opencode/work/pr-7")
        );
        assert_eq!(
            resolve_worktree_path(main, Path::new("/tmp/opencode/work/pr-7")).unwrap(),
            PathBuf::from("/tmp/opencode/work/pr-7")
        );
        for bad in [
            ".",
            "",
            "pr/7",
            "subdir",
            "../main",
            "../../work/main",
            "..",
            "/tmp/opencode/work",
            "/tmp/opencode/work/main/nested",
            "/tmp/opencode",
        ] {
            assert!(
                resolve_worktree_path(main, Path::new(bad)).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn head_sources_build_fetch_args() {
        let pull = PrHeadSource::pull_ref(9);
        assert_eq!(pull.fetch_source(), "refs/pull/9/head");
        assert_eq!(
            pull.fetch_destination("origin", 9),
            "+refs/pull/9/head:refs/remotes/origin/pr/9"
        );
        assert_eq!(pull.fetch_from("origin"), "origin");
        assert_eq!(pull.editable_branch(), None);

        let fork = PrHeadSource::fork("https://example.invalid/fork.git", "topic");
        assert_eq!(
            fork.fetch_from("origin"),
            "https://example.invalid/fork.git"
        );
        assert_eq!(fork.fetch_source(), "refs/heads/topic");
        assert_eq!(fork.editable_branch(), Some("topic"));
    }

    #[test]
    fn full_oid_recognition() {
        assert!(is_full_oid(&"a".repeat(40)));
        assert!(is_full_oid(&"f".repeat(64)));
        assert!(!is_full_oid("head7"));
        assert!(!is_full_oid(&"g".repeat(40)));
    }
}

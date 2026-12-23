//! Branch create, switch, rename, delete and listing (including remote branches).
//!
//! Branches can be created from any commit-ish (commit OID, tag, branch or `HEAD`),
//! with tracking set up explicitly. Deleting an unmerged branch returns
//! [`GitError::UnmergedBranchDelete`] with a warning until the caller confirms.
//! [`BRANCH_COMMANDS`] exposes stable command-palette descriptors for `hallmark-app`.

use std::path::Path;
use std::sync::Arc;

use hallmark_core::{Branch as DomainBranch, CommitId, RefName, VcsCapability};
use serde::{Deserialize, Serialize};

use crate::backend::GitBackend;
use crate::detect::{require_git_capability, safe_name};
use crate::error::{GitError, Result};
use crate::process::ProcessPool;

/// Explicit approval gate for deleting an unmerged branch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeleteBranchApproval {
    /// Return [`GitError::UnmergedBranchDelete`] with a warning when unmerged.
    #[default]
    RequireConfirmation,
    /// The user confirmed deleting commits that are not merged.
    Confirmed,
}

/// Information about one local or remote branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchInfo {
    /// Short display name (`main`, `origin/main`).
    pub name: String,
    /// Fully qualified ref (`refs/heads/main`, `refs/remotes/origin/main`).
    pub ref_name: RefName,
    pub target: Option<CommitId>,
    pub upstream: Option<RefName>,
    pub ahead: u64,
    pub behind: u64,
    pub is_head: bool,
    pub is_remote: bool,
    /// Remote name for remote-tracking branches.
    pub remote: Option<String>,
    /// Whether this local branch is fully merged into `HEAD` or its upstream.
    pub merged: bool,
}

impl BranchInfo {
    /// Convert to the shared domain [`DomainBranch`] used by `VcsBackend::branches`.
    #[must_use]
    pub fn to_domain(&self) -> DomainBranch {
        DomainBranch {
            name: self.name.clone(),
            ref_name: self.ref_name.clone(),
            target: self.target.clone(),
            upstream: self.upstream.clone(),
            ahead: self.ahead,
            behind: self.behind,
            is_head: self.is_head,
            protected: false,
        }
    }
}

/// Result of [`GitBackend::switch_branch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchSwitchOutcome {
    pub branch: String,
    /// True when a local tracking branch was created from a remote-tracking ref.
    pub created_local: bool,
}

/// Result of [`GitBackend::delete_branch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteBranchOutcome {
    pub name: String,
    pub merged: bool,
    /// Present when an unmerged branch was deleted after confirmation.
    pub warning: Option<String>,
}

/// Stable command-palette descriptor that `hallmark-app` can register directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitCommandSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub category: &'static str,
}

/// Commands exposed for branch management in the command palette.
pub const BRANCH_COMMANDS: &[GitCommandSpec] = &[
    GitCommandSpec {
        id: "branch.create",
        title: "Create branch",
        category: "Branch",
    },
    GitCommandSpec {
        id: "branch.switch",
        title: "Switch branch",
        category: "Branch",
    },
    GitCommandSpec {
        id: "branch.rename",
        title: "Rename branch",
        category: "Branch",
    },
    GitCommandSpec {
        id: "branch.delete",
        title: "Delete branch",
        category: "Branch",
    },
    GitCommandSpec {
        id: "branch.show_remote",
        title: "Show remote branches",
        category: "Branch",
    },
];

/// Look up one branch command descriptor by id.
#[must_use]
pub fn branch_command(id: &str) -> Option<GitCommandSpec> {
    BRANCH_COMMANDS.iter().copied().find(|c| c.id == id)
}

/// Case-insensitive substring search over [`BRANCH_COMMANDS`] for palette autocomplete.
#[must_use]
pub fn search_branch_commands(query: &str) -> Vec<GitCommandSpec> {
    let needle = query.trim().to_ascii_lowercase();
    BRANCH_COMMANDS
        .iter()
        .copied()
        .filter(|c| {
            needle.is_empty()
                || format!("{} {} {}", c.title, c.category, c.id)
                    .to_ascii_lowercase()
                    .contains(&needle)
        })
        .collect()
}

/// Branch operations backed by a bounded process pool.
#[derive(Clone, Debug)]
pub struct Branches {
    pool: Arc<ProcessPool>,
}

impl Branches {
    #[must_use]
    pub fn new(pool: Arc<ProcessPool>) -> Self {
        Self { pool }
    }

    /// List local branches (with upstream ahead/behind and merged state) and,
    /// optionally, remote-tracking branches.
    pub async fn list(&self, root: &Path, include_remote: bool) -> Result<Vec<BranchInfo>> {
        let head = crate::sync::Sync::new(Arc::clone(&self.pool))
            .current_branch(root)
            .await?;
        let local_out = self
            .pool
            .git(
                [
                    "for-each-ref",
                    "--format=%(refname)%00%(refname:short)%00%(objectname)%00%(upstream)",
                    "refs/heads",
                ],
                root,
            )
            .await?;
        let sync = crate::sync::Sync::new(Arc::clone(&self.pool));
        let mut branches = Vec::new();
        for line in local_out.stdout_utf8().lines() {
            let mut parts = line.split('\0');
            let (Some(ref_name), Some(short), Some(oid), Some(upstream)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if short.is_empty() {
                continue;
            }
            let upstream = (!upstream.is_empty()).then(|| RefName(upstream.to_owned()));
            let (ahead, behind) = match &upstream {
                Some(upstream) => sync
                    .count_ahead_behind(root, short, &upstream.0)
                    .await
                    .unwrap_or((0, 0)),
                None => (0, 0),
            };
            let merged = match is_ancestor(&self.pool, root, ref_name, "HEAD").await {
                Ok(merged) => merged,
                Err(_) => false,
            } || match &upstream {
                Some(upstream) => is_ancestor(&self.pool, root, ref_name, &upstream.0)
                    .await
                    .unwrap_or(false),
                None => false,
            };
            branches.push(BranchInfo {
                name: short.to_owned(),
                ref_name: RefName(ref_name.to_owned()),
                target: (!oid.is_empty()).then(|| CommitId(oid.to_owned())),
                upstream,
                ahead,
                behind,
                is_head: head.as_deref() == Some(short),
                is_remote: false,
                remote: None,
                merged,
            });
        }

        if include_remote {
            let remote_out = self
                .pool
                .git(
                    [
                        "for-each-ref",
                        "--format=%(refname)%00%(refname:short)%00%(objectname)",
                        "refs/remotes",
                    ],
                    root,
                )
                .await?;
            for line in remote_out.stdout_utf8().lines() {
                let mut parts = line.split('\0');
                let (Some(ref_name), Some(short), Some(oid)) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    continue;
                };
                if short.is_empty() || ref_name.ends_with("/HEAD") {
                    continue;
                }
                let remote = short.split('/').next().map(str::to_owned);
                branches.push(BranchInfo {
                    name: short.to_owned(),
                    ref_name: RefName(ref_name.to_owned()),
                    target: (!oid.is_empty()).then(|| CommitId(oid.to_owned())),
                    upstream: None,
                    ahead: 0,
                    behind: 0,
                    is_head: false,
                    is_remote: true,
                    remote,
                    merged: false,
                });
            }
        }
        Ok(branches)
    }

    /// Look up one local or remote branch by short name.
    pub async fn info(&self, root: &Path, name: &str) -> Result<BranchInfo> {
        let all = self.list(root, true).await?;
        all.into_iter()
            .find(|b| b.name == name || b.ref_name.0 == name)
            .ok_or_else(|| GitError::backend(format!("branch not found: {name}")))
    }

    /// Create `name` at `start_point` (default `HEAD`), with explicit tracking.
    pub async fn create(
        &self,
        root: &Path,
        name: &str,
        start_point: Option<&str>,
        track: bool,
    ) -> Result<BranchInfo> {
        let name = safe_name(name)?.to_owned();
        let start_point = start_point.map(safe_rev).transpose()?.map(str::to_owned);
        let mut args = vec![
            "branch".to_owned(),
            if track { "--track" } else { "--no-track" }.to_owned(),
            name.clone(),
        ];
        if let Some(start) = &start_point {
            args.push(start.clone());
        }
        self.pool.git(args, root).await?;

        // When creating from HEAD with tracking requested, mirror the current branch's
        // remote if that remote already has a branch of the same name (e.g. after fetch).
        if track && start_point.is_none() {
            let current_remote = match crate::sync::Sync::new(Arc::clone(&self.pool))
                .current_branch(root)
                .await?
            {
                Some(current) => {
                    let key = format!("branch.{current}.remote");
                    self.pool
                        .git(["config", "--get", &key], root)
                        .await
                        .ok()
                        .map(|out| out.stdout_trimmed())
                        .filter(|s| !s.is_empty())
                }
                None => None,
            };
            let remote = current_remote.unwrap_or_else(|| "origin".to_owned());
            let candidate = format!("refs/remotes/{remote}/{name}");
            if ref_exists(&self.pool, root, &candidate).await? {
                self.pool
                    .git(["branch", "--set-upstream-to", &candidate, &name], root)
                    .await?;
            }
        }
        self.info(root, &name).await
    }

    /// Check out `name`. When `name` is a remote-tracking branch with no local branch,
    /// creates a local branch that tracks it.
    pub async fn switch(&self, root: &Path, name: &str) -> Result<BranchSwitchOutcome> {
        let name = safe_name(name)?.to_owned();
        let local_ref = format!("refs/heads/{name}");
        if !ref_exists(&self.pool, root, &local_ref).await?
            && ref_exists(&self.pool, root, &format!("refs/remotes/{name}")).await?
        {
            let short = name.split_once('/').map_or(name.as_str(), |(_, rest)| rest);
            safe_name(short)?;
            self.pool
                .git(["checkout", "-q", "-b", short, "--track", &name], root)
                .await?;
            return Ok(BranchSwitchOutcome {
                branch: short.to_owned(),
                created_local: true,
            });
        }
        safe_rev(&name)?;
        self.pool.git(["checkout", "-q", &name], root).await?;
        Ok(BranchSwitchOutcome {
            branch: name,
            created_local: false,
        })
    }

    /// Rename a local branch, preserving its upstream tracking configuration.
    pub async fn rename(&self, root: &Path, old: &str, new: &str) -> Result<BranchInfo> {
        let old = safe_name(old)?.to_owned();
        let new = safe_name(new)?.to_owned();
        self.pool.git(["branch", "-m", &old, &new], root).await?;
        self.info(root, &new).await
    }

    /// Delete a local branch, guarding unmerged commits until confirmed.
    pub async fn delete(
        &self,
        root: &Path,
        name: &str,
        approval: DeleteBranchApproval,
    ) -> Result<DeleteBranchOutcome> {
        let name = safe_name(name)?.to_owned();
        let ref_name = format!("refs/heads/{name}");
        if !ref_exists(&self.pool, root, &ref_name).await? {
            return Err(GitError::backend(format!("branch not found: {name}")));
        }
        let head = crate::sync::Sync::new(Arc::clone(&self.pool))
            .current_branch(root)
            .await?;
        if head.as_deref() == Some(name.as_str()) {
            return Err(GitError::backend(format!(
                "cannot delete the currently checked-out branch {name}"
            )));
        }

        let info = self.info(root, &name).await?;
        let mut merged = is_ancestor(&self.pool, root, &ref_name, "HEAD")
            .await
            .unwrap_or(false);
        if !merged {
            if let Some(upstream) = &info.upstream {
                merged = is_ancestor(&self.pool, root, &ref_name, &upstream.0)
                    .await
                    .unwrap_or(false);
            }
        }
        let warning = (!merged).then(|| {
            format!(
                "commits on '{name}' are not merged into HEAD or its upstream and will become unreachable"
            )
        });
        if warning.is_some() && approval != DeleteBranchApproval::Confirmed {
            return Err(GitError::UnmergedBranchDelete {
                name,
                warning: warning.expect("warning present"),
            });
        }
        let flag = if merged { "-d" } else { "-D" };
        self.pool.git(["branch", flag, &name], root).await?;
        Ok(DeleteBranchOutcome {
            name,
            merged,
            warning,
        })
    }
}

impl GitBackend {
    /// List local branches and (optionally) remote-tracking branches with tracking,
    /// ahead/behind and merged state.
    pub async fn list_branches(
        &self,
        repo: &hallmark_core::RepoId,
        include_remote: bool,
    ) -> Result<Vec<BranchInfo>> {
        require_git_capability(VcsCapability::Branches)?;
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        Branches::new(Arc::clone(self.pool()))
            .list(&root, include_remote)
            .await
    }

    /// List only remote-tracking branches.
    pub async fn list_remote_branches(
        &self,
        repo: &hallmark_core::RepoId,
    ) -> Result<Vec<BranchInfo>> {
        let mut branches = self.list_branches(repo, true).await?;
        branches.retain(|b| b.is_remote);
        Ok(branches)
    }

    /// Resolve one branch by short name or full ref.
    pub async fn branch_info(
        &self,
        repo: &hallmark_core::RepoId,
        name: &str,
    ) -> Result<BranchInfo> {
        require_git_capability(VcsCapability::Branches)?;
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        Branches::new(Arc::clone(self.pool()))
            .info(&root, name)
            .await
    }

    /// Create `name` from any commit-ish (`None` defaults to `HEAD`).
    /// `track` explicitly sets or suppresses upstream tracking.
    pub async fn create_branch(
        &self,
        repo: &hallmark_core::RepoId,
        name: &str,
        start_point: Option<&str>,
        track: bool,
    ) -> Result<BranchInfo> {
        require_git_capability(VcsCapability::Branches)?;
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        Branches::new(Arc::clone(self.pool()))
            .create(&root, name, start_point, track)
            .await
    }

    /// Check out an existing local branch, or create a local tracking branch from a
    /// remote-tracking branch of the same name.
    pub async fn switch_branch(
        &self,
        repo: &hallmark_core::RepoId,
        name: &str,
    ) -> Result<BranchSwitchOutcome> {
        require_git_capability(VcsCapability::Branches)?;
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        Branches::new(Arc::clone(self.pool()))
            .switch(&root, name)
            .await
    }

    /// Rename a local branch.
    pub async fn rename_branch(
        &self,
        repo: &hallmark_core::RepoId,
        old: &str,
        new: &str,
    ) -> Result<BranchInfo> {
        require_git_capability(VcsCapability::Branches)?;
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        Branches::new(Arc::clone(self.pool()))
            .rename(&root, old, new)
            .await
    }

    /// Delete a local branch; unmerged branches require [`DeleteBranchApproval::Confirmed`].
    pub async fn delete_branch(
        &self,
        repo: &hallmark_core::RepoId,
        name: &str,
        approval: DeleteBranchApproval,
    ) -> Result<DeleteBranchOutcome> {
        require_git_capability(VcsCapability::Branches)?;
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        Branches::new(Arc::clone(self.pool()))
            .delete(&root, name, approval)
            .await
    }
}

/// Validate a commit-ish revision argument (branch, tag, OID or `HEAD`).
pub fn safe_rev(rev: &str) -> Result<&str> {
    if rev.is_empty()
        || rev.starts_with('-')
        || rev.contains("..")
        || rev.contains("//")
        || rev.contains('\\')
        || rev.contains('\0')
        || rev.chars().any(|c| {
            c.is_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '@' | '{')
        })
    {
        return Err(GitError::backend(format!("invalid git revision: {rev}")));
    }
    Ok(rev)
}

async fn ref_exists(pool: &ProcessPool, root: &Path, full_ref: &str) -> Result<bool> {
    match pool
        .git(["show-ref", "--verify", "--quiet", full_ref], root)
        .await
    {
        Ok(_) => Ok(true),
        Err(GitError::CommandFailed {
            status: Some(1), ..
        }) => Ok(false),
        Err(err) => Err(err),
    }
}

async fn is_ancestor(
    pool: &ProcessPool,
    root: &Path,
    ancestor: &str,
    descendant: &str,
) -> Result<bool> {
    safe_rev(ancestor)?;
    safe_rev(descendant)?;
    match pool
        .git(["merge-base", "--is-ancestor", ancestor, descendant], root)
        .await
    {
        Ok(_) => Ok(true),
        Err(GitError::CommandFailed {
            status: Some(1), ..
        }) => Ok(false),
        Err(_) => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_commands_are_exposed_for_the_palette() {
        assert_eq!(BRANCH_COMMANDS.len(), 5);
        assert_eq!(
            branch_command("branch.create").map(|c| c.title),
            Some("Create branch")
        );
        let hits = search_branch_commands("REMOTE");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "branch.show_remote");
        assert_eq!(search_branch_commands("").len(), BRANCH_COMMANDS.len());
    }

    #[test]
    fn safe_rev_rejects_option_injection_and_ranges() {
        assert_eq!(safe_rev("HEAD").unwrap(), "HEAD");
        assert_eq!(safe_rev("abc1234").unwrap(), "abc1234");
        assert_eq!(safe_rev("feature/x").unwrap(), "feature/x");
        assert!(safe_rev("--delete").is_err());
        assert!(safe_rev("a..b").is_err());
        assert!(safe_rev("HEAD~1").is_err());
        assert!(safe_rev("bad name").is_err());
    }

    #[test]
    fn branch_info_converts_to_domain_branch() {
        let info = BranchInfo {
            name: "main".to_owned(),
            ref_name: RefName("refs/heads/main".to_owned()),
            target: Some(CommitId("abc".to_owned())),
            upstream: Some(RefName("refs/remotes/origin/main".to_owned())),
            ahead: 2,
            behind: 1,
            is_head: true,
            is_remote: false,
            remote: None,
            merged: false,
        };
        let domain = info.to_domain();
        assert_eq!(domain.name, "main");
        assert_eq!(domain.ahead, 2);
        assert_eq!(domain.behind, 1);
        assert!(domain.is_head);
    }
}

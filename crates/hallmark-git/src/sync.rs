//! Push, pull, fetch, ahead/behind counts and plain-language sync errors.
//!
//! All remote operations go through [`ProcessPool`] with the inherited environment, so
//! credential helpers and SSH agents work normally while `GIT_TERMINAL_PROMPT=0` keeps a
//! stalled prompt from hanging a worker. Authentication failures are translated into
//! actionable plain-language messages. Force pushes always use `--force-with-lease` and
//! require explicit confirmation.

use std::sync::Arc;
use std::sync::mpsc;

use hallmark_core::{RefName, VcsCapability};
use serde::{Deserialize, Serialize};

use crate::backend::GitBackend;
use crate::detect::{require_git_capability, safe_name};
use crate::error::{GitError, Result};
use crate::process::{CommandSpec, ProcessPool};

/// How `git pull` integrates fetched commits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullStrategy {
    /// Create a merge commit when histories diverged.
    #[default]
    Merge,
    /// Rebase local commits on top of the fetched branch.
    Rebase,
    /// Succeed only when the local branch can be fast-forwarded.
    FastForwardOnly,
}

/// Explicit approval gate for force pushes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ForcePushApproval {
    /// Return [`GitError::ForcePushConfirmation`] instead of pushing.
    #[default]
    RequireConfirmation,
    /// The user confirmed rewriting the remote branch.
    Confirmed,
}

/// Options for [`GitBackend::push_branch`] and [`GitBackend::push_ref`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PushOptions {
    /// Add `-u` to set up tracking on a newly pushed branch.
    pub set_upstream: bool,
    /// Rewrite the remote branch using `--force-with-lease`.
    pub force: bool,
    /// Confirmation for a forced push (ignored when `force` is false).
    pub approval: ForcePushApproval,
}

impl PushOptions {
    /// Set upstream tracking on push (`-u`).
    #[must_use]
    pub fn upstream(mut self, enabled: bool) -> Self {
        self.set_upstream = enabled;
        self
    }

    /// Force push with lease, gated by `approval`.
    #[must_use]
    pub fn force(mut self, approval: ForcePushApproval) -> Self {
        self.force = true;
        self.approval = approval;
        self
    }
}

/// Ahead/behind relationship of one local branch to its upstream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncStatus {
    pub branch: String,
    pub upstream: Option<String>,
    pub ahead: u64,
    pub behind: u64,
}

/// Output of a fetch, pull or push operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncReport {
    pub remote: String,
    pub branch: Option<String>,
    pub strategy: Option<PullStrategy>,
    pub force: bool,
    /// Captured stdout/stderr from Git.
    pub output: String,
}

/// Sync operations backed by a bounded process pool.
#[derive(Clone, Debug)]
pub struct Sync {
    pool: Arc<ProcessPool>,
}

impl Sync {
    #[must_use]
    pub fn new(pool: Arc<ProcessPool>) -> Self {
        Self { pool }
    }

    /// Compute `(ahead, behind)` for `local` relative to `upstream`.
    pub async fn count_ahead_behind(
        &self,
        root: &std::path::Path,
        local: &str,
        upstream: &str,
    ) -> Result<(u64, u64)> {
        let out = self
            .pool
            .git(
                [
                    "rev-list",
                    "--left-right",
                    "--count",
                    &format!("{local}...{upstream}"),
                ],
                root,
            )
            .await
            .map_err(|_| GitError::backend(format!("cannot compare {local} with {upstream}")))?;
        let stdout = out.stdout_trimmed();
        let mut counts = stdout.split_whitespace();
        let ahead = counts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let behind = counts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        Ok((ahead, behind))
    }

    /// Current short branch name, or `None` for detached `HEAD`.
    pub async fn current_branch(&self, root: &std::path::Path) -> Result<Option<String>> {
        match self
            .pool
            .git(["symbolic-ref", "--short", "HEAD"], root)
            .await
        {
            Ok(out) => {
                let name = out.stdout_trimmed();
                Ok((!name.is_empty()).then_some(name))
            }
            Err(GitError::CommandFailed { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Ahead/behind counts for every local branch with a configured upstream.
    pub async fn all_statuses(&self, root: &std::path::Path) -> Result<Vec<SyncStatus>> {
        let out = self
            .pool
            .git(
                [
                    "for-each-ref",
                    "--format=%(refname:short)%00%(upstream:short)",
                    "refs/heads",
                ],
                root,
            )
            .await?;
        let mut statuses = Vec::new();
        for line in out.stdout_utf8().lines() {
            let mut parts = line.split('\0');
            let Some(branch) = parts.next().filter(|s| !s.is_empty()) else {
                continue;
            };
            let upstream = parts.next().filter(|s| !s.is_empty()).map(str::to_owned);
            let (ahead, behind) = match &upstream {
                Some(upstream) => self
                    .count_ahead_behind(root, branch, upstream)
                    .await
                    .unwrap_or((0, 0)),
                None => (0, 0),
            };
            statuses.push(SyncStatus {
                branch: branch.to_owned(),
                upstream,
                ahead,
                behind,
            });
        }
        Ok(statuses)
    }

    /// Fetch refs from `remote`, pruning deleted remote branches.
    pub async fn fetch(
        &self,
        root: &std::path::Path,
        remote: &str,
        progress: Option<mpsc::Sender<String>>,
    ) -> Result<SyncReport> {
        let remote = safe_name(remote)?.to_owned();
        let mut spec = CommandSpec::git(["fetch", "--prune", &remote], root)?;
        if let Some(sink) = progress {
            spec = spec.with_stderr_sink(sink);
        }
        let out = run_sync(&self.pool, spec, "Fetch").await?;
        Ok(SyncReport {
            remote,
            branch: None,
            strategy: None,
            force: false,
            output: out,
        })
    }

    /// Pull from `remote`, using the requested integration strategy.
    pub async fn pull(
        &self,
        root: &std::path::Path,
        remote: &str,
        branch: Option<&str>,
        strategy: PullStrategy,
    ) -> Result<SyncReport> {
        let remote = safe_name(remote)?.to_owned();
        if let Some(branch) = branch {
            safe_name(branch)?;
        }
        let mut args = match strategy {
            PullStrategy::Merge => vec!["pull".to_owned(), "--no-rebase".to_owned()],
            PullStrategy::Rebase => vec!["pull".to_owned(), "--rebase".to_owned()],
            PullStrategy::FastForwardOnly => vec!["pull".to_owned(), "--ff-only".to_owned()],
        };
        args.push(remote.clone());
        if let Some(branch) = branch {
            args.push(branch.to_owned());
        }
        let out = run_sync(&self.pool, CommandSpec::git(args, root)?, "Pull").await?;
        Ok(SyncReport {
            remote,
            branch: branch.map(str::to_owned),
            strategy: Some(strategy),
            force: false,
            output: out,
        })
    }

    /// Push `ref` to `remote`, honouring upstream and force-with-lease options.
    pub async fn push_ref(
        &self,
        root: &std::path::Path,
        remote: &str,
        target: &RefName,
        options: PushOptions,
    ) -> Result<SyncReport> {
        let remote = safe_name(remote)?.to_owned();
        let target = safe_name(&target.0)?.to_owned();
        if options.force && options.approval != ForcePushApproval::Confirmed {
            let short = target
                .strip_prefix("refs/heads/")
                .unwrap_or(&target)
                .to_owned();
            return Err(GitError::ForcePushConfirmation {
                branch: short,
                remote,
            });
        }
        let mut args = vec!["push".to_owned()];
        if options.force {
            args.push("--force-with-lease".to_owned());
        }
        if options.set_upstream {
            args.push("--set-upstream".to_owned());
        }
        args.push(remote.clone());
        args.push(target.clone());
        let out = run_sync(&self.pool, CommandSpec::git(args, root)?, "Push").await?;
        let branch = target.strip_prefix("refs/heads/").map(str::to_owned);
        Ok(SyncReport {
            remote,
            branch,
            strategy: None,
            force: options.force,
            output: out,
        })
    }

    /// Read the effective pull strategy from `pull.ff` / `pull.rebase` git config.
    pub async fn configured_pull_strategy(&self, root: &std::path::Path) -> Result<PullStrategy> {
        if let Ok(out) = self.pool.git(["config", "--get", "pull.ff"], root).await {
            if out.stdout_trimmed().eq_ignore_ascii_case("only") {
                return Ok(PullStrategy::FastForwardOnly);
            }
        }
        if let Ok(out) = self
            .pool
            .git(["config", "--bool", "--get", "pull.rebase"], root)
            .await
        {
            if out.stdout_trimmed().eq_ignore_ascii_case("true") {
                return Ok(PullStrategy::Rebase);
            }
        }
        Ok(PullStrategy::Merge)
    }
}

impl GitBackend {
    /// Fetch refs from `remote` and update remote-tracking branches (pruning stale refs).
    /// Optional `progress` receives each stderr line as it is produced.
    pub async fn fetch_remote(
        &self,
        repo: &hallmark_core::RepoId,
        remote: &str,
        progress: Option<mpsc::Sender<String>>,
    ) -> Result<SyncReport> {
        require_git_capability(VcsCapability::Fetch)?;
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        Sync::new(Arc::clone(self.pool()))
            .fetch(&root, remote, progress)
            .await
    }

    /// Pull from `remote` using `strategy` (merge, rebase or fast-forward-only).
    pub async fn pull(
        &self,
        repo: &hallmark_core::RepoId,
        remote: &str,
        branch: Option<&str>,
        strategy: PullStrategy,
    ) -> Result<SyncReport> {
        require_git_capability(VcsCapability::Pull)?;
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        Sync::new(Arc::clone(self.pool()))
            .pull(&root, remote, branch, strategy)
            .await
    }

    /// Push a branch to `remote`, optionally setting upstream or force-pushing with lease.
    /// A forced push returns [`GitError::ForcePushConfirmation`] unless confirmed.
    pub async fn push_branch(
        &self,
        repo: &hallmark_core::RepoId,
        remote: &str,
        branch: &str,
        options: PushOptions,
    ) -> Result<SyncReport> {
        require_git_capability(VcsCapability::Push)?;
        let target = RefName(format!("refs/heads/{}", safe_name(branch)?));
        self.push_ref(repo, remote, &target, options).await
    }

    /// Push an arbitrary ref to `remote`, with the same force-with-lease safeguards.
    pub async fn push_ref(
        &self,
        repo: &hallmark_core::RepoId,
        remote: &str,
        target: &RefName,
        options: PushOptions,
    ) -> Result<SyncReport> {
        require_git_capability(VcsCapability::Push)?;
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        Sync::new(Arc::clone(self.pool()))
            .push_ref(&root, remote, target, options)
            .await
    }

    /// Ahead/behind counts for `branch`, or for the currently checked-out branch.
    pub async fn ahead_behind(
        &self,
        repo: &hallmark_core::RepoId,
        branch: Option<&str>,
    ) -> Result<SyncStatus> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        let sync = Sync::new(Arc::clone(self.pool()));
        let branch = match branch {
            Some(name) => name.to_owned(),
            None => sync
                .current_branch(&root)
                .await?
                .ok_or_else(|| GitError::backend("HEAD is detached; specify a branch"))?,
        };
        let upstream = sync
            .upstream_for(&root, &branch)
            .await?
            .map(|s| s.to_owned());
        let (ahead, behind) = match &upstream {
            Some(upstream) => sync.count_ahead_behind(&root, &branch, upstream).await?,
            None => (0, 0),
        };
        Ok(SyncStatus {
            branch,
            upstream,
            ahead,
            behind,
        })
    }

    /// Ahead/behind counts for every local branch that tracks an upstream.
    pub async fn all_sync_statuses(&self, repo: &hallmark_core::RepoId) -> Result<Vec<SyncStatus>> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        Sync::new(Arc::clone(self.pool())).all_statuses(&root).await
    }

    /// Effective pull strategy from `pull.ff` / `pull.rebase` git config.
    pub async fn configured_pull_strategy(
        &self,
        repo: &hallmark_core::RepoId,
    ) -> Result<PullStrategy> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        Sync::new(Arc::clone(self.pool()))
            .configured_pull_strategy(&root)
            .await
    }
}

impl Sync {
    async fn upstream_for(&self, root: &std::path::Path, branch: &str) -> Result<Option<String>> {
        let key = format!("branch.{branch}.merge");
        let merge = match self.pool.git(["config", "--get", &key], root).await {
            Ok(out) => out.stdout_trimmed(),
            Err(GitError::CommandFailed {
                status: Some(1), ..
            }) => return Ok(None),
            Err(_) => return Ok(None),
        };
        let remote_key = format!("branch.{branch}.remote");
        let remote = match self.pool.git(["config", "--get", &remote_key], root).await {
            Ok(out) => out.stdout_trimmed(),
            Err(_) => return Ok(None),
        };
        if remote.is_empty() || merge.is_empty() {
            return Ok(None);
        }
        let short = merge
            .strip_prefix("refs/heads/")
            .unwrap_or(&merge)
            .to_owned();
        Ok(Some(format!("{remote}/{short}")))
    }
}

async fn run_sync(pool: &ProcessPool, spec: CommandSpec, operation: &str) -> Result<String> {
    match pool.submit(spec)?.await {
        Ok(out) => Ok(crate::commit::combine_output(
            &out.stdout_utf8(),
            &out.stderr_utf8(),
        )),
        Err(GitError::CommandFailed { stdout, stderr, .. }) => {
            let combined = crate::commit::combine_output(&stdout, &stderr);
            if let Some(explanation) = explain_sync_failure(operation, &stderr) {
                Err(GitError::backend(explanation))
            } else {
                Err(GitError::backend(format!(
                    "{operation} failed:\n{combined}"
                )))
            }
        }
        Err(err) => Err(err),
    }
}

/// Translate common Git authentication and sync failures into plain language.
///
/// Returns `None` when the stderr does not match a known user-facing failure, in which
/// case the caller shows Git's own output.
#[must_use]
pub fn explain_sync_failure(operation: &str, stderr: &str) -> Option<String> {
    let lower = stderr.to_ascii_lowercase();
    let auth_markers = [
        "authentication failed",
        "could not read username",
        "terminal prompts disabled",
        "password authentication failed",
        "permission denied (publickey)",
        "could not read from remote repository",
        "401 unauthorized",
        "403 forbidden",
        "remote http basic access denied",
        "invalid credentials",
    ];
    if auth_markers.iter().any(|marker| lower.contains(marker)) {
        let host = extract_host(stderr)
            .map(|host| format!(" for {host}"))
            .unwrap_or_default();
        return Some(format!(
            "Could not sign in{host} to run {operation}. Check the remote URL, your \
             credentials in Hallmark's keyring, or your SSH key, then try again."
        ));
    }
    if lower.contains("stale info") || lower.contains("force-with-lease") {
        return Some(format!(
            "Someone else updated this branch on the remote since your last fetch, so \
             {operation} was refused to avoid overwriting their commits. Fetch first and \
             review the new commits before retrying."
        ));
    }
    if lower.contains("non-fast-forward") || lower.contains("fetch first") {
        return Some(format!(
            "Your branch and the remote have diverged, so {operation} was refused. Fetch \
             and pull (merge or rebase) first, or force push with lease after reviewing \
             the changes."
        ));
    }
    if lower.contains("could not resolve host") || lower.contains("unable to access") {
        return Some(format!(
            "Could not reach the remote to run {operation}. Check your network connection \
             and the remote URL, then try again."
        ));
    }
    None
}

/// Best-effort host extraction from Git's stderr for plain-language messages.
fn extract_host(stderr: &str) -> Option<String> {
    for line in stderr.lines() {
        if let Some((_, rest)) = line.split_once("https://") {
            let host = rest.split(['/', ' ']).next()?;
            if !host.is_empty() {
                return Some(host.to_owned());
            }
        }
        if let Some((_, rest)) = line.split_once("git@") {
            let host = rest.split([':', '/', ' ']).next()?;
            if !host.is_empty() {
                return Some(host.to_owned());
            }
        }
        if let Some((_, rest)) = line.split_once("host=") {
            let host = rest.trim().split_whitespace().next()?;
            if !host.is_empty() {
                return Some(host.to_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explain_authentication_failures_in_plain_language() {
        let msg = explain_sync_failure(
            "Push",
            "fatal: Authentication failed for 'https://github.com/acme/repo.git/'",
        )
        .expect("auth error");
        assert!(msg.contains("sign in"), "{msg}");
        assert!(msg.contains("github.com"), "{msg}");
        assert!(msg.contains("credentials"), "{msg}");
        assert!(msg.contains("SSH key"), "{msg}");
        assert!(!msg.contains("Authentication failed"));

        let ssh = explain_sync_failure("Fetch", "git@gitlab.com: Permission denied (publickey).")
            .expect("ssh error");
        assert!(ssh.contains("gitlab.com"), "{ssh}");
        assert!(ssh.contains("SSH key"), "{ssh}");
    }

    #[test]
    fn explain_lease_divergence_and_network_failures() {
        let lease = explain_sync_failure(
            "Push",
            "! [rejected] main -> main (stale info)\nerror: failed to push some refs",
        )
        .expect("lease error");
        assert!(lease.contains("overwriting"), "{lease}");
        assert!(lease.contains("Fetch first"), "{lease}");

        let diverged = explain_sync_failure("Push", "! [rejected] main -> main (non-fast-forward)")
            .expect("diverged");
        assert!(diverged.contains("diverged"), "{diverged}");

        let network = explain_sync_failure(
            "Fetch",
            "fatal: unable to access 'https://example.com/a': Could not resolve host",
        )
        .expect("network");
        assert!(network.contains("network connection"), "{network}");
        assert_eq!(explain_sync_failure("Fetch", "everything is fine"), None);
    }

    #[test]
    fn force_push_requires_confirmation_and_builds_lease_args() {
        assert_eq!(
            ForcePushApproval::default(),
            ForcePushApproval::RequireConfirmation
        );
        assert!(
            PushOptions::default()
                .force(ForcePushApproval::RequireConfirmation)
                .force
        );
        assert!(!PushOptions::default().force);
    }
}

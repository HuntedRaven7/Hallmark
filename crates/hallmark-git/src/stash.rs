//! Automatic stashing on branch switch: named stashes tied to a branch, restored on
//! return, with byte-exact backups so failures never lose uncommitted work.
//!
//! Switching to another branch with uncommitted changes saves them under a branch-tied
//! label (`hallmark:auto-stash:<branch>:<token>`), writes a metadata record pointing at
//! the resulting stash commit OID, and switches. On returning to that branch the stash
//! is re-applied with `--index` (preserving staged/unstaged separation) and dropped only
//! after a clean restore. Conflicts leave the stash intact and are returned as
//! [`StashAction::RestoreConflict`] together with [`StashManager::conflicts`] data for
//! the conflict resolver. A byte-for-byte backup of the index and dirty files guards
//! every step so failures leave the working tree untouched.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use hallmark_core::{ChangeId, Conflict, ConflictStatus, VcsCapability};
use serde::{Deserialize, Serialize};

use crate::backend::GitBackend;
use crate::detect::require_git_capability;
use crate::error::{GitError, Result};
use crate::paths::validate_rel_path;
use crate::process::ProcessPool;
use crate::status::{StageStatus, status_at};

/// Prefix used for named stash messages created by Hallmark.
pub const AUTO_STASH_PREFIX: &str = "hallmark:auto-stash:";

/// Directory below `.git` holding auto-stash metadata and safety backups.
const AUTO_STASH_DIR: &str = "hallmark-autostash";

static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Options controlling what automatic stashing includes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoStashOptions {
    /// Include untracked files (`git stash push -u`).
    pub include_untracked: bool,
    /// Include ignored files as well (`git stash push -a`).
    pub include_ignored: bool,
}

impl AutoStashOptions {
    /// Include untracked files when stashing.
    #[must_use]
    pub fn include_untracked(mut self, enabled: bool) -> Self {
        self.include_untracked = enabled;
        self
    }

    /// Include ignored files (implies untracked files) when stashing.
    #[must_use]
    pub fn include_ignored(mut self, enabled: bool) -> Self {
        self.include_ignored = enabled;
        self
    }

    fn stash_flag(self) -> Option<&'static str> {
        if self.include_ignored {
            Some("-a")
        } else if self.include_untracked {
            Some("-u")
        } else {
            None
        }
    }
}

/// Metadata for one branch-tied automatic stash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoStashEntry {
    /// Unique token used in the stash message and metadata filename.
    pub token: String,
    /// Branch name the work belongs to (`detached:<oid>` when `HEAD` is detached).
    pub branch: String,
    /// Stash commit message (`hallmark:auto-stash:<branch>:<token>`).
    pub label: String,
    /// Stable OID of the stash commit (unlike `stash@{n}`, unaffected by later stashes).
    pub stash_oid: String,
    /// `HEAD` commit when the stash was created.
    pub base_commit: Option<String>,
    pub include_untracked: bool,
    pub include_ignored: bool,
    pub created_at: i64,
    /// Repo-relative paths included in the stash and safety backup.
    pub paths: Vec<String>,
    pub consumed: bool,
}

/// What happened during [`GitBackend::switch_with_autostash`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StashAction {
    /// Working tree was clean; nothing needed to be stashed or restored.
    None,
    /// Uncommitted work was saved under a named stash tied to `from_branch`.
    Stashed(AutoStashEntry),
    /// Saved work for the destination branch was restored cleanly.
    Restored(AutoStashEntry),
    /// Work from the previous branch was stashed, and work for the destination restored.
    StashedAndRestored {
        stashed: AutoStashEntry,
        restored: AutoStashEntry,
    },
    /// Restore hit conflicts; the stash is kept intact for the resolver.
    RestoreConflict {
        entry: AutoStashEntry,
        conflicted_paths: Vec<String>,
    },
    /// Restore failed for a non-conflict reason; the stash is kept intact.
    RestoreFailed {
        entry: AutoStashEntry,
        reason: String,
    },
}

/// Outcome of a branch switch with automatic stashing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoStashSwitchOutcome {
    pub from_branch: Option<String>,
    pub to_branch: String,
    pub action: StashAction,
}

/// Result of attempting to restore one auto-stash entry.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RestoreOutcome {
    Clean,
    Conflict(Vec<String>),
    Failed(String),
}

/// Automatic stash manager backed by the bounded process pool.
#[derive(Clone, Debug)]
pub struct StashManager {
    pool: Arc<ProcessPool>,
}

impl StashManager {
    #[must_use]
    pub fn new(pool: Arc<ProcessPool>) -> Self {
        Self { pool }
    }

    /// Switch to `target`, stashing uncommitted work and restoring any stash tied to
    /// the destination branch.
    pub async fn switch_with_autostash(
        &self,
        root: &Path,
        git_dir: &Path,
        target: &str,
        options: AutoStashOptions,
    ) -> Result<AutoStashSwitchOutcome> {
        if has_in_progress_operation(git_dir) {
            return Err(GitError::backend(
                "cannot auto-stash while a merge, rebase, cherry-pick or bisect is in progress; working tree left untouched",
            ));
        }
        crate::branch::safe_rev(target)?;
        let from_branch = self.branch_key(root).await?;
        let to_branch = if from_branch.as_deref() == Some(target) {
            from_branch.clone()
        } else {
            None
        };
        let status = status_at(root)?;
        if let Some(error) = &status.error {
            return Err(GitError::backend(format!(
                "cannot inspect working tree before switching: {error}"
            )));
        }
        let dirty_paths = self.dirty_paths(root, &status, options).await?;
        let is_dirty = !dirty_paths.is_empty();

        let mut stashed: Option<AutoStashEntry> = None;
        let mut backup: Option<BackupHandle> = None;

        if is_dirty && to_branch.is_none() {
            let token = next_token();
            let branch_key = from_branch.clone().unwrap_or_else(|| "detached".to_owned());
            let label = auto_stash_label(&branch_key, &token);
            let base_commit = self.head_oid(root).await.ok();
            let saved = write_backup(&self.pool, root, git_dir, &token, &dirty_paths).await?;
            backup = Some(saved);

            let mut args = vec!["stash".to_owned(), "push".to_owned(), "-q".to_owned()];
            if let Some(flag) = options.stash_flag() {
                args.push(flag.to_owned());
            }
            args.push("-m".to_owned());
            args.push(label.clone());
            let stash_result = self.pool.git(args, root).await;
            if let Err(err) = stash_result {
                if let Some(saved) = backup.take() {
                    let _ = restore_backup(&self.pool, root, git_dir, &saved).await;
                }
                return Err(GitError::backend(format!(
                    "could not stash uncommitted work before switching (working tree left untouched): {err}"
                )));
            }

            let stash_oid = self.pool.git(["rev-parse", "refs/stash"], root).await;
            let stash_oid = match stash_oid {
                Ok(out) => out.stdout_trimmed(),
                Err(err) => {
                    if let Some(saved) = backup.take() {
                        let _ = restore_backup(&self.pool, root, git_dir, &saved).await;
                    }
                    return Err(GitError::backend(format!(
                        "stash created but could not be identified; working tree left untouched: {err}"
                    )));
                }
            };
            let entry = AutoStashEntry {
                token,
                branch: branch_key,
                label,
                stash_oid,
                base_commit,
                include_untracked: options.include_untracked,
                include_ignored: options.include_ignored,
                created_at: now_unix(),
                paths: dirty_paths,
                consumed: false,
            };
            if let Err(err) = write_metadata(git_dir, &entry) {
                let _ = self.drop_stash_oid(root, &entry.stash_oid).await;
                if let Some(saved) = backup.take() {
                    let _ = restore_backup(&self.pool, root, git_dir, &saved).await;
                }
                return Err(GitError::backend(format!(
                    "could not record automatic stash metadata (working tree left untouched): {err}"
                )));
            }
            stashed = Some(entry);
        }

        let switched = if to_branch.is_some() {
            Ok(crate::branch::BranchSwitchOutcome {
                branch: from_branch.clone().unwrap_or_else(|| "HEAD".to_owned()),
                created_local: false,
            })
        } else {
            crate::branch::Branches::new(Arc::clone(&self.pool))
                .switch(root, target)
                .await
        };

        let switched = match switched {
            Ok(outcome) => outcome,
            Err(err) => {
                if let Some(entry) = &stashed {
                    // Return to the original HEAD before restoring the exact backup.
                    if let Some(original) = &from_branch {
                        let _ = self.pool.git(["checkout", "-q", original], root).await;
                    } else if let Some(oid) = &entry.base_commit {
                        let _ = self.pool.git(["checkout", "-q", oid], root).await;
                    }
                    if let Some(saved) = backup.take() {
                        restore_backup(&self.pool, root, git_dir, &saved).await?;
                        // The backup is byte-exact, so the temporary stash can be removed.
                        let _ = self.drop_stash_oid(root, &entry.stash_oid).await;
                        let _ = remove_metadata(git_dir, &entry.token);
                    }
                }
                return Err(GitError::backend(format!(
                    "could not switch to {target} (working tree left untouched): {err}"
                )));
            }
        };

        // Keep the byte-exact backup alongside the named stash until the stash is
        // restored: `git stash apply --index` can resurrect a path that was staged
        // as added but deleted from the working tree, so exact reconciliation is
        // required before dropping the stash.
        drop(backup);

        let to_branch = switched.branch;
        let mut action = match stashed {
            Some(entry) => StashAction::Stashed(entry),
            None => StashAction::None,
        };

        if let Some(pending) = self.pending_stash_for(git_dir, &to_branch).await? {
            if self
                .stash_ref_for_oid(root, &pending.stash_oid)
                .await?
                .is_none()
            {
                action = StashAction::RestoreFailed {
                    entry: pending,
                    reason: "stash commit is missing from the stash reflog".to_owned(),
                };
            } else {
                match restore_entry(&self.pool, root, &pending).await? {
                    RestoreOutcome::Clean => {
                        self.finalize_clean_restore(root, git_dir, &pending).await?;
                        let _ = self.drop_stash_oid(root, &pending.stash_oid).await;
                        let _ = remove_metadata(git_dir, &pending.token);
                        action = match action {
                            StashAction::Stashed(stashed) => StashAction::StashedAndRestored {
                                stashed,
                                restored: pending,
                            },
                            _ => StashAction::Restored(pending),
                        };
                    }
                    RestoreOutcome::Conflict(conflicted_paths) => {
                        action = StashAction::RestoreConflict {
                            entry: pending,
                            conflicted_paths,
                        };
                    }
                    RestoreOutcome::Failed(reason) => {
                        action = StashAction::RestoreFailed {
                            entry: pending,
                            reason,
                        };
                    }
                }
            }
        }

        Ok(AutoStashSwitchOutcome {
            from_branch,
            to_branch,
            action,
        })
    }

    /// Restore the latest unconsumed automatic stash tied to `branch`, if any.
    pub async fn restore_branch_stash(
        &self,
        root: &Path,
        git_dir: &Path,
        branch: &str,
    ) -> Result<StashAction> {
        let Some(pending) = self.pending_stash_for(git_dir, branch).await? else {
            return Ok(StashAction::None);
        };
        match restore_entry(&self.pool, root, &pending).await? {
            RestoreOutcome::Clean => {
                self.finalize_clean_restore(root, git_dir, &pending).await?;
                let _ = self.drop_stash_oid(root, &pending.stash_oid).await;
                let _ = remove_metadata(git_dir, &pending.token);
                Ok(StashAction::Restored(pending))
            }
            RestoreOutcome::Conflict(conflicted_paths) => Ok(StashAction::RestoreConflict {
                entry: pending,
                conflicted_paths,
            }),
            RestoreOutcome::Failed(reason) => Ok(StashAction::RestoreFailed {
                entry: pending,
                reason,
            }),
        }
    }

    /// Save a lane's uncommitted working-tree state under a lane-tied named stash (#124).
    ///
    /// Only `paths` are stashed (`git stash push -u -- <paths>`), with a byte-exact backup
    /// guarding the index and those paths. The stash is listed in the Operations Timeline as
    /// an automatic stash backup and remains recoverable until explicitly undone.
    pub async fn stash_lane(
        &self,
        root: &Path,
        git_dir: &Path,
        lane: &str,
        paths: &[String],
    ) -> Result<Option<AutoStashEntry>> {
        if has_in_progress_operation(git_dir) {
            return Err(GitError::backend(
                "cannot stash lane while a merge, rebase, cherry-pick or bisect is in progress; working tree left untouched",
            ));
        }
        let mut validated = Vec::with_capacity(paths.len());
        for path in paths {
            validated.push(validate_rel_path(path)?);
        }
        if validated.is_empty() {
            return Ok(None);
        }
        let mut status_args = vec![
            "status".to_owned(),
            "--porcelain".to_owned(),
            "--untracked-files=all".to_owned(),
            "-z".to_owned(),
            "--".to_owned(),
        ];
        status_args.extend(validated.iter().cloned());
        let status_out = self.pool.git(status_args, root).await?;
        if status_out.stdout.iter().all(|&b| b == 0) {
            return Ok(None);
        }

        let token = next_token();
        let branch = format!("lane/{lane}");
        let label = format!("{AUTO_STASH_PREFIX}{branch}:{token}");
        let base_commit = self.head_oid(root).await.ok();
        let backup = write_backup(&self.pool, root, git_dir, &token, &validated).await?;

        let mut args = vec![
            "stash".to_owned(),
            "push".to_owned(),
            "-q".to_owned(),
            "-u".to_owned(),
            "-m".to_owned(),
            label.clone(),
            "--".to_owned(),
        ];
        args.extend(validated.iter().cloned());
        let stashed = self.pool.git(args, root).await;
        if let Err(err) = stashed {
            let _ = restore_backup(&self.pool, root, git_dir, &backup).await;
            return Err(GitError::backend(format!(
                "could not stash lane {lane} (working tree left untouched): {err}"
            )));
        }
        let stash_oid = match self.pool.git(["rev-parse", "refs/stash"], root).await {
            Ok(out) => out.stdout_trimmed(),
            Err(err) => {
                let _ = restore_backup(&self.pool, root, git_dir, &backup).await;
                return Err(GitError::backend(format!(
                    "lane stash created but could not be identified (working tree left untouched): {err}"
                )));
            }
        };
        let entry = AutoStashEntry {
            token,
            branch,
            label,
            stash_oid,
            base_commit,
            include_untracked: true,
            include_ignored: false,
            created_at: now_unix(),
            paths: validated,
            consumed: false,
        };
        if let Err(err) = write_metadata(git_dir, &entry) {
            let _ = self.drop_stash_oid(root, &entry.stash_oid).await;
            let _ = restore_backup(&self.pool, root, git_dir, &backup).await;
            return Err(GitError::backend(format!(
                "could not record lane stash metadata (working tree left untouched): {err}"
            )));
        }
        Ok(Some(entry))
    }

    /// List unconsumed automatic stashes, newest first.
    #[must_use]
    pub fn list_autostashes(&self, git_dir: &Path) -> Vec<AutoStashEntry> {
        read_metadata(git_dir)
    }

    /// Explicitly drop one automatic stash and its metadata.
    pub async fn drop_autostash(&self, root: &Path, git_dir: &Path, token: &str) -> Result<()> {
        let entry = read_metadata(git_dir)
            .into_iter()
            .find(|e| e.token == token)
            .ok_or_else(|| GitError::backend(format!("automatic stash not found: {token}")))?;
        let _ = self.drop_stash_oid(root, &entry.stash_oid).await;
        let _cleanup = remove_backup(git_dir, &entry.token).await;
        remove_metadata(git_dir, token)
    }

    /// Reconcile a cleanly applied stash with its byte-exact backup before dropping it.
    ///
    /// `git stash apply --index` can deviate from the saved state for paths staged as
    /// added but deleted in the working tree (`AD`), recreating the file from the index.
    /// When `HEAD` is unchanged since the stash was created, the backup is the canonical
    /// index and working-tree snapshot, so restoring it guarantees exact round-tripping.
    async fn finalize_clean_restore(
        &self,
        root: &Path,
        git_dir: &Path,
        entry: &AutoStashEntry,
    ) -> Result<()> {
        let handle = BackupHandle {
            token: entry.token.clone(),
        };
        if backup_dir(git_dir, &handle.token)
            .join("meta.json")
            .is_file()
            && self.head_oid(root).await.ok() == entry.base_commit
        {
            restore_backup(&self.pool, root, git_dir, &handle).await?;
        } else {
            let _cleanup = remove_backup(git_dir, &handle.token).await;
        }
        Ok(())
    }

    /// Parse conflicts currently present in the working tree/index for the resolver.
    pub async fn conflicts(&self, root: &Path) -> Result<Vec<Conflict>> {
        let out = match self
            .pool
            .git(["diff", "--name-only", "--diff-filter=U", "-z"], root)
            .await
        {
            Ok(out) => out,
            Err(GitError::CommandFailed {
                status: Some(1), ..
            }) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let paths: Vec<String> = out
            .stdout
            .split(|&b| b == 0)
            .filter(|bytes| !bytes.is_empty())
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .collect();
        let mut conflicts = Vec::with_capacity(paths.len());
        for path in paths {
            let text = fs::read_to_string(root.join(&path)).unwrap_or_default();
            let marker_start = parse_conflict_markers(&text).map(|(start, _)| start);
            let marker_end = parse_conflict_markers(&text).map(|(_, end)| end);
            conflicts.push(Conflict {
                id: format!("working-copy:{path}"),
                path: path.clone(),
                change_id: ChangeId("working-copy".to_owned()),
                status: ConflictStatus::Unresolved,
                marker_start,
                marker_end,
                base: self.index_stage(root, &path, 1).await,
                ours: self.index_stage(root, &path, 2).await,
                theirs: self.index_stage(root, &path, 3).await,
                resolved_text: None,
                preferred_side: None,
            });
        }
        Ok(conflicts)
    }

    async fn index_stage(&self, root: &Path, path: &str, stage: u8) -> Option<String> {
        let spec = format!(":{stage}:{path}");
        self.pool
            .git(["show", &spec], root)
            .await
            .ok()
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    async fn branch_key(&self, root: &Path) -> Result<Option<String>> {
        match self
            .pool
            .git(["symbolic-ref", "--short", "HEAD"], root)
            .await
        {
            Ok(out) => {
                let branch = out.stdout_trimmed();
                Ok((!branch.is_empty()).then_some(branch))
            }
            Err(GitError::CommandFailed { .. }) => {
                let head = self.head_oid(root).await?;
                Ok(Some(format!("detached:{}", &head[..head.len().min(8)])))
            }
            Err(err) => Err(err),
        }
    }

    async fn head_oid(&self, root: &Path) -> Result<String> {
        Ok(self
            .pool
            .git(["rev-parse", "HEAD"], root)
            .await?
            .stdout_trimmed())
    }

    async fn dirty_paths(
        &self,
        root: &Path,
        status: &crate::status::Status,
        options: AutoStashOptions,
    ) -> Result<Vec<String>> {
        let mut paths: Vec<String> = status
            .entries
            .iter()
            .filter(|entry| {
                entry.staged != StageStatus::Unmodified
                    || !matches!(
                        entry.unstaged,
                        StageStatus::Unmodified | StageStatus::Untracked | StageStatus::Ignored
                    )
                    || (options.include_untracked && entry.unstaged == StageStatus::Untracked)
            })
            .map(|entry| entry.path.clone())
            .collect();
        if options.include_ignored {
            let ignored = self
                .pool
                .git(
                    [
                        "ls-files",
                        "--others",
                        "--ignored",
                        "--exclude-standard",
                        "-z",
                    ],
                    root,
                )
                .await?;
            for bytes in ignored.stdout.split(|&b| b == 0).filter(|b| !b.is_empty()) {
                let path = String::from_utf8_lossy(bytes).into_owned();
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }
        paths.sort();
        Ok(paths)
    }

    async fn pending_stash_for(
        &self,
        git_dir: &Path,
        branch: &str,
    ) -> Result<Option<AutoStashEntry>> {
        Ok(read_metadata(git_dir)
            .into_iter()
            .filter(|entry| !entry.consumed && entry.branch == branch)
            .max_by(|a, b| {
                a.created_at
                    .cmp(&b.created_at)
                    .then_with(|| a.token.cmp(&b.token))
            }))
    }

    async fn stash_ref_for_oid(&self, root: &Path, oid: &str) -> Result<Option<String>> {
        let out = self
            .pool
            .git(["stash", "list", "--format=%gd%x00%H"], root)
            .await?;
        for line in out.stdout_utf8().lines() {
            let mut parts = line.split('\0');
            if let (Some(stash_ref), Some(hash)) = (parts.next(), parts.next())
                && hash == oid
            {
                return Ok(Some(stash_ref.to_owned()));
            }
        }
        Ok(None)
    }

    async fn drop_stash_oid(&self, root: &Path, oid: &str) -> Result<()> {
        if let Some(stash_ref) = self.stash_ref_for_oid(root, oid).await? {
            self.pool
                .git(["stash", "drop", "-q", &stash_ref], root)
                .await?;
        }
        Ok(())
    }
}

impl GitBackend {
    /// Switch branches, automatically stashing uncommitted work under a named stash
    /// tied to the current branch and restoring the destination branch's stash on return.
    ///
    /// Stash conflicts are returned in [`StashAction::RestoreConflict`] without dropping
    /// the stash, so no work is ever lost. Any switch failure restores a byte-exact
    /// backup, leaving the working tree untouched.
    pub async fn switch_with_autostash(
        &self,
        repo: &hallmark_core::RepoId,
        target: &str,
        options: AutoStashOptions,
    ) -> Result<AutoStashSwitchOutcome> {
        require_git_capability(VcsCapability::Stash)?;
        require_git_capability(VcsCapability::Branches)?;
        let (root, git_dir) = crate::backend_repo_paths(self, repo)?;
        StashManager::new(Arc::clone(self.pool()))
            .switch_with_autostash(&root, &git_dir, target, options)
            .await
    }

    /// Restore the pending automatic stash for `branch`, if any.
    pub async fn restore_branch_stash(
        &self,
        repo: &hallmark_core::RepoId,
        branch: &str,
    ) -> Result<StashAction> {
        require_git_capability(VcsCapability::Stash)?;
        let (root, git_dir) = crate::backend_repo_paths(self, repo)?;
        StashManager::new(Arc::clone(self.pool()))
            .restore_branch_stash(&root, &git_dir, branch)
            .await
    }

    /// List unconsumed automatic stashes for a repository, newest first.
    pub async fn list_autostashes(
        &self,
        repo: &hallmark_core::RepoId,
    ) -> Result<Vec<AutoStashEntry>> {
        require_git_capability(VcsCapability::Stash)?;
        let (_, git_dir) = crate::backend_repo_paths(self, repo)?;
        Ok(StashManager::new(Arc::clone(self.pool())).list_autostashes(&git_dir))
    }

    /// Save `paths` under a lane-tied named stash before applying or unapplying a lane (#124).
    pub async fn stash_lane(
        &self,
        repo: &hallmark_core::RepoId,
        lane: &str,
        paths: &[String],
    ) -> Result<Option<AutoStashEntry>> {
        require_git_capability(VcsCapability::Stash)?;
        let (root, git_dir) = crate::backend_repo_paths(self, repo)?;
        StashManager::new(Arc::clone(self.pool()))
            .stash_lane(&root, &git_dir, lane, paths)
            .await
    }

    /// Explicitly drop one automatic stash by token (e.g. after resolving conflicts).
    pub async fn drop_autostash(&self, repo: &hallmark_core::RepoId, token: &str) -> Result<()> {
        require_git_capability(VcsCapability::Stash)?;
        let (root, git_dir) = crate::backend_repo_paths(self, repo)?;
        StashManager::new(Arc::clone(self.pool()))
            .drop_autostash(&root, &git_dir, token)
            .await
    }

    /// Parse conflicts in the working tree/index for the conflict resolver.
    pub async fn conflicts(&self, repo: &hallmark_core::RepoId) -> Result<Vec<Conflict>> {
        require_git_capability(VcsCapability::ConflictMarkers)?;
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        StashManager::new(Arc::clone(self.pool()))
            .conflicts(&root)
            .await
    }
}

/// Build the branch-tied stash label.
#[must_use]
pub fn auto_stash_label(branch: &str, token: &str) -> String {
    format!("{AUTO_STASH_PREFIX}{branch}:{token}")
}

/// Check whether the stash label belongs to Hallmark's automatic stashing.
#[must_use]
pub fn is_auto_stash_label(label: &str) -> bool {
    label.starts_with(AUTO_STASH_PREFIX)
}

/// Find 1-based start/end line numbers of Git conflict markers in `text`.
#[must_use]
pub fn parse_conflict_markers(text: &str) -> Option<(u64, u64)> {
    let mut start = None;
    for (index, line) in text.lines().enumerate() {
        let line_no = index as u64 + 1;
        if line.starts_with("<<<<<<<") && start.is_none() {
            start = Some(line_no);
        } else if line.starts_with(">>>>>>>")
            && let Some(start) = start
        {
            return Some((start, line_no));
        }
    }
    None
}

async fn restore_entry(
    pool: &ProcessPool,
    root: &Path,
    entry: &AutoStashEntry,
) -> Result<RestoreOutcome> {
    let out = pool
        .git(["stash", "apply", "--index", &entry.stash_oid], root)
        .await;
    match out {
        Ok(_) => Ok(RestoreOutcome::Clean),
        Err(GitError::CommandFailed { stdout, stderr, .. }) => {
            let diff = pool
                .git(["diff", "--name-only", "--diff-filter=U", "-z"], root)
                .await;
            let conflicted: Vec<String> = diff
                .map(|out| {
                    out.stdout
                        .split(|&b| b == 0)
                        .filter(|b| !b.is_empty())
                        .map(|b| String::from_utf8_lossy(b).into_owned())
                        .collect()
                })
                .unwrap_or_default();
            if !conflicted.is_empty() {
                return Ok(RestoreOutcome::Conflict(conflicted));
            }
            let combined = crate::commit::combine_output(&stdout, &stderr);
            let lower = combined.to_ascii_lowercase();
            if lower.contains("untracked") || lower.contains("already exists") {
                return Ok(RestoreOutcome::Conflict(entry.paths.clone()));
            }
            Ok(RestoreOutcome::Failed(combined))
        }
        Err(err) => Err(err),
    }
}

fn has_in_progress_operation(git_dir: &Path) -> bool {
    [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "rebase-merge",
        "rebase-apply",
    ]
    .iter()
    .any(|marker| git_dir.join(marker).exists())
}

fn next_token() -> String {
    let timestamp = now_unix();
    let pid = std::process::id();
    let counter = TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{timestamp:013}-{pid:08}-{counter:08x}")
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn metadata_dir(git_dir: &Path) -> PathBuf {
    git_dir.join(AUTO_STASH_DIR)
}

fn write_metadata(git_dir: &Path, entry: &AutoStashEntry) -> Result<()> {
    let dir = metadata_dir(git_dir);
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join(format!("{}.json", entry.token)),
        serde_json::to_vec_pretty(entry)?,
    )?;
    Ok(())
}

fn remove_metadata(git_dir: &Path, token: &str) -> Result<()> {
    let path = metadata_dir(git_dir).join(format!("{token}.json"));
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn read_metadata(git_dir: &Path) -> Vec<AutoStashEntry> {
    let Ok(entries) = fs::read_dir(metadata_dir(git_dir)) else {
        return Vec::new();
    };
    let mut out: Vec<AutoStashEntry> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let raw = fs::read_to_string(entry.path()).ok()?;
            serde_json::from_str::<AutoStashEntry>(&raw).ok()
        })
        .filter(|entry| !entry.consumed)
        .collect();
    out.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.token.cmp(&a.token))
    });
    out
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct BackupFile {
    path: String,
    existed: bool,
    #[cfg(unix)]
    mode: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Backup {
    token: String,
    had_index: bool,
    files: Vec<BackupFile>,
}

struct BackupHandle {
    token: String,
}

fn backup_dir(git_dir: &Path, token: &str) -> PathBuf {
    git_dir.join("hallmark-autostash-backups").join(token)
}

async fn write_backup(
    pool: &ProcessPool,
    root: &Path,
    git_dir: &Path,
    token: &str,
    paths: &[String],
) -> Result<BackupHandle> {
    let root = root.to_path_buf();
    let git_dir = git_dir.to_path_buf();
    let token = token.to_owned();
    let paths = paths.to_vec();
    pool.submit_fn(move || -> Result<BackupHandle> {
        let dir = backup_dir(&git_dir, &token);
        fs::create_dir_all(dir.join("worktree"))?;
        let had_index = git_dir.join("index").is_file();
        if had_index {
            fs::copy(git_dir.join("index"), dir.join("index"))?;
        }
        let mut files = Vec::with_capacity(paths.len());
        for path in paths {
            let rel = validate_rel_path(&path)?;
            let target = root.join(&rel);
            match fs::symlink_metadata(&target) {
                Ok(meta) if !meta.is_dir() => {
                    let bytes = fs::read(&target)?;
                    let saved = dir.join("worktree").join(&rel);
                    if let Some(parent) = saved.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::write(&saved, bytes)?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let mode = meta.permissions().mode() & 0o777;
                        fs::set_permissions(&saved, fs::Permissions::from_mode(mode))?;
                        files.push(BackupFile {
                            path: path.clone(),
                            existed: true,
                            mode: Some(mode),
                        });
                    }
                    #[cfg(not(unix))]
                    files.push(BackupFile {
                        path: path.clone(),
                        existed: true,
                    });
                }
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    files.push(BackupFile {
                        path: path.clone(),
                        existed: false,
                        #[cfg(unix)]
                        mode: None,
                    });
                }
                Err(err) => return Err(err.into()),
            }
        }
        fs::write(
            dir.join("meta.json"),
            serde_json::to_vec_pretty(&Backup {
                token: token.clone(),
                had_index,
                files,
            })?,
        )?;
        Ok(BackupHandle { token })
    })?
    .await
}

async fn restore_backup(
    pool: &ProcessPool,
    root: &Path,
    git_dir: &Path,
    handle: &BackupHandle,
) -> Result<()> {
    let root = root.to_path_buf();
    let git_dir = git_dir.to_path_buf();
    let token = handle.token.clone();
    pool.submit_fn(move || -> Result<()> {
        let dir = backup_dir(&git_dir, &token);
        let meta: Backup = serde_json::from_slice(&fs::read(dir.join("meta.json"))?)?;
        if meta.had_index {
            fs::copy(dir.join("index"), git_dir.join("index"))?;
        }
        for file in meta.files {
            let rel = validate_rel_path(&file.path)?;
            let target = root.join(&rel);
            let saved = dir.join("worktree").join(&rel);
            if file.existed {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&saved, &target)?;
                #[cfg(unix)]
                if let Some(mode) = file.mode {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&target, fs::Permissions::from_mode(mode))?;
                }
            } else if target.exists() {
                fs::remove_file(&target)?;
            }
        }
        let _ = fs::remove_dir_all(dir);
        Ok(())
    })?
    .await
}

async fn remove_backup(git_dir: &Path, token: &str) -> Result<()> {
    match fs::remove_dir_all(backup_dir(git_dir, token)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_identifies_hallmark_auto_stashes() {
        let label = auto_stash_label("feature/x", "token-1");
        assert_eq!(label, "hallmark:auto-stash:feature/x:token-1");
        assert!(is_auto_stash_label(&label));
        assert!(!is_auto_stash_label("WIP on main"));
    }

    #[test]
    fn conflict_markers_are_located() {
        let text = "line 1\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> other\nline 7\n";
        assert_eq!(parse_conflict_markers(text), Some((2, 6)));
        assert_eq!(parse_conflict_markers("clean\n"), None);
    }

    #[test]
    fn options_select_stash_inclusion_flag() {
        assert_eq!(AutoStashOptions::default().stash_flag(), None);
        assert_eq!(
            AutoStashOptions::default()
                .include_untracked(true)
                .stash_flag(),
            Some("-u")
        );
        assert_eq!(
            AutoStashOptions::default()
                .include_ignored(true)
                .stash_flag(),
            Some("-a")
        );
    }

    #[test]
    fn metadata_round_trips_json() {
        let entry = AutoStashEntry {
            token: "t1".to_owned(),
            branch: "feature".to_owned(),
            label: auto_stash_label("feature", "t1"),
            stash_oid: "abc".to_owned(),
            base_commit: Some("def".to_owned()),
            include_untracked: true,
            include_ignored: false,
            created_at: 1_700_000_000,
            paths: vec!["a.txt".to_owned()],
            consumed: false,
        };
        let json = serde_json::to_string(&entry).unwrap();
        let decoded: AutoStashEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, entry);
    }
}

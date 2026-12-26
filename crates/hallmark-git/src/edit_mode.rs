//! GitButler-style edit mode: focus and amend one commit in isolation (#123).
//!
//! Entering edit mode auto-stashes all other work via [`crate::stash::StashManager`] and
//! checks out the target commit alone (detached `HEAD`). Changes made in that checkout are
//! ordinary working-tree changes, so the Unassigned column, diff viewer, review and risk flags
//! work unchanged. Saving stages and amends the isolated commit, replays dependent commits with
//! `git rebase --onto` on a temporary branch, updates the original branch only after the rebase
//! succeeds, and restores the auto-stash. Cancelling switches back with automatic stashing so
//! edit-mode work is preserved as a named stash while the exact prior working tree is restored.
//!
//! Session metadata lives in `<git-dir>/hallmark-edit-mode/session.json`, and a single
//! `hallmark-history-undo` record captures the pre-edit `HEAD` for plain-language undo.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use hallmark_core::{Conflict, ConflictResolution, VcsCapability};
use serde::{Deserialize, Serialize};

use crate::backend::GitBackend;
use crate::detect::require_git_capability;
use crate::error::GitError;
use crate::process::{CommandSpec, ProcessPool};
use crate::rebase_ops::{
    HistoryRewriteError, PublishedApproval, RewriteOutcome, UndoRecord, current_branch,
    finish_rewrite, has_in_progress_rewrite, load_history, run_with_output, undo_path,
    undo_records,
};
use crate::stash::{AutoStashOptions, StashAction, StashManager};

const EDIT_MODE_DIR: &str = "hallmark-edit-mode";
const SESSION_FILE: &str = "session.json";

/// Persisted description of an active edit-mode session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditModeSession {
    pub token: String,
    /// Full OID of the commit being isolated.
    pub target_oid: String,
    pub target_short_id: String,
    pub target_subject: String,
    /// Branch checked out before entering (`None` when `HEAD` was detached).
    pub original_branch: Option<String>,
    pub original_head: String,
    /// Branch key under which pre-edit work was auto-stashed (`detached:<oid>` when detached).
    pub autostash_branch: String,
    pub autostash_token: Option<String>,
    /// Commits above the target on the original first-parent chain, oldest first.
    pub dependent_oids: Vec<String>,
    /// Short-lived branch used while replaying dependent commits onto the amended target.
    pub temp_branch: String,
    pub created_at: i64,
}

impl EditModeSession {
    /// Revision to check out when leaving edit mode.
    #[must_use]
    pub fn restore_target(&self) -> &str {
        self.original_branch
            .as_deref()
            .unwrap_or(&self.original_head)
    }

    /// Plain-language headline for the prominent edit-mode banner.
    #[must_use]
    pub fn banner_text(&self) -> String {
        format!(
            "Edit mode: {} {} — isolating commit with {} dependent commit(s)",
            self.target_short_id,
            self.target_subject,
            self.dependent_oids.len()
        )
    }

    /// Plain-language description recorded as a one-click undo entry on save.
    #[must_use]
    pub fn undo_description(&self) -> String {
        format!(
            "Amended {} in edit mode and rebased {} commit(s)",
            self.target_short_id,
            self.dependent_oids.len()
        )
    }
}

/// Outcome of entering, saving, cancelling or resolving conflicts in edit mode.
// The conflict variant carries both the session and the undo record for the resolver; boxing
// the payload would churn every public matcher for a rarely constructed enum.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum EditModeOutcome {
    Entered {
        session: EditModeSession,
        action: StashAction,
    },
    Saved {
        session: EditModeSession,
        action: StashAction,
        undo: UndoRecord,
    },
    /// Dependent commits hit conflicts; the rebase stays in progress for the resolver.
    Conflict {
        session: EditModeSession,
        description: String,
        conflicts: Vec<Conflict>,
        undo: UndoRecord,
    },
    Cancelled {
        session: EditModeSession,
        action: StashAction,
    },
}

/// Branch key used by `stash.rs` when `HEAD` is detached at `oid`.
#[must_use]
pub fn detached_branch_key(oid: &str) -> String {
    format!("detached:{}", &oid[..oid.len().min(8)])
}

/// Path of the persisted edit-mode session metadata.
#[must_use]
pub fn session_path(git_dir: &Path) -> PathBuf {
    git_dir.join(EDIT_MODE_DIR).join(SESSION_FILE)
}

/// Reads the active edit-mode session, if one is recorded for this working tree.
#[must_use]
pub fn active_session(git_dir: &Path) -> Option<EditModeSession> {
    let raw = fs::read_to_string(session_path(git_dir)).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_session(git_dir: &Path, session: &EditModeSession) -> std::io::Result<()> {
    let path = session_path(git_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec_pretty(session)?)
}

fn remove_session(git_dir: &Path) {
    let _ = fs::remove_file(session_path(git_dir));
}

/// Merge a separate branch-stash restore into an action returned by `switch_with_autostash`.
fn combine_restore(action: StashAction, restored: StashAction) -> StashAction {
    match (action, restored) {
        (StashAction::Stashed(stashed), StashAction::Restored(entry)) => {
            StashAction::StashedAndRestored {
                stashed,
                restored: entry,
            }
        }
        (_, restored) => restored,
    }
}

fn is_restore_action(action: &StashAction) -> bool {
    matches!(
        action,
        StashAction::Restored(_)
            | StashAction::StashedAndRestored { .. }
            | StashAction::RestoreConflict { .. }
            | StashAction::RestoreFailed { .. }
    )
}

/// Plain-language status for what happened to pre-edit work.
#[must_use]
pub fn stash_notice(action: &StashAction) -> Option<String> {
    match action {
        StashAction::Stashed(entry) => Some(format!(
            "Other work saved safely in stash {}",
            entry.label.rsplit(':').next().unwrap_or(&entry.token)
        )),
        StashAction::Restored(entry) => Some(format!(
            "Restored saved work from {}",
            entry.label.rsplit(':').next().unwrap_or(&entry.token)
        )),
        StashAction::StashedAndRestored { restored, .. } => Some(format!(
            "Saved edit work and restored prior work from {}",
            restored.label.rsplit(':').next().unwrap_or(&restored.token)
        )),
        StashAction::RestoreConflict { entry, .. } => Some(format!(
            "Prior work kept in stash {} — resolve restore conflicts",
            entry.token
        )),
        StashAction::RestoreFailed { entry, .. } => Some(format!(
            "Prior work kept in stash {} — restore failed",
            entry.token
        )),
        StashAction::None => None,
    }
}

/// Enter edit mode for `target` (full OID, short id or prefix in the linear history).
///
/// All other work is auto-stashed with a byte-exact backup before checking out the target
/// commit alone. Published commits require [`PublishedApproval::Confirmed`].
pub async fn enter_edit_mode(
    pool: &ProcessPool,
    root: &Path,
    git_dir: &Path,
    target: &str,
    approval: PublishedApproval,
) -> Result<EditModeOutcome, HistoryRewriteError> {
    require_git_capability(VcsCapability::Rebase)?;
    require_git_capability(VcsCapability::Stash)?;
    require_git_capability(VcsCapability::Branches)?;
    if has_in_progress_rewrite(git_dir) {
        return Err(HistoryRewriteError::OperationInProgress);
    }
    if active_session(git_dir).is_some() {
        return Err(HistoryRewriteError::InvalidSelection(
            "already in edit mode; save and exit or cancel first".to_owned(),
        ));
    }
    let history = load_history(pool, root).await?;
    let index = history
        .iter()
        .position(|c| c.oid == target || c.short_id == target || c.oid.starts_with(target))
        .ok_or_else(|| {
            HistoryRewriteError::InvalidSelection(format!(
                "commit {target:?} is not in the current linear history"
            ))
        })?;
    let commit = &history[index];
    let published: Vec<String> = history[..=index]
        .iter()
        .filter(|c| c.published)
        .map(|c| c.short_id.clone())
        .collect();
    if !published.is_empty() && approval != PublishedApproval::Confirmed {
        return Err(HistoryRewriteError::PublishedHistory(published.join(", ")));
    }

    let original_branch = current_branch(pool, root).await?;
    let original_head = pool
        .git(["rev-parse", "HEAD"], root)
        .await?
        .stdout_trimmed();
    let autostash_branch = original_branch
        .clone()
        .unwrap_or_else(|| detached_branch_key(&original_head));
    let dependent_oids: Vec<String> = history[..index]
        .iter()
        .rev()
        .map(|c| c.oid.clone())
        .collect();

    let switch = StashManager::new(Arc::new(pool.clone()))
        .switch_with_autostash(
            root,
            git_dir,
            &commit.oid,
            AutoStashOptions::default().include_untracked(true),
        )
        .await?;
    let autostash_token = match &switch.action {
        StashAction::Stashed(entry) | StashAction::StashedAndRestored { stashed: entry, .. } => {
            Some(entry.token.clone())
        }
        StashAction::RestoreConflict { .. } | StashAction::RestoreFailed { .. } => {
            // stash.rs kept the prior stash intact; return to the original checkout.
            let _ = pool.git(["checkout", "-q", &original_head], root).await;
            return Err(HistoryRewriteError::InvalidSelection(
                "could not restore a branch stash while entering edit mode; prior work is preserved in a named stash".to_owned(),
            ));
        }
        _ => None,
    };

    let token = next_token();
    let session = EditModeSession {
        token: token.clone(),
        target_oid: commit.oid.clone(),
        target_short_id: commit.short_id.clone(),
        target_subject: commit.subject.clone(),
        original_branch,
        original_head,
        autostash_branch,
        autostash_token,
        dependent_oids,
        temp_branch: format!("hallmark-edit-mode-{token}"),
        created_at: now_unix(),
    };
    write_session(git_dir, &session)?;
    Ok(EditModeOutcome::Entered {
        session,
        action: switch.action,
    })
}

/// Save edit mode: amend the isolated commit, rebase dependents and restore prior work.
///
/// A single undo record covering the original branch tip is written before the first write,
/// and the original branch ref moves only after all dependent commits replay cleanly.
pub async fn save_edit_mode(
    pool: &ProcessPool,
    root: &Path,
    git_dir: &Path,
    message: Option<&str>,
) -> Result<EditModeOutcome, HistoryRewriteError> {
    require_git_capability(VcsCapability::Rebase)?;
    if has_in_progress_rewrite(git_dir) {
        return Err(HistoryRewriteError::OperationInProgress);
    }
    let session = active_session(git_dir)
        .ok_or_else(|| HistoryRewriteError::InvalidSelection("not in edit mode".to_owned()))?;
    let head = pool
        .git(["rev-parse", "HEAD"], root)
        .await?
        .stdout_trimmed();
    if head != session.target_oid {
        return Err(HistoryRewriteError::InvalidSelection(format!(
            "edit mode expects HEAD at {}, found {}; use Save & exit or Cancel in the isolated checkout",
            short_oid(&session.target_oid),
            short_oid(&head)
        )));
    }

    // Record the pre-edit branch tip (not the detached target checkout) so one-click
    // undo restores the original branch/HEAD after Save & exit returns to it.
    let undo = write_session_undo_record(git_dir, &session)?;

    // Stage every working-tree change made in edit mode and amend the isolated commit.
    let stage = pool.git(["add", "-A"], root).await;
    if let Err(err) = stage {
        let _ = fs::remove_file(undo_path(git_dir, &undo.id));
        return Err(err.into());
    }
    let mut amend_args = vec!["commit".to_owned(), "--amend".to_owned(), "-q".to_owned()];
    if let Some(message) = message.filter(|m| !m.trim().is_empty()) {
        amend_args.push("-m".to_owned());
        amend_args.push(message.trim().to_owned());
    } else {
        amend_args.push("--no-edit".to_owned());
    }
    let amend_spec = CommandSpec::git(amend_args, root)?.with_env("GIT_EDITOR", "true");
    let amend = run_with_output(pool, amend_spec).await?;
    let amended_oid = pool
        .git(["rev-parse", "HEAD"], root)
        .await?
        .stdout_trimmed();
    if !amend.success() && amended_oid == session.target_oid {
        let combined = format!(
            "{}\n{}",
            amend.stdout_utf8().trim(),
            amend.stderr_utf8().trim()
        );
        if !combined.to_ascii_lowercase().contains("nothing to commit") {
            let _ = fs::remove_file(undo_path(git_dir, &undo.id));
            let _ = abort_to_prior(pool, root, git_dir, &session).await;
            return Err(HistoryRewriteError::Git(GitError::backend(format!(
                "could not amend {} in edit mode: {}",
                session.target_short_id,
                combined.trim()
            ))));
        }
    }

    let mut new_head = amended_oid.clone();
    if !session.dependent_oids.is_empty() {
        let branch_err = pool
            .git(
                ["branch", "-f", &session.temp_branch, &session.original_head],
                root,
            )
            .await;
        if let Err(err) = branch_err {
            let _ = fs::remove_file(undo_path(git_dir, &undo.id));
            let _ = abort_to_prior(pool, root, git_dir, &session).await;
            return Err(err.into());
        }
        let spec = CommandSpec::git(
            [
                "rebase",
                "--onto",
                &amended_oid,
                &session.target_oid,
                &session.temp_branch,
            ],
            root,
        )?
        .with_env("GIT_EDITOR", "true")
        .with_env("GIT_SEQUENCE_EDITOR", "true");
        let out = run_with_output(pool, spec).await?;
        let outcome = match finish_rewrite(
            pool,
            root,
            git_dir,
            &session.undo_description(),
            &undo,
            out,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                // finish_rewrite aborted the rebase and removed the undo record;
                // put the checkout and stashed work back exactly as they were.
                let _ = abort_to_prior(pool, root, git_dir, &session).await;
                return Err(err);
            }
        };
        match outcome {
            RewriteOutcome::Applied { .. } => {
                new_head = pool
                    .git(["rev-parse", "HEAD"], root)
                    .await?
                    .stdout_trimmed();
            }
            RewriteOutcome::Conflict {
                description,
                conflicts,
                ..
            } => {
                return Ok(EditModeOutcome::Conflict {
                    session,
                    description,
                    conflicts,
                    undo,
                });
            }
        }
    }

    let action = restore_prior_state(pool, root, git_dir, &session, &new_head, &undo).await?;
    Ok(EditModeOutcome::Saved {
        session,
        action,
        undo,
    })
}

/// Cancel edit mode and restore the exact prior working tree.
///
/// Edit-mode edits are not thrown away: `switch_with_autostash` saves them under a named,
/// recoverable stash (with a plain-language undo entry) before restoring the branch's stash.
pub async fn cancel_edit_mode(
    pool: &ProcessPool,
    root: &Path,
    git_dir: &Path,
) -> Result<EditModeOutcome, HistoryRewriteError> {
    let session = active_session(git_dir)
        .ok_or_else(|| HistoryRewriteError::InvalidSelection("not in edit mode".to_owned()))?;
    if has_in_progress_rewrite(git_dir) {
        crate::rebase_ops::abort_rewrite(pool, root).await?;
        let _ = pool
            .git(["checkout", "-q", &session.original_head], root)
            .await;
        let _ = pool.git(["branch", "-D", &session.temp_branch], root).await;
    }
    let action = abort_to_prior(pool, root, git_dir, &session).await?;
    Ok(EditModeOutcome::Cancelled { session, action })
}

/// Resolve conflicts from an edit-mode rebase and finish saving when complete.
pub async fn resolve_edit_mode_conflicts(
    pool: &ProcessPool,
    root: &Path,
    git_dir: &Path,
    resolutions: &[(String, ConflictResolution)],
) -> Result<EditModeOutcome, HistoryRewriteError> {
    let session = active_session(git_dir)
        .ok_or_else(|| HistoryRewriteError::InvalidSelection("not in edit mode".to_owned()))?;
    let undo = undo_records(git_dir)
        .into_iter()
        .next()
        .unwrap_or_else(|| UndoRecord {
            id: format!("edit-mode-{}", session.token),
            kind: "edit-mode".to_owned(),
            description: session.undo_description(),
            before_head: session.original_head.clone(),
            branch: session.original_branch.clone(),
            onto_before: None,
            absorb_backup: None,
            absorb_remainder: None,
            timestamp: session.created_at,
        });
    match crate::rebase_ops::resolve_rewrite_conflicts(pool, root, resolutions).await? {
        RewriteOutcome::Applied { .. } => {
            let new_head = pool
                .git(["rev-parse", "HEAD"], root)
                .await?
                .stdout_trimmed();
            let action =
                restore_prior_state(pool, root, git_dir, &session, &new_head, &undo).await?;
            Ok(EditModeOutcome::Saved {
                session,
                action,
                undo,
            })
        }
        RewriteOutcome::Conflict {
            description,
            conflicts,
            ..
        } => Ok(EditModeOutcome::Conflict {
            session,
            description,
            conflicts,
            undo,
        }),
    }
}

async fn restore_prior_state(
    pool: &ProcessPool,
    root: &Path,
    git_dir: &Path,
    session: &EditModeSession,
    new_head: &str,
    undo: &UndoRecord,
) -> Result<StashAction, HistoryRewriteError> {
    // Move the original branch before checking it out so the index and working tree
    // are reconciled to the rebased tip by checkout.
    if let Some(branch) = &session.original_branch {
        pool.git(
            ["update-ref", &format!("refs/heads/{branch}"), new_head],
            root,
        )
        .await?;
    }
    pool.git(["checkout", "-q", session.restore_target()], root)
        .await?;
    let _ = pool.git(["branch", "-D", &session.temp_branch], root).await;
    let action = StashManager::new(Arc::new(pool.clone()))
        .restore_branch_stash(root, git_dir, &session.autostash_branch)
        .await?;
    remove_session(git_dir);
    // A no-op save (no edits) leaves HEAD unchanged; don't leave a stale undo record.
    if new_head == session.original_head {
        let _ = fs::remove_file(undo_path(git_dir, &undo.id));
    }
    Ok(action)
}

async fn abort_to_prior(
    pool: &ProcessPool,
    root: &Path,
    git_dir: &Path,
    session: &EditModeSession,
) -> Result<StashAction, HistoryRewriteError> {
    let switch = StashManager::new(Arc::new(pool.clone()))
        .switch_with_autostash(
            root,
            git_dir,
            session.restore_target(),
            AutoStashOptions::default().include_untracked(true),
        )
        .await?;
    let mut action = switch.action;
    // Detached destinations use a raw OID as `to_branch` in stash.rs, while the stash
    // itself is keyed by `detached:<oid>`. Restore that stash explicitly when needed.
    if session.original_branch.is_none()
        && session.autostash_token.is_some()
        && !is_restore_action(&action)
    {
        let restored = StashManager::new(Arc::new(pool.clone()))
            .restore_branch_stash(root, git_dir, &session.autostash_branch)
            .await?;
        action = combine_restore(action, restored);
    }
    if !matches!(
        action,
        StashAction::RestoreConflict { .. } | StashAction::RestoreFailed { .. }
    ) {
        let _ = pool.git(["branch", "-D", &session.temp_branch], root).await;
        remove_session(git_dir);
    }
    Ok(action)
}

/// Write a single undo snapshot describing the pre-edit branch tip.
fn write_session_undo_record(
    git_dir: &Path,
    session: &EditModeSession,
) -> Result<UndoRecord, HistoryRewriteError> {
    let record = UndoRecord {
        id: format!(
            "edit-mode-{}-{}",
            now_unix(),
            short_oid(&session.original_head)
        ),
        kind: "edit-mode".to_owned(),
        description: session.undo_description(),
        before_head: session.original_head.clone(),
        branch: session.original_branch.clone(),
        onto_before: None,
        absorb_backup: None,
        absorb_remainder: None,
        timestamp: now_unix(),
    };
    let dir = git_dir.join("hallmark-history-undo");
    fs::create_dir_all(&dir)?;
    fs::write(
        undo_path(git_dir, &record.id),
        serde_json::to_string_pretty(&record)?,
    )?;
    Ok(record)
}

fn short_oid(oid: &str) -> &str {
    &oid[..oid.len().min(7)]
}

fn next_token() -> String {
    format!("{}-{}", now_unix(), std::process::id())
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

// Thin `GitBackend` facade so UI callers work from a registered `RepoId`.

impl GitBackend {
    /// Enter edit mode for a commit in the registered repository.
    pub async fn enter_edit_mode(
        &self,
        repo: &hallmark_core::RepoId,
        target: &str,
        approval: PublishedApproval,
    ) -> Result<EditModeOutcome, HistoryRewriteError> {
        let (root, git_dir) = crate::backend_repo_paths(self, repo)?;
        enter_edit_mode(self.pool(), &root, &git_dir, target, approval).await
    }

    /// Save and exit edit mode.
    pub async fn save_edit_mode(
        &self,
        repo: &hallmark_core::RepoId,
        message: Option<&str>,
    ) -> Result<EditModeOutcome, HistoryRewriteError> {
        let (root, git_dir) = crate::backend_repo_paths(self, repo)?;
        save_edit_mode(self.pool(), &root, &git_dir, message).await
    }

    /// Cancel edit mode and restore the prior working tree.
    pub async fn cancel_edit_mode(
        &self,
        repo: &hallmark_core::RepoId,
    ) -> Result<EditModeOutcome, HistoryRewriteError> {
        let (root, git_dir) = crate::backend_repo_paths(self, repo)?;
        cancel_edit_mode(self.pool(), &root, &git_dir).await
    }

    /// Resolve conflicts from an edit-mode rebase.
    pub async fn resolve_edit_mode_conflicts(
        &self,
        repo: &hallmark_core::RepoId,
        resolutions: &[(String, ConflictResolution)],
    ) -> Result<EditModeOutcome, HistoryRewriteError> {
        let (root, git_dir) = crate::backend_repo_paths(self, repo)?;
        resolve_edit_mode_conflicts(self.pool(), &root, &git_dir, resolutions).await
    }

    /// Active edit-mode session, if the registered repository is in edit mode.
    pub async fn edit_mode_session(
        &self,
        repo: &hallmark_core::RepoId,
    ) -> Result<Option<EditModeSession>, GitError> {
        let (_, git_dir) = crate::backend_repo_paths(self, repo)?;
        Ok(active_session(&git_dir))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stash::{AutoStashEntry, auto_stash_label};

    fn session() -> EditModeSession {
        EditModeSession {
            token: "1700000000-42".to_owned(),
            target_oid: "abcdef1234567890".to_owned(),
            target_short_id: "abcdef1".to_owned(),
            target_subject: "feat: isolate me".to_owned(),
            original_branch: Some("main".to_owned()),
            original_head: "9999999999999999".to_owned(),
            autostash_branch: "main".to_owned(),
            autostash_token: Some("token".to_owned()),
            dependent_oids: vec!["1111111111111111".to_owned()],
            temp_branch: "hallmark-edit-mode-1700000000-42".to_owned(),
            created_at: 1_700_000_000,
        }
    }

    #[test]
    fn session_metadata_round_trips() {
        let original = session();
        let json = serde_json::to_string(&original).expect("serialize");
        let decoded: EditModeSession = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, original);
        assert_eq!(decoded.restore_target(), "main");
        assert!(decoded.banner_text().contains("Edit mode: abcdef1"));
        assert!(decoded.undo_description().contains("1 commit(s)"));
    }

    #[test]
    fn detached_branch_key_matches_stash_convention() {
        assert_eq!(detached_branch_key("abcdef123456"), "detached:abcdef12");
        assert_eq!(detached_branch_key("abc"), "detached:abc");
    }

    #[test]
    fn session_path_sits_inside_git_dir() {
        let path = session_path(Path::new("/tmp/repo/.git"));
        assert_eq!(
            path,
            PathBuf::from("/tmp/repo/.git/hallmark-edit-mode/session.json")
        );
    }

    #[test]
    fn combine_restore_keeps_both_stash_and_restore_labels() {
        let stashed = StashAction::Stashed(AutoStashEntry {
            token: "a".into(),
            branch: "detached:abcdef12".into(),
            label: auto_stash_label("detached:abcdef12", "a"),
            stash_oid: "111".into(),
            base_commit: Some("abc".into()),
            include_untracked: true,
            include_ignored: false,
            created_at: 1,
            paths: vec!["x.txt".into()],
            consumed: false,
        });
        let restored = StashAction::Restored(AutoStashEntry {
            token: "b".into(),
            branch: "main".into(),
            label: auto_stash_label("main", "b"),
            stash_oid: "222".into(),
            base_commit: Some("def".into()),
            include_untracked: true,
            include_ignored: false,
            created_at: 2,
            paths: vec!["y.txt".into()],
            consumed: false,
        });
        assert!(is_restore_action(&restored));
        assert!(!is_restore_action(&stashed));
        assert!(matches!(
            combine_restore(stashed, restored),
            StashAction::StashedAndRestored { .. }
        ));
        assert!(stash_notice(&StashAction::None).is_none());
    }
}

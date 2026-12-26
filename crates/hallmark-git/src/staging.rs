//! Whole-file index operations: stage, unstage, stage all and recoverable discard.
//!
//! Every destructive discard first snapshots the index and the affected working-tree
//! file into `<git-dir>/hallmark-undo/<id>/`, serialized on the [`ProcessPool`] so the
//! snapshot cannot race with a `git` write. Undo restores that snapshot exactly,
//! including staged content and untracked files, without touching `HEAD`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use hallmark_core::{ChangeId, Operation, OperationId, OperationKind, RepoId};
use serde::{Deserialize, Serialize};

use crate::error::{GitError, Result};
use crate::paths::validate_rel_path;
use crate::process::{CommandSpec, ProcessPool};
use crate::status::{StageStatus, status_at};

/// Explicit approval gate for destructive discard operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscardApproval {
    /// Return [`GitError::ConfirmationRequired`] instead of discarding.
    RequireConfirmation,
    /// The user confirmed the discard.
    Confirmed,
}

/// Category of an undoable local snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UndoKind {
    DiscardFile,
    DiscardAll,
    /// Exact working-tree and index state saved before applying a lane (#124).
    LaneApply,
    /// Exact working-tree and index state saved before unapplying a lane (#124).
    LaneUnapply,
}

impl UndoKind {
    /// Plain-language verb for a snapshot's origin.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::DiscardFile | Self::DiscardAll => "discarding",
            Self::LaneApply => "applying a lane",
            Self::LaneUnapply => "unapplying a lane",
        }
    }
}

/// One saved working-tree file in an undo snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotFile {
    pub path: String,
    /// False when the file did not exist before the discard (untracked file).
    pub existed: bool,
}

/// Metadata for a recoverable discard snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoSnapshot {
    pub id: String,
    pub repo: RepoId,
    pub kind: UndoKind,
    pub description: String,
    pub timestamp: i64,
    pub affected: Vec<String>,
    pub files: Vec<SnapshotFile>,
    pub had_index: bool,
    pub consumed: bool,
}

impl UndoSnapshot {
    /// Domain operation identifier used by `VcsBackend::operations` / `undo`.
    #[must_use]
    pub fn operation_id(&self) -> OperationId {
        OperationId(format!("hallmark-undo:{}", self.id))
    }

    /// Convert to a normalized domain [`Operation`].
    #[must_use]
    pub fn to_operation(&self) -> Operation {
        Operation {
            id: self.operation_id(),
            kind: OperationKind::Restore,
            description: self.description.clone(),
            timestamp: self.timestamp,
            author: None,
            affected: self
                .affected
                .iter()
                .map(|path| ChangeId(path.clone()))
                .collect(),
            parents: Vec::new(),
        }
    }
}

/// Whole-file index operations for one backend instance.
#[derive(Clone, Debug)]
pub struct Staging {
    pool: Arc<ProcessPool>,
}

impl Staging {
    #[must_use]
    pub fn new(pool: Arc<ProcessPool>) -> Self {
        Self { pool }
    }

    /// Stage all changes (additions, modifications, deletions) for one path.
    pub async fn stage_file(&self, repo_root: &Path, path: &str) -> Result<()> {
        let path = validate_rel_path(path)?;
        self.pool
            .submit(CommandSpec::git(["add", "-A", "--", &path], repo_root)?)?
            .await?;
        Ok(())
    }

    /// Unstage one path, restoring its index entry to `HEAD` (or removing a newly added entry).
    pub async fn unstage_file(&self, repo_root: &Path, path: &str) -> Result<()> {
        let path = validate_rel_path(path)?;
        let reset = self
            .pool
            .submit(CommandSpec::git(
                ["reset", "-q", "HEAD", "--", &path],
                repo_root,
            )?)?
            .await;
        match reset {
            Ok(_) => Ok(()),
            Err(_) => {
                // Unborn HEAD: remove the staged entry so the file becomes untracked.
                self.pool
                    .submit(CommandSpec::git(
                        ["rm", "--cached", "-q", "--", &path],
                        repo_root,
                    )?)?
                    .await?;
                Ok(())
            }
        }
    }

    /// Stage all working-tree changes (`git add -A`).
    pub async fn stage_all(&self, repo_root: &Path) -> Result<()> {
        self.pool
            .submit(CommandSpec::git(["add", "-A"], repo_root)?)?
            .await?;
        Ok(())
    }

    /// Snapshot the exact index and working-tree bytes of `affected` before an operation.
    ///
    /// `description` overrides the default discard wording for lane apply/unapply (#124).
    pub async fn snapshot_paths(
        &self,
        repo_id: &RepoId,
        repo_root: &Path,
        git_dir: &Path,
        kind: UndoKind,
        description: Option<String>,
        affected: &[String],
    ) -> Result<UndoSnapshot> {
        let root = repo_root.to_path_buf();
        let dir = git_dir.to_path_buf();
        let id = repo_id.clone();
        let affected = affected.to_vec();
        self.pool
            .submit_fn(move || write_snapshot(&id, &root, &dir, kind, description, &affected))?
            .await
    }

    /// Restore a saved snapshot's exact bytes without consuming its timeline entry.
    ///
    /// Used to roll back a failed lane operation or to reverse the apply state when
    /// unapplying a lane while keeping the apply entry undoable in the Operations Timeline.
    pub async fn restore_exact(
        &self,
        repo_root: &Path,
        git_dir: &Path,
        snapshot: &UndoSnapshot,
    ) -> Result<UndoSnapshot> {
        let root = repo_root.to_path_buf();
        let dir = git_dir.to_path_buf();
        let snapshot = snapshot.clone();
        self.pool
            .submit_fn(move || restore_snapshot(&root, &dir, &snapshot, false))?
            .await
    }

    /// Discard all staged and unstaged changes to one file, creating an undo snapshot first.
    pub async fn discard_file(
        &self,
        repo_id: &RepoId,
        repo_root: &Path,
        git_dir: &Path,
        path: &str,
        approval: DiscardApproval,
    ) -> Result<UndoSnapshot> {
        let path = validate_rel_path(path)?;
        if approval != DiscardApproval::Confirmed {
            return Err(GitError::ConfirmationRequired { path });
        }
        let status = status_at(repo_root)?;
        let entry = status
            .entries
            .iter()
            .find(|entry| entry.path == path)
            .ok_or_else(|| GitError::backend(format!("no changes to discard for {path}")))?;
        if entry.staged == StageStatus::Unmerged || entry.unstaged == StageStatus::Unmerged {
            return Err(GitError::backend(format!(
                "{path} is conflicted; resolve the conflict before discarding"
            )));
        }

        let snapshot = self
            .create_snapshot(
                repo_id,
                repo_root,
                git_dir,
                UndoKind::DiscardFile,
                std::slice::from_ref(&path),
            )
            .await?;

        let discard: Result<()> = async {
            if entry.staged == StageStatus::Added {
                // Newly staged file that does not exist in HEAD: remove from index and worktree.
                self.pool
                    .submit(CommandSpec::git(
                        ["rm", "-q", "-f", "--", &path],
                        repo_root,
                    )?)?
                    .await?;
            } else if entry.staged != StageStatus::Unmodified {
                // Restore both index and worktree from HEAD.
                self.pool
                    .submit(CommandSpec::git(
                        ["checkout", "-q", "HEAD", "--", &path],
                        repo_root,
                    )?)?
                    .await?;
            } else if entry.unstaged == StageStatus::Untracked {
                let target = repo_root.join(&path);
                let meta = fs::symlink_metadata(&target)?;
                if meta.is_dir() {
                    return Err(GitError::backend(format!(
                        "cannot discard untracked directory: {path}"
                    )));
                }
                fs::remove_file(&target)?;
            } else if entry.unstaged != StageStatus::Unmodified {
                // Restore worktree from the index.
                self.pool
                    .submit(CommandSpec::git(
                        ["checkout", "-q", "--", &path],
                        repo_root,
                    )?)?
                    .await?;
            }
            Ok(())
        }
        .await;

        if discard.is_err() {
            let dir = snapshot_dir(git_dir, &snapshot.id);
            let _ = fs::remove_dir_all(dir);
            discard?;
        }
        Ok(snapshot)
    }

    /// List undo snapshots for a repository, newest first.
    #[must_use]
    pub fn snapshots(&self, git_dir: &Path) -> Vec<UndoSnapshot> {
        let dir = git_dir.join("hallmark-undo");
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut out: Vec<UndoSnapshot> = entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let meta = fs::read_to_string(entry.path().join("meta.json")).ok()?;
                serde_json::from_str::<UndoSnapshot>(&meta).ok()
            })
            .collect();
        out.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then_with(|| b.id.cmp(&a.id)));
        out
    }

    /// Restore the latest undo snapshot, or a specific operation/snapshot id.
    pub async fn undo(
        &self,
        repo_root: &Path,
        git_dir: &Path,
        op: Option<&OperationId>,
    ) -> Result<UndoSnapshot> {
        let mut snapshots = self.snapshots(git_dir);
        snapshots.retain(|s| !s.consumed);
        let target = match op {
            Some(id) => {
                let raw = id.0.strip_prefix("hallmark-undo:").unwrap_or(&id.0);
                snapshots
                    .into_iter()
                    .find(|s| s.id == raw)
                    .ok_or_else(|| GitError::SnapshotNotFound(id.0.clone()))?
            }
            None => snapshots
                .into_iter()
                .next()
                .ok_or_else(|| GitError::SnapshotNotFound("latest".to_owned()))?,
        };
        let root = repo_root.to_path_buf();
        let dir = git_dir.to_path_buf();
        let snapshot = target.clone();
        self.pool
            .submit_fn(move || restore_snapshot(&root, &dir, &snapshot, true))?
            .await
    }

    async fn create_snapshot(
        &self,
        repo_id: &RepoId,
        repo_root: &Path,
        git_dir: &Path,
        kind: UndoKind,
        affected: &[String],
    ) -> Result<UndoSnapshot> {
        self.snapshot_paths(repo_id, repo_root, git_dir, kind, None, affected)
            .await
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

static SNAPSHOT_COUNTER: AtomicU64 = AtomicU64::new(0);

fn snapshot_dir(git_dir: &Path, id: &str) -> PathBuf {
    git_dir.join("hallmark-undo").join(id)
}

fn write_snapshot(
    repo_id: &RepoId,
    repo_root: &Path,
    git_dir: &Path,
    kind: UndoKind,
    description: Option<String>,
    affected: &[String],
) -> Result<UndoSnapshot> {
    let timestamp = now_unix();
    let nonce = std::process::id();
    let counter = SNAPSHOT_COUNTER.fetch_add(1, Ordering::Relaxed);
    let id = format!(
        "{timestamp:013}-{nonce:08}-{counter:08x}-{:08x}",
        ffnv1a_slice(&timestamp.to_le_bytes())
    );
    let snap = snapshot_dir(git_dir, &id);
    fs::create_dir_all(snap.join("worktree"))?;

    let index_path = git_dir.join("index");
    let had_index = index_path.is_file();
    if had_index {
        fs::copy(&index_path, snap.join("index"))?;
    }

    let mut files = Vec::with_capacity(affected.len());
    for path in affected {
        let target = repo_root.join(path);
        let existed = match fs::symlink_metadata(&target) {
            Ok(meta) if !meta.is_dir() => {
                let bytes = fs::read(&target)?;
                let saved = snap.join("worktree").join(path);
                if let Some(parent) = saved.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&saved, bytes)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(
                        &saved,
                        fs::Permissions::from_mode(meta.permissions().mode() & 0o777),
                    )?;
                }
                true
            }
            Ok(_) => false,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => return Err(GitError::Io(err)),
        };
        files.push(SnapshotFile {
            path: path.clone(),
            existed,
        });
    }

    let description = description.unwrap_or_else(|| {
        if affected.len() == 1 {
            format!("Discard changes to {}", affected[0])
        } else {
            format!("Discard changes to {} files", affected.len())
        }
    });
    let snapshot = UndoSnapshot {
        id,
        repo: repo_id.clone(),
        kind,
        description,
        timestamp,
        affected: affected.to_vec(),
        files,
        had_index,
        consumed: false,
    };
    fs::write(
        snap.join("meta.json"),
        serde_json::to_vec_pretty(&snapshot)?,
    )?;
    Ok(snapshot)
}

fn restore_snapshot(
    repo_root: &Path,
    git_dir: &Path,
    snapshot: &UndoSnapshot,
    consume: bool,
) -> Result<UndoSnapshot> {
    let snap = snapshot_dir(git_dir, &snapshot.id);
    if !snap.join("meta.json").is_file() {
        return Err(GitError::SnapshotNotFound(snapshot.id.clone()));
    }
    if snapshot.had_index {
        fs::copy(snap.join("index"), git_dir.join("index"))?;
    }
    for file in &snapshot.files {
        let target = repo_root.join(&file.path);
        let saved = snap.join("worktree").join(&file.path);
        if file.existed {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&saved, &target)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&saved)?.permissions().mode() & 0o777;
                fs::set_permissions(&target, fs::Permissions::from_mode(mode))?;
            }
        } else if target.exists() {
            fs::remove_file(&target)?;
        }
    }
    let mut updated = snapshot.clone();
    if consume {
        updated.consumed = true;
        fs::write(snap.join("meta.json"), serde_json::to_vec_pretty(&updated)?)?;
    }
    Ok(updated)
}

fn ffnv1a_slice(bytes: &[u8]) -> u32 {
    let mut hash = 0x811c_9dc5_u32;
    for byte in bytes {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_round_trips_json() {
        let snapshot = UndoSnapshot {
            id: "snap-1".to_owned(),
            repo: RepoId("git:1".to_owned()),
            kind: UndoKind::DiscardFile,
            description: "Discard changes to a.txt".to_owned(),
            timestamp: 1_700_000_000,
            affected: vec!["a.txt".to_owned()],
            files: vec![SnapshotFile {
                path: "a.txt".to_owned(),
                existed: true,
            }],
            had_index: true,
            consumed: false,
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        let decoded: UndoSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, snapshot);
        assert_eq!(decoded.operation_id().0, "hallmark-undo:snap-1");
        assert_eq!(decoded.to_operation().kind, OperationKind::Restore);
    }
}

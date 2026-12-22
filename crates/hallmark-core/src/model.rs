//! Core VCS domain entities: `Repo`, `Change`, `Branch`, `Bookmark`, `Worktree`,
//! `Operation` and `Conflict`.

use serde::{Deserialize, Serialize};

use crate::{
    ChangeId, CommitId, Diff, OperationId, RefName, RepoId, WorktreeId,
    capabilities::{ForgeKind, VcsKind},
};

/// A remote configured on a repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remote {
    /// Remote name, e.g. `origin`.
    pub name: String,
    /// Fetch/push URL.
    pub url: String,
    /// Forge inferred from the URL, if recognized.
    pub forge: Option<ForgeKind>,
}

/// A repository opened by a backend.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repo {
    pub id: RepoId,
    pub name: String,
    /// Canonical path to the working tree, or to the repository directory for
    /// bare repositories. Forward-slash separated string for cross-platform fixtures.
    pub root: String,
    pub kind: VcsKind,
    pub remotes: Vec<Remote>,
    /// Currently checked-out ref, if any (jj working-copy changes have no branch).
    pub head: Option<RefName>,
    /// For jj: the repo is colocated with a Git repo in the same directory.
    pub colocated: bool,
    /// Currently active worktree.
    pub worktree: Option<WorktreeId>,
}

/// Author or committer identity. No credentials or tokens are ever stored here.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Author {
    pub name: String,
    pub email: String,
}

/// What a [`Change`] represents in the backend's model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    /// An immutable committed change (Git commit or jj commit).
    #[default]
    Commit,
    /// Git working tree relative to HEAD, not staged.
    Unstaged,
    /// Git staging index relative to HEAD.
    Staged,
    /// jj working-copy change: mutable, always present, no staging index.
    WorkingCopy,
    /// Combined diff (e.g. stacked changes or a review range).
    Aggregate,
}

/// High-level status of a change for display in the Changes view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeStatus {
    #[default]
    Clean,
    Untracked,
    Modified,
    Staged,
    Conflicted,
    Empty,
}

/// A unit of review: a commit, a Git staged/unstaged bucket, or a jj
/// working-copy change. Backends map their native representation onto this type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub id: ChangeId,
    /// Concrete commit id, if this change has been committed.
    pub commit_id: Option<CommitId>,
    /// Parent commit ids (empty for the root change).
    pub parents: Vec<CommitId>,
    pub kind: ChangeKind,
    pub status: ChangeStatus,
    /// First line of the commit description or jj description.
    pub title: String,
    /// Full commit message or jj description.
    pub description: String,
    pub author: Option<Author>,
    /// Creation or last-update time as Unix seconds.
    pub timestamp: Option<i64>,
    /// jj bookmarks pointing at (or ancestors of) this change.
    pub bookmarks: Vec<Bookmark>,
    /// Git branches pointing at this change.
    pub branches: Vec<Branch>,
    pub diff: Diff,
    /// True for the mutable working-copy change (`WorkingCopy` or Git working tree).
    pub is_working_copy: bool,
    /// True when the change contains unresolved conflicts.
    pub has_conflicts: bool,
}

impl Change {
    /// Whether this change is mutable and can be amended/rebased in place.
    pub fn is_mutable(&self) -> bool {
        self.is_working_copy
            || matches!(
                self.kind,
                ChangeKind::WorkingCopy | ChangeKind::Staged | ChangeKind::Unstaged
            )
    }
}

/// Git-style branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Branch {
    /// Short name, e.g. `main`.
    pub name: String,
    /// Fully qualified ref, e.g. `refs/heads/main`.
    pub ref_name: RefName,
    pub target: Option<CommitId>,
    /// Upstream tracking ref, e.g. `refs/remotes/origin/main`.
    pub upstream: Option<RefName>,
    pub ahead: u64,
    pub behind: u64,
    pub is_head: bool,
    /// Server-side protection (from forge settings), if known.
    pub protected: bool,
}

/// jj-style bookmark: a movable name that follows the working-copy change when
/// it is created or moved from that change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
    pub name: String,
    pub target: Option<CommitId>,
    /// Remote name when this bookmark exists on a remote (e.g. `origin`).
    pub remote: Option<String>,
    /// True when the bookmark is tracked by jj and moves with the working copy.
    pub is_tracked: bool,
}

/// Lifecycle state of a worktree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeStatus {
    #[default]
    Active,
    Prunable,
    Locked,
    Missing,
}

/// One working tree (the main checkout or a linked Git worktree / jj workspace).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Worktree {
    pub id: WorktreeId,
    /// Canonical path with forward slashes.
    pub path: String,
    /// Checked-out ref, if any.
    pub head: Option<RefName>,
    /// jj working-copy change id for this workspace.
    pub working_copy: Option<ChangeId>,
    pub status: WorktreeStatus,
    pub is_main: bool,
}

/// Category of an operation in a backend's history (jj op log or Git reflog).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    Commit,
    Amend,
    Rebase,
    Squash,
    Split,
    Absorb,
    Restore,
    Undo,
    Redo,
    Push,
    Pull,
    Fetch,
    Merge,
    BranchCreate,
    BranchDelete,
    BookmarkMove,
    Stash,
    WorktreeAdd,
    WorktreeRemove,
    ConflictResolve,
    Checkout,
}

/// A record from the backend's operation log (jj op log or Git reflog), used by
/// "plain-language undo" and history views.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
    pub id: OperationId,
    pub kind: OperationKind,
    pub description: String,
    /// Unix seconds.
    pub timestamp: i64,
    pub author: Option<Author>,
    /// Changes or commits affected by the operation.
    pub affected: Vec<ChangeId>,
    /// Parent operation ids (jj op log is a DAG; Git reflog is linear).
    pub parents: Vec<OperationId>,
}

/// Which side of a conflict to prefer when auto-resolving.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictSide {
    Ours,
    Theirs,
    Base,
    Both,
}

/// Resolution state of a conflict.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictStatus {
    #[default]
    Unresolved,
    Resolved,
    Skipped,
}

/// A conflict in a file. Git exposes conflict markers in the working tree; jj
/// records conflicts as first-class materialized snapshots with `ours`/`theirs`/`base`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    /// Stable identifier within a change, e.g. `{change_id}:{path}:{index}`.
    pub id: String,
    pub path: String,
    pub change_id: ChangeId,
    pub status: ConflictStatus,
    /// 1-based marker bounds in the materialized file, when known.
    pub marker_start: Option<u64>,
    pub marker_end: Option<u64>,
    /// Conflicting segments. `None` for additions/deletions on that side.
    pub ours: Option<String>,
    pub theirs: Option<String>,
    pub base: Option<String>,
    /// Suggested merged content, if the backend can compute one.
    pub resolved_text: Option<String>,
    pub preferred_side: Option<ConflictSide>,
}

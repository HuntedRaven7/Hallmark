//! Shared domain model and backend/forge trait contracts for Hallmark:
//! `Repo`, `Change`, `Diff` (file → hunk → line), `Branch`/`Bookmark`, `Worktree`,
//! `Operation`, `Conflict`, [`CapabilitySet`], [`VcsBackend`] and [`ForgeProvider`].
//!
//! Every domain type derives `serde::Serialize` and `serde::Deserialize` so the
//! same structures serve fixtures, backend conformance tests and the agent
//! interface. See [docs/PLAN.md](../../../docs/PLAN.md) and
//! [ADR 0002](../../../docs/adr/0002-domain-model.md) for the architecture.

#![forbid(unsafe_code)]

mod capabilities;
mod diff;
mod error;
mod forge;
mod ids;
mod model;
mod traits;

pub use capabilities::{
    Capability, CapabilitySet, ForgeCapabilities, ForgeCapability, ForgeKind, VcsCapabilities,
    VcsCapability, VcsKind,
};
pub use diff::{
    BinaryDiff, Diff, DiffLine, DiffStats, FileDiff, FileMode, FileStatus, Hunk, LineKind,
    LineRange, Rename,
};
pub use error::{CoreError, Result};
pub use forge::{
    CheckRun, CheckStatus, Comment, DiffSide, NewComment, PullRequest, PullRequestFilter,
    ReviewEvent, ReviewState, Reviewer,
};
pub use ids::{ChangeId, CommitId, OperationId, RefName, RepoId, WorktreeId};
pub use model::{
    Author, Bookmark, Branch, Change, ChangeKind, ChangeStatus, Conflict, ConflictSide,
    ConflictStatus, Operation, OperationKind, Remote, Repo, Worktree, WorktreeStatus,
};
pub use traits::{
    ConflictResolution, ForgeProvider, HunkSelection, VcsBackend, require_forge, require_vcs,
};

/// Name of this crate, useful for diagnostics and capability reporting.
pub const NAME: &str = "hallmark-core";

#[cfg(test)]
mod tests;

//! Git backend: `gix` for reads (repo open, status, revwalk, trees, blob diffs) and
//! the `git` CLI for writes (staging, rebase, stash, worktree, reflog, cherry-pick,
//! rerere), executed through a bounded process pool so the UI never blocks.
//!
//! ## Module layout
//!
//! | Module | Responsibility |
//! |---|---|
//! | [`backend`] | [`GitBackend`] (`VcsBackend` impl) and first-class entry points |
//! | [`detect`] | Git/jj/bare/worktree detection, binary lookup and capability guard |
//! | [`error`] | [`GitError`] and result alias |
//! | [`paths`] | Cross-platform path normalization and repository ids |
//! | [`process`] | Bounded `git` CLI process pool, cancellation and progress streaming |
//! | [`repos`] | Open/init/clone, add many, recent list, quick switcher, worktrees |
//! | [`staging`] | Whole-file stage/unstage/stage all, confirmed discard, undo snapshots |
//! | [`status`] | Fast `gix` status and porcelain v1 rendering |
//! | [`watch`] | Native filesystem watcher with debounced status refresh |
//!
//! Later M1 issues (#18–#30) can add dedicated modules (diffs, branches, history,
//! conflicts, undo, push/fetch) and wire them into [`backend`] without changing the
//! core process pool, detection or registry APIs.

#![forbid(unsafe_code)]

pub mod backend;
pub mod detect;
pub mod error;
pub mod paths;
pub mod process;
pub mod repos;
pub mod staging;
pub mod status;
pub mod watch;

pub use backend::{GitBackend, GitBackendConfig};
pub use detect::{
    BinaryStatus, VcsDetection, detect_git, detect_vcs, ensure_git, ensure_vcs_binary, find_binary,
    git_capabilities, missing_vcs_binary_error,
};
pub use error::{GitError, Result};
pub use process::{
    CancelToken, CommandOutput, CommandSpec, ProcessPool, ProcessPoolConfig, ProcessTicket,
};
pub use repos::{
    AddOutcome, CloneOptions, CloneProgress, CloneStage, MatchField, RecentRepo, RepoMatch,
    RepoRegistry,
};
pub use staging::{DiscardApproval, SnapshotFile, Staging, UndoKind, UndoSnapshot};
pub use status::{STATUS_LATENCY_TARGET, StageStatus, Status, StatusEntry, status_at};
pub use watch::{RepoWatcher, WatchConfig, WatchNotification};

/// Name of this crate, useful for diagnostics and capability reporting.
pub const NAME: &str = "hallmark-git";

#[cfg(test)]
mod tests {
    use super::NAME;

    #[test]
    fn crate_name_is_stable() {
        assert_eq!(NAME, "hallmark-git");
    }
}

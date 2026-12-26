//! Git backend: `gix` for reads (repo open, status, revwalk, trees, blob diffs) and
//! the `git` CLI for writes (staging, rebase, stash, worktree, reflog, cherry-pick,
//! rerere), executed through a bounded process pool so the UI never blocks.
//!
//! ## Module layout
//!
//! | Module | Responsibility |
//! |---|---|
//! | [`backend`] | [`GitBackend`] (`VcsBackend` impl) and first-class entry points |
//! | [`branch`] | Branch create, switch, rename, delete, remote branches and palette commands |
//! | [`commit`] | Commit, amend, sign-off, GPG/SSH signing, hooks and message templates |
//! | [`conflict_resolve`] | Guided three-way conflict resolution, rerere and one-click continue/abort |
//! | [`detect`] | Git/jj/bare/worktree detection, binary lookup and capability guard |
//! | [`edit_mode`] | Isolated commit edit mode: autostash, amend, dependent rebase and undo (#123) |
//! | [`error`] | [`GitError`] and result alias |
//! | [`partial_stage`] | Hunk- and line-level staging via `git apply --cached` on synthesized patches |
//! | [`paths`] | Cross-platform path normalization and repository ids |
//! | [`pr_checkout`] | One-click PR checkout into a linked worktree (#44) |
//! | [`process`] | Bounded `git` CLI process pool, cancellation and progress streaming |
//! | [`rebase_ops`] | Scripted rebase todo reorder/squash, ordered cherry-pick, conflicts and undo |
//! | [`repos`] | Open/init/clone, add many, recent list, quick switcher, worktrees |
//! | [`staging`] | Whole-file stage/unstage/stage all, confirmed discard, undo snapshots |
//! | [`stash`] | Branch-tied automatic stashing, conflict surfacing and safety backups |
//! | [`status`] | Fast `gix` status and porcelain v1 rendering |
//! | [`sync`] | Push, pull, fetch, ahead/behind counts and plain-language auth errors |
//! | [`undo`] | Plain-language undo from reflog, discard snapshots and stash backups |
//! | [`watch`] | Native filesystem watcher with debounced status refresh |
//! | [`worktree_ops`] | Worktree dashboard rows, creation and safe removal |
//!
//! Later M1 issues (#18–#30) can add dedicated modules (diffs, history)
//! and wire them into [`backend`] without changing the core process pool,
//! detection or registry APIs.

#![forbid(unsafe_code)]

pub mod backend;
pub mod branch;
pub mod commit;
pub mod conflict_resolve;
pub mod detect;
pub mod edit_mode;
pub mod error;
/// Visual commit graph built from `gix` revwalk, with lane layout and filters.
pub mod history;
pub mod partial_stage;
pub mod paths;
pub mod pr_checkout;
pub mod process;
pub mod rebase_ops;
pub mod repos;
pub mod stacked;
pub mod staging;
pub mod stash;
pub mod status;
pub mod sync;
pub mod undo;
pub mod watch;
pub mod worktree_ops;

pub use backend::{GitBackend, GitBackendConfig};
pub use branch::{
    BRANCH_COMMANDS, BranchInfo, BranchSwitchOutcome, DeleteBranchApproval, DeleteBranchOutcome,
    GitCommandSpec, branch_command, safe_rev, search_branch_commands,
};
pub use commit::{
    CONVENTIONAL_COMMIT_TYPES, CommitOptions, CommitOutcome, Commits, SigningConfig, SigningMode,
    conventional_commit_hint, is_conventional_commit, load_commit_template,
    strip_template_comments,
};
pub use conflict_resolve::{
    ConflictAbortOutcome, ConflictContinueOutcome, ConflictKind, ConflictOperation,
    ConflictResolver, ConflictSession, ConflictView, RerereStatus, StashConflictSession,
    StashPopOutcome, classify_conflict, count_conflict_blocks, detect_operation,
    has_conflict_markers, is_binary_blob, is_marker_line, parse_cat_file_batch,
    parse_marker_sections, parse_unmerged_index, resolve_stage_bytes,
};
pub use detect::{
    BinaryStatus, VcsDetection, detect_git, detect_vcs, ensure_git, ensure_vcs_binary, find_binary,
    git_capabilities, missing_vcs_binary_error,
};
pub use edit_mode::{EditModeOutcome, EditModeSession, active_session as active_edit_mode_session};
pub use error::{GitError, Result};
pub use partial_stage::{PartialStaging, diff_args};
pub use pr_checkout::{
    PR_REF_PREFIX, PrCheckout, PrCheckoutManager, PrCheckoutSpec, PrCheckoutTracking, PrHeadSource,
    checkout_not_found, is_full_oid, resolve_worktree_path, validate_branch_name,
};
pub use process::{
    CancelToken, CommandOutput, CommandSpec, ProcessPool, ProcessPoolConfig, ProcessTicket,
};
pub use rebase_ops::{
    CherryPickOutcome, CherryPickPreview, CommitInfo, DetachSpec, EmptyCommitPolicy,
    HistoryRewriteError, PublishedApproval, RewriteKind, RewriteOutcome, RewritePreview,
    UndoRecord,
};
pub use repos::{
    AddOutcome, CloneOptions, CloneProgress, CloneStage, MatchField, RecentRepo, RepoMatch,
    RepoRegistry,
};
pub use stacked::{
    AncestryEdge, LocalStack, LocalStackGraph, RestackApproval, RestackFailure, RestackOutcome,
    RestackReport, StackBranch, StackBranchSnapshot, StackError, StackLink, StackOps,
    StackTopology, build_local_stack_graph, mark_needs_restack, short_branch_name,
};
pub use staging::{DiscardApproval, SnapshotFile, Staging, UndoKind, UndoSnapshot};
pub use stash::{
    AUTO_STASH_PREFIX, AutoStashEntry, AutoStashOptions, AutoStashSwitchOutcome, StashAction,
    StashManager, auto_stash_label, is_auto_stash_label, parse_conflict_markers,
};
pub use status::{STATUS_LATENCY_TARGET, StageStatus, Status, StatusEntry, status_at};
pub use sync::{
    ForcePushApproval, PullStrategy, PushOptions, Sync, SyncReport, SyncStatus,
    explain_sync_failure,
};
pub use undo::{
    ReflogRow, UndoEntry, UndoEntryKind, UndoManager, UndoOutcome, UndoPlan, describe_discard,
    describe_reflog, parse_reflog, undo_description,
};
pub use watch::{RepoWatcher, WatchConfig, WatchNotification};
pub use worktree_ops::{
    WorktreeError, WorktreeLink, WorktreeRemovalApproval, WorktreeRow, load_links, save_link,
};

/// Resolve `(working_tree_root, git_dir)` for a registered repository.
///
/// Shared by the `impl GitBackend` blocks in dedicated feature modules.
pub(crate) fn backend_repo_paths(
    backend: &GitBackend,
    repo: &hallmark_core::RepoId,
) -> Result<(std::path::PathBuf, std::path::PathBuf)> {
    use hallmark_core::CoreError;

    let managed = backend
        .registry()
        .managed(repo)
        .ok_or_else(|| CoreError::NotFound {
            kind: "repository",
            id: repo.0.clone(),
        })?;
    let root = std::path::PathBuf::from(&managed.repo.root);
    let git_dir = managed
        .detection
        .git_dir
        .clone()
        .unwrap_or_else(|| root.join(".git"));
    Ok((root, git_dir))
}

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

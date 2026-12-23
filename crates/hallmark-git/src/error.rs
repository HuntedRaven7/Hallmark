//! Error type for the Git backend, with clear diagnostics for missing VCS binaries
//! and user-facing guards (cancellation, discard confirmation).

use hallmark_core::{CoreError, VcsKind};
use thiserror::Error;

/// Result alias for `hallmark-git` internals.
pub type Result<T> = std::result::Result<T, GitError>;

/// Errors produced by `hallmark-git`.
#[derive(Debug, Error)]
pub enum GitError {
    /// The `git` executable is not available on `PATH`.
    #[error(
        "git executable not found on PATH; install Git and ensure `git` is available, then restart Hallmark"
    )]
    GitBinaryMissing,

    /// A repository of the given VCS kind was found, but its CLI is not installed.
    #[error(
        "{kind:?} repository detected at {path}, but `{binary}` is not available on PATH; install {binary} to work with this repository"
    )]
    VcsBinaryMissing {
        kind: VcsKind,
        path: String,
        binary: &'static str,
    },

    /// A user cancellation token fired while a process was running or queued.
    #[error("operation cancelled")]
    Cancelled,

    /// The bounded process pool has no free worker or queue slot right now.
    #[error("git process pool is busy; try again shortly")]
    PoolBusy,

    /// A destructive operation requires explicit confirmation before proceeding.
    #[error("confirmation required before discarding {path}")]
    ConfirmationRequired { path: String },

    /// A force push requires explicit confirmation before proceeding.
    #[error(
        "force push of {branch} to {remote} requires confirmation (--force-with-lease protects other people's commits)"
    )]
    ForcePushConfirmation { branch: String, remote: String },

    /// Deleting an unmerged branch requires explicit confirmation.
    #[error("branch {name} is not fully merged; {warning}")]
    UnmergedBranchDelete { name: String, warning: String },

    /// A requested undo snapshot does not exist (or was already consumed).
    #[error("undo snapshot not found: {0}")]
    SnapshotNotFound(String),

    /// A `git` command exited unsuccessfully.
    #[error("git {args} failed in {cwd}: {stderr}")]
    CommandFailed {
        args: String,
        cwd: String,
        status: Option<i32>,
        stdout: String,
        stderr: String,
    },

    /// A filesystem watcher could not be created or registered.
    #[error("filesystem watch error: {0}")]
    Watch(String),

    /// Other backend failures.
    #[error("{0}")]
    Backend(String),

    /// Shared domain error (including capability guards and `NotFound`).
    #[error(transparent)]
    Core(#[from] CoreError),

    /// Underlying I/O failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// Undo snapshot metadata serialization failure.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl GitError {
    /// Construct a [`GitError::Backend`] from any displayable message.
    pub fn backend(msg: impl Into<String>) -> Self {
        Self::Backend(msg.into())
    }
}

impl From<GitError> for CoreError {
    fn from(err: GitError) -> Self {
        match err {
            GitError::Core(core) => core,
            other => CoreError::Backend(other.to_string()),
        }
    }
}

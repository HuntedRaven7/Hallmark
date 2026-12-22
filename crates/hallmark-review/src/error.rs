//! Error type for the review model, risk engine and verification runner.

use thiserror::Error;

/// Errors returned by `hallmark-review` APIs.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ReviewError {
    /// Per-repo configuration is malformed (e.g. empty command, unsafe cwd,
    /// suppression without a reason).
    #[error("invalid review config: {0}")]
    InvalidConfig(String),
    /// A verification command could not be started or completed.
    #[error("verification error: {0}")]
    Command(String),
    /// An I/O error while streaming output or spawning a process.
    #[error("io error: {0}")]
    Io(String),
    /// The verification was cancelled by the caller or timed out.
    #[error("verification cancelled")]
    Cancelled,
}

/// Convenience result alias for `hallmark-review`.
pub type Result<T> = std::result::Result<T, ReviewError>;

impl From<std::io::Error> for ReviewError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

//! Errors produced by the agent interface. Never contain tokens or secret values.

use thiserror::Error;

/// Result alias for `hallmark-agent`.
pub type Result<T> = std::result::Result<T, AgentError>;

/// Errors from review context, JSON-RPC dispatch, approvals and local transport.
#[derive(Debug, Error)]
pub enum AgentError {
    /// The requested repository is not present in the review context.
    #[error("unknown repository: {0}")]
    UnknownRepo(String),
    /// The requested change is not present in the review context.
    #[error("unknown change: {0}")]
    UnknownChange(String),
    /// The requested pull request is not present in the review context.
    #[error("unknown pull request: {0}")]
    UnknownPullRequest(u64),
    /// Arguments did not satisfy the versioned tool schema.
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    /// A mutating tool lacks the per-repo permission.
    #[error("permission denied: {permission} is not granted for {repo}")]
    PermissionDenied {
        repo: String,
        permission: &'static str,
    },
    /// Human approval has not been granted for this exact request.
    #[error("human approval required for {0}")]
    ApprovalRequired(String),
    /// The approval id is unknown, already consumed or does not match the request.
    #[error("invalid approval: {0}")]
    InvalidApproval(String),
    /// The review context could not fulfill the request.
    #[error("review context error: {0}")]
    Context(String),
    /// Local socket / stdio framing or I/O failure.
    #[error("transport error: {0}")]
    Transport(String),
    /// Loopback token authentication failure or invalid listener configuration.
    #[error("authentication error: {0}")]
    Authentication(String),
    /// Keyring or token storage failure.
    #[error("token store error: {0}")]
    TokenStore(String),
}

impl From<serde_json::Error> for AgentError {
    fn from(error: serde_json::Error) -> Self {
        Self::InvalidRequest(error.to_string())
    }
}

impl From<std::io::Error> for AgentError {
    fn from(error: std::io::Error) -> Self {
        Self::Transport(error.to_string())
    }
}

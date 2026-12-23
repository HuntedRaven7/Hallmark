//! MCP server over stdio, an authenticated loopback local socket (Unix socket /
//! Windows named pipe), per-repo permissions and the approval extension point.
//! Never binds to `0.0.0.0`.
//!
//! Agents are treated as another reviewer: Hallmark has no chat or prompt
//! console. See [ADR 0005](../../../docs/adr/0005-agent-review-interface.md)
//! and [docs/agent-protocol.md](../../../docs/agent-protocol.md).

#![forbid(unsafe_code)]

pub mod approval;
pub mod checkpoints;
pub mod context;
pub mod error;
pub mod mcp;
pub mod permissions;
pub mod schema;
pub mod socket;
pub mod token;

pub use approval::{
    ApprovalDecision, ApprovalGate, ApprovalRequest, ApprovalRequiredResult, ApprovalStore,
    DenyAll, InMemoryPermissionStore, PermissionStore, PreApproved, RequireHumanApproval,
};
pub use context::{
    ChangesSinceReview, CommentArgs, DiffSelector, InMemoryReviewContext, MutationKind,
    RecordReviewArgs, ReviewContext, ReviewRecord, ReviewSnapshot,
};
pub use error::{AgentError, Result};
pub use mcp::{AgentServer, ToolInvocation};
pub use socket::LoopbackServer;
pub use token::{LoopbackConfig, LoopbackEndpoint, TokenStore};

/// Name of this crate, useful for diagnostics and capability reporting.
pub const NAME: &str = "hallmark-agent";

#[cfg(test)]
mod tests {
    use super::NAME;

    #[test]
    fn crate_name_is_stable() {
        assert_eq!(NAME, "hallmark-agent");
    }
}

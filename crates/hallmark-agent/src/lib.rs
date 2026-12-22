//! MCP server over stdio, an authenticated loopback local socket (Unix socket / Windows
//! named pipe), per-repo permissions and checkpoints. Never binds to `0.0.0.0`.
//!
//! See [docs/PLAN.md](../../../docs/PLAN.md) for the architecture.

#![forbid(unsafe_code)]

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

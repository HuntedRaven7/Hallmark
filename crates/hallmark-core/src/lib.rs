//! Shared domain model for Hallmark: `Repo`, `Change`, `Diff` (file → hunk → line),
//! `Branch`/`Bookmark`, `Worktree`, `Operation`, `Conflict`, and capability sets.
//!
//! See [docs/PLAN.md](../../../docs/PLAN.md) for the architecture.

#![forbid(unsafe_code)]

/// Name of this crate, useful for diagnostics and capability reporting.
pub const NAME: &str = "hallmark-core";

#[cfg(test)]
mod tests {
    use super::NAME;

    #[test]
    fn crate_name_is_stable() {
        assert_eq!(NAME, "hallmark-core");
    }
}

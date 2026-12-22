//! Git backend: `gix` for reads (repo open, status, revwalk, trees, blob diffs) and
//! the `git` CLI for writes (staging, rebase, stash, worktree, reflog, cherry-pick,
//! rerere), executed through a bounded process pool so the UI never blocks.
//!
//! See [docs/PLAN.md](../../../docs/PLAN.md) for the architecture.

#![forbid(unsafe_code)]

pub mod detect;
pub mod error;
pub mod paths;
pub mod process;
pub mod status;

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

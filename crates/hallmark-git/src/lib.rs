//! Git backend: `gix` for reads (repo open, revwalk, trees, blob diffs, status) and
//! the `git` CLI for writes (staging via `git apply --cached`, rebase, stash, worktree,
//! reflog, cherry-pick, rerere), executed through a process pool so the UI never blocks.
//!
//! See [docs/PLAN.md](../../../docs/PLAN.md) for the architecture.

#![forbid(unsafe_code)]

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

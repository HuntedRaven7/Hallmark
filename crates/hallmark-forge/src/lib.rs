//! `ForgeProvider` trait and direct-API providers for GitHub (REST + GraphQL), GitLab,
//! Forgejo and Gitea. Credentials are imported from `gh`, `glab` and `tea` as a convenience,
//! never a runtime dependency.
//!
//! This crate also owns the shared [`http`] client and [`credentials`] store that all
//! providers build on (M3 issues #38 and #40).
//!
//! See [docs/PLAN.md](../../../docs/PLAN.md) for the architecture.

#![forbid(unsafe_code)]

pub mod credentials;
pub mod http;

/// Name of this crate, useful for diagnostics and capability reporting.
pub const NAME: &str = "hallmark-forge";

#[cfg(test)]
mod tests {
    use super::NAME;

    #[test]
    fn crate_name_is_stable() {
        assert_eq!(NAME, "hallmark-forge");
    }
}

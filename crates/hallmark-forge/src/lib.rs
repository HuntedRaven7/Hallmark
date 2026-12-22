//! `ForgeProvider` trait and direct-API providers for GitHub (REST + GraphQL), GitLab,
//! Forgejo and Gitea. Credentials are imported from `gh`, `glab` and `tea` as a convenience,
//! never a runtime dependency.
//!
//! See [docs/PLAN.md](../../../docs/PLAN.md) for the architecture.

#![forbid(unsafe_code)]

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

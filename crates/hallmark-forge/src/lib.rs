//! `ForgeProvider` trait and direct-API providers for GitHub (REST + GraphQL), GitLab,
//! Forgejo and Gitea. Credentials are imported from `gh`, `glab` and `tea` as a convenience,
//! never a runtime dependency.
//!
//! This crate also owns the shared [`http`] client and [`credentials`] store that all
//! providers build on (M3 issues #38 and #40), plus GitHub sign-in, `gh` import and
//! multi-account management (M3 issues #39 and #41).
//!
//! See [docs/PLAN.md](../../../docs/PLAN.md) for the architecture and
//! [ADR 0004](../../../docs/adr/0004-github-auth-and-accounts.md) for auth design.

#![forbid(unsafe_code)]

pub mod accounts;
pub mod auth;
pub mod credentials;
pub mod forgejo;
pub mod gitea;
pub mod github;
pub mod gitlab;
pub mod glab_import;
pub mod http;
pub mod tea_import;
pub mod unified_inbox;

mod gitea_family;
mod rest_common;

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

//! First-class, opt-in Jujutsu backend behind the same `VcsBackend` trait with explicit
//! capability flags. Hallmark never creates `.jj/` without user consent.
//!
//! See [docs/PLAN.md](../../../docs/PLAN.md) for the architecture.

#![forbid(unsafe_code)]

pub mod version;

pub use version::{JjVersion, MIN_JJ_VERSION, VersionCheck};

/// Name of this crate, useful for diagnostics and capability reporting.
pub const NAME: &str = "hallmark-jj";

#[cfg(test)]
mod tests {
    use super::NAME;

    #[test]
    fn crate_name_is_stable() {
        assert_eq!(NAME, "hallmark-jj");
    }
}

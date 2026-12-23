//! Review model, risk flags, verification runner and "since last review" tracking.
//!
//! | Module | Purpose |
//! |---|---|
//! | [`annotations`] | Structured agent findings, provenance and intent grouping |
//! | [`error`] | [`ReviewError`] and result alias |
//! | [`risk`] | Pluggable, per-repo configurable risk flags with file/line anchors and suppressions |
//! | [`verify`] | Configured test commands, streaming output, cancellation and stale-result tracking |
//!
//! See [docs/PLAN.md](../../../docs/PLAN.md) for the architecture.

#![forbid(unsafe_code)]

/// Name of this crate, useful for diagnostics and capability reporting.
pub const NAME: &str = "hallmark-review";

pub mod annotations;
pub mod error;
pub mod risk;
pub mod verify;

#[cfg(test)]
mod tests;

pub use error::{Result, ReviewError};

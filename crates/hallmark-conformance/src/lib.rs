//! Shared cross-backend conformance suite and property-based invariants (#37, #71).
//!
//! [`suite`] defines one backend-agnostic conformance suite that talks only to
//! [`hallmark_core::VcsBackend`] and the filesystem, plus explicit setup hooks for
//! backend-specific situations (Git's staging index, jj's op log, conflict fixtures).
//! Every check declares its required capabilities; checks whose capabilities are
//! absent are reported as `Skipped` with a printed reason rather than silently
//! passing or failing. Methods that are declared by the trait but not yet
//! implemented by a concrete backend are reported as `Pending` with a printed
//! reason so CI stays green while still surfacing exactly what did and did not run.
//!
//! [`pbt`] provides a fixed-seed `proptest` configuration (with an extended
//! nightly mode) and pure strategies for generating valid diffs and text edits
//! used by the integration suites in `tests/`.
//!
//! Invoke both suites with:
//!
//! ```sh
//! cargo test -p hallmark-conformance --locked -- --nocapture
//! HALLMARK_PBT_EXTENDED=1 cargo test -p hallmark-conformance --locked -- --nocapture
//! ```

#![forbid(unsafe_code)]

pub mod pbt;
pub mod suite;

pub use suite::{
    CheckResult, CheckStatus, ConformanceHooks, ConformanceReport, ConformanceScenario, NoHooks,
    run_all,
};

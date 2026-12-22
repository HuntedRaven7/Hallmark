//! Shared test harness for Hallmark (M0 Foundation, issue #13).
//!
//! | Module | Purpose |
//! |---|---|
//! | [`git`] | Real git fixture repos: scripted history, merges, conflicts, CRLF, no-newline-at-EOF, binary, renames, bare remotes |
//! | [`jj`] | Optional colocated `jj` fixtures, gated on `jj` being on `PATH` |
//! | [`strategy`] | `proptest` strategies for histories, file contents and diffs |
//! | [`headless`] | Headless Rune helper: `--script`, `--tree` assertions, PNG snapshot comparison |
//!
//! The `proptest` crate is re-exported as [`proptest`] so downstream crates can add
//! `hallmark-test` as a dev-dependency and write property tests without managing another pin.
//!
//! ```no_run
//! use hallmark_test::{git::GitFixture, strategy, headless};
//!
//! let fixture = GitFixture::new()?;
//! let repo = fixture.edge_case_repo("edges")?;
//! assert_eq!(repo.log()?.len(), 2);
//! let app = headless::HeadlessApp::discover()?;
//! let run = app.capture(fixture.root())?;
//! run.tree()?.assert_key("hallmark-window")?;
//! # Ok::<(), hallmark_test::TestError>(())
//! ```

#![forbid(unsafe_code)]

pub mod error;
pub mod git;
pub mod headless;
pub mod jj;
mod process;
pub mod strategy;

pub use error::{CommandOutput, Result, TestError};
pub use proptest;

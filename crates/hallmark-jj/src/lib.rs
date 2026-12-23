//! First-class, opt-in Jujutsu backend behind the same `VcsBackend` trait with explicit
//! capability flags. Hallmark never creates `.jj/` without user consent.
//!
//! | Module | Purpose |
//! |---|---|
//! | [`backend`] | [`JjBackend`]: `VcsBackend` implementation and jj-specific helpers |
//! | [`cli`] | Bounded explicit-argv `jj` CLI runner |
//! | [`conflict`] | First-class jj conflicts and materialized marker parsing |
//! | [`conformance`] | Shareable `VcsBackend` conformance suite (also used by #37) |
//! | [`detect`] | Read-only `.jj/` detection, opt-in colocation prompt and approval |
//! | [`diff`] | `jj diff --git` → shared `Diff` parser |
//! | [`gix_reads`] | `gix` reads of colocated Git remotes/HEAD, `jj` CLI fallback |
//! | [`bookmarks`] | Bookmark create/move/delete/track/push and UI command model |
//! | [`history_edit`] | Split (file/hunk/line), squash and absorb |
//! | [`undo`] | Plain-language operation-log undo and restore-to |
//! | [`template`] | jj 0.48.0 JSON templates for all read paths |
//! | [`version`] | `jj` binary version detection and minimum version enforcement |
//!
//! See [docs/PLAN.md](../../../docs/PLAN.md) for the architecture.

#![forbid(unsafe_code)]

pub mod backend;
pub mod bookmarks;
pub mod cli;
pub mod conflict;
pub mod conformance;
pub mod detect;
pub mod diff;
pub mod gix_reads;
pub mod history_edit;
pub mod template;
pub mod undo;
pub mod version;

pub use backend::JjBackend;
pub use bookmarks::{BookmarkCommand, BookmarkCommandResult, BookmarkView};
pub use cli::JjCli;
pub use detect::{
    ColocationApproval, ColocationPrompt, DetectionReport, find_git_root, find_jj_root,
};
pub use history_edit::{AbsorbRequest, SplitRequest, SplitResult, SplitSelection, SquashRequest};
pub use undo::UndoEntry;
pub use version::{JjVersion, MIN_JJ_VERSION, VersionCheck};

/// Name of this crate, useful for diagnostics and capability reporting.
pub const NAME: &str = "hallmark-jj";

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_core::{CapabilitySet, VcsBackend, VcsCapabilities, VcsCapability};

    #[test]
    fn crate_name_is_stable() {
        assert_eq!(NAME, "hallmark-jj");
    }

    #[test]
    fn capabilities_match_jj_reference_profile() {
        let caps = JjBackend::default().capabilities();
        assert_eq!(caps, CapabilitySet::vcs(VcsCapabilities::jj()));
        assert!(!caps.supports_vcs(VcsCapability::StagingIndex));
        assert!(!caps.supports_vcs(VcsCapability::PartialStaging));
        assert!(!caps.supports_vcs(VcsCapability::Stash));
        for cap in [
            VcsCapability::WorkingCopyChange,
            VcsCapability::Bookmarks,
            VcsCapability::OpLog,
            VcsCapability::Split,
            VcsCapability::Absorb,
            VcsCapability::Colocated,
            VcsCapability::FirstClassConflicts,
        ] {
            assert!(caps.supports_vcs(cap), "missing {cap}");
        }
    }

    #[test]
    fn backend_is_object_safe() {
        let backend: &dyn VcsBackend = &JjBackend::default();
        assert_eq!(backend.name(), "jj");
    }
}

//! Cross-backend conformance suite against real `git` and `jj` repositories.
//!
//! The exact same [`hallmark_conformance::run_all`] suite runs against both
//! backends, with backend-specific setup supplied through [`ConformanceHooks`].
//! Capability-gated checks print explicit skip reasons; checks whose backing
//! trait method is not yet implemented are reported as pending with a printed
//! reason. This file also runs the suite over generated `proptest` histories.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;

use hallmark_conformance::{ConformanceHooks, ConformanceScenario, pbt, run_all};
use hallmark_core::{
    ChangeId, CoreError, RepoId, Result, VcsBackend, VcsCapabilities, VcsCapability, VcsKind,
    require_vcs,
};
use hallmark_git::{DiscardApproval, GitBackend, process::block_on};
use hallmark_jj::JjBackend;
use hallmark_test::git::GitFixture;
use hallmark_test::jj::{JjFixture, is_available};
use hallmark_test::{proptest::prelude::*, strategy::history_spec};

const UNDO_FILE: &str = "undo.txt";
const UNDO_CONTENT: &str = "undo-me\n";

/// Git-specific setup: stage the working copy before committing, and create a
/// recoverable discard snapshot to exercise the reflog-style undo path.
#[derive(Debug)]
struct GitHooks {
    backend: GitBackend,
}

impl ConformanceHooks for GitHooks {
    fn before_commit(&self, repo: &RepoId) -> Result<()> {
        block_on(self.backend.stage_all(repo)).map_err(CoreError::from)
    }

    fn prepare_undo(&self, repo: &RepoId, root: &Path) -> Result<()> {
        fs::write(root.join(UNDO_FILE), UNDO_CONTENT)
            .map_err(|err| CoreError::Backend(err.to_string()))?;
        block_on(
            self.backend
                .discard_file(repo, UNDO_FILE, DiscardApproval::Confirmed),
        )
        .map_err(CoreError::from)?;
        if root.join(UNDO_FILE).exists() {
            return Err(CoreError::Backend(
                "git discard did not remove the working-copy file".to_owned(),
            ));
        }
        Ok(())
    }

    fn verify_undo(&self, root: &Path) -> Result<()> {
        let restored = fs::read_to_string(root.join(UNDO_FILE))
            .map_err(|err| CoreError::Backend(err.to_string()))?;
        if restored != UNDO_CONTENT {
            return Err(CoreError::Backend(format!(
                "git undo did not restore {UNDO_FILE}: {restored:?}"
            )));
        }
        Ok(())
    }
}

/// jj-specific setup: the working copy itself is committed, and a working-copy
/// write creates a new op-log operation that `jj undo` reverts.
#[derive(Debug)]
struct JjHooks {
    backend: JjBackend,
}

impl ConformanceHooks for JjHooks {
    fn prepare_undo(&self, repo: &RepoId, root: &Path) -> Result<()> {
        fs::write(root.join(UNDO_FILE), UNDO_CONTENT)
            .map_err(|err| CoreError::Backend(err.to_string()))?;
        // Force a working-copy snapshot so the op log records this write.
        block_on(self.backend.diff(repo, &ChangeId::new("@"))).map(|_| ())
    }

    fn verify_undo(&self, root: &Path) -> Result<()> {
        if root.join(UNDO_FILE).exists() {
            return Err(CoreError::Backend(
                "jj undo did not revert the last op-log operation".to_owned(),
            ));
        }
        Ok(())
    }
}

fn setup_jj_identity(fixture: &JjFixture) {
    fixture
        .jj(["config", "set", "--repo", "user.name", "Hallmark Test"])
        .unwrap();
    fixture
        .jj([
            "config",
            "set",
            "--repo",
            "user.email",
            "test@hallmark.invalid",
        ])
        .unwrap();
}

fn jj_conflict_fixture() -> JjFixture {
    let fixture = JjFixture::new().unwrap().expect("jj on PATH");
    setup_jj_identity(&fixture);
    fixture.write_text("shared.txt", "base\n").unwrap();
    fixture.describe("base").unwrap();
    fixture.new_change().unwrap();
    fixture.write_text("shared.txt", "left\n").unwrap();
    fixture.describe("left").unwrap();
    let left = fixture
        .jj(["log", "--no-graph", "-r", "@", "-T", "change_id ++ \"\\n\""])
        .unwrap()
        .stdout
        .trim()
        .to_owned();
    fixture.jj(["new", "@-"]).unwrap();
    fixture.write_text("shared.txt", "right\n").unwrap();
    fixture.describe("right").unwrap();
    let right = fixture
        .jj(["log", "--no-graph", "-r", "@", "-T", "change_id ++ \"\\n\""])
        .unwrap()
        .stdout
        .trim()
        .to_owned();
    fixture.jj(["new", &left, &right, "-m", "merge"]).unwrap();
    fixture
}

#[tokio::test]
async fn git_backend_passes_shared_conformance_suite() {
    let fixture = GitFixture::new().unwrap();
    let repo = fixture.init("conformance-git").unwrap();
    // A committed conflict-marker file supplies the Git conflict-marker fixture.
    repo.write_text(
        "shared.txt",
        "<<<<<<< HEAD\nmain change\n=======\nother change\n>>>>>>> other\n",
    )
    .unwrap();
    repo.commit_all("base").unwrap();

    let backend = GitBackend::new();
    let hooks = GitHooks {
        backend: GitBackend::clone(&backend),
    };
    let report = run_all(
        &backend,
        &ConformanceScenario {
            root: repo.path(),
            kind: VcsKind::Git,
            working_copy_id: "WORKTREE",
            ref_name: Some("main"),
            conflict: Some(("HEAD", "shared.txt")),
            hooks: &hooks,
        },
    )
    .await;
    report.assert_no_failures();
    assert!(
        report.passed().len() >= 8,
        "conformance suite did not exercise enough Git checks:\n{}",
        report.summary()
    );
    // Capability-gated checks must print skip reasons for Git's missing flags.
    assert!(report.skipped().iter().any(|c| c.name == "bookmarks"));
    assert!(report.skipped().iter().any(|c| c.name == "undo_op_log"));
    assert!(
        report
            .skipped()
            .iter()
            .any(|c| c.name == "working_copy_change")
    );
}

#[tokio::test]
async fn jj_backend_passes_shared_conformance_suite() {
    let Some(fixture) = JjFixture::new().unwrap() else {
        eprintln!("SKIP jj conformance suite: jj not on PATH");
        return;
    };
    assert!(is_available());
    setup_jj_identity(&fixture);
    fixture.bookmark_create("main").unwrap();

    let backend = JjBackend::new().unwrap();
    let hooks = JjHooks {
        backend: GitBackend::clone(&backend),
    };
    let report = run_all(
        &backend,
        &ConformanceScenario {
            root: fixture.repo(),
            kind: VcsKind::Jj,
            working_copy_id: "@",
            ref_name: Some("main"),
            conflict: None,
            hooks: &hooks,
        },
    )
    .await;
    report.assert_no_failures();
    assert!(
        report.passed().len() >= 12,
        "conformance suite did not exercise enough jj checks:\n{}",
        report.summary()
    );
    // Capability-gated checks must print skip reasons for jj's missing flags.
    assert!(report.skipped().iter().any(|c| c.name == "staged_diff"));
    assert!(
        report
            .skipped()
            .iter()
            .any(|c| c.name == "staging_round_trip")
    );
    assert!(report.skipped().iter().any(|c| c.name == "undo_reflog"));
    assert!(report.skipped().iter().any(|c| c.name == "branches"));
}

#[tokio::test]
async fn jj_backend_passes_conformance_with_first_class_conflicts() {
    if !is_available() {
        eprintln!("SKIP jj conflict conformance: jj not on PATH");
        return;
    }
    let fixture = jj_conflict_fixture();
    let backend = JjBackend::new().unwrap();
    let hooks = JjHooks {
        backend: GitBackend::clone(&backend),
    };
    let report = run_all(
        &backend,
        &ConformanceScenario {
            root: fixture.repo(),
            kind: VcsKind::Jj,
            working_copy_id: "@",
            ref_name: None,
            conflict: Some(("@-", "shared.txt")),
            hooks: &hooks,
        },
    )
    .await;
    report.assert_no_failures();
    assert!(
        report
            .passed()
            .iter()
            .any(|c| c.name == "conflicts_first_class"),
        "expected first-class conflict check to pass:\n{}",
        report.summary()
    );
}

#[test]
fn capability_gating_reports_explicit_unsupported_flags() {
    let git = VcsCapabilities::git();
    let jj = VcsCapabilities::jj();
    for cap in [
        VcsCapability::StagingIndex,
        VcsCapability::PartialStaging,
        VcsCapability::Branches,
        VcsCapability::Reflog,
    ] {
        assert!(git.get(cap), "git should support {cap}");
        assert!(!jj.get(cap), "jj should not support {cap}");
        let err = require_vcs("jj", hallmark_core::CapabilitySet::vcs(jj), &[cap])
            .expect_err("jj must reject missing capability");
        assert!(err.to_string().contains(cap.name()), "{err}");
    }
    for cap in [
        VcsCapability::WorkingCopyChange,
        VcsCapability::Bookmarks,
        VcsCapability::OpLog,
        VcsCapability::FirstClassConflicts,
    ] {
        assert!(jj.get(cap), "jj should support {cap}");
        assert!(!git.get(cap), "git should not support {cap}");
        let err = require_vcs("git", hallmark_core::CapabilitySet::vcs(git), &[cap])
            .expect_err("git must reject missing capability");
        assert!(err.to_string().contains(cap.name()), "{err}");
    }
}

proptest! {
    #![proptest_config(pbt::config(8))]

    /// The shared conformance suite passes on arbitrary generated Git histories
    /// (LF/CRLF, no-newline-at-EOF, binary files, deletions and renames).
    #[test]
    fn conformance_holds_over_generated_histories(spec in history_spec(2)) {
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.scripted_history("pbt-conformance", &spec).expect("history");
        let backend = GitBackend::new();
        let hooks = GitHooks { backend: backend.clone() };
        let report = block_on(run_all(
            &backend,
            &ConformanceScenario {
                root: repo.path(),
                kind: VcsKind::Git,
                working_copy_id: "WORKTREE",
                ref_name: Some("main"),
                conflict: None,
                hooks: &hooks,
            },
        ));
        prop_assert!(
            report.all_passed(),
            "conformance failed for generated history {:?}:\n{}",
            spec,
            report.summary()
        );
    }
}

//! End-to-end tests against real git fixture repositories.

mod common;

use std::sync::{Arc, Mutex};

use hallmark_review::risk::{
    FlagKind, RefUpdate, RepoState, RiskConfig, RiskEngine, RiskThresholds,
};
use hallmark_review::verify::{
    CommandOutcome, OutputEvent, OutputStream, VerificationStatus, VerificationStore,
    VerifyCommand, VerifyConfig, VerifyRequest, VerifyRunner, VerifyTarget,
};
use hallmark_test::git::GitFixture;

use common::parse_unified_diff;

#[test]
fn risk_flags_and_verification_against_a_real_git_fixture() {
    let fixture = GitFixture::new().unwrap();
    let repo = fixture.init("review-e2e").unwrap();

    repo.write_text("README.md", "demo repo\n").unwrap();
    repo.write_text(
        "Cargo.toml",
        "[package]\nname = \"demo\"\n\n[dependencies]\n",
    )
    .unwrap();
    repo.write_text("Cargo.lock", "# lock\n").unwrap();
    repo.write_text(
        ".github/workflows/ci.yml",
        "name: CI\non: [push]\njobs:\n  test:\n    runs-on: ubuntu-latest\n",
    )
    .unwrap();
    repo.write_text(
        "tests/app.test.ts",
        "describe('app', () => {\n  it('works', () => {});\n  it('also works', () => {});\n});\n",
    )
    .unwrap();
    repo.write_text("src/config.rs", "pub const MODE: &str = \"safe\";\n")
        .unwrap();
    repo.write_text("scripts/run.sh", "#!/bin/sh\necho ok\n")
        .unwrap();
    repo.git(["add", "--", "scripts/run.sh"]).unwrap();
    repo.git(["update-index", "--chmod=-x", "--", "scripts/run.sh"])
        .unwrap();
    let base = repo.commit_all("base commit").unwrap();

    // Second commit exercises all risk categories.
    repo.write_text(
        "Cargo.toml",
        "[package]\nname = \"demo\"\n\n[dependencies]\nserde = \"1\"\n",
    )
    .unwrap();
    repo.write_text(
        "Cargo.lock",
        "# lock\n[[package]]\nname = \"serde\"\nchecksum = \"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\"\n",
    )
    .unwrap();
    repo.write_text(
        ".github/workflows/ci.yml",
        "name: CI\non: [push]\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo changed\n",
    )
    .unwrap();
    repo.write_text(
        "tests/app.test.ts",
        "describe('app', () => {\n  it.skip('works', () => {});\n});\n",
    )
    .unwrap();
    repo.write_text(
        "src/config.rs",
        "pub const MODE: &str = \"safe\";\nconst KEY: &str = \"AKIAIOSFODNN7EXAMPLE\";\n",
    )
    .unwrap();
    for path in [
        "Cargo.toml",
        "Cargo.lock",
        ".github/workflows/ci.yml",
        "tests/app.test.ts",
        "src/config.rs",
    ] {
        repo.stage(path).unwrap();
    }
    repo.git(["update-index", "--chmod=+x", "--", "scripts/run.sh"])
        .unwrap();
    let head = repo
        .commit("add dep, skip test, secret, CI change, chmod")
        .unwrap();
    assert_ne!(base, head);

    let raw = repo
        .git(["diff", "--unified=3", "--no-renames", &base, &head])
        .unwrap();
    let diff = parse_unified_diff(&raw.stdout);
    diff.validate().unwrap();
    assert!(
        diff.files.len() >= 6,
        "parsed files: {:?}",
        diff.files.len()
    );

    let mut state = RepoState::default().with_published_ref("refs/heads/main", base.clone());
    state.record_update(RefUpdate::force_push("refs/heads/main", base, head.clone()));
    let config = RiskConfig {
        thresholds: RiskThresholds {
            max_files: 20,
            max_lines_changed: 400,
            max_single_file_lines: 250,
        },
        ..RiskConfig::default()
    };
    let report = RiskEngine::default().analyze(&diff, &state, &config);
    for kind in [
        FlagKind::DeletedTest,
        FlagKind::SkippedTest,
        FlagKind::NewDependency,
        FlagKind::LockfileChurn,
        FlagKind::PossibleSecret,
        FlagKind::CiConfigChange,
        FlagKind::PublishedHistoryRewritten,
        FlagKind::PermissionChange,
    ] {
        assert!(
            report.by_kind(kind).next().is_some(),
            "missing flag {kind:?} in {:?}",
            report.flags
        );
    }
    assert!(report.by_kind(FlagKind::PossibleSecret).all(|f| {
        !serde_json::to_string(f)
            .unwrap()
            .contains("AKIAIOSFODNN7EXAMPLE")
    }));
    assert!(
        report
            .flags
            .iter()
            .all(|f| !f.anchors.is_empty() && !f.message.is_empty())
    );

    // Verify step: real commands executed in the fixture repo, streamed output,
    // result tied to the exact commit, then marked stale when the diff changes.
    let events: Arc<Mutex<Vec<OutputEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_events = events.clone();
    let runner = VerifyRunner::with_sink(Arc::new(move |event| {
        sink_events.lock().unwrap().push(event);
    }));
    let verify_config = VerifyConfig {
        commands: vec![
            VerifyCommand::new("git status", "git", ["status", "--porcelain"]),
            VerifyCommand::new("git head", "git", ["rev-parse", "HEAD"]),
        ],
        stop_on_failure: true,
    };
    let target = VerifyTarget::from_commit(head.clone());
    let verification = runner
        .run(VerifyRequest::new(
            repo.path(),
            verify_config.clone(),
            target.clone(),
        ))
        .unwrap();
    assert_eq!(verification.status, VerificationStatus::Passed);
    assert_eq!(verification.target, target);
    assert_eq!(verification.results.len(), 2);
    assert!(
        verification
            .results
            .iter()
            .all(|r| r.outcome == CommandOutcome::Passed && r.exit_code == Some(0))
    );
    assert!(verification.results[1].stdout.trim() == head);
    assert!(
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.stream == OutputStream::Stdout && e.line == head)
    );

    let mut store = VerificationStore::default();
    store.record(verification);
    assert!(store.latest_fresh().is_some());

    // Change the diff: the recorded verification must be marked stale.
    repo.write_text("README.md", "demo repo changed\n").unwrap();
    let changed = repo.commit_all("change readme").unwrap();
    let raw2 = repo
        .git(["diff", "--unified=3", "--no-renames", &head, &changed])
        .unwrap();
    let diff2 = parse_unified_diff(&raw2.stdout);
    diff2.validate().unwrap();
    assert!(store.invalidate_if_diff_changed(&diff2));
    assert!(store.latest().unwrap().stale);
    assert!(store.latest_fresh().is_none());

    // A fresh verification of the new diff clears staleness.
    let fresh = runner
        .run(VerifyRequest::new(
            repo.path(),
            verify_config,
            VerifyTarget::from_diff(&diff2),
        ))
        .unwrap();
    store.record(fresh);
    assert!(!store.latest().unwrap().stale);
    assert!(store.latest_fresh().is_some());
    assert!(store.for_target(&VerifyTarget::from_diff(&diff2)).is_some());
}

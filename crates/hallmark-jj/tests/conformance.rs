//! Shareable conformance suite executed against `JjBackend`.
//!
//! [`hallmark_jj::conformance::run_all`] is public so #37 can run the exact same
//! suite against `GitBackend` on real repositories.

use hallmark_core::VcsKind;
use hallmark_jj::{
    JjBackend,
    conformance::{ConformanceScenario, run_all},
};
use hallmark_test::jj::{JjFixture, is_available};

fn setup_identity(fixture: &JjFixture) {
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

#[tokio::test]
async fn jj_backend_passes_shared_conformance_suite() {
    let Some(fixture) = JjFixture::new().unwrap() else {
        eprintln!("skipping jj conformance suite: jj not on PATH");
        return;
    };
    assert!(is_available());
    setup_identity(&fixture);
    fixture.bookmark_create("main").unwrap();

    let backend = JjBackend::new().unwrap();
    let report = run_all(
        &backend,
        &ConformanceScenario {
            root: fixture.repo(),
            kind: VcsKind::Jj,
            working_copy_id: "@",
            ref_name: Some("main"),
            conflict: None,
        },
    )
    .await;
    report.assert_all_passed();
}

#[tokio::test]
async fn jj_backend_passes_conformance_with_first_class_conflicts() {
    let Some(fixture) = JjFixture::new().unwrap() else {
        eprintln!("skipping jj conflict conformance: jj not on PATH");
        return;
    };
    setup_identity(&fixture);

    // Build a 2-sided conflict in the working copy:
    // base -> left, base -> right, merge(left, right).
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

    let backend = JjBackend::new().unwrap();
    let report = run_all(
        &backend,
        &ConformanceScenario {
            root: fixture.repo(),
            kind: VcsKind::Jj,
            working_copy_id: "@",
            ref_name: None,
            conflict: Some(("@", "shared.txt")),
        },
    )
    .await;
    report.assert_all_passed();
}

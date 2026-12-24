//! M7 Workspace UI — lane cards, vertical commit rails and staged drop zone (#118).
//!
//! Drives headless Rune `--snap`, `--tree` and scripted shortcuts/taps against real Git fixtures
//! and demo session tabs. Assertions target PNG dimensions, zero layout warnings, element-tree
//! keys/text and dynamic properties rather than host-specific PNG baselines.

#![forbid(unsafe_code)]

use hallmark_test::git::GitFixture;
use hallmark_test::headless::{HeadlessApp, HeadlessRun};

use crate::common::{
    PNG_HEIGHT, PNG_WIDTH, app, assert_snapshot, capture, capture_script, repo_app,
};

const SCENARIO: &str = "m7-lane-cards";

fn assert_capture(run: &HeadlessRun) {
    let tree = run.tree().expect("element tree");
    tree.assert_no_warnings().unwrap_or_else(|e| panic!("{SCENARIO}: {e}"));
    let png = run.png().expect("PNG snapshot");
    assert_png_size(&png.path, PNG_WIDTH, PNG_HEIGHT).expect("Rune scale 2");
}

fn tabs_app(count: usize) -> HeadlessApp {
    app()
        .arg("--hallmark-tabs")
        .arg(count.to_string())
        .arg("--hallmark-view")
        .arg("lane-board")
}

fn labels(tree: &hallmark_test::headless::ElementTree) -> Vec<&str> {
    tree.elements
        .iter()
        .filter_map(|e| e.label.as_deref())
        .collect()
}

#[test]
fn m7_lane_header_metrics_and_order_toggle() {
    let builder = tabs_app(5);
    let initial = capture(&builder, SCENARIO, "header");
    assert_snapshot(&initial, SCENARIO, "header");
    let tree = initial.tree().expect("header tree");
    for key in [
        "lane-board",
        "lane-header-0",
        "lane-kind-icon-0",
        "lane-ahead-behind-0",
        "lane-unpushed-0",
        "lane-pr-badge-0",
        "lane-ci-0",
        "lane-risk-0",
        "lane-push-0",
        "lane-create-pr-0",
        "lane-view-pr-0",
        "lane-drop-zone-0",
        "lane-start-commit-0",
        "lane-commit-rail-0",
        "lane-commit-rail-stroke-0",
    ] {
        tree.assert_key(key).expect("lane header key");
    }
    let header_labels = labels(tree);
    for expected in [
        "Start a commit...",
        "Push (lane.push)",
        "Create PR (lane.create_pr)",
        "View PR (lane.view_pr)",
        "Start a commit (lane.start_commit)",
    ] {
        assert!(
            header_labels.iter().any(|l| l.contains(expected)),
            "missing lane header label {expected:?}"
        );
    }
    tree.assert_text("lane-order-0", "oldest to newest")
        .expect("default oldest-to-newest order");

    let toggled = capture_script(
        &builder,
        SCENARIO,
        "order-toggle",
        "m7_lane_order.json",
        40,
        5,
    );
    assert_snapshot(&toggled, SCENARIO, "order-toggle");
    toggled
        .tree()
        .expect("order toggle tree")
        .assert_text("lane-order-0", "newest to oldest")
        .expect("toggle switches commit rail order");
    assert!(
        toggled
            .tree()
            .expect("order toggle tree")
            .assert_any_text("Commit rail order: newest to oldest")
            .is_ok(),
        "order toggle reports status"
    );
}

#[test]
fn m7_pr_buttons_respect_capability_and_approval_gates() {
    let builder = tabs_app(5);
    let gate = capture_script(
        &builder,
        SCENARIO,
        "pr-gate",
        "m7_lane_pr_gate.json",
        50,
        5,
    );
    assert_snapshot(&gate, SCENARIO, "pr-gate");
    let tree = gate.tree().expect("PR gate tree");
    assert!(
        tree.assert_any_text("View PR #3").is_ok(),
        "approved forge capability opens the linked PR: {}",
        crate::common::tree_text(&gate)
    );
    assert!(
        tree.assert_any_text("Create PR unavailable").is_ok(),
        "PR lane cannot create another PR"
    );
}

/// Creates a Git fixture with upstream, two commits and a staged lane change.
fn lane_repo_fixture(fixture: &GitFixture, name: &str) -> hallmark_test::git::GitRepo {
    let remote = fixture
        .bare_remote(&format!("{name}-origin.git"))
        .expect("bare remote");
    let repo = fixture.clone_remote(&remote, name).expect("clone");
    repo.write_text("README.md", "Hallmark lane fixture\n")
        .expect("write README");
    repo.commit_all("base: fixture").expect("base commit");
    repo.push("origin", "main").expect("push base");
    repo.fetch("origin").expect("fetch");
    repo.set_upstream("main", "origin").expect("upstream");
    repo.write_text("src/lane.rs", "pub fn lane() {}\n")
        .expect("write lane");
    repo.commit_all("feat: first lane commit").expect("first commit");
    repo.write_text("src/rail.rs", "pub fn rail() {}\n")
        .expect("write staged file");
    repo.stage("src/rail.rs").expect("stage lane change");
    repo
}

#[test]
fn m7_commit_rail_expansion_and_commit_editor_on_real_repo() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = lane_repo_fixture(&fixture, "m7-lane-rails");
    let builder = repo_app(repo.path(), None)
        .arg("--hallmark-tabs")
        .arg("2")
        .arg("--hallmark-view")
        .arg("lane-board");

    let initial = capture(&builder, SCENARIO, "repo-rails");
    assert_snapshot(&initial, SCENARIO, "repo-rails");
    let tree = initial.tree().expect("repo rails tree");
    for key in [
        "assignment-row-0",
        "hunk-drag-handle-0",
        "lane-drag-handle-0",
        "lane-drop-zone-0",
        "lane-commit-rail-0",
        "lane-commit-rail-stroke-0",
        "commit-drag-handle-0-0",
        "commit-card-0-0",
    ] {
        tree.assert_key(key).expect("repo rail key");
    }
    assert!(
        labels(tree)
            .iter()
            .any(|l| l.contains("Drag handle for hunk")),
        "unassigned hunk drag handle must be announced"
    );

    let expanded = capture_script(
        &builder,
        SCENARIO,
        "repo-expanded",
        "m7_lane_expand.json",
        40,
        5,
    );
    assert_snapshot(&expanded, SCENARIO, "repo-expanded");
    let expanded_tree = expanded.tree().expect("expanded tree");
    expanded_tree
        .assert_key("commit-files-0-0")
        .expect("expanded commit shows changed files");
    assert!(
        expanded_tree
            .assert_any_text("Changed files for")
            .is_ok(),
        "expansion reports changed files: {}",
        crate::common::tree_text(&expanded)
    );

    let commits_before = repo.log().expect("git log").len();
    let editor = capture_script(
        &builder,
        SCENARIO,
        "repo-editor",
        "m7_lane_commit_editor.json",
        50,
        5,
    );
    assert_snapshot(&editor, SCENARIO, "repo-editor");
    let editor_tree = editor.tree().expect("commit editor tree");
    assert!(
        editor_tree
            .assert_any_text("Start a commit")
            .is_ok(),
        "Start a commit opens the commit editor: {}",
        crate::common::tree_text(&editor)
    );
    assert_eq!(
        repo.log().expect("git log after commit").len(),
        commits_before + 1,
        "submitting the editor message commits the staged lane change"
    );
}

#[test]
fn m7_many_lanes_and_commits_use_bounded_virtualization() {
    let builder = tabs_app(20).arg("--hallmark-huge-diff").arg("0");
    let captured = capture(&builder, SCENARIO, "many-lanes");
    assert_snapshot(&captured, SCENARIO, "many-lanes");
    let tree = captured.tree().expect("many lanes tree");
    let lane_cards = tree
        .keys()
        .into_iter()
        .filter(|k| k.starts_with("lane-card-"))
        .count();
    assert!(lane_cards > 0 && lane_cards < 20, "lanes bounded: {lane_cards}");
    tree.assert_key("lane-commit-rail-stroke-0")
        .expect("vertical commit rail line");
}

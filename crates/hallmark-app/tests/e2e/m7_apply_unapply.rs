//! M7 Apply and unapply lanes (GitButler virtual branches) with stock-Git safety notice (#124).
//!
//! Headless scenarios drive the real `hallmark-app` binary on `GitFixture` repositories and demo
//! sessions, asserting exact working-tree bytes, PNG dimensions, zero layout warnings, element-tree
//! keys/text and Operations Timeline undo without committed host PNG baselines.

#![forbid(unsafe_code)]

use std::fs;

use hallmark_test::git::{GitFixture, GitRepo};
use hallmark_test::headless::{ElementTree, HeadlessApp, HeadlessRun, InputScript};

use crate::common::{app, assert_snapshot, capture, capture_script, repo_app, tree_text};

const SCENARIO: &str = "m7-apply-unapply";

fn demo_app(tabs: usize) -> HeadlessApp {
    app()
        .arg("--hallmark-tabs")
        .arg(tabs.to_string())
        .arg("--hallmark-view")
        .arg("lane-board")
}

/// Captures an inline script with standard PNG/tree assertions.
fn capture_inline(builder: &HeadlessApp, name: &str, steps: InputScript) -> HeadlessRun {
    let dir = crate::common::artifact_root(SCENARIO).join(name);
    steps.write(&dir.join("script.json")).expect("write script");
    let run = builder
        .clone()
        .script_file(dir.join("script.json"))
        .frames(90)
        .every(5)
        .capture(&dir)
        .unwrap_or_else(|e| panic!("capture {name}: {e}"));
    assert_snapshot(&run, SCENARIO, name);
    run
}

fn find_row_key(tree: &ElementTree, needle: &str) -> Option<String> {
    tree.elements
        .iter()
        .find(|element| {
            element
                .key
                .as_deref()
                .is_some_and(|key| key.starts_with("operations-row-"))
                && element.text_content().is_some_and(|text| {
                    text.to_ascii_lowercase()
                        .contains(&needle.to_ascii_lowercase())
                })
        })
        .and_then(|element| element.key.clone())
}

/// Repo with one staged hunk assigned to the focused lane and one unassigned hunk in the worktree.
fn apply_repo(fixture: &GitFixture, name: &str) -> (GitRepo, String, String) {
    let repo = fixture.init(name).expect("init");
    repo.write_text("README.md", "Hallmark apply fixture\n")
        .expect("README");
    let base: String = (0..40)
        .map(|index| format!("fn line_{index}() {{}}\n"))
        .collect();
    repo.write_text("src/lane.rs", &base).expect("base file");
    repo.commit_all("base").expect("base commit");

    let assigned = format!("pub fn assigned_hunk() {{}}\n{base}");
    let original = format!("{assigned}pub fn unassigned_hunk() {{}}\n");
    repo.write_text("src/lane.rs", &original)
        .expect("two uncommitted hunks");
    (repo, assigned, original)
}

#[test]
fn m7_lane_cards_expose_apply_and_unapply_actions() {
    let builder = demo_app(3);
    let initial = capture(&builder, SCENARIO, "demo-initial");
    assert_snapshot(&initial, SCENARIO, "demo-initial");
    let tree = initial.tree().expect("demo initial tree");
    for key in [
        "lane-apply-row-0",
        "lane-apply-0",
        "lane-unapply-0",
        "lane-apply-status-0",
    ] {
        tree.assert_key(key).expect("apply/unapply lane key");
    }
    let labels: Vec<&str> = tree
        .elements
        .iter()
        .filter_map(|element| element.label.as_deref())
        .collect();
    for expected in ["Apply (lane.apply)", "Unapply (lane.unapply)"] {
        assert!(
            labels.iter().any(|label| label.contains(expected)),
            "missing lane action label {expected:?}"
        );
    }
}

#[test]
fn m7_multiple_applied_lanes_show_stock_git_notice_and_undo() {
    let builder = demo_app(3);
    let applied = capture_script(
        &builder,
        SCENARIO,
        "demo-two-applied",
        "m7_apply_two_lanes.json",
        90,
        5,
    );
    assert_snapshot(&applied, SCENARIO, "demo-two-applied");
    let tree = applied.tree().expect("two applied lanes tree");
    for key in ["workspace-lane-warning", "lane-board-multi-lane-warning"] {
        tree.assert_key(key)
            .unwrap_or_else(|e| panic!("{key}: {e}; tree: {}", tree_text(&applied)));
    }
    for expected in [
        "Multiple lanes are applied to one working tree",
        "Stock git switch and Git index commands operate on one branch at a time",
        "Hallmark's Apply / Unapply lane actions instead",
    ] {
        assert!(
            tree.assert_any_text(expected).is_ok(),
            "missing plain-language notice {expected:?}: {}",
            tree_text(&applied)
        );
    }
    assert!(
        tree.assert_any_text("Applied lane").is_ok(),
        "apply status reported: {}",
        tree_text(&applied)
    );

    let undone = capture_script(
        &builder,
        SCENARIO,
        "demo-undo-apply",
        "m7_apply_two_lanes_undo.json",
        120,
        5,
    );
    assert_snapshot(&undone, SCENARIO, "demo-undo-apply");
    let undone_tree = undone.tree().expect("undo tree");
    assert!(
        undone_tree.by_key("workspace-lane-warning").is_none(),
        "undoing one applied lane clears the multi-lane warning: {}",
        tree_text(&undone)
    );
    assert!(
        undone_tree.assert_any_text("Undo: Applied lane").is_ok(),
        "timeline undo reports the undone apply: {}",
        tree_text(&undone)
    );
}

#[test]
fn m7_apply_unapply_preserves_exact_bytes_refuses_overlap_and_undoes() {
    let fixture = GitFixture::new().expect("fixture");
    let (repo, assigned, original) = apply_repo(&fixture, "m7-apply-unapply");
    let builder = repo_app(repo.path(), Some("lane-board"))
        .arg("--hallmark-tabs")
        .arg("2");

    // Assign hunk 0 to the focused lane; exact working-tree bytes stay untouched.
    let assigned_run = capture_script(
        &builder,
        SCENARIO,
        "repo-assign-hunk",
        "m7_assign_hunk.json",
        90,
        5,
    );
    assert_snapshot(&assigned_run, SCENARIO, "repo-assign-hunk");
    assert_eq!(
        fs::read_to_string(repo.path().join("src/lane.rs")).expect("read lane file"),
        original,
        "assignment preserves exact working-tree bytes"
    );

    // Apply explains affected files in a confirmation overlay before acting.
    let preview = capture_script(
        &builder,
        SCENARIO,
        "repo-apply-preview",
        "m7_apply_lane_preview.json",
        90,
        5,
    );
    assert_snapshot(&preview, SCENARIO, "repo-apply-preview");
    let preview_tree = preview.tree().expect("preview tree");
    preview_tree
        .assert_text_contains("lane-apply-explanation", "src/lane.rs")
        .expect("confirmation explains affected files before acting");
    preview_tree
        .assert_text("lane-apply-file-0", "src/lane.rs")
        .expect("confirmation lists the exact affected file");
    preview_tree
        .assert_key("lane-apply-confirm")
        .expect("confirm button");

    // Escape cancels without touching bytes.
    let canceled = capture_script(
        &builder,
        SCENARIO,
        "repo-apply-cancel",
        "m7_apply_lane_cancel.json",
        90,
        5,
    );
    assert_snapshot(&canceled, SCENARIO, "repo-apply-cancel");
    let canceled_tree = canceled.tree().expect("cancel tree");
    assert!(
        canceled_tree.assert_any_text("Canceled Apply lane").is_ok(),
        "cancel status: {}",
        tree_text(&canceled)
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("src/lane.rs")).expect("read lane file"),
        original,
        "canceled apply does not touch working-tree bytes"
    );

    // Confirm apply: only the lane's staged hunk remains in the working tree.
    let applied = capture_script(
        &builder,
        SCENARIO,
        "repo-apply-confirm",
        "m7_apply_lane_confirm.json",
        90,
        5,
    );
    assert_snapshot(&applied, SCENARIO, "repo-apply-confirm");
    let applied_tree = applied.tree().expect("apply tree");
    applied_tree
        .assert_text_contains("lane-apply-status-0", "Applied")
        .expect("lane card reports applied state");
    assert!(
        applied_tree.assert_any_text("Applied lane").is_ok(),
        "apply status: {}",
        tree_text(&applied)
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("src/lane.rs")).expect("applied bytes"),
        assigned,
        "apply writes the lane's exact bytes without disturbing other files"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("README.md")).expect("README"),
        "Hallmark apply fixture\n"
    );

    // An uncommitted overlapping edit on the applied file blocks unapply and names the file.
    let overlapped = format!("{assigned}pub fn overlapping_edit() {{}}\n");
    fs::write(repo.path().join("src/lane.rs"), &overlapped).expect("overlapping edit");
    let refused = capture_script(
        &builder,
        SCENARIO,
        "repo-unapply-refused",
        "m7_unapply_lane_refuse.json",
        90,
        5,
    );
    assert_snapshot(&refused, SCENARIO, "repo-unapply-refused");
    let refused_tree = refused.tree().expect("refusal tree");
    refused_tree
        .assert_key("lane-board-apply-notice")
        .expect("apply/unapply notice mounted");
    assert!(
        refused_tree
            .assert_any_text("overlapping edits in src/lane.rs")
            .is_ok()
            && refused_tree
                .assert_any_text("Would affect: src/lane.rs")
                .is_ok(),
        "refusal explains overlapping files: {}",
        tree_text(&refused)
    );
    assert!(
        refused_tree.by_key("lane-apply-dialog").is_none(),
        "refused unapply does not open a confirmation dialog"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("src/lane.rs")).expect("unchanged bytes"),
        overlapped,
        "refused unapply preserves exact working-tree bytes"
    );

    // Restore applied bytes, preview the affected files, then confirm unapply.
    fs::write(repo.path().join("src/lane.rs"), &assigned).expect("restore applied bytes");
    let unapply_preview = capture_script(
        &builder,
        SCENARIO,
        "repo-unapply-preview",
        "m7_unapply_lane_preview.json",
        90,
        5,
    );
    assert_snapshot(&unapply_preview, SCENARIO, "repo-unapply-preview");
    unapply_preview
        .tree()
        .expect("unapply preview tree")
        .assert_text_contains("lane-apply-explanation", "src/lane.rs")
        .expect("unapply explains affected files before acting");
    let unapplied = capture_script(
        &builder,
        SCENARIO,
        "repo-unapply-confirm",
        "m7_unapply_lane_confirm.json",
        90,
        5,
    );
    assert_snapshot(&unapplied, SCENARIO, "repo-unapply-confirm");
    let unapplied_tree = unapplied.tree().expect("unapply tree");
    assert!(
        unapplied_tree.assert_any_text("Unapplied lane").is_ok(),
        "unapply status: {}",
        tree_text(&unapplied)
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("src/lane.rs")).expect("restored bytes"),
        original,
        "unapply restores exact pre-apply working-tree bytes"
    );

    // Both apply and unapply are undoable from the Operations Timeline via exact snapshots.
    let timeline_builder = repo_app(repo.path(), Some("operations"))
        .arg("--hallmark-tabs")
        .arg("2");
    let timeline = timeline_builder
        .capture(&crate::common::artifact_root(SCENARIO).join("repo-timeline-initial"))
        .expect("timeline initial capture");
    let unapply_row = find_row_key(
        timeline.tree().expect("timeline tree"),
        "Undo: unapplied lane",
    )
    .expect("unapply timeline row");
    let mut undo_unapply = InputScript::new();
    undo_unapply
        .tap(0.10, &unapply_row)
        .tap(0.35, "timeline-revert-button");
    let undo_unapply_run = capture_inline(
        &timeline_builder,
        "repo-timeline-undo-unapply",
        undo_unapply,
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("src/lane.rs")).expect("undo unapply bytes"),
        assigned,
        "timeline undo of unapply restores exact applied bytes"
    );

    let apply_row_after = find_row_key(
        undo_unapply_run.tree().expect("undo unapply tree"),
        "Undo: applied lane",
    )
    .expect("apply timeline row after first undo");
    let mut undo_apply = InputScript::new();
    undo_apply
        .tap(0.10, &apply_row_after)
        .tap(0.35, "timeline-revert-button");
    let undo_apply_run = capture_inline(&timeline_builder, "repo-timeline-undo-apply", undo_apply);
    assert_eq!(
        fs::read_to_string(repo.path().join("src/lane.rs")).expect("undo apply bytes"),
        original,
        "timeline undo of apply restores exact pre-apply bytes"
    );
    assert!(
        undo_unapply_run
            .tree()
            .expect("undo unapply tree")
            .assert_any_text("Undo: unapplied lane")
            .is_ok()
            && undo_apply_run
                .tree()
                .expect("undo apply tree")
                .assert_any_text("Undo: applied lane")
                .is_ok(),
        "both timeline undos report plain-language status"
    );
}

/// Ensures headless scripts stay parseable as input scripts.
#[test]
fn m7_apply_scripts_are_valid_json() {
    for name in [
        "m7_apply_two_lanes.json",
        "m7_apply_two_lanes_undo.json",
        "m7_assign_hunk.json",
        "m7_apply_lane_preview.json",
        "m7_apply_lane_cancel.json",
        "m7_apply_lane_confirm.json",
        "m7_unapply_lane_refuse.json",
        "m7_unapply_lane_preview.json",
        "m7_unapply_lane_confirm.json",
    ] {
        let steps = crate::common::script(name);
        assert!(!steps.steps().is_empty(), "{name} has steps");
    }
}

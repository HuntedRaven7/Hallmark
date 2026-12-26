//! M7 lane assignment (#119): drag file/hunk/line payloads onto lanes or staged drop zones,
//! keyboard alternatives via the command palette, exact working-tree preservation, unassignment,
//! conflict resolver surfacing and jj split/restore adaptation.
//!
//! Headless scenarios drive the real `hallmark-app` binary on `GitFixture` and `JjFixture`
//! repositories via `--snap`, `--tree` and replayable `--script` gestures. No host PNG baselines
//! are committed; assertions target PNG dimensions, zero layout warnings, element-tree keys/text
//! and exact repository state.

use std::fs;
use std::path::Path;
use std::process::Command;

use hallmark_test::headless::{HeadlessApp, HeadlessRun, InputScript};
use hallmark_test::jj::{JjFixture, is_available};
use serde_json::json;

use crate::common::{assert_snapshot, capture_script, repo_app, script, tree_text};

const SCENARIO: &str = "m7-assignment";

fn board_app(repo: &Path) -> HeadlessApp {
    repo_app(repo, Some("changes"))
        .arg("--hallmark-tabs")
        .arg("2")
}

fn git_output(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .expect("git command");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn staged_diff(repo: &Path) -> String {
    git_output(repo, &["diff", "--cached"])
}

fn reset_index(repo: &Path) {
    let status = Command::new("git")
        .current_dir(repo)
        .args(["reset", "-q"])
        .status()
        .expect("git reset");
    assert!(status.success(), "git reset failed");
}

/// Captures an inline `InputScript`, using the standard PNG/tree assertions.
fn capture_inline(builder: &HeadlessApp, name: &str, steps: InputScript) -> HeadlessRun {
    let dir = crate::common::artifact_root(SCENARIO).join(name);
    steps.write(&dir.join("script.json")).expect("write script");
    let app = builder
        .clone()
        .script_file(dir.join("script.json"))
        .frames(90)
        .every(5);
    let run = app
        .capture(&dir)
        .unwrap_or_else(|e| panic!("capture {name}: {e}"));
    assert_snapshot(&run, SCENARIO, name);
    run
}

/// Two distant hunks in one file, with the first hunk starting on an added line.
fn two_hunk_repo(
    fixture: &hallmark_test::git::GitFixture,
    name: &str,
) -> (std::path::PathBuf, String) {
    let repo = fixture.init(name).expect("init repo");
    repo.write_text("README.md", "Hallmark assignment fixture\n")
        .expect("README");
    let original: String = (0..40)
        .map(|index| format!("fn line_{index}() {{}}\n"))
        .collect();
    repo.write_text("src/lane.rs", &original)
        .expect("base file");
    repo.commit_all("base: fixture").expect("base commit");
    let mut modified = String::from("pub fn first_hunk() {}\n");
    modified.push_str(&original);
    modified.push_str("pub fn second_hunk() {}\n");
    repo.write_text("src/lane.rs", &modified)
        .expect("two uncommitted hunks");
    (repo.path().to_path_buf(), modified)
}

#[test]
fn m7_assignment_drags_file_hunk_and_line_with_exact_worktree_preservation() {
    let fixture = hallmark_test::git::GitFixture::new().expect("fixture");
    let (repo, expected_bytes) = two_hunk_repo(&fixture, "assignment-drags");
    let builder = board_app(&repo);

    // FileDrag onto the staged drop zone.
    let file = capture_script(
        &builder,
        SCENARIO,
        "drag-file",
        "m7_assignment_drag_file.json",
        90,
        5,
    );
    let file_text = tree_text(&file);
    assert!(
        file_text.contains("Assigned src/lane.rs to lane"),
        "file drag should assign to the lane: {file_text}"
    );
    assert!(
        file_text.contains("(Git index)"),
        "git assignment should name the capability-driven backend: {file_text}"
    );
    assert_eq!(
        git_output(&repo, &["diff", "--cached", "--name-only"]).trim(),
        "src/lane.rs"
    );
    assert_eq!(
        fs::read_to_string(repo.join("src/lane.rs")).expect("read file"),
        expected_bytes,
        "assignment must preserve exact working-tree bytes"
    );
    file.tree()
        .expect("file drag tree")
        .assert_key("assignment-drag-handle-0")
        .expect("unassigned drag handle mounted");

    reset_index(&repo);

    // HunkDrag onto the staged drop zone.
    let hunk = capture_script(
        &builder,
        SCENARIO,
        "drag-hunk",
        "m7_assignment_drag_hunk.json",
        90,
        5,
    );
    let hunk_text = tree_text(&hunk);
    assert!(
        hunk_text.contains("Assigned hunk 1 of src/lane.rs to lane"),
        "hunk drag should assign the selected hunk: {hunk_text}"
    );
    let hunk_diff = staged_diff(&repo);
    assert!(hunk_diff.contains("pub fn first_hunk()"));
    assert!(!hunk_diff.contains("pub fn second_hunk()"));
    assert_eq!(
        fs::read_to_string(repo.join("src/lane.rs")).expect("read file"),
        expected_bytes
    );

    // Command palette unassign reverses the hunk assignment.
    let unassigned = capture_script(
        &builder,
        SCENARIO,
        "palette-unassign",
        "m7_assignment_palette_unassign.json",
        120,
        5,
    );
    let unassigned_text = tree_text(&unassigned);
    assert!(
        unassigned_text.contains("Unassigned src/lane.rs"),
        "command palette unassignment should restore the Unassigned list: {}",
        tree_text(&unassigned)
    );
    assert!(
        staged_diff(&repo).is_empty(),
        "unassignment must reverse the staged hunk"
    );
    assert_eq!(
        fs::read_to_string(repo.join("src/lane.rs")).expect("read file"),
        expected_bytes
    );

    // LineDrag onto the lane card itself (not just its staged drop zone).
    let line = capture_script(
        &builder,
        SCENARIO,
        "drag-line",
        "m7_assignment_drag_line.json",
        90,
        5,
    );
    let line_text = tree_text(&line);
    assert!(
        line_text.contains("Assigned line 1 of src/lane.rs to lane"),
        "line drag onto lane card should assign the selected line: {line_text}"
    );
    let line_diff = staged_diff(&repo);
    assert!(line_diff.contains("pub fn first_hunk()"));
    assert!(!line_diff.contains("pub fn second_hunk()"));
    assert_eq!(
        fs::read_to_string(repo.join("src/lane.rs")).expect("read file"),
        expected_bytes
    );

    let final_unassign = capture_script(
        &builder,
        SCENARIO,
        "final-unassign",
        "m7_assignment_palette_unassign.json",
        120,
        5,
    );
    assert!(
        staged_diff(&repo).is_empty(),
        "final unassignment must leave the index clean"
    );
    assert!(
        tree_text(&final_unassign).contains("Unassigned src/lane.rs"),
        "Unassigned changes column should be restored"
    );
    assert_eq!(
        fs::read_to_string(repo.join("src/lane.rs")).expect("read file"),
        expected_bytes
    );
}

#[test]
fn m7_assignment_command_palette_assign_and_unassign_roundtrip() {
    let fixture = hallmark_test::git::GitFixture::new().expect("fixture");
    let (repo, expected_bytes) = two_hunk_repo(&fixture, "assignment-palette");
    let builder = board_app(&repo);

    let assigned = capture_script(
        &builder,
        SCENARIO,
        "palette-assign",
        "m7_assignment_palette_assign.json",
        120,
        5,
    );
    let text = tree_text(&assigned);
    assert!(
        text.contains("Assigned src/lane.rs to lane"),
        "palette command should assign to the focused lane: {text}"
    );
    assert_eq!(
        git_output(&repo, &["diff", "--cached", "--name-only"]).trim(),
        "src/lane.rs"
    );
    assert_eq!(
        fs::read_to_string(repo.join("src/lane.rs")).expect("read file"),
        expected_bytes
    );

    let restored = capture_script(
        &builder,
        SCENARIO,
        "palette-restored",
        "m7_assignment_palette_unassign.json",
        120,
        5,
    );
    assert!(
        tree_text(&restored).contains("Unassigned src/lane.rs"),
        "unassign should restore the Unassigned column: {}",
        tree_text(&restored)
    );
    assert!(staged_diff(&repo).is_empty());
    assert_eq!(
        fs::read_to_string(repo.join("src/lane.rs")).expect("read file"),
        expected_bytes
    );
}

#[test]
fn m7_assignment_conflicts_surface_in_conflict_resolver() {
    let fixture = hallmark_test::git::GitFixture::new().expect("fixture");
    let conflict = fixture
        .conflict_fixture("assignment-conflict")
        .expect("conflict fixture");
    let repo = conflict.repo.path();
    let before = fs::read(repo.join("shared.txt")).expect("read conflicted file");
    let builder = board_app(repo);

    let captured = capture_script(
        &builder,
        SCENARIO,
        "conflict-resolver",
        "m7_assignment_conflict.json",
        90,
        5,
    );
    let tree = captured.tree().expect("conflict tree");
    tree.assert_key("assignment-conflict-resolver")
        .expect("conflict resolver must be surfaced");
    tree.assert_key("assignment-conflict-0")
        .expect("conflict explanation must be rendered");
    let text = tree_text(&captured);
    assert!(
        text.contains("Conflict resolver") && text.contains("shared.txt"),
        "conflict explanation should name the conflicted path: {text}"
    );
    assert_eq!(
        fs::read(repo.join("shared.txt")).expect("read conflicted file"),
        before,
        "blocked assignment must preserve exact conflicted bytes"
    );
}

#[test]
fn m7_assignment_jj_uses_split_and_restore_without_git_index() {
    if !is_available() {
        eprintln!("SKIP [planned] M7 jj assignment E2E: jj is not on PATH");
        return;
    }
    let Some(fixture) = JjFixture::new().expect("jj fixture") else {
        eprintln!("SKIP [planned] M7 jj assignment E2E: jj is not on PATH");
        return;
    };
    fixture
        .write_text("README.md", "Hallmark jj assignment fixture\n")
        .expect("README");
    fixture
        .write_text("src/lane.rs", "pub fn base() {}\n")
        .expect("base file");
    fixture.describe("base: jj fixture").expect("describe base");
    fixture.new_change().expect("new working copy");
    fixture
        .write_text(
            "src/lane.rs",
            "pub fn added() {}\npub fn base() {}\npub fn tail() {}\n",
        )
        .expect("working-copy change");
    fixture
        .write_text("src/other.rs", "pub fn untouched() {}\n")
        .expect("second unassigned file");
    let before = fs::read(fixture.repo().join("src/lane.rs")).expect("read file");
    let builder = board_app(fixture.repo());

    let assigned = capture_script(
        &builder,
        SCENARIO,
        "jj-split",
        "m7_assignment_jj_file.json",
        90,
        5,
    );
    let assigned_text = tree_text(&assigned);
    assert!(
        assigned_text.contains("Split src/lane.rs into its own change"),
        "jj assignment must map to jj split rather than a Git index: {assigned_text}"
    );
    assert_eq!(
        fs::read(fixture.repo().join("src/lane.rs")).expect("read file"),
        before,
        "jj split must preserve exact working-tree bytes"
    );
    let log = fixture.log().expect("jj log");
    assert!(
        log.iter()
            .any(|line| line.contains("Split src/lane.rs from working copy")),
        "jj split should create a change for the assigned file: {log:?}"
    );
    assert_eq!(
        git_output(fixture.repo(), &["diff", "--cached", "--name-only"]).trim(),
        "",
        "jj assignment must never claim a Git staging index exists"
    );

    // Assign then unassign within one session so the assignment ledger can reverse the split.
    let roundtrip = JjFixture::new()
        .expect("roundtrip jj fixture")
        .expect("jj available");
    roundtrip
        .write_text("README.md", "Hallmark jj assignment fixture\n")
        .expect("README");
    roundtrip
        .write_text("src/lane.rs", "pub fn base() {}\n")
        .expect("base file");
    roundtrip
        .describe("base: jj fixture")
        .expect("describe base");
    roundtrip.new_change().expect("new working copy");
    roundtrip
        .write_text(
            "src/lane.rs",
            "pub fn added() {}\npub fn base() {}\npub fn tail() {}\n",
        )
        .expect("working-copy change");
    roundtrip
        .write_text("src/other.rs", "pub fn untouched() {}\n")
        .expect("second unassigned file");
    let roundtrip_before = fs::read(roundtrip.repo().join("src/lane.rs")).expect("read file");
    let steps = script("m7_assignment_jj_roundtrip.json");
    let restored = capture_inline(&board_app(roundtrip.repo()), "jj-restore", steps);
    let restored_text = tree_text(&restored);
    assert!(
        restored_text.contains("Unassigned src/lane.rs"),
        "unassignment should restore the jj working copy: {restored_text}"
    );
    assert_eq!(
        fs::read(roundtrip.repo().join("src/lane.rs")).expect("read file"),
        roundtrip_before,
        "jj unassignment must preserve exact working-tree bytes"
    );
}

#[test]
fn m7_assignment_inline_drag_payloads_have_stable_keys() {
    let fixture = hallmark_test::git::GitFixture::new().expect("fixture");
    let (repo, _) = two_hunk_repo(&fixture, "assignment-inline");
    let builder = board_app(&repo);
    let mut steps = InputScript::new();
    steps
        .step(json!({"t": 0.10, "type": "key", "name": "l", "cmd": true, "alt": true}))
        .step(json!({"t": 0.25, "type": "tap", "key": "assignment-expand-0"}));
    let run = capture_inline(&builder, "expanded-payloads", steps);
    let tree = run.tree().expect("expanded tree");
    for key in [
        "assignment-drag-handle-0",
        "assignment-hunk-handle-0-0",
        "assignment-line-handle-0-0-0",
        "lane-card-demo-lane-00-0",
        "lane-drop-zone-0",
    ] {
        tree.assert_key(key).expect("typed drag payload key");
    }
}

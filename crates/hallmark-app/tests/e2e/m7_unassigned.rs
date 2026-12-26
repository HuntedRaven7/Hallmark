//! M7 Unassigned changes column (#117): rich file/hunk/line cards, drag assignment and absorb,
//! keyboard equivalents, "Commit to new branch / Start session" and binary/huge notices.
//!
//! All scenarios drive the real headless `hallmark-app` binary against `GitFixture` repositories
//! through `--snap`, `--tree` and replayable Rune `--script` gestures. No host PNG baselines are
//! committed; assertions target PNG dimensions, zero layout warnings, element-tree keys/text and
//! real git index state.

use std::path::{Path, PathBuf};

use hallmark_test::git::GitFixture;
use hallmark_test::headless::HeadlessApp;

use crate::common::{app, assert_snapshot, capture_script, repo_app, tree_text};

const SCENARIO: &str = "m7-unassigned";

/// Rich working tree with added, modified, deleted, renamed, untracked, binary, large and
/// risk-flagged files.
fn rich_repo(fixture: &GitFixture) -> PathBuf {
    let repo = fixture.init("unassigned-rich").expect("init rich repo");
    repo.write_text("README.md", "Hallmark unassigned fixture\n")
        .expect("README");
    repo.write_text("src/lib.rs", "pub fn base() {}\n")
        .expect("lib.rs");
    repo.write_text("src/old.rs", "pub fn old() {}\n")
        .expect("old.rs");
    repo.write_text("src/move_me.rs", "pub fn moved() {}\n")
        .expect("move_me.rs");
    repo.write_text("tests/smoke_test.rs", "#[test] fn smoke() {}\n")
        .expect("smoke test");
    repo.write_text(".github/workflows/ci.yml", "name: CI\non: push\n")
        .expect("ci config");
    repo.write_binary("assets/logo.bin", &[0, 1, 2, 3])
        .expect("base binary");
    repo.write_text("data/large.txt", "base\n")
        .expect("base large");
    repo.commit_all("base: unassigned fixture")
        .expect("base commit");

    repo.write_text("src/added.rs", "pub fn added() {}\n")
        .expect("added.rs");
    repo.write_text(
        "src/lib.rs",
        "pub fn base() {}\npub fn extra() -> u32 { 42 }\n",
    )
    .expect("modify lib.rs");
    repo.delete_file("src/old.rs").expect("delete old.rs");
    repo.rename("src/move_me.rs", "src/moved.rs")
        .expect("rename move_me.rs");
    repo.delete_file("tests/smoke_test.rs")
        .expect("delete smoke test");
    repo.write_text(
        ".github/workflows/ci.yml",
        "name: CI\non: [push, pull_request]\n",
    )
    .expect("modify ci config");
    repo.write_binary("assets/logo.bin", &[0, 1, 2, 3, 255])
        .expect("binary file");
    let large: String = (0..2_100)
        .map(|line| format!("large line {line}\n"))
        .collect();
    repo.write_text("data/large.txt", &large)
        .expect("large file");
    repo.path().to_path_buf()
}

/// Single uncommitted modified file with two hunks, for deterministic drag/keyboard scripts.
fn single_change_repo(fixture: &GitFixture, name: &str) -> PathBuf {
    let repo = fixture.init(name).expect("init repo");
    repo.write_text("README.md", "Hallmark drag fixture\n")
        .expect("README");
    let original: String = (0..40)
        .map(|line| format!("fn line_{line}() {{}}\n"))
        .collect();
    repo.write_text("src/lane.rs", &original).expect("lane.rs");
    repo.commit_all("base: fixture").expect("base commit");
    let mut modified = original.clone();
    modified.insert_str(0, "pub fn first_hunk() {}\n");
    modified.push_str("pub fn second_hunk() {}\n");
    repo.write_text("src/lane.rs", &modified)
        .expect("uncommitted hunks");
    repo.path().to_path_buf()
}

fn board_app(repo: &Path) -> HeadlessApp {
    repo_app(repo, Some("changes"))
        .arg("--hallmark-tabs")
        .arg("2")
}

fn staged_files(repo: &Path) -> Vec<String> {
    let output = std::process::Command::new("git")
        .current_dir(repo)
        .args(["diff", "--cached", "--name-only"])
        .output()
        .expect("git diff --cached");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

#[test]
fn m7_unassigned_column_shows_statuses_stats_hunks_risk_and_notices() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = rich_repo(&fixture);
    let builder = board_app(&repo);
    let captured = capture_script(
        &builder,
        SCENARIO,
        "rich-cards",
        "m7_unassigned_board.json",
        60,
        5,
    );
    assert_snapshot(&captured, SCENARIO, "rich-cards");
    let tree = captured.tree().expect("rich cards tree");
    for key in [
        "lane-board",
        "lane-board-unassigned",
        "unassigned-new-session",
        "lane-drop-zone-0",
        "lane-board-unassigned-viewport",
    ] {
        tree.assert_key(key).expect("unassigned board key");
    }
    let text = tree_text(&captured);
    for expected in [
        "Unassigned changes",
        "added",
        "modified",
        "deleted",
        "renamed",
        "untracked",
        "hunk(s)",
        "+1 -0",
        "[binary]",
        "[?] ci_config_change",
        "[!] deleted_test",
        "Large file — press alt+o to load the full diff",
        "Binary file — text diff unavailable",
        "Commit to new branch / Start session",
    ] {
        assert!(
            text.contains(expected),
            "missing {expected:?} in unassigned column: {text}"
        );
    }
    assert!(
        tree.keys()
            .iter()
            .any(|key| key.starts_with("assignment-row-")),
        "file cards should be mounted"
    );
    assert!(
        tree.keys()
            .iter()
            .any(|key| key.starts_with("assignment-load-large-")),
        "large file should offer a lazy-load button"
    );
    assert!(
        tree.keys()
            .iter()
            .any(|key| key.starts_with("assignment-risk-")),
        "risk badge should be mounted on an unassigned card"
    );
}

#[test]
fn m7_unassigned_drags_assign_file_and_absorb_hunk_into_commit() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = single_change_repo(&fixture, "unassigned-drag");
    let builder = board_app(&repo);

    let assigned = capture_script(
        &builder,
        SCENARIO,
        "drag-assign",
        "m7_unassigned_drag_to_lane.json",
        90,
        5,
    );
    assert_snapshot(&assigned, SCENARIO, "drag-assign");
    let text = tree_text(&assigned);
    assert!(
        text.contains("Assigned src/lane.rs") && text.contains("to lane"),
        "scripted file drag should assign to the lane: {text}"
    );
    assert_eq!(
        staged_files(&repo),
        vec!["src/lane.rs"],
        "file drag must stage the selected file"
    );

    // Reset the index so the absorb drag stages the hunk selection from a clean working tree.
    let status = std::process::Command::new("git")
        .current_dir(&repo)
        .args(["reset", "-q"])
        .status()
        .expect("git reset");
    assert!(status.success(), "git reset failed");

    let preview = capture_script(
        &builder,
        SCENARIO,
        "drag-absorb-preview",
        "m7_unassigned_drag_hunk_preview.json",
        90,
        5,
    );
    assert_snapshot(&preview, SCENARIO, "drag-absorb-preview");
    let preview_tree = preview.tree().expect("absorb preview tree");
    preview_tree
        .assert_key("assignment-expand-0")
        .expect("file card expands hunk/line cards");
    let preview_tree = preview.tree().expect("absorb preview tree");
    preview_tree
        .assert_key("reorder-overlay")
        .expect("absorb confirmation shows the rewrite preview");
    preview_tree
        .assert_key("reorder-absorb-diff-title")
        .expect("absorb confirmation shows the exact diff");
    let preview_text = tree_text(&preview);
    assert!(
        preview_text.contains("Absorb src/lane.rs hunk 1")
            && preview_text.contains("confirm with mod+alt+shift+enter"),
        "hunk drag should preview absorb into a commit: {preview_text}"
    );
    assert!(
        preview_text.contains("pub fn first_hunk()"),
        "absorb confirmation must include the exact diff lines: {preview_text}"
    );

    let absorbed = capture_script(
        &builder,
        SCENARIO,
        "drag-absorb",
        "m7_unassigned_drag_hunk_absorb.json",
        120,
        5,
    );
    assert_snapshot(&absorbed, SCENARIO, "drag-absorb");
    let text = tree_text(&absorbed);
    assert!(
        text.contains("Absorb confirmed into"),
        "confirm chord should apply the absorb preview: {text}"
    );
    let committed = String::from_utf8_lossy(
        &std::process::Command::new("git")
            .current_dir(&repo)
            .args(["show", "HEAD:src/lane.rs"])
            .output()
            .expect("git show")
            .stdout,
    )
    .into_owned();
    assert!(
        committed.contains("pub fn first_hunk()"),
        "absorbed hunk must be folded into the target commit: {committed}"
    );
    let worktree = std::fs::read_to_string(repo.join("src/lane.rs")).expect("worktree file");
    assert!(
        worktree.contains("pub fn second_hunk()"),
        "unselected hunk must remain uncommitted: {worktree}"
    );
    assert!(
        staged_files(&repo).is_empty(),
        "absorb must commit the selected hunk rather than leave it staged"
    );
}

#[test]
fn m7_unassigned_keyboard_equivalents_and_new_session_prompt() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = single_change_repo(&fixture, "unassigned-keys");
    let builder = board_app(&repo);

    let keyboard = capture_script(
        &builder,
        SCENARIO,
        "keyboard-alt-l",
        "m7_unassigned_keyboard_alt.json",
        90,
        5,
    );
    assert_snapshot(&keyboard, SCENARIO, "keyboard-alt-l");
    let text = tree_text(&keyboard);
    assert!(
        text.contains("Staged 1 hunk selection(s)"),
        "alt+l should stage the selected line via changes.rs: {text}"
    );
    let diff = std::process::Command::new("git")
        .current_dir(&repo)
        .args(["diff", "--cached"])
        .output()
        .expect("git diff --cached");
    let staged_diff = String::from_utf8_lossy(&diff.stdout);
    assert!(
        staged_diff.contains("pub fn first_hunk()"),
        "alt+l should stage the selected line: {staged_diff}"
    );

    let status = std::process::Command::new("git")
        .current_dir(&repo)
        .args(["reset", "-q"])
        .status()
        .expect("git reset");
    assert!(status.success(), "git reset failed");

    let prompt = capture_script(
        &builder,
        SCENARIO,
        "new-session-prompt",
        "m7_unassigned_new_session_prompt.json",
        120,
        5,
    );
    assert_snapshot(&prompt, SCENARIO, "new-session-prompt");
    let prompt_tree = prompt.tree().expect("new session prompt tree");
    for key in [
        "unassigned-new-session-dialog",
        "unassigned-new-session-name",
        "unassigned-start-session",
        "unassigned-cancel-session",
    ] {
        prompt_tree.assert_key(key).expect("prompt key");
    }
    let prompt_text = tree_text(&prompt);
    assert!(
        prompt_text.contains("feature-from-unassigned"),
        "typed branch name should appear in the prompt: {prompt_text}"
    );

    let session = capture_script(
        &builder,
        SCENARIO,
        "new-session",
        "m7_unassigned_new_session.json",
        120,
        5,
    );
    assert_snapshot(&session, SCENARIO, "new-session");
    let tree = session.tree().expect("new session tree");
    tree.assert_key("changes-view")
        .expect("new session transitions to the Changes view");
    assert!(
        !tree.keys().contains(&"unassigned-new-session-dialog"),
        "new session prompt must close after confirmation"
    );
    let text = tree_text(&session);
    assert!(
        text.contains("Started session") && text.contains("new-branch-"),
        "new branch / session should confirm in plain language: {text}"
    );
    assert_eq!(
        staged_files(&repo),
        vec!["src/lane.rs"],
        "new session must stage the selected unassigned change"
    );
}

#[test]
fn m7_unassigned_conflicted_file_shows_notice() {
    let fixture = GitFixture::new().expect("fixture");
    let conflict = fixture
        .conflict_fixture("unassigned-conflict")
        .expect("conflict");
    let builder = app().env("HALLMARK_REPO", conflict.repo.path());
    let captured = capture_script(
        &builder,
        SCENARIO,
        "conflicted",
        "m7_unassigned_board.json",
        60,
        5,
    );
    assert_snapshot(&captured, SCENARIO, "conflicted");
    let text = tree_text(&captured);
    assert!(
        text.contains("conflicted") && text.contains("Conflicted file"),
        "conflicted file should show a status and notice: {text}"
    );
}

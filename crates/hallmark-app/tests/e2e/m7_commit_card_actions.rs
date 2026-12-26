//! M7 commit card actions (#122): stats/actions on expansion, squash drag, keyboard
//! equivalents, published-history guard and one-click plain-language undo.
//!
//! Drives headless Rune `--snap`, `--tree` and scripted shortcuts/taps/drags against real Git
//! fixtures. Assertions target PNG dimensions, zero layout warnings, element-tree keys/text and
//! on-disk Git state — never host-specific PNG baselines.

#![forbid(unsafe_code)]

use hallmark_test::git::{GitFixture, GitRepo};

use crate::common::{assert_snapshot, capture, capture_script, repo_app};

const SCENARIO: &str = "m7-commit-card-actions";

fn card_repo_fixture(fixture: &GitFixture, name: &str) -> GitRepo {
    let repo = fixture.init(name).expect("init");
    repo.write_text("README.md", "Hallmark commit card fixture\n")
        .expect("write README");
    repo.commit_all("base: fixture").expect("base commit");
    repo.write_text("src/lane.rs", "pub fn lane() {}\n")
        .expect("write lane");
    repo.commit_all("feat: first lane commit")
        .expect("first commit");
    repo.write_text("src/rail.rs", "pub fn rail() {}\n")
        .expect("write rail");
    repo.commit_all("feat: second lane commit")
        .expect("second commit");
    repo
}

fn tree(repo: &GitRepo) -> String {
    repo.git(["ls-tree", "-r", "HEAD"]).expect("ls-tree").stdout
}

#[test]
fn m7_commit_card_expand_shows_stats_files_and_all_actions() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = card_repo_fixture(&fixture, "m7-card-expand");
    let builder = repo_app(repo.path(), None)
        .arg("--hallmark-tabs")
        .arg("2")
        .arg("--hallmark-view")
        .arg("lane-board");
    let initial = capture(&builder, SCENARIO, "initial");
    assert_snapshot(&initial, SCENARIO, "initial");

    let expanded = capture_script(
        &builder,
        SCENARIO,
        "expanded",
        "m7_commit_card_expand.json",
        40,
        5,
    );
    assert_snapshot(&expanded, SCENARIO, "expanded");
    let tree = expanded.tree().expect("expanded tree");
    for key in [
        "commit-stats-0-0",
        "commit-files-0-0",
        "commit-file-0-0-0",
        "commit-actions-0-0",
        "commit-action-0-0-edit",
        "commit-action-0-0-uncommit",
        "commit-action-0-0-undo",
        "commit-action-0-0-squash",
        "commit-action-0-0-split",
        "commit-action-0-0-up",
        "commit-action-0-0-down",
        "commit-action-0-0-move",
    ] {
        tree.assert_key(key).expect("expanded commit card key");
    }
    assert!(
        tree.assert_any_text("Uncommit (commit.uncommit_file)")
            .is_ok(),
        "accessible action label: {}",
        crate::common::tree_text(&expanded)
    );
}

#[test]
fn m7_commit_card_squash_applies_and_shows_one_click_undo() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = card_repo_fixture(&fixture, "m7-card-squash");
    let before_head = repo.head().expect("head");
    let before_tree = tree(&repo);
    let commits_before = repo.log().expect("log").len();
    let builder = repo_app(repo.path(), None)
        .arg("--hallmark-tabs")
        .arg("2")
        .arg("--hallmark-view")
        .arg("lane-board");

    let squashed = capture_script(
        &builder,
        SCENARIO,
        "squash",
        "m7_commit_card_squash.json",
        60,
        5,
    );
    assert_snapshot(&squashed, SCENARIO, "squash");
    assert_eq!(
        repo.log().expect("log after squash").len(),
        commits_before - 1
    );
    assert_eq!(tree(&repo), before_tree, "squash preserves final tree");
    let squashed_tree = squashed.tree().expect("squash tree");
    squashed_tree
        .assert_key("lane-undo-rewrite")
        .expect("one-click undo button shown after rewrite");
    assert!(
        squashed_tree.assert_any_text("Undo:").is_ok(),
        "plain-language undo label shown: {}",
        crate::common::tree_text(&squashed)
    );

    // Undo is captured on a fresh, identically seeded fixture: the undo script squashes
    // and then clicks the one-click undo button, which must restore the pre-squash HEAD.
    let undo_fixture = GitFixture::new().expect("undo fixture");
    let undo_repo = card_repo_fixture(&undo_fixture, "m7-card-squash-undo");
    let undo_builder = repo_app(undo_repo.path(), None)
        .arg("--hallmark-tabs")
        .arg("2")
        .arg("--hallmark-view")
        .arg("lane-board");
    let undone = capture_script(
        &undo_builder,
        SCENARIO,
        "undo",
        "m7_commit_card_undo.json",
        80,
        5,
    );
    assert_snapshot(&undone, SCENARIO, "undo");
    assert_eq!(undo_repo.head().expect("head after undo"), before_head);
    assert_eq!(
        undo_repo.log().expect("log after undo").len(),
        commits_before
    );
    assert_eq!(tree(&undo_repo), before_tree);
}

#[test]
fn m7_commit_card_edit_message_preview_and_drag_squash_preview() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = card_repo_fixture(&fixture, "m7-card-preview");
    let builder = repo_app(repo.path(), None)
        .arg("--hallmark-tabs")
        .arg("2")
        .arg("--hallmark-view")
        .arg("lane-board");

    let edited = capture_script(
        &builder,
        SCENARIO,
        "edit-preview",
        "m7_commit_card_edit.json",
        60,
        5,
    );
    assert_snapshot(&edited, SCENARIO, "edit-preview");
    let edit_tree = edited.tree().expect("edit preview tree");
    edit_tree
        .assert_key("reorder-overlay")
        .expect("edit message opens rewrite preview");
    assert!(
        edit_tree.assert_any_text("Edit message of").is_ok(),
        "reword preview explained: {}",
        crate::common::tree_text(&edited)
    );

    let dragged = capture_script(
        &builder,
        SCENARIO,
        "drag-squash",
        "m7_commit_card_drag_squash.json",
        60,
        5,
    );
    assert_snapshot(&dragged, SCENARIO, "drag-squash");
    let drag_tree = dragged.tree().expect("drag squash tree");
    drag_tree
        .assert_key("reorder-overlay")
        .expect("drag onto adjacent commit previews squash");
    assert!(
        drag_tree.assert_any_text("Squash").is_ok(),
        "squash preview explained: {}",
        crate::common::tree_text(&dragged)
    );
}

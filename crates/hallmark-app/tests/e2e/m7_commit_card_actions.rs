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

fn subjects(repo: &GitRepo) -> Vec<String> {
    repo.log()
        .expect("log")
        .into_iter()
        .map(|line| {
            line.split_once(' ')
                .map_or(line.clone(), |(_, subject)| subject.to_owned())
        })
        .collect()
}

fn board(repo: &GitRepo) -> hallmark_test::headless::HeadlessApp {
    repo_app(repo.path(), None)
        .arg("--hallmark-tabs")
        .arg("2")
        .arg("--hallmark-view")
        .arg("lane-board")
}

/// Base commit + three lane commits, the newest touching two files so every commit rubbing
/// action (uncommit file, split, reorder, reword) can be exercised via card controls.
fn rubbing_repo(fixture: &GitFixture, name: &str) -> GitRepo {
    let repo = fixture.init(name).expect("init");
    repo.write_text("README.md", "Hallmark commit rubbing fixture\n")
        .expect("write README");
    repo.commit_all("base: fixture").expect("base commit");
    repo.write_text("src/one.rs", "pub fn one() {}\n")
        .expect("write one");
    repo.commit_all("feat: first commit").expect("first commit");
    repo.write_text("src/two.rs", "pub fn two() {}\n")
        .expect("write two");
    repo.commit_all("feat: second commit")
        .expect("second commit");
    repo.write_text("a.txt", "a1\n").expect("write a");
    repo.write_text("b.txt", "b1\n").expect("write b");
    repo.commit_all("feat: two-file commit")
        .expect("two-file commit");
    repo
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

#[test]
fn m7_commit_card_uncommit_split_reorder_and_edit_apply() {
    // Uncommit b.txt from the newest commit via the card's file row + Uncommit button.
    let fixture = GitFixture::new().expect("fixture");
    let repo = rubbing_repo(&fixture, "m7-card-uncommit");
    let before_tree = tree(&repo);
    let before_log = repo.log().expect("log");
    let before_b = std::fs::read_to_string(repo.path().join("b.txt")).expect("b.txt before");
    let uncommitted = capture_script(
        &board(&repo),
        SCENARIO,
        "uncommit",
        "m7_commit_card_uncommit.json",
        80,
        5,
    );
    assert_snapshot(&uncommitted, SCENARIO, "uncommit");
    let uncommitted_tree = uncommitted.tree().expect("uncommit tree");
    uncommitted_tree
        .assert_key("lane-undo-rewrite")
        .expect("one-click undo button shown after uncommit");
    assert!(
        uncommitted_tree.assert_any_text("Undo:").is_ok(),
        "plain-language undo label shown: {}",
        crate::common::tree_text(&uncommitted)
    );
    assert_eq!(
        repo.log().expect("log after uncommit").len(),
        before_log.len()
    );
    assert_ne!(
        tree(&repo),
        before_tree,
        "HEAD tree loses the uncommitted file while working tree bytes stay"
    );
    assert!(
        !repo
            .git_raw(["cat-file", "-e", "HEAD:b.txt"])
            .expect("cat-file b.txt")
            .status
            .success(),
        "b.txt must be removed from HEAD"
    );
    assert_eq!(
        repo.git(["show", "HEAD:a.txt"])
            .expect("show a.txt")
            .stdout
            .trim(),
        "a1",
        "other file stays committed"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("b.txt")).expect("b.txt after"),
        before_b,
        "uncommitted b.txt keeps exact working-tree bytes"
    );
    assert!(
        !repo
            .git(["status", "--porcelain", "--", "b.txt"])
            .expect("status b.txt")
            .stdout
            .trim()
            .is_empty(),
        "b.txt remains uncommitted"
    );

    // Split drops the newest commit's contents into Unassigned while preserving exact bytes.
    let split_fixture = GitFixture::new().expect("split fixture");
    let split_repo = rubbing_repo(&split_fixture, "m7-card-split");
    let split_log = split_repo.log().expect("split log");
    let split_files = ["a.txt", "b.txt"].map(|p| {
        (
            p,
            std::fs::read_to_string(split_repo.path().join(p)).expect("read split file"),
        )
    });
    let split = capture_script(
        &board(&split_repo),
        SCENARIO,
        "split",
        "m7_commit_card_split.json",
        80,
        5,
    );
    assert_snapshot(&split, SCENARIO, "split");
    let split_result = split.tree().expect("split tree");
    assert!(
        split_result.assert_any_text("Undo:").is_ok(),
        "plain-language undo label shown: {}",
        crate::common::tree_text(&split)
    );
    assert!(
        split_result.by_key("lane-undo-rewrite").is_some(),
        "split exposes one-click undo"
    );
    assert_eq!(
        split_repo.log().expect("log after split").len(),
        split_log.len()
    );
    assert!(
        split_repo
            .git(["diff", "--name-only", "HEAD~1", "HEAD"])
            .expect("split commit diff")
            .stdout
            .trim()
            .is_empty(),
        "split leaves an empty commit with its changes uncommitted"
    );
    for path in ["a.txt", "b.txt"] {
        assert!(
            !split_repo
                .git(["status", "--porcelain", "--", path])
                .expect("split status")
                .stdout
                .trim()
                .is_empty(),
            "{path} becomes uncommitted after split"
        );
    }
    for (path, expected) in split_files {
        assert_eq!(
            std::fs::read_to_string(split_repo.path().join(path)).expect("read after split"),
            expected,
            "{path} working-tree bytes preserved"
        );
    }

    // Reorder moves the top card down one slot without changing any tree content.
    let reorder_fixture = GitFixture::new().expect("reorder fixture");
    let reorder_repo = rubbing_repo(&reorder_fixture, "m7-card-reorder");
    let reorder_tree = tree(&reorder_repo);
    let before_subjects = subjects(&reorder_repo);
    let reordered = capture_script(
        &board(&reorder_repo),
        SCENARIO,
        "reorder",
        "m7_commit_card_reorder.json",
        80,
        5,
    );
    assert_snapshot(&reordered, SCENARIO, "reorder");
    let reordered_tree = reordered.tree().expect("reorder tree");
    assert!(
        reordered_tree.assert_any_text("Undo:").is_ok(),
        "plain-language undo label shown: {}",
        crate::common::tree_text(&reordered)
    );
    assert!(
        reordered_tree.by_key("lane-undo-rewrite").is_some(),
        "reorder exposes one-click undo"
    );
    assert_eq!(
        tree(&reorder_repo),
        reorder_tree,
        "reorder preserves final tree"
    );
    let after_subjects = subjects(&reorder_repo);
    assert_eq!(after_subjects.len(), before_subjects.len());
    assert_eq!(
        after_subjects.last().expect("newest subject"),
        "feat: second commit",
        "newest commit moved down one slot"
    );
    assert_eq!(
        after_subjects[before_subjects.len() - 2],
        "feat: two-file commit"
    );

    // Reword applies the edited message while keeping the exact tree.
    let edit_fixture = GitFixture::new().expect("edit fixture");
    let edit_repo = rubbing_repo(&edit_fixture, "m7-card-edit-apply");
    let edit_tree = tree(&edit_repo);
    let edit_log_len = edit_repo.log().expect("edit log").len();
    let edited = capture_script(
        &board(&edit_repo),
        SCENARIO,
        "edit-apply",
        "m7_commit_card_edit_apply.json",
        80,
        5,
    );
    assert_snapshot(&edited, SCENARIO, "edit-apply");
    assert_eq!(
        subjects(&edit_repo).last().map(String::as_str),
        Some("feat: reworded from card")
    );
    assert_eq!(edit_repo.log().expect("log after edit").len(), edit_log_len);
    assert_eq!(tree(&edit_repo), edit_tree, "reword preserves final tree");
    assert!(
        edited
            .tree()
            .expect("edit apply tree")
            .by_key("lane-undo-rewrite")
            .is_some(),
        "reword exposes one-click undo"
    );
}

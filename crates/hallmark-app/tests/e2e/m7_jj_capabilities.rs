//! M7 jj capability adaptation for lanes and sessions (#129).
//!
//! Drives the headless Rune app against real colocated jj repositories and asserts:
//! - lanes map to jj `@` and local bookmarks; `@` is the active lane,
//! - no fake Git staging UI is rendered (capability-gated),
//! - the commit rail shows change ids, bookmarks and op-log entries,
//! - stage-like actions map to `JjBackend` split/restore/squash/absorb/bookmark,
//! - undo uses the `UndoEntry` parent via `restore_to_operation`.
//!
//! Assertions target PNG dimensions, zero layout warnings, element-tree keys/text and
//! live repository state rather than host-specific PNG baselines.

#![forbid(unsafe_code)]

use hallmark_core::{ChangeId, RepoId, VcsBackend};
use hallmark_git::process::block_on;
use hallmark_jj::{
    JjBackend,
    history_edit::{AbsorbRequest, SquashRequest},
};
use hallmark_test::jj::{JjFixture, is_available};

use crate::common::{assert_snapshot, capture, capture_script, repo_app, skip_planned, tree_text};

const SCENARIO: &str = "m7-jj-capabilities";

fn jj_fixture() -> Option<JjFixture> {
    if !is_available() {
        skip_planned(
            "M7 jj capability E2E",
            "jj is not on PATH; CI installs jj v0.48.0",
        );
        return None;
    }
    match JjFixture::new().expect("colocated jj fixture") {
        Some(fixture) => Some(fixture),
        None => {
            skip_planned("M7 jj capability E2E", "jj is not on PATH");
            None
        }
    }
}

/// Creates a colocated jj workspace with two working-copy files, a local bookmark
/// and multiple operation-log entries.
fn setup_jj_repo(fixture: &JjFixture) -> String {
    fixture
        .write_text("a.txt", "one\ntwo\n")
        .expect("write a.txt");
    fixture
        .write_text("b.txt", "three\nfour\n")
        .expect("write b.txt");
    fixture
        .describe("working copy: a.txt and b.txt")
        .expect("describe working copy");
    fixture
        .bookmark_create("feature")
        .expect("bookmark feature");
    fixture
        .jj(["new", "-m", "next change"])
        .expect("create next change");
    fixture
        .write_text("c.txt", "five\nsix\n")
        .expect("write c.txt");
    fixture
        .write_text("d.txt", "seven\neight\n")
        .expect("write d.txt");
    fixture
        .describe("working copy: c.txt and d.txt")
        .expect("describe active @");
    let backend = JjBackend::new().expect("jj backend");
    let repo_id = RepoId::new(fixture.repo().to_string_lossy());
    let wc = block_on(backend.change(&repo_id, &ChangeId::new("@"))).expect("working copy @");
    assert!(
        wc.is_working_copy,
        "expected @ to be the working-copy change"
    );
    wc.id.as_str().chars().take(8).collect()
}

#[test]
fn m7_jj_lane_board_hides_fake_staging_and_shows_changes_bookmarks_op_log() {
    let Some(fixture) = jj_fixture() else {
        return;
    };
    let short_change_id = setup_jj_repo(&fixture);
    let builder = repo_app(fixture.repo(), Some("lane-board"));
    let captured = capture(&builder, SCENARIO, "lane-board");
    assert_snapshot(&captured, SCENARIO, "lane-board");
    let tree = captured.tree().expect("jj lane board tree");
    for key in [
        "lane-board",
        "lane-card-@",
        "lane-card-feature",
        "lane-title-0",
        "jj-file-row-0",
        "jj-lane-actions-0",
        "jj-lane-notice-0",
        "jj-split-file-0",
        "jj-split-hunk-0",
        "jj-split-line-0",
        "jj-restore-0",
        "jj-squash-0",
        "jj-absorb-0",
        "jj-bookmark-0",
        "jj-undo-0",
        "jj-rail-0",
        "jj-rail-item-0-0",
        "jj-rail-item-0-1",
        "jj-rail-item-0-2",
    ] {
        tree.assert_key(key).expect("jj lane board key");
    }
    for fake in [
        "lane-drop-zone-0",
        "lane-staged-0",
        "lane-start-commit-0",
        "lane-create-pr-0",
        "assignment-row-0",
        "assignment-drag-handle-0",
        "hunk-drag-handle-0",
    ] {
        assert!(
            !tree.keys().contains(&fake),
            "fake Git staging element {fake} rendered in jj lane board: {}",
            tree_text(&captured)
        );
    }
    tree.assert_text_contains("lane-title-0", &short_change_id)
        .expect("active @ lane shows the working-copy change id");
    let text = tree_text(&captured);
    for expected in [
        "no staging area",
        "bookmark feature",
        "Undo:",
        "restore_to_operation",
    ] {
        assert!(
            text.contains(expected),
            "jj lane board missing {expected:?}: {text}"
        );
    }
    for fake in ["Start a commit...", "Drop files or hunks here", "Staged ("] {
        assert!(
            !text.contains(fake),
            "fake Git staging text {fake:?} rendered in jj lane board: {text}"
        );
    }
}

#[test]
fn m7_jj_changes_view_and_operations_timeline_have_no_staging_sections() {
    let Some(fixture) = jj_fixture() else {
        return;
    };
    let short_change_id = setup_jj_repo(&fixture);

    let changes = capture(
        &repo_app(fixture.repo(), Some("changes")),
        SCENARIO,
        "changes",
    );
    assert_snapshot(&changes, SCENARIO, "changes");
    let tree = changes.tree().expect("jj changes tree");
    for key in [
        "jj-view",
        "jj-auto-snapshot-notice",
        "jj-snapshot-notice-text",
        "jj-controls",
        "jj-section-working-copy",
        "jj-ledger",
        "jj-bookmarks",
        "jj-undo-entry",
    ] {
        tree.assert_key(key).expect("jj changes view key");
    }
    tree.assert_text_contains("jj-section-working-copy", "Working copy (@)")
        .expect("working-copy section label");
    tree.assert_text_contains("jj-bookmarks", "feature")
        .expect("bookmark shown in jj ledger");
    tree.assert_text_contains("jj-change-summary", &short_change_id)
        .expect("@ change id shown in jj summary");
    let text = tree_text(&changes);
    assert!(
        text.contains("no staging area"),
        "plain-language auto-snapshot explanation missing: {text}"
    );
    assert!(
        !text.contains("Staged") && !text.contains("Unstaged"),
        "jj changes view must not render Staged/Unstaged sections: {text}"
    );

    let ops = capture(
        &repo_app(fixture.repo(), Some("operations")),
        SCENARIO,
        "operations",
    );
    assert_snapshot(&ops, SCENARIO, "operations");
    let ops_tree = ops.tree().expect("jj operations tree");
    ops_tree
        .assert_key("operations-rows")
        .expect("operation rows");
    assert!(
        ops_tree.assert_any_text("Undo:").is_ok(),
        "operation-log entries use plain-language undo labels: {}",
        tree_text(&ops)
    );
}

#[test]
fn m7_jj_stage_like_action_maps_to_backend_split_and_undo_to_parent_operation() {
    let Some(fixture) = jj_fixture() else {
        return;
    };
    let short_change_id = setup_jj_repo(&fixture);
    let backend = JjBackend::new().expect("jj backend");
    let repo_id = RepoId::new(fixture.repo().to_string_lossy());
    let before = fixture.log().expect("jj log before split").len();

    let builder = repo_app(fixture.repo(), Some("lane-board"));
    let split = capture_script(&builder, SCENARIO, "split", "m7_jj_split.json", 50, 5);
    assert_snapshot(&split, SCENARIO, "split");
    assert_eq!(
        fixture.log().expect("jj log after split").len(),
        before + 1,
        "mod+alt+enter splits the selected @ file into its own jj change"
    );
    assert!(
        split
            .tree()
            .expect("split tree")
            .assert_any_text("Split c.txt into its own change")
            .is_ok(),
        "split reports a plain-language status: {}",
        tree_text(&split)
    );

    // Squash and absorb map to the same JjBackend history-editing APIs on real repos.
    let history = block_on(backend.undo_history(&repo_id, 8)).expect("undo history");
    let restorable = history
        .iter()
        .find(|entry| entry.restorable && !entry.operation.parents.is_empty())
        .expect("restorable jj operation");
    let parent = restorable.operation.parents[0].clone();
    let restored = block_on(backend.restore_to_operation(&repo_id, &parent))
        .expect("restore_to_operation from UndoEntry parent");
    assert!(!restored.description.is_empty());
    assert_eq!(
        fixture.log().expect("jj log after restore").len(),
        before,
        "restore_to_operation undoes the split operation"
    );

    // Verify the capability-gated squash/absorb APIs exposed to the lane board are callable.
    block_on(backend.squash(
        &repo_id,
        SquashRequest {
            from: Some("@".to_owned()),
            ..SquashRequest::default()
        },
    ))
    .expect("squash @ into parent");
    block_on(backend.absorb(&repo_id, AbsorbRequest::default())).expect("absorb @ into ancestors");
    let wc = block_on(backend.change(&repo_id, &ChangeId::new("@"))).expect("working copy @");
    assert!(
        wc.is_working_copy,
        "working copy @ remains after history edits"
    );
    assert!(!short_change_id.is_empty());
}

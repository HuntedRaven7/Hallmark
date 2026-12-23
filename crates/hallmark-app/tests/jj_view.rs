//! Headless Rune E2E tests for the jj working-copy change view (#33).
//!
//! These drive the real `hallmark-app` binary with `HALLMARK_REPO` pointing at a colocated
//! jj repository created by [`JjFixture`], asserting both the element tree and PNG snapshot.
//! CI installs `jj` v0.48.0 on Linux, macOS and Windows; locally the tests skip if `jj` is absent.

#![forbid(unsafe_code)]

use hallmark_test::headless::{HeadlessApp, InputScript, assert_png_diff, assert_png_size};
use hallmark_test::jj::{JjFixture, is_available};
use serde_json::json;

fn app() -> HeadlessApp {
    HeadlessApp::discover().expect("built hallmark-app binary")
}

fn repo_env(app: HeadlessApp, fixture: &JjFixture) -> HeadlessApp {
    app.env("HALLMARK_REPO", fixture.repo())
}

fn setup_identity(fixture: &JjFixture) {
    fixture
        .jj(["config", "set", "--repo", "user.name", "Hallmark Test"])
        .expect("set user.name");
    fixture
        .jj([
            "config",
            "set",
            "--repo",
            "user.email",
            "test@hallmark.invalid",
        ])
        .expect("set user.email");
}

/// A colocated jj repo with a base change and two modified files in `@`.
fn working_copy_fixture() -> Option<JjFixture> {
    let fixture = JjFixture::new().expect("jj fixture")?;
    setup_identity(&fixture);
    fixture
        .write_text("a.txt", "one\ntwo\nthree\n")
        .expect("write a.txt");
    fixture.write_text("b.txt", "base\n").expect("write b.txt");
    fixture.describe("base").expect("describe base");
    fixture.new_change().expect("new change");
    fixture
        .write_text("a.txt", "one\nTWO\nthree\n")
        .expect("modify a.txt");
    fixture
        .write_text("b.txt", "changed\n")
        .expect("modify b.txt");
    Some(fixture)
}

fn working_copy_diff(fixture: &JjFixture) -> String {
    fixture
        .jj(["diff", "--git", "-r", "@"])
        .expect("jj diff @")
        .stdout
}

#[test]
fn jj_working_copy_view_explains_auto_snapshot_and_hides_staging() {
    let Some(fixture) = working_copy_fixture() else {
        eprintln!("skipping jj E2E: jj not on PATH");
        return;
    };
    let out = fixture.root().join("capture");
    let run = repo_env(app(), &fixture)
        .size(900, 640)
        .capture(&out)
        .expect("jj capture");
    assert_png_size(&run.png().expect("jj PNG").path, 1800, 1280).expect("Rune scale 2");
    let tree = run.tree().expect("jj element tree");
    println!(
        "jj tree keys: {:?}; section: {:?}; notice: {:?}; status: {:?}",
        tree.keys(),
        tree.text_for_key("jj-section-label"),
        tree.text_for_key("jj-notice-text"),
        tree.text_for_key("view-status")
    );
    tree.assert_no_warnings().expect("no layout warnings");

    for key in [
        "jj-view",
        "jj-auto-snapshot-notice",
        "jj-snapshot-notice-text",
        "jj-controls",
        "jj-split-file",
        "jj-split-hunk",
        "jj-split-line",
        "jj-restore-file",
        "jj-bookmark-button",
        "jj-undo-button",
        "jj-ledger",
        "jj-bookmarks",
        "jj-undo-entry",
        "jj-section-working-copy",
        "jj-section-label",
        "jj-file-list",
        "jj-file-0",
        "jj-notice",
        "jj-notice-text",
        "diff-viewport",
        "diff-viewer",
    ] {
        tree.assert_key(key).expect("key present");
    }
    // Capability-driven adaptation: no staged section, no index actions.
    for key in [
        "changes-section-staged",
        "changes-section-unstaged",
        "changes-controls",
        "changes-stage-file",
        "changes-stage-all",
    ] {
        assert!(tree.by_key(key).is_none(), "staging UI leaked: {key}");
    }
    tree.assert_text_contains("jj-snapshot-notice-text", "automatically snapshots")
        .expect("auto-snapshot notice");
    tree.assert_text_contains("jj-snapshot-notice-text", "no staging area")
        .expect("no staging area notice");
    tree.assert_text_contains("jj-section-label", "Working copy (@)")
        .expect("working-copy section label");
    for text in ["a.txt", "b.txt", "Working copy (@)", "Bookmarks:"] {
        tree.assert_any_text(text).expect("text present");
    }

    // Plain-language help expands via the notice's help button.
    let mut help = InputScript::new();
    help.tap(0.1, "jj-help-toggle");
    let help_run = repo_env(app(), &fixture)
        .size(900, 640)
        .run_script(&help, &out.join("help"))
        .expect("help capture");
    let help_tree = help_run.tree().expect("help tree");
    help_tree
        .assert_key("jj-snapshot-help")
        .expect("help panel");
    help_tree
        .assert_text_contains("jj-help-snapshot", "no staging index")
        .expect("help explains no index");
    help_tree
        .assert_text_contains("jj-help-split", "split")
        .expect("help explains split");
    assert_png_diff(&help_run.snap_path, &run.snap_path).expect("help changes PNG");
}

#[test]
fn jj_stage_like_actions_split_and_restore_instead_of_staging() {
    if !is_available() {
        eprintln!("skipping jj E2E: jj not on PATH");
        return;
    }
    let out = std::env::temp_dir().join(format!("hallmark-jj-actions-{}", std::process::id()));

    // alt+s splits the selected file out of @ into its own change.
    let fixture = working_copy_fixture().expect("split fixture");
    let before = fixture.log().expect("log").len();
    let mut script = InputScript::new();
    script.step(json!({"t": 0.1, "type": "key", "name": "s", "alt": true}));
    let run = repo_env(app(), &fixture)
        .run_script(&script, &out.join("split-file"))
        .expect("split file capture");
    let tree = run.tree().expect("split file tree");
    tree.assert_text_contains("view-status", "Split")
        .expect("split status");
    assert_eq!(
        fixture.log().expect("log").len(),
        before + 1,
        "split did not create a new change"
    );
    let diff = working_copy_diff(&fixture);
    assert!(!diff.contains("a.txt"), "split file still in @: {diff}");
    assert!(
        diff.contains("b.txt"),
        "remaining file missing from @: {diff}"
    );

    // alt+h splits the selected hunk of a.txt into its own change.
    let fixture = working_copy_fixture().expect("split hunk fixture");
    let before = fixture.log().expect("log").len();
    let mut script = InputScript::new();
    script.step(json!({"t": 0.1, "type": "key", "name": "h", "alt": true}));
    let run = repo_env(app(), &fixture)
        .run_script(&script, &out.join("split-hunk"))
        .expect("split hunk capture");
    run.tree()
        .expect("split hunk tree")
        .assert_text_contains("view-status", "Split hunk")
        .expect("split hunk status");
    assert_eq!(
        fixture.log().expect("log").len(),
        before + 1,
        "hunk split did not create a new change"
    );
    let diff = working_copy_diff(&fixture);
    assert!(!diff.contains("TWO"), "split hunk still in @: {diff}");
    assert!(
        diff.contains("b.txt"),
        "remaining file missing from @: {diff}"
    );

    // alt+d then alt+y restores the selected file back to its parent, and alt+z undoes it.
    let fixture = working_copy_fixture().expect("restore fixture");
    let mut script = InputScript::new();
    script
        .step(json!({"t": 0.1, "type": "key", "name": "d", "alt": true}))
        .step(json!({"t": 0.2, "type": "key", "name": "y", "alt": true}));
    let run = repo_env(app(), &fixture)
        .run_script(&script, &out.join("restore"))
        .expect("restore capture");
    run.tree()
        .expect("restore tree")
        .assert_text_contains("view-status", "Restored")
        .expect("restore status");
    let diff = working_copy_diff(&fixture);
    assert!(
        !diff.contains("a.txt"),
        "restore did not revert a.txt: {diff}"
    );
    assert!(
        diff.contains("b.txt"),
        "restore removed unrelated file: {diff}"
    );

    let mut undo = InputScript::new();
    undo.step(json!({"t": 0.1, "type": "key", "name": "z", "alt": true}));
    let undone = repo_env(app(), &fixture)
        .run_script(&undo, &out.join("undo"))
        .expect("undo capture");
    undone
        .tree()
        .expect("undo tree")
        .assert_text_contains("view-status", "Undid")
        .expect("undo status");
    assert!(
        working_copy_diff(&fixture).contains("TWO"),
        "op-log undo did not restore a.txt"
    );
}

#[test]
fn jj_bookmark_entry_point_uses_jj_backend() {
    let Some(fixture) = working_copy_fixture() else {
        eprintln!("skipping jj E2E: jj not on PATH");
        return;
    };
    let out = fixture.root().join("bookmark-capture");
    let mut script = InputScript::new();
    script.tap(0.1, "jj-bookmark-button");
    let run = repo_env(app(), &fixture)
        .run_script(&script, &out)
        .expect("bookmark capture");
    run.tree()
        .expect("bookmark tree")
        .assert_text_contains("jj-bookmarks", "hallmark-")
        .expect("bookmark created at @");
    let bookmarks = fixture
        .jj(["bookmark", "list"])
        .expect("jj bookmark list")
        .stdout;
    assert!(
        bookmarks.contains("hallmark-"),
        "bookmark missing from jj: {bookmarks}"
    );
}

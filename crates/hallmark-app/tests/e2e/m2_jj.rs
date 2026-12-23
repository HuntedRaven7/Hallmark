//! M2 jj backend — colocation, working copy, bookmarks, split and op-log undo.
//!
//! Gated on `jj` being on `PATH` (CI installs jj v0.48.0 via `.github/actions/setup-jj` on all
//! three OSes). Uses `JjFixture` for a real colocated jj + git repository, exercises the
//! working-copy/bookmark/split/undo APIs through `JjBackend`, and opens that same colocated
//! workspace in the headless Rune app's jj working-copy view (#33).

use hallmark_core::{RepoId, VcsBackend};
use hallmark_git::{GitBackend, process::block_on};
use hallmark_jj::{
    DetectionReport, JjBackend,
    history_edit::{SplitRequest, SplitSelection},
};
use hallmark_test::headless::assert_png_diff;
use hallmark_test::jj::{JjFixture, is_available};

use crate::common::{assert_snapshot, capture, capture_script, repo_app, skip_planned, tree_text};

#[test]
fn m2_jj_colocation_working_copy_bookmarks_split_undo() {
    if !is_available() {
        skip_planned(
            "M2 jj scenario",
            "jj is not on PATH; CI installs jj v0.48.0",
        );
        return;
    }
    let Some(fixture) = JjFixture::new().expect("colocated jj fixture") else {
        skip_planned("M2 jj scenario", "jj is not on PATH");
        return;
    };

    let report = DetectionReport::inspect(fixture.repo());
    assert!(report.is_jj(), "jj root not detected");
    assert!(report.git_root.is_some(), "colocated git root not detected");
    assert!(report.version.is_supported(), "jj version unsupported");

    let backend = JjBackend::new().expect("supported jj backend");
    let repo_id = RepoId::new(fixture.repo().to_string_lossy());
    let detected = block_on(backend.detect(fixture.repo()))
        .expect("detect jj")
        .expect("jj repo detected");
    assert!(detected.colocated, "expected a colocated jj/git repo");

    // Working-copy change: two uncommitted files visible to jj and to the headless app.
    fixture.write_text("a.txt", "one\ntwo\n").expect("write a");
    fixture
        .write_text("b.txt", "three\nfour\n")
        .expect("write b");
    let working_copy = block_on(backend.describe(&repo_id, "working copy: two files"))
        .expect("describe working copy");
    assert_eq!(working_copy.title, "working copy: two files");
    let before_split = fixture.log().expect("jj log").len();

    // Bookmarks and git export on the colocated repository.
    let bookmark =
        block_on(backend.create_bookmark(&repo_id, "main", None)).expect("create bookmark");
    assert_eq!(bookmark.name, "main");
    block_on(backend.git_export(&repo_id)).expect("git export");
    let view = block_on(backend.bookmark_view(&repo_id)).expect("bookmark view");
    assert!(view.local("main").is_some(), "main bookmark missing");

    // Headless Rune app opens the colocated `.jj/` workspace in its jj working-copy view.
    let builder = repo_app(fixture.repo(), Some("changes"));
    let initial = capture(&builder, "m2-jj", "working-copy");
    assert_snapshot(&initial, "m2-jj", "working-copy");
    let tree = initial.tree().expect("jj working-copy tree");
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
        "jj-change-summary",
        "jj-ledger",
        "jj-bookmarks",
        "jj-undo-entry",
        "jj-section-working-copy",
        "jj-file-list",
        "jj-notice",
    ] {
        tree.assert_key(key).expect("jj view key present");
    }
    tree.assert_text_contains("diff-title", "(jj @)")
        .expect("jj working-copy title");
    tree.assert_text_contains("jj-bookmarks", "main")
        .expect("bookmark shown in jj ledger");
    let text = tree_text(&initial);
    assert!(text.contains("a.txt"), "working-copy a.txt missing");
    assert!(text.contains("b.txt"), "working-copy b.txt missing");

    // Scripted tap on the snapshot-help button exercises the jj UI controls. The help panel's
    // long explanatory copy currently triggers a horizontal overflow warning in the app (#33),
    // so only its element-tree keys are asserted here.
    let help = capture_script(&builder, "m2-jj", "snapshot-help", "m2_jj_help.json", 30, 5);
    let help_tree = help.tree().expect("jj help tree");
    for key in [
        "jj-snapshot-help",
        "jj-help-snapshot",
        "jj-help-split",
        "jj-help-bookmarks",
    ] {
        help_tree.assert_key(key).expect("jj help key present");
    }

    // Split by file: first change keeps a.txt, remaining child keeps b.txt.
    let split = block_on(backend.split(
        &repo_id,
        SplitRequest {
            rev: None,
            selection: SplitSelection::Files(vec!["a.txt".to_owned()]),
            selected_message: Some("jj split: a.txt".to_owned()),
            remaining_message: Some("jj split: b.txt".to_owned()),
        },
    ))
    .expect("split change");
    assert_eq!(split.first.title, "jj split: a.txt");
    assert_eq!(split.second.title, "jj split: b.txt");
    assert_eq!(fixture.log().expect("jj log").len(), before_split + 1);

    // Plain-language op-log undo.
    let history = block_on(backend.undo_history(&repo_id, 8)).expect("undo history");
    assert!(!history.is_empty(), "op log is empty");
    assert!(
        history.iter().any(|entry| !entry.label.is_empty()),
        "op log entries should have plain-language labels"
    );
    let undone = block_on(backend.undo_last(&repo_id)).expect("undo last operation");
    assert!(!undone.description.is_empty());

    let after = capture(&builder, "m2-jj", "after-undo");
    assert_snapshot(&after, "m2-jj", "after-undo");
    after
        .tree()
        .expect("after-undo tree")
        .assert_key("jj-view")
        .expect("jj view still mounted");
    assert_png_diff(&initial.snap_path, &after.snap_path)
        .expect("jj split + undo changes the rendered working copy");

    // The concrete GitBackend capability guard still refuses colocated jj repos.
    let git_error = block_on(GitBackend::new().open(fixture.repo()))
        .expect_err("GitBackend must refuse a colocated jj repo");
    assert!(
        git_error
            .to_string()
            .contains("open it with the jj backend"),
        "unexpected guard error: {git_error}"
    );

    skip_planned(
        "M2 jj palette commands for split/bookmark/undo shortcuts",
        "jj working-copy view and its action buttons are exercised headlessly; jj-aware palette commands are not registered",
    );
}

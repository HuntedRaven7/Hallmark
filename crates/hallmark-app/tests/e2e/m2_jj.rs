//! M2 jj backend — colocation, working copy, bookmarks, split and op-log undo.
//!
//! Gated on `jj` being on `PATH` (CI installs jj v0.48.0 via `.github/actions/setup-jj` on all
//! three OSes). Uses `JjFixture` for a real colocated jj + git repository and opens the same
//! working copy in the headless Rune app.

use hallmark_core::{RepoId, VcsBackend};
use hallmark_git::process::block_on;
use hallmark_jj::{
    DetectionReport, JjBackend,
    history_edit::{SplitRequest, SplitSelection},
};
use hallmark_test::headless::assert_png_diff;
use hallmark_test::jj::{JjFixture, is_available};

use crate::common::{assert_snapshot, capture, repo_app, skip_planned, tree_text};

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

    // Working-copy change: two uncommitted files visible both to jj and to the headless app.
    fixture.write_text("a.txt", "one\ntwo\n").expect("write a");
    fixture
        .write_text("b.txt", "three\nfour\n")
        .expect("write b");
    let working_copy = block_on(backend.describe(&repo_id, "working copy: two files"))
        .expect("describe working copy");
    assert_eq!(working_copy.title, "working copy: two files");

    let before = capture(
        &repo_app(fixture.repo(), Some("changes")),
        "m2-jj",
        "working-copy",
    );
    assert_snapshot(&before, "m2-jj", "working-copy");
    let tree = before.tree().expect("working copy tree");
    tree.assert_key("changes-view").expect("Changes view");
    assert!(
        tree_text(&before).contains("a.txt"),
        "working copy a.txt missing"
    );
    assert!(
        tree_text(&before).contains("b.txt"),
        "working copy b.txt missing"
    );

    // Bookmarks and git export on the colocated repository.
    let bookmark =
        block_on(backend.create_bookmark(&repo_id, "main", None)).expect("create bookmark");
    assert_eq!(bookmark.name, "main");
    block_on(backend.git_export(&repo_id)).expect("git export");
    let view = block_on(backend.bookmark_view(&repo_id)).expect("bookmark view");
    assert!(view.local("main").is_some(), "main bookmark missing");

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
    assert_eq!(fixture.log().expect("jj log").len(), 3);

    // Plain-language op-log undo.
    let history = block_on(backend.undo_history(&repo_id, 8)).expect("undo history");
    assert!(!history.is_empty(), "op log is empty");
    assert!(
        history.iter().any(|entry| !entry.label.is_empty()),
        "op log entries should have plain-language labels"
    );
    let undone = block_on(backend.undo_last(&repo_id)).expect("undo last operation");
    assert!(!undone.description.is_empty());

    let after = capture(
        &repo_app(fixture.repo(), Some("changes")),
        "m2-jj",
        "after-undo",
    );
    assert_snapshot(&after, "m2-jj", "after-undo");
    assert_png_diff(&before.snap_path, &after.snap_path)
        .expect("jj split + undo changes the rendered working copy");

    skip_planned(
        "M2 jj working-copy view and op-log UI (#33)",
        "hallmark-app opens GitBackend only; jj bookmarks/split/undo are exercised via JjBackend",
    );
}

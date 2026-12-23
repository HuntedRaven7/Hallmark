//! M2 jj backend — colocation, working copy, bookmarks, split and op-log undo.
//!
//! Gated on `jj` being on `PATH` (CI installs jj v0.48.0 via `.github/actions/setup-jj` on all
//! three OSes). Uses `JjFixture` for a real colocated jj + git repository. `hallmark-app`'s
//! GitBackend deliberately refuses colocated jj repos until the jj working-copy view (#33)
//! lands, so the headless shell capture verifies that guard while `JjBackend` exercises the
//! real working-copy/bookmark/split/undo flows.

use hallmark_core::{RepoId, VcsBackend};
use hallmark_git::{GitBackend, process::block_on};
use hallmark_jj::{
    DetectionReport, JjBackend,
    history_edit::{SplitRequest, SplitSelection},
};
use hallmark_test::jj::{JjFixture, is_available};

use crate::common::{app, assert_snapshot, capture, skip_planned};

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

    // Working-copy change: two uncommitted files visible to jj.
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

    // The GitBackend capability guard refuses colocated jj repos with a clear message.
    let git_error = block_on(GitBackend::new().open(fixture.repo()))
        .expect_err("GitBackend must refuse a colocated jj repo");
    assert!(
        git_error
            .to_string()
            .contains("open it with the jj backend"),
        "unexpected guard error: {git_error}"
    );

    // Headless shell baseline with no repository open (deterministic PNG + element tree).
    let shell = capture(&app(), "m2-jj", "shell-placeholder");
    assert_snapshot(&shell, "m2-jj", "shell-placeholder");
    let tree = shell.tree().expect("shell tree");
    tree.assert_key("hallmark-window").expect("window key");
    tree.assert_key("diff-viewport").expect("diff viewport");
    tree.assert_text_contains("diff-line-count", "2000 lines")
        .expect("virtualized diff line count");

    skip_planned(
        "M2 jj working-copy view and op-log UI (#33)",
        "hallmark-app opens GitBackend only and refuses colocated jj repos; jj colocation, working copy, bookmarks, split and undo were exercised via JjBackend",
    );
}

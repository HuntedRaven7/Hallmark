//! M7 Operations Timeline (#128): global/per-session plain-language undo over real Git and jj
//! repositories, snapshot previews, session filters, keyboard navigation and safety warnings.
//!
//! Assertions target PNG dimensions, zero layout warnings, element-tree keys/text and on-disk
//! repository state rather than platform-specific PNG baselines.

#![forbid(unsafe_code)]

use std::fs;

use hallmark_core::VcsBackend;
use hallmark_git::{DiscardApproval, GitBackend, process::block_on};
use hallmark_jj::JjBackend;
use hallmark_test::git::GitFixture;
use hallmark_test::headless::{HeadlessApp, HeadlessRun, InputScript, assert_png_size};
use hallmark_test::jj::{JjFixture, is_available};
use serde_json::json;

use crate::common::{PNG_HEIGHT, PNG_WIDTH, app, artifact_root, capture, skip_planned};

const SCENARIO: &str = "m7-operations-timeline";

fn assert_capture(run: &HeadlessRun) {
    let tree = run.tree().expect("element tree");
    tree.assert_no_warnings().expect("no layout warnings");
    let png = run.png().expect("PNG");
    assert_png_size(&png.path, PNG_WIDTH, PNG_HEIGHT).expect("Rune scale 2");
}

fn capture_script(builder: &HeadlessApp, name: &str, script: &InputScript) -> HeadlessRun {
    let dir = artifact_root(SCENARIO).join(name);
    fs::create_dir_all(&dir).expect("create capture dir");
    let script_path = dir.join("script.json");
    script.write(&script_path).expect("write input script");
    let app = builder
        .clone()
        .script_file(&script_path)
        .frames(60)
        .every(5);
    app.capture(&dir).expect("capture script run")
}

fn find_row_key(run: &HeadlessRun, needle: &str) -> Option<String> {
    run.tree()
        .expect("tree")
        .elements
        .iter()
        .find(|element| {
            element
                .key
                .as_deref()
                .is_some_and(|key| key.starts_with("operations-row-"))
                && element
                    .text_content()
                    .is_some_and(|text| text.contains(needle))
        })
        .and_then(|element| element.key.clone())
}

fn rebase_fixture(fixture: &GitFixture) -> (hallmark_test::git::GitRepo, String) {
    let repo = fixture.init("m7-timeline-git").expect("init");
    repo.write_text("shared.txt", "base\n").expect("write");
    repo.commit_all("base").expect("commit base");
    repo.checkout_new("feature").expect("checkout feature");
    repo.write_text("a.txt", "a\n").expect("write a");
    repo.commit_all("feature: 1").expect("commit 1");
    repo.write_text("b.txt", "b\n").expect("write b");
    repo.commit_all("feature: 2").expect("commit 2");
    repo.write_text("c.txt", "c\n").expect("write c");
    repo.commit_all("feature: 3").expect("commit 3");
    let before_rebase = repo.head().expect("head before rebase");

    repo.checkout("main").expect("checkout main");
    repo.write_text("shared.txt", "main change\n")
        .expect("write main");
    repo.commit_all("main: edit shared.txt")
        .expect("commit main");
    repo.checkout("feature").expect("back to feature");
    repo.git(["rebase", "main"]).expect("rebase");
    (repo, before_rebase)
}

#[test]
fn m7_timeline_git_entries_preview_filter_keyboard_and_one_click_revert() {
    let fixture = GitFixture::new().expect("fixture");
    let (repo, before_rebase) = rebase_fixture(&fixture);

    // Add a byte-exact discard snapshot alongside the reflog operations.
    repo.write_text("d.txt", "discarded line\n")
        .expect("write discarded file");
    let backend = GitBackend::new();
    let repo_id = block_on(backend.open(repo.path())).expect("open").id;
    block_on(backend.discard_file(&repo_id, "d.txt", DiscardApproval::Confirmed)).expect("discard");

    let builder = app()
        .env("HALLMARK_REPO", repo.path())
        .arg("--hallmark-tabs")
        .arg("2")
        .env("HALLMARK_VIEW", "operations");
    let initial = capture(&builder, SCENARIO, "git-initial");
    assert_capture(&initial);
    let tree = initial.tree().expect("tree");
    tree.assert_text("view-title", "Operations Timeline")
        .expect("timeline panel title");
    for key in [
        "operations-viewport",
        "operations-rows",
        "timeline-filter-bar",
        "timeline-filter-all",
        "timeline-filter-session-0",
        "timeline-preview",
        "timeline-preview-diff",
        "timeline-revert-button",
    ] {
        tree.assert_key(key).expect("keyed element");
    }
    tree.assert_any_text("Undo: rebased 3 commits onto main")
        .expect("reflog entry in plain language");
    tree.assert_any_text("Undo: discarded changes to d.txt")
        .expect("discard snapshot entry in plain language");
    tree.assert_any_text("2023-11-14 22:13 UTC")
        .expect("timestamp shown for fixed fixture commit");
    tree.assert_any_text("Workspace")
        .expect("affected session shown for global operations");

    // Keyboard navigation and snapshot preview.
    let mut keyboard = InputScript::new();
    keyboard
        .step(json!({"t": 0.10, "type": "key", "name": "i", "cmd": true, "alt": true}))
        .step(json!({"t": 0.25, "type": "key", "name": "q", "cmd": true, "alt": true}));
    let keyboard_run = capture_script(&builder, "git-keyboard", &keyboard);
    assert_capture(&keyboard_run);
    keyboard_run
        .tree()
        .expect("keyboard tree")
        .assert_any_text("Timeline preview:")
        .expect("mod+alt+q previews the selected snapshot");

    // Session filter cycling via keyboard.
    let mut filter_keys = InputScript::new();
    filter_keys.step(json!({"t": 0.10, "type": "key", "name": "d", "cmd": true, "alt": true}));
    let filtered = capture_script(&builder, "git-filter", &filter_keys);
    assert_capture(&filtered);
    filtered
        .tree()
        .expect("filter tree")
        .assert_any_text("Timeline filter:")
        .expect("mod+alt+d cycles the session filter");

    // Selecting the reflog rebase row shows a diff preview of the files it will restore.
    let rebase_key =
        find_row_key(&initial, "Undo: rebased 3 commits onto main").expect("rebase timeline row");
    let preview_run = capture_script(
        &builder,
        "git-preview",
        InputScript::new().tap(0.10, &rebase_key),
    );
    assert_capture(&preview_run);
    preview_run
        .tree()
        .expect("preview tree")
        .assert_any_text("shared.txt")
        .expect("snapshot preview lists the affected file/diff");

    // One-click revert restores HEAD, index and working tree to before the rebase.
    let mut revert = InputScript::new();
    revert
        .tap(0.10, &rebase_key)
        .tap(0.35, "timeline-revert-button");
    let reverted = capture_script(&builder, "git-revert", &revert);
    assert_capture(&reverted);
    reverted
        .tree()
        .expect("reverted tree")
        .assert_any_text("Undo: rebased 3 commits onto main")
        .expect("revert reports the undone operation");
    assert_eq!(repo.head().expect("head after revert"), before_rebase);
    assert_eq!(
        fs::read_to_string(repo.path().join("shared.txt")).expect("shared.txt"),
        "base\n"
    );
    for path in ["a.txt", "b.txt", "c.txt"] {
        assert!(repo.path().join(path).exists(), "{path} restored");
    }
    assert!(
        !repo.path().join("d.txt").exists(),
        "unrelated discard stays"
    );
}

#[test]
fn m7_timeline_warns_and_refuses_unsafe_revert() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("m7-timeline-unsafe").expect("init");
    repo.write_text("tracked.txt", "baseline\n")
        .expect("write baseline");
    repo.commit_all("first").expect("first commit");
    repo.write_text("tracked.txt", "second\n")
        .expect("write second");
    repo.commit_all("second").expect("second commit");
    let head_before = repo.head().expect("head");
    repo.write_text("tracked.txt", "uncommitted work\n")
        .expect("dirty worktree");

    let builder = app()
        .env("HALLMARK_REPO", repo.path())
        .env("HALLMARK_VIEW", "operations");
    let initial = capture(&builder, SCENARIO, "git-unsafe");
    assert_capture(&initial);
    initial
        .tree()
        .expect("unsafe tree")
        .assert_any_text("working tree has uncommitted changes")
        .expect("safety warning shown before reverting");

    let commit_key =
        find_row_key(&initial, "Undo: committed: second").expect("commit timeline row");
    let mut revert = InputScript::new();
    revert
        .tap(0.10, &commit_key)
        .tap(0.35, "timeline-revert-button");
    let blocked = capture_script(&builder, "git-unsafe-revert", &revert);
    assert_capture(&blocked);
    blocked
        .tree()
        .expect("blocked tree")
        .assert_any_text("Undo blocked:")
        .expect("unsafe revert is refused with a warning");
    assert_eq!(repo.head().expect("head unchanged"), head_before);
    assert_eq!(
        fs::read_to_string(repo.path().join("tracked.txt")).expect("tracked.txt"),
        "uncommitted work\n"
    );
}

#[test]
fn m7_timeline_jj_op_log_preview_and_revert() {
    if !is_available() {
        skip_planned(
            "M7 jj timeline scenario",
            "jj is not on PATH; CI installs jj v0.48.0",
        );
        return;
    }
    let Some(fixture) = JjFixture::new().expect("jj fixture") else {
        skip_planned("M7 jj timeline scenario", "jj is not on PATH");
        return;
    };
    let backend = JjBackend::new().expect("jj backend");
    let repo = hallmark_core::RepoId::new(fixture.repo().to_string_lossy());
    fixture.write_text("a.txt", "one\ntwo\n").expect("write a");
    block_on(backend.describe(&repo, "working copy: two lines")).expect("describe working copy");
    block_on(backend.create_bookmark(&repo, "main", None)).expect("create bookmark");
    block_on(backend.git_export(&repo)).expect("git export");
    block_on(backend.new_change(&repo, Some("jj timeline change"))).expect("new change");
    let before_log = fixture.log().expect("jj log before revert");

    let builder = app()
        .env("HALLMARK_REPO", fixture.repo())
        .env("HALLMARK_VIEW", "operations");
    let initial = capture(&builder, SCENARIO, "jj-initial");
    assert_capture(&initial);
    let tree = initial.tree().expect("jj timeline tree");
    tree.assert_text("view-title", "Operations Timeline")
        .expect("timeline title");
    tree.assert_key("operations-viewport")
        .expect("timeline viewport");
    tree.assert_key("timeline-preview-diff")
        .expect("snapshot preview");
    tree.assert_key("timeline-filter-all")
        .expect("session filter");
    tree.assert_any_text("Undo:")
        .expect("plain-language jj op-log entries");
    tree.assert_any_text("restoring an earlier jj operation")
        .expect("jj op restore warning shown in preview");

    let first_row = find_row_key(&initial, "Undo:").expect("jj operation row");
    let mut revert = InputScript::new();
    revert
        .tap(0.10, &first_row)
        .tap(0.35, "timeline-revert-button");
    let reverted = capture_script(&builder, "jj-revert", &revert);
    assert_capture(&reverted);
    reverted
        .tree()
        .expect("jj reverted tree")
        .assert_any_text("Restored jj repository to operation")
        .expect("jj op restore reported");
    assert_ne!(
        fixture.log().expect("jj log after revert"),
        before_log,
        "jj op restore changes repository state"
    );
}

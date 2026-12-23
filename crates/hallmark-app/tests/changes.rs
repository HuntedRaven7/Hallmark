//! Headless E2E tests for the Changes view (#16) against real git fixture repositories.
//!
//! Rune's `--snap`/`--tree`/`--script` flags drive the actual `hallmark-app` binary with
//! `HALLMARK_REPO`, so these checks exercise real `GitBackend` status, diffs and writes.

#![forbid(unsafe_code)]

use hallmark_test::git::GitFixture;
use hallmark_test::headless::{HeadlessApp, InputScript, assert_png_diff, assert_png_size};
use serde_json::json;

fn app() -> HeadlessApp {
    HeadlessApp::discover().expect("built hallmark-app binary")
}

fn repo_env(app: HeadlessApp, repo: &hallmark_test::git::GitRepo) -> HeadlessApp {
    app.env("HALLMARK_REPO", repo.path())
}

#[test]
fn changes_view_renders_statuses_binary_and_large_files_in_headless_png() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("changes-statuses").expect("init");
    repo.write_text("src/lib.rs", "pub fn base() {}\npub fn keep() {}\n")
        .expect("write");
    repo.write_text("old_name.txt", "same\nline two\nline three\n")
        .expect("write");
    repo.write_binary("blob.bin", &[0, 1, 2, 3]).expect("write");
    repo.write_text("large.txt", "initial\n").expect("write");
    repo.commit_all("base").expect("commit");

    repo.write_text("src/lib.rs", "pub fn base() {}\npub fn changed() {}\n")
        .expect("modify");
    repo.rename("old_name.txt", "new_name.txt").expect("rename");
    repo.write_binary("blob.bin", &[0, 1, 2, 3, 4, 5])
        .expect("modify binary");
    repo.write_text("untracked.txt", "new file\n")
        .expect("untracked");
    let huge: String = (0..2_100)
        .map(|i| format!("generated line {i}\n"))
        .collect();
    repo.write_text("large.txt", &huge).expect("write large");
    repo.stage("src/lib.rs").expect("stage modification");

    let root =
        std::env::temp_dir().join(format!("hallmark-changes-statuses-{}", std::process::id()));
    let run = repo_env(app(), &repo)
        .size(900, 640)
        .capture(&root)
        .expect("changes capture");
    assert_png_size(&run.png().expect("changes PNG").path, 1800, 1280).expect("Rune scale 2");
    let tree = run.tree().expect("changes element tree");
    tree.assert_no_warnings().expect("no layout warnings");
    for key in [
        "changes-view",
        "changes-controls",
        "changes-sections",
        "changes-section-staged",
        "changes-section-unstaged",
        "changes-notice",
        "changes-notice-text",
        "diff-viewport",
        "diff-viewer",
    ] {
        tree.assert_key(key).expect("key present");
    }
    for text in [
        "Staged",
        "Unstaged",
        "modified",
        "renamed",
        "deleted",
        "untracked",
        "binary",
        "large",
        "← old_name.txt",
    ] {
        tree.assert_any_text(text).expect("status text present");
    }

    // Selecting the binary file shows a graceful notice instead of binary bytes.
    let mut select_binary = InputScript::new();
    select_binary.tap(0.1, "changes-file-unstaged-0");
    let binary_run = repo_env(app(), &repo)
        .size(900, 640)
        .run_script(&select_binary, &root.join("binary"))
        .expect("binary capture");
    binary_run
        .tree()
        .expect("binary tree")
        .assert_text_contains("changes-notice-text", "Binary file")
        .expect("binary notice");

    // Selecting the large file shows the large-file notice; alt+o loads the full virtualized diff.
    let mut select_large = InputScript::new();
    select_large
        .tap(0.1, "changes-file-unstaged-1")
        .step(json!({"t": 0.2, "type": "key", "name": "o", "alt": true}));
    let large_run = repo_env(app(), &repo)
        .size(900, 640)
        .run_script(&select_large, &root.join("large"))
        .expect("large capture");
    let large_tree = large_run.tree().expect("large tree");
    large_tree
        .assert_key("diff-line-3")
        .expect("loaded diff lines");
    assert_png_diff(&large_run.snap_path, &run.snap_path).expect("loading full diff changes PNG");
}

#[test]
fn changes_keyboard_stage_unstage_discard_and_undo_against_real_git() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("changes-actions").expect("init");
    repo.write_text("a.txt", "one\ntwo\n").expect("write");
    repo.write_text("b.txt", "base\n").expect("write");
    repo.commit_all("base").expect("commit");
    repo.write_text("a.txt", "one\ntwo\nthree\n")
        .expect("modify a");
    repo.write_text("b.txt", "changed\n").expect("modify b");

    let root =
        std::env::temp_dir().join(format!("hallmark-changes-actions-{}", std::process::id()));

    // alt+s stages the selected file (a.txt).
    let mut stage = InputScript::new();
    stage.step(json!({"t": 0.1, "type": "key", "name": "s", "alt": true}));
    let staged_run = repo_env(app(), &repo)
        .run_script(&stage, &root.join("stage"))
        .expect("stage capture");
    assert!(
        repo.status().expect("status").contains("M  a.txt"),
        "alt+s did not stage a.txt: {:?} (status: {:?})",
        repo.status().expect("status"),
        staged_run
            .tree()
            .expect("stage tree")
            .text_for_key("view-status")
    );

    // alt+u unstages it again.
    let mut unstage = InputScript::new();
    unstage.step(json!({"t": 0.1, "type": "key", "name": "u", "alt": true}));
    let unstaged_run = repo_env(app(), &repo)
        .run_script(&unstage, &root.join("unstage"))
        .expect("unstage capture");
    assert!(
        repo.status().expect("status").contains(" M a.txt"),
        "alt+u did not unstage a.txt: {:?} (status: {:?}, notice: {:?})",
        repo.status().expect("status"),
        unstaged_run
            .tree()
            .expect("unstage tree")
            .text_for_key("view-status"),
        unstaged_run
            .tree()
            .expect("unstage tree")
            .text_for_key("changes-notice-text")
    );

    // alt+d asks for confirmation; alt+y confirms and creates an undo snapshot.
    let mut discard = InputScript::new();
    discard
        .step(json!({"t": 0.1, "type": "key", "name": "d", "alt": true}))
        .step(json!({"t": 0.2, "type": "key", "name": "y", "alt": true}));
    let discarded = repo_env(app(), &repo)
        .run_script(&discard, &root.join("discard"))
        .expect("discard capture");
    assert!(
        !repo.status().expect("status").contains("a.txt"),
        "discard did not remove a.txt changes: {:?}",
        repo.status().expect("status")
    );
    discarded
        .tree()
        .expect("discard tree")
        .assert_text_contains("view-status", "Discarded")
        .expect("discard status");

    // alt+z restores the discarded file from its snapshot.
    let mut undo = InputScript::new();
    undo.step(json!({"t": 0.1, "type": "key", "name": "z", "alt": true}));
    let undone = repo_env(app(), &repo)
        .run_script(&undo, &root.join("undo"))
        .expect("undo capture");
    assert!(
        repo.status().expect("status").contains(" M a.txt"),
        "undo did not restore a.txt: {:?}",
        repo.status().expect("status")
    );
    undone
        .tree()
        .expect("undo tree")
        .assert_text_contains("view-status", "Undo:")
        .expect("undo status");

    // mod+shift+a stages all changes.
    let mut stage_all = InputScript::new();
    stage_all.step(json!({"t": 0.1, "type": "key", "name": "a", "cmd": true, "shift": true}));
    repo_env(app(), &repo)
        .run_script(&stage_all, &root.join("stage-all"))
        .expect("stage all capture");
    let status = repo.status().expect("status");
    assert!(
        status.contains("M  a.txt"),
        "stage all missed a.txt: {status}"
    );
    assert!(
        status.contains("M  b.txt"),
        "stage all missed b.txt: {status}"
    );
}

#[test]
fn changes_hunk_and_line_staging_wired_to_partial_staging() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("changes-partial").expect("init");
    let mut base = String::new();
    for i in 0..30 {
        base.push_str(&format!("line {i}\n"));
    }
    repo.write_text("src/hunks.txt", &base).expect("write");
    repo.commit_all("base").expect("commit");

    let mut edited = base.clone();
    edited = edited.replace("line 1\n", "line 1 edited\n");
    edited = edited.replace("line 25\n", "line 25 edited\n");
    repo.write_text("src/hunks.txt", &edited).expect("edit");

    let root =
        std::env::temp_dir().join(format!("hallmark-changes-partial-{}", std::process::id()));

    // alt+h stages the first hunk via GitBackend::stage_hunks.
    let mut stage_hunk = InputScript::new();
    stage_hunk.step(json!({"t": 0.1, "type": "key", "name": "h", "alt": true}));
    repo_env(app(), &repo)
        .run_script(&stage_hunk, &root.join("hunk"))
        .expect("hunk capture");
    let staged = repo.git(["diff", "--cached"]).expect("staged diff");
    assert!(
        staged.stdout.contains("+line 1 edited"),
        "hunk not staged: {}",
        staged.stdout
    );
    assert!(
        !staged.stdout.contains("+line 25 edited"),
        "second hunk should remain unstaged"
    );
    let unstaged = repo.git(["diff"]).expect("unstaged diff");
    assert!(unstaged.stdout.contains("+line 25 edited"));

    // Select a single added line in the remaining hunk and stage it with alt+l.
    let mut stage_line = InputScript::new();
    stage_line
        .step(json!({"t": 0.1, "type": "key", "name": "Down", "cmd": true}))
        .tap(0.2, "diff-line-6")
        .step(json!({"t": 0.3, "type": "key", "name": "l", "alt": true}));
    let run = repo_env(app(), &repo)
        .run_script(&stage_line, &root.join("line"))
        .expect("line capture");
    run.tree()
        .expect("line tree")
        .assert_any_text("Staged 1 hunk selection(s)")
        .expect("line staging status");
    let staged = repo.git(["diff", "--cached"]).expect("staged diff");
    assert!(staged.stdout.contains("+line 1 edited"));
    assert!(
        staged.stdout.contains("+line 25 edited"),
        "line not staged: {}",
        staged.stdout
    );
}

#[test]
fn changes_view_shows_conflicted_files() {
    let fixture = GitFixture::new().expect("fixture");
    let conflict = fixture
        .conflict_fixture("changes-conflict")
        .expect("conflict");
    let root =
        std::env::temp_dir().join(format!("hallmark-changes-conflict-{}", std::process::id()));
    let run = repo_env(app(), &conflict.repo)
        .size(900, 640)
        .capture(&root)
        .expect("conflict capture");
    let tree = run.tree().expect("conflict tree");
    tree.assert_no_warnings().expect("no layout warnings");
    tree.assert_any_text("conflicted")
        .expect("conflicted badge");
    tree.assert_text_contains("changes-notice-text", "Conflicted file")
        .expect("conflict notice");
}

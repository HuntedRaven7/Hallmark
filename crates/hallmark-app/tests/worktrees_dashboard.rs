//! Headless E2E tests for the worktree dashboard (#62) against real git fixture repositories.

#![forbid(unsafe_code)]

use std::path::Path;

use hallmark_test::git::GitFixture;
use hallmark_test::headless::{HeadlessApp, InputScript};
use serde_json::json;

fn app() -> HeadlessApp {
    HeadlessApp::discover().expect("built hallmark-app binary")
}

fn temp_root(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("hallmark-{tag}-{}", std::process::id()))
}

fn worktree_list(repo: &hallmark_test::git::GitRepo) -> String {
    repo.git(["worktree", "list", "--porcelain"])
        .expect("worktree list")
        .stdout
}

fn path_for_branch(repo: &hallmark_test::git::GitRepo, branch: &str) -> std::path::PathBuf {
    let list = worktree_list(repo);
    list.split("\n\n")
        .find(|block| block.contains(&format!("branch refs/heads/{branch}")))
        .and_then(|block| {
            block
                .lines()
                .find_map(|line| line.strip_prefix("worktree "))
        })
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| panic!("worktree for {branch} not in: {list}"))
}

#[test]
fn dashboard_lists_main_and_linked_worktrees_with_branch_status_and_pr() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("dash-main").expect("init");
    repo.write_text("a.txt", "a\n").expect("write");
    repo.commit_all("base").expect("commit");
    repo.git(["worktree", "add", "-q", "-b", "pr-77", "../dash-pr"])
        .expect("add worktree");
    let linked = fixture.root().join("dash-pr");
    std::fs::write(linked.join("dirty.txt"), "unsaved\n").expect("dirty linked worktree");

    let run = app()
        .env("HALLMARK_REPO", repo.path())
        .env("HALLMARK_VIEW", "worktrees")
        .capture(&temp_root("worktree-dashboard"))
        .expect("dashboard capture");
    let tree = run.tree().expect("tree");
    tree.assert_no_warnings().expect("no warnings");
    for key in [
        "worktree-dashboard",
        "worktree-controls",
        "worktree-rows",
        "worktree-row-0",
        "worktree-row-1",
        "worktree-branch-1",
        "worktree-status-1",
        "worktree-link-1",
    ] {
        tree.assert_key(key).expect("dashboard key");
    }
    tree.assert_any_text("pr-77").expect("linked branch");
    tree.assert_any_text("1 changed file")
        .expect("dirty status");
    tree.assert_any_text("PR #77").expect("linked PR");
}

#[test]
fn dashboard_creates_switches_and_safely_removes_worktrees() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("dash-actions").expect("init");
    repo.write_text("a.txt", "a\n").expect("write");
    repo.commit_all("base").expect("commit");

    let root = temp_root("worktree-create");
    let mut create = InputScript::new();
    create
        .step(json!({"t": 0.1, "focus_key": "worktree-new-branch"}))
        .step(json!({"t": 0.2, "type": "type", "text": "pr-42"}))
        .step(json!({"t": 0.4, "focus_key": "worktree-new-path"}))
        .step(json!({"t": 0.5, "type": "type", "text": "review-42"}))
        .step(json!({"t": 1.2, "type": "key", "name": "w", "alt": true, "shift": true}));
    let created = app()
        .env("HALLMARK_REPO", repo.path())
        .env("HALLMARK_VIEW", "worktrees")
        .run_script(&create, &root)
        .expect("create capture");
    let created_tree = created.tree().expect("create tree");
    assert!(
        created_tree.assert_any_text("Created worktree").is_ok(),
        "worktree creation failed: status {:?}",
        created_tree.text_for_key("view-status")
    );
    let list = worktree_list(&repo);
    assert!(list.contains("pr-42"), "worktree not created: {list}");

    // Unsaved work in the linked worktree must block ordinary removal.
    let linked = path_for_branch(&repo, "pr-42");
    std::fs::write(linked.join("dirty.txt"), "unsaved\n").expect("dirty new worktree");
    let mut remove = InputScript::new();
    remove
        .step(json!({"t": 0.1, "type": "key", "name": "j", "alt": true, "shift": true}))
        .step(json!({"t": 0.2, "type": "key", "name": "d", "alt": true, "shift": true}));
    let warned = app()
        .env("HALLMARK_REPO", repo.path())
        .env("HALLMARK_VIEW", "worktrees")
        .run_script(&remove, &root.join("warn"))
        .expect("warn capture");
    warned
        .tree()
        .expect("warn tree")
        .assert_any_text("unsaved change(s)")
        .expect("unsaved-work warning");
    assert!(
        warned
            .tree()
            .expect("warn tree")
            .assert_key("worktree-force-remove-1")
            .is_ok()
    );
    assert!(
        worktree_list(&repo).contains("pr-42"),
        "dirty worktree must not be removed"
    );

    // Explicit force removal in the same session cleans it up.
    let mut force = InputScript::new();
    force
        .step(json!({"t": 0.1, "type": "key", "name": "j", "alt": true, "shift": true}))
        .step(json!({"t": 0.2, "type": "key", "name": "d", "alt": true, "shift": true}))
        .step(json!({"t": 0.4, "type": "key", "name": "y", "alt": true, "shift": true}));
    app()
        .env("HALLMARK_REPO", repo.path())
        .env("HALLMARK_VIEW", "worktrees")
        .run_script(&force, &root.join("force"))
        .expect("force capture");
    assert!(
        !worktree_list(&repo).contains("pr-42"),
        "force removal did not remove worktree: {}",
        worktree_list(&repo)
    );
}

#[test]
fn dashboard_opens_a_linked_worktree_in_headless_tree() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("dash-open").expect("init");
    repo.write_text("a.txt", "a\n").expect("write");
    repo.commit_all("base").expect("commit");
    repo.git(["worktree", "add", "-q", "-b", "task/ABC-1", "../dash-task"])
        .expect("add worktree");
    let linked = fixture.root().join("dash-task");
    assert!(Path::new(&linked).is_dir());

    let mut script = InputScript::new();
    script
        .step(json!({"t": 0.1, "type": "key", "name": "j", "alt": true, "shift": true}))
        .step(json!({"t": 0.2, "type": "key", "name": "o", "alt": true, "shift": true}));
    let run = app()
        .env("HALLMARK_REPO", repo.path())
        .env("HALLMARK_VIEW", "worktrees")
        .run_script(&script, &temp_root("worktree-open"))
        .expect("open capture");
    let tree = run.tree().expect("tree");
    tree.assert_any_text("Switched to worktree")
        .expect("switch status");
}

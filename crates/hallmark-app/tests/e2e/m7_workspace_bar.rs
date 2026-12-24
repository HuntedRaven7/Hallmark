//! M7 Workspace UI — left navigation rail and top workspace bar (#114).
//!
//! Drives headless Rune `--snap`, `--tree` and scripted pointer/keyboard input against both the
//! default synthetic diff and a real Git fixture with a non-`main` target branch, asserting PNG
//! rendering, element-tree keys/text, accessibility labels and tooltips, and the fetch/update flow.

use hallmark_test::git::GitFixture;
use hallmark_test::headless::{HeadlessApp, InputScript};

use crate::common::{app, assert_snapshot, capture, capture_script, has_command, repo_app};

const SCENARIO: &str = "m7-workspace-bar";

fn raw_tree_json(run: &hallmark_test::headless::HeadlessRun) -> String {
    std::fs::read_to_string(&run.tree_path).expect("read element tree")
}

/// Builds a deterministic Git repo tracking `origin/trunk`, two commits behind the remote.
fn upstream_fixture() -> (GitFixture, std::path::PathBuf, std::path::PathBuf) {
    let fixture = GitFixture::new().expect("fixture");
    let remote = fixture.bare_remote("origin.git").expect("bare remote");
    fixture
        .git([
            "--git-dir",
            remote.to_str().expect("remote path"),
            "symbolic-ref",
            "HEAD",
            "refs/heads/trunk",
        ])
        .expect("remote default branch");

    let seed = fixture.clone_remote(&remote, "seed").expect("seed clone");
    seed.write_text("README.md", "Hallmark workspace fixture\n")
        .expect("write README");
    seed.commit_all("base: fixture").expect("base commit");
    seed.push("origin", "trunk").expect("push base");
    seed.fetch("origin").expect("fetch");
    seed.set_upstream("trunk", "origin").expect("upstream");

    let workspace = fixture
        .clone_remote(&remote, "workspace")
        .expect("workspace clone");
    workspace.fetch("origin").expect("fetch");
    workspace
        .set_upstream("trunk", "origin")
        .expect("set upstream");

    let producer = fixture
        .clone_remote(&remote, "producer")
        .expect("producer clone");
    producer
        .write_text("one.txt", "upstream one\n")
        .expect("write one");
    producer.commit_all("upstream: one").expect("commit one");
    producer
        .write_text("two.txt", "upstream two\n")
        .expect("write two");
    producer.commit_all("upstream: two").expect("commit two");
    producer
        .push("origin", "trunk")
        .expect("push upstream commits");

    workspace.fetch("origin").expect("fetch upstream refs");
    (fixture, remote, workspace.path().to_path_buf())
}

#[test]
fn m7_navigation_rail_top_bar_labels_and_tooltips() {
    let builder = app();
    let initial = capture(&builder, SCENARIO, "rail");
    assert_snapshot(&initial, SCENARIO, "rail");
    let tree = initial.tree().expect("rail tree");
    for key in [
        "hallmark-window",
        "diff-header",
        "diff-title",
        "diff-viewport",
        "header-palette-button",
        "shell-sidebar",
        "nav-changes",
        "nav-review",
        "nav-history",
        "nav-worktrees",
        "nav-agent",
        "nav-operations",
        "nav-keymap",
        "nav-settings",
        "workspace-top-bar",
        "top-target-branch",
        "top-upstream-pill",
        "top-repo-switcher",
        "top-new-session",
        "shell-status",
    ] {
        tree.assert_key(key).expect("rail/top bar key");
    }
    let labels: Vec<&str> = tree
        .elements
        .iter()
        .filter_map(|e| e.label.as_deref())
        .collect();
    for label in [
        "Main navigation",
        "Workspace",
        "Reviews / Inbox",
        "History",
        "Worktrees",
        "Agent sessions",
        "Operations Timeline",
        "Keybindings",
        "Settings",
        "New branch / session",
    ] {
        assert!(
            labels.contains(&label),
            "missing accessibility label {label:?}"
        );
    }
    tree.assert_text("top-upstream-pill", "0 upstream commits")
        .expect("upstream pill text");

    let raw = raw_tree_json(&initial);
    for help in [
        "Workspace — Changes and staging (mod+1)",
        "Reviews / Inbox — pre-push review (mod+2)",
        "Agent sessions and findings (mod+alt+v)",
        "Operations timeline and undo history (mod+alt+t)",
        "Theme and workspace settings (mod+alt+s)",
        "Choose the target branch for upstream commits",
        "Fetch from",
        "Switch between registered repositories",
        "Create a new branch lane session",
    ] {
        assert!(
            raw.contains(help),
            "missing tooltip {help:?} in element tree"
        );
    }

    for command in [
        "view.changes",
        "view.review",
        "view.history",
        "view.worktrees",
        "view.keymap",
        "workspace.agent_sessions",
        "workspace.operations",
        "workspace.settings",
        "workspace.target_branch",
        "workspace.fetch",
        "workspace.update",
        "workspace.repo_switcher",
    ] {
        assert!(has_command(command), "command {command} is registered");
    }
}

#[test]
fn m7_rail_scripted_activation_and_keyboard_focus() {
    let builder = app();

    let agent = capture_script(
        &builder,
        SCENARIO,
        "rail-agent",
        "m7_rail_agent.json",
        60,
        5,
    );
    assert_snapshot(&agent, SCENARIO, "rail-agent");
    let tree = agent.tree().expect("agent tree");
    tree.assert_text("view-title", "Agent sessions")
        .expect("agent panel title");
    tree.assert_key("agent-review-panel")
        .expect("agent review panel");

    let operations = capture_script(
        &builder,
        SCENARIO,
        "rail-operations",
        "m7_rail_operations.json",
        60,
        5,
    );
    assert_snapshot(&operations, SCENARIO, "rail-operations");
    let tree = operations.tree().expect("operations tree");
    tree.assert_text("view-title", "Operations Timeline")
        .expect("operations title");
    tree.assert_key("operations-viewport")
        .expect("operations viewport");

    let settings = capture_script(
        &builder,
        SCENARIO,
        "rail-settings",
        "m7_rail_settings.json",
        60,
        5,
    );
    assert_snapshot(&settings, SCENARIO, "rail-settings");
    let tree = settings.tree().expect("settings tree");
    tree.assert_text("view-title", "Settings")
        .expect("settings title");
    tree.assert_key("settings-viewport")
        .expect("settings viewport");

    let keyboard = capture_script(
        &builder,
        SCENARIO,
        "rail-keyboard",
        "m7_rail_keyboard.json",
        90,
        5,
    );
    assert_snapshot(&keyboard, SCENARIO, "rail-keyboard");
    let tree = keyboard.tree().expect("rail keyboard tree");
    tree.assert_text("view-title", "Operations Timeline")
        .expect("Tab + Enter activates the focused rail button");
}

#[test]
fn m7_top_bar_target_upstream_fetch_and_update() {
    let (_fixture, remote, workspace) = upstream_fixture();
    let builder = repo_app(&workspace, Some("changes"));

    let initial = capture(&builder, SCENARIO, "git-target");
    assert_snapshot(&initial, SCENARIO, "git-target");
    let tree = initial.tree().expect("git target tree");
    tree.assert_text_contains("top-target-branch", "origin/trunk")
        .expect("target branch derived from GitBackend upstream");
    tree.assert_text("top-upstream-pill", "2 upstream commits")
        .expect("upstream commit count from GitBackend");
    tree.assert_text_contains("top-repo-switcher", "workspace")
        .expect("repo name from RepoRegistry");
    tree.assert_key("top-update-button")
        .expect("update action shown when behind upstream");
    assert!(
        !raw_tree_json(&initial).contains("origin/main"),
        "target branch must not be hard-coded to main"
    );

    let fetched = capture_script(&builder, SCENARIO, "fetch", "m7_top_fetch.json", 60, 5);
    assert_snapshot(&fetched, SCENARIO, "fetch");
    fetched
        .tree()
        .expect("fetch tree")
        .assert_any_text("Fetched origin: 2 upstream commits")
        .expect("fetching keeps upstream commit count accurate");

    let updated = capture_script(&builder, SCENARIO, "update", "m7_top_update.json", 60, 5);
    assert_snapshot(&updated, SCENARIO, "update");
    let tree = updated.tree().expect("update tree");
    assert!(
        tree.assert_any_text("Updated from origin/trunk: 0 upstream commits")
            .is_ok(),
        "update flow should integrate upstream commits: {}",
        crate::common::tree_text(&updated)
    );
    tree.assert_text("top-upstream-pill", "0 upstream commits")
        .expect("upstream pill reflects updated state");
    assert!(
        tree.by_key("top-update-button").is_none(),
        "update button disappears once up to date"
    );

    // Verify the fixture remote really advanced the workspace HEAD via the update flow.
    let head = std::process::Command::new("git")
        .current_dir(&workspace)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("git rev-parse workspace");
    let remote_head = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(&remote)
        .args(["rev-parse", "refs/heads/trunk"])
        .output()
        .expect("git rev-parse remote");
    assert_eq!(
        String::from_utf8_lossy(&head.stdout).trim(),
        String::from_utf8_lossy(&remote_head.stdout).trim(),
        "update flow did not fast-forward workspace HEAD"
    );
}

#[test]
fn m7_top_bar_menus_and_new_session() {
    let (_fixture, _remote, workspace) = upstream_fixture();
    let builder: HeadlessApp = repo_app(&workspace, Some("changes"));

    let target = capture_script(
        &builder,
        SCENARIO,
        "target-menu",
        "m7_top_target_menu.json",
        60,
        5,
    );
    assert_snapshot(&target, SCENARIO, "target-menu");
    let tree = target.tree().expect("target menu tree");
    tree.assert_key("top-target-menu").expect("target menu");
    tree.assert_key("top-target-option-0")
        .expect("target option");
    assert!(tree.assert_any_text("Select target branch").is_ok());

    let selected = capture_script(
        &builder,
        SCENARIO,
        "target-select",
        "m7_top_target_select.json",
        60,
        5,
    );
    assert_snapshot(&selected, SCENARIO, "target-select");
    let tree = selected.tree().expect("target select tree");
    assert!(tree.by_key("top-target-menu").is_none());
    tree.assert_text_contains("top-target-branch", "origin/trunk")
        .expect("selecting the first candidate keeps origin/trunk as target");

    let repos = capture_script(
        &builder,
        SCENARIO,
        "repo-menu",
        "m7_top_repo_menu.json",
        60,
        5,
    );
    assert_snapshot(&repos, SCENARIO, "repo-menu");
    let tree = repos.tree().expect("repo menu tree");
    tree.assert_key("top-repo-menu")
        .expect("repo switcher menu");
    tree.assert_key("top-repo-option-0").expect("repo option");
    assert!(
        tree.by_key("top-repo-option-0")
            .expect("repo option")
            .label
            .as_deref()
            .is_some_and(|label| label.contains("workspace")),
        "repo switcher should offer registered repository names"
    );

    let new_session = capture_script(
        &builder,
        SCENARIO,
        "new-session",
        "m7_top_new_session.json",
        60,
        5,
    );
    assert_snapshot(&new_session, SCENARIO, "new-session");
    new_session
        .tree()
        .expect("new session tree")
        .assert_any_text("Opened session tab: Branch 1")
        .expect("new branch / session button creates a branch lane session");

    // A scripted Escape closes the open menu without changing repository state.
    let mut escape = InputScript::new();
    escape.tap(0.10, "top-repo-switcher").key(0.30, "Escape");
    let closed = builder
        .run_script(
            &escape,
            &crate::common::artifact_root(SCENARIO).join("repo-escape"),
        )
        .expect("repo escape capture");
    assert_snapshot(&closed, SCENARIO, "repo-escape");
    assert!(
        closed
            .tree()
            .expect("repo escape tree")
            .by_key("top-repo-menu")
            .is_none(),
        "Escape should close the repo switcher menu"
    );
}

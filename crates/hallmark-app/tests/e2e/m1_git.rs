//! M1 Local Git MVP — one headless scenario per user-facing feature.
//!
//! Scenarios drive the real `hallmark-app` binary through `--snap`, `--tree` and `--script`
//! against `hallmark_test::git` fixtures (real `git` repositories and bare remotes), asserting
//! both the rendered element tree and the resulting on-disk git state.

use std::path::Path;

use hallmark_app::diff_view::{DiffRow, DiffViewerState};
use hallmark_core::VcsBackend;
use hallmark_core::VcsBackend;
use hallmark_git::{GitBackend, process::block_on, stash::AutoStashOptions};
use hallmark_test::git::{GitFixture, GitRepo, MergeOutcome};
use hallmark_test::headless::{InputScript, assert_png_diff, assert_png_eq};
use serde_json::json;

use crate::common::{
    app, assert_snapshot, capture, capture_script, capture_with_script, repo_app, skip_planned,
    tree_text,
};

fn remote_head(remote: &Path) -> String {
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(remote)
        .args(["rev-parse", "refs/heads/main"])
        .output()
        .expect("git rev-parse on bare remote");
    assert!(out.status.success(), "remote rev-parse failed");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write_verify_config(repo: &GitRepo, pass: bool) {
    let args = if pass {
        ["--version"]
    } else {
        ["hallmark-e2e-failing-verify"]
    };
    let config = json!({
        "commands": [{"name": "check", "program": "git", "args": args}],
        "stop_on_failure": true,
    });
    repo.write_text(".hallmark/verify.json", &config.to_string())
        .expect("write verify config");
}

fn setup_upstream(fixture: &GitFixture, name: &str) -> (std::path::PathBuf, GitRepo) {
    let remote = fixture
        .bare_remote(&format!("{name}-origin.git"))
        .expect("bare remote");
    let repo = fixture.clone_remote(&remote, name).expect("clone remote");
    repo.write_text("README.md", "Hallmark E2E fixture\n")
        .expect("write README");
    repo.write_text("tests/legacy.rs", "#[test] fn old() {}\n")
        .expect("write test");
    write_verify_config(&repo, true);
    repo.commit_all("base: fixture").expect("commit base");
    repo.push("origin", "main").expect("push base");
    repo.fetch("origin").expect("fetch");
    repo.set_upstream("main", "origin").expect("set upstream");
    (remote, repo)
}

/// M1 · Open, clone and switch repositories.
#[test]
fn m1_clone_open_switch() {
    let fixture = GitFixture::new().expect("fixture");
    let remote = fixture.bare_remote("origin.git").expect("bare remote");
    let seed = fixture.init("seed").expect("seed");
    seed.add_remote("origin", &remote).expect("add remote");
    seed.write_text("README.md", "seed\n").expect("write");
    seed.commit_all("initial").expect("commit");
    seed.push("origin", "main").expect("push main");
    seed.create_branch("topic").expect("branch");
    seed.push("origin", "topic").expect("push topic");

    let checkout = fixture
        .clone_remote(&remote, "checkout")
        .expect("clone remote");
    assert_eq!(checkout.branch().expect("branch"), "main");
    let log = checkout.log().expect("log");
    assert_eq!(log.len(), 1);
    assert!(log[0].ends_with("initial"), "unexpected log: {log:?}");

    // Open via HALLMARK_REPO.
    let via_env = capture(
        &repo_app(checkout.path(), Some("changes")),
        "m1-clone-open-switch",
        "open-env",
    );
    assert_snapshot(&via_env, "m1-clone-open-switch", "open-env");
    let tree = via_env.tree().expect("tree");
    tree.assert_text_contains("diff-title", "Hallmark — checkout")
        .expect("title shows opened repo");
    tree.assert_text_contains("view-status", "Opened checkout")
        .expect("status shows opened repo");
    tree.assert_key("changes-view").expect("Changes view");
    tree.assert_text("changes-notice-text", "No changes")
        .expect("clean cloned working tree");

    // Opening via the `--hallmark-repo` CLI flag renders the same PNG.
    let flag_app = app()
        .arg("--hallmark-repo")
        .arg(checkout.path())
        .arg("--hallmark-view")
        .arg("changes");
    let via_flag = capture(&flag_app, "m1-clone-open-switch", "open-flag");
    assert_png_eq(&via_env.snap_path, &via_flag.snap_path)
        .expect("env and CLI flag produce identical PNGs");

    // Switch to another registered repository and verify the headless shell follows.
    let other = fixture.init("other-repo").expect("second repo");
    other
        .write_text("other.txt", "different repo\n")
        .expect("write");
    other.commit_all("other initial").expect("commit");
    let switched = capture(
        &app()
            .arg("--hallmark-repo")
            .arg(other.path())
            .arg("--hallmark-view")
            .arg("changes"),
        "m1-clone-open-switch",
        "switched",
    );
    assert_snapshot(&switched, "m1-clone-open-switch", "switched");
    switched
        .tree()
        .expect("switched tree")
        .assert_text_contains("diff-title", "Hallmark — other-repo")
        .expect("title reflects switched repo");
    assert_png_diff(&via_env.snap_path, &switched.snap_path)
        .expect("switching repositories changes the rendered PNG");

    // Backend recent/quick-switcher/switch paths against the same real repositories.
    let backend = GitBackend::new();
    let first_id = block_on(backend.open(checkout.path()))
        .expect("register checkout")
        .id;
    let second_id = block_on(backend.open(other.path()))
        .expect("register other")
        .id;
    assert_eq!(backend.recent_repos().len(), 2);
    assert!(
        backend
            .quick_switcher("other")
            .iter()
            .any(|m| m.repo.id == second_id)
    );
    assert_eq!(
        backend.switch(&first_id).expect("switch back").name,
        "checkout"
    );

    skip_planned(
        "M1 clone/add/switch UI dialog",
        "headless startup accepts --hallmark-repo / HALLMARK_REPO; interactive repo chooser is not registered",
    );
}

/// M1 · File, hunk and line staging in the Changes view.
#[test]
fn m1_file_hunk_line_staging() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("staging").expect("init");
    let mut base = String::new();
    for i in 0..30 {
        base.push_str(&format!("line {i}\n"));
    }
    repo.write_text("src/hunks.txt", &base)
        .expect("write hunks");
    repo.write_text("notes.txt", "original note\n")
        .expect("write note");
    repo.commit_all("base").expect("commit");

    let mut edited = base.clone();
    edited = edited.replace("line 1\n", "line 1 edited\n");
    edited = edited.replace("line 25\n", "line 25 edited\n");
    repo.write_text("src/hunks.txt", &edited)
        .expect("edit hunks");
    repo.write_text("notes.txt", "updated note\n")
        .expect("edit note");
    repo.write_text("added.txt", "untracked\n")
        .expect("untracked");

    let builder = repo_app(repo.path(), Some("changes"));
    let initial = capture(&builder, "m1-staging", "initial");
    assert_snapshot(&initial, "m1-staging", "initial");
    let tree = initial.tree().expect("tree");
    tree.assert_text_contains("changes-counts", "0 staged · 3 unstaged")
        .expect("three unstaged files");
    for path in ["added.txt", "notes.txt", "src/hunks.txt"] {
        assert!(tree_text(&initial).contains(path), "missing {path}");
    }

    // Stage a whole file by selecting notes.txt and pressing alt+s.
    let staged_file = capture_script(
        &builder,
        "m1-staging",
        "stage-file",
        "m1_stage_file.json",
        36,
        6,
    );
    assert_snapshot(&staged_file, "m1-staging", "stage-file");
    assert!(
        repo.status().expect("status").contains("M  notes.txt"),
        "alt+s did not stage notes.txt: {}",
        repo.status().expect("status")
    );
    staged_file
        .tree()
        .expect("stage tree")
        .assert_text_contains("changes-counts", "1 staged · 2 unstaged")
        .expect("counts after staging one file");
    assert_png_diff(&initial.snap_path, &staged_file.snap_path)
        .expect("staging a file updates the PNG");

    // Stage one hunk of src/hunks.txt with alt+h.
    repo.unstage_all().expect("reset index for hunk scenario");
    let staged_hunk = capture_script(
        &builder,
        "m1-staging",
        "stage-hunk",
        "m1_stage_hunk.json",
        36,
        6,
    );
    assert_snapshot(&staged_hunk, "m1-staging", "stage-hunk");
    let cached = repo.git(["diff", "--cached"]).expect("cached diff");
    assert!(cached.stdout.contains("+line 1 edited"), "hunk missing");
    assert!(
        !cached.stdout.contains("+line 25 edited"),
        "second hunk must stay unstaged"
    );
    staged_hunk
        .tree()
        .expect("hunk tree")
        .assert_any_text("Staged 1 hunk selection(s)")
        .expect("hunk stage status");

    // Stage a single line inside the second hunk (cmd+Down, tap its added line, alt+l).
    // Use the app's exact DiffViewerState row layout to find the added line's virtual row key.
    repo.unstage_all().expect("reset index for line scenario");
    let backend = GitBackend::new();
    let repo_id = block_on(backend.open(repo.path())).expect("open repo").id;
    let diff = block_on(backend.partial_staging().unstaged_diff(&repo_id))
        .expect("normalized unstaged diff");
    let viewer = DiffViewerState::new(diff);
    let added_row = (0..viewer.row_count()).find(|&i| {
        matches!(
            viewer.row(i),
            Some(DiffRow::Unified { sign: '+', display, .. })
                if display.contains("line 25 edited")
        )
    });
    let row_key = format!(
        "diff-line-{}",
        added_row.expect("added line row in normalized diff")
    );
    let probe = capture(&builder, "m1-staging", "stage-line-probe");
    let mounted = probe.tree().expect("probe tree").keys();
    assert!(
        mounted.contains(&row_key.as_str()),
        "{row_key} not mounted; mounted diff lines: {:?}",
        mounted
            .iter()
            .filter(|k| k.starts_with("diff-line-"))
            .collect::<Vec<_>>()
    );
    let mut line_script = InputScript::new();
    line_script
        .step(json!({"t": 0.10, "type": "key", "name": "Down", "cmd": true}))
        .tap(0.20, &row_key)
        .step(json!({"t": 0.30, "type": "key", "name": "l", "alt": true}));
    let staged_line =
        capture_with_script(&builder, "m1-staging", "stage-line", &line_script, 36, 6);
    assert_snapshot(&staged_line, "m1-staging", "stage-line");
    let cached = repo.git(["diff", "--cached"]).expect("cached diff");
    assert!(
        cached.stdout.contains("+line 25 edited"),
        "selected line was not staged: {}",
        cached.stdout
    );
    assert!(
        !cached.stdout.contains("+line 1 edited"),
        "only the selected line should be staged: {}",
        cached.stdout
    );

    // Unstage the hunk again via alt+1 (staged section) + alt+r.
    repo.unstage_all()
        .expect("reset index for unstage scenario");
    let unstaged_hunk = capture_script(
        &builder,
        "m1-staging",
        "unstage-hunk",
        "m1_unstage_hunk.json",
        42,
        6,
    );
    assert_snapshot(&unstaged_hunk, "m1-staging", "unstage-hunk");
    assert!(
        repo.git(["diff", "--cached"])
            .expect("cached diff")
            .stdout
            .is_empty(),
        "alt+r did not unstage the hunk"
    );
    unstaged_hunk
        .tree()
        .expect("unstage tree")
        .assert_any_text("Unstaged 1 hunk selection(s)")
        .expect("hunk unstage status");
}

/// M1 · Commit, push, pull, fetch and ahead/behind counts.
#[test]
fn m1_sync_ahead_behind() {
    let fixture = GitFixture::new().expect("fixture");
    let (remote, repo) = setup_upstream(&fixture, "sync");
    let base: String = (0..40).map(|i| format!("line {i}\n")).collect();

    // Two local commits ahead.
    repo.write_text("src/lib.rs", &base.replace("line 1\n", "line 1 edited\n"))
        .expect("edit");
    repo.commit_all("local: first").expect("commit first");
    repo.write_text("src/lib.rs", &base.replace("line 35\n", "line 35 edited\n"))
        .expect("edit again");
    let local_head = repo.commit_all("local: second").expect("commit second");
    assert_eq!(repo.ahead_behind().expect("ahead/behind"), (2, 0));

    // A peer pushes one commit to the same remote; fetch leaves us 2 ahead, 1 behind.
    let peer = fixture.clone_remote(&remote, "sync-peer").expect("peer");
    peer.write_text("peer.txt", "from peer\n")
        .expect("peer write");
    peer.commit_all("peer: add note").expect("peer commit");
    peer.push("origin", "main").expect("peer push");
    repo.fetch("origin").expect("fetch peer");
    assert_eq!(repo.ahead_behind().expect("ahead/behind"), (2, 1));

    let review = capture(
        &repo_app(repo.path(), Some("review")),
        "m1-sync-ahead-behind",
        "diverged",
    );
    assert_snapshot(&review, "m1-sync-ahead-behind", "diverged");
    let tree = review.tree().expect("review tree");
    tree.assert_text_contains("review-ahead-behind", "↑2 ↓1")
        .expect("ahead/behind summary");
    tree.assert_text_contains("review-commit-count", "2 outgoing commit(s)")
        .expect("outgoing commit count");

    // Pull with rebase then push: ahead/behind returns to zero and remote receives our commits.
    repo.git(["pull", "--rebase", "origin", "main"])
        .expect("pull --rebase");
    assert_eq!(repo.ahead_behind().expect("ahead/behind"), (2, 0));
    repo.push("origin", "main").expect("push");
    repo.fetch("origin").expect("fetch after push");
    assert_eq!(repo.ahead_behind().expect("ahead/behind"), (0, 0));
    let pushed_head = repo.head().expect("rebased head");
    assert_ne!(
        local_head, pushed_head,
        "rebase should replay local commits"
    );
    assert_eq!(
        remote_head(&remote),
        pushed_head,
        "remote head did not advance to the rebased push"
    );
    assert!(
        repo.path().join("peer.txt").is_file(),
        "pull did not bring peer.txt"
    );

    let clean = capture(
        &repo_app(repo.path(), Some("review")),
        "m1-sync-ahead-behind",
        "in-sync",
    );
    assert_snapshot(&clean, "m1-sync-ahead-behind", "in-sync");
    assert_png_diff(&review.snap_path, &clean.snap_path)
        .expect("in-sync review PNG differs from diverged review");
}

/// M1 · Branches with automatic stashing on switch.
#[test]
fn m1_branch_autostash() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("branches").expect("init");
    repo.write_text("shared.txt", "base\n").expect("write");
    repo.commit_all("base").expect("commit");
    repo.create_branch("feature").expect("create feature");
    repo.checkout("feature").expect("checkout feature");
    repo.write_text("shared.txt", "feature content\n")
        .expect("feature edit");
    repo.commit_all("feature: edit shared")
        .expect("feature commit");
    repo.checkout("main").expect("back to main");
    // Uncommitted work on main is stashed under a named stash tied to main.
    repo.write_text("shared.txt", "wip on main\n")
        .expect("dirty main");

    let dirty_before = capture(
        &repo_app(repo.path(), Some("changes")),
        "m1-branch-autostash",
        "dirty-main",
    );
    assert_snapshot(&dirty_before, "m1-branch-autostash", "dirty-main");
    let dirty_tree = dirty_before.tree().expect("dirty tree");
    dirty_tree
        .assert_text_contains("changes-notice-text", "shared.txt")
        .expect("working copy shows shared.txt change");
    let backend = GitBackend::new();
    let repo_id = block_on(backend.open(repo.path())).expect("open repo").id;
    let switched =
        block_on(backend.switch_with_autostash(&repo_id, "feature", AutoStashOptions::default()))
            .expect("switch with autostash");
    assert_eq!(switched.to_branch, "feature");
    assert_eq!(repo.branch().expect("branch"), "feature");
    assert_eq!(
        std::fs::read_to_string(repo.path().join("shared.txt")).expect("read"),
        "feature content\n"
    );
    assert_eq!(
        block_on(backend.list_autostashes(&repo_id))
            .expect("autostashes")
            .len(),
        1
    );

    let clean_feature = capture(
        &repo_app(repo.path(), Some("changes")),
        "m1-branch-autostash",
        "clean-feature",
    );
    assert_snapshot(&clean_feature, "m1-branch-autostash", "clean-feature");
    clean_feature
        .tree()
        .expect("feature tree")
        .assert_text("changes-notice-text", "No changes")
        .expect("feature branch is clean");
    assert_png_diff(&dirty_before.snap_path, &clean_feature.snap_path)
        .expect("branch switch changes the rendered PNG");

    // Switching back restores the named stash.
    let returned =
        block_on(backend.switch_with_autostash(&repo_id, "main", AutoStashOptions::default()))
            .expect("switch back");
    assert_eq!(returned.to_branch, "main");
    assert_eq!(
        std::fs::read_to_string(repo.path().join("shared.txt")).expect("read"),
        "wip on main\n"
    );
    assert!(
        block_on(backend.list_autostashes(&repo_id))
            .expect("autostashes")
            .is_empty()
    );
    let restored = capture(
        &repo_app(repo.path(), Some("changes")),
        "m1-branch-autostash",
        "restored-main",
    );
    assert_snapshot(&restored, "m1-branch-autostash", "restored-main");
    assert_png_eq(&dirty_before.snap_path, &restored.snap_path)
        .expect("restored stash renders identically to the original dirty state");

    skip_planned(
        "M1 branch switch / autostash UI controls",
        "branch and stash APIs are implemented in hallmark-git; palette commands for branch switching are not registered",
    );
}

/// M1 · Visual history graph and side-by-side diff viewer.
#[test]
fn m1_history_side_by_side() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("history").expect("init");
    repo.write_text("README.md", "line 1\nline 2\n")
        .expect("write");
    repo.commit_all("base: readme").expect("base");
    repo.create_branch("feature").expect("branch");
    repo.checkout("feature").expect("checkout feature");
    repo.write_text("feature.txt", "feature work\n")
        .expect("write feature");
    repo.commit_all("feature: add feature.txt")
        .expect("feature commit");
    repo.checkout("main").expect("checkout main");
    repo.write_text("README.md", "line 1\nline 2 edited\n")
        .expect("edit readme");
    repo.commit_all("main: edit readme").expect("main commit");
    let merge = repo.merge("feature").expect("merge");
    assert!(matches!(merge, MergeOutcome::Clean(_)));

    let history = capture(
        &repo_app(repo.path(), Some("history")),
        "m1-history-side-by-side",
        "history",
    );
    assert_snapshot(&history, "m1-history-side-by-side", "history");
    let tree = history.tree().expect("history tree");
    tree.assert_key("history-graph").expect("history graph");
    tree.assert_key("history-viewport")
        .expect("history viewport");
    tree.assert_text_contains("history-match-count", "/4")
        .expect("four commits visible");
    assert!(tree_text(&history).contains("base: readme"));
    assert!(tree_text(&history).contains("feature: add feature.txt"));
    assert!(tree_text(&history).contains("merge"));

    // Filter by message via cmd+f + typing.
    let filtered = capture_script(
        &repo_app(repo.path(), Some("history")),
        "m1-history-side-by-side",
        "history-filter",
        "m1_history_filter.json",
        90,
        10,
    );
    assert_snapshot(&filtered, "m1-history-side-by-side", "history-filter");
    let filtered_tree = filtered.tree().expect("filtered tree");
    filtered_tree
        .assert_text_contains("history-match-count", "1/4")
        .expect("message filter reduces matches");
    assert!(tree_text(&filtered).contains("feature: add feature.txt"));

    // alt+Enter on the filtered history opens the selected commit diff in Review view.
    let opened = capture_script(
        &repo_app(repo.path(), Some("history")),
        "m1-history-side-by-side",
        "history-open-commit",
        "m1_history_open_commit.json",
        90,
        10,
    );
    assert_snapshot(&opened, "m1-history-side-by-side", "history-open-commit");
    opened
        .tree()
        .expect("opened tree")
        .assert_text("view-title", "Review")
        .expect("alt+Enter opens commit diff");

    // Toggle side-by-side mode in the Changes view (cmd+d).
    let unified = capture(
        &repo_app(repo.path(), Some("changes")),
        "m1-history-side-by-side",
        "unified",
    );
    let side_by_side = capture_script(
        &repo_app(repo.path(), Some("changes")),
        "m1-history-side-by-side",
        "side-by-side",
        "m1_side_by_side.json",
        30,
        6,
    );
    assert_snapshot(&side_by_side, "m1-history-side-by-side", "side-by-side");
    let side_tree = side_by_side.tree().expect("side-by-side tree");
    side_tree
        .assert_text("diff-mode-toggle", "Side-by-side")
        .expect("mode toggle switched");
    assert!(
        side_tree
            .by_key("diff-viewport")
            .and_then(|e| e.label.as_deref())
            .is_some_and(|label| label.contains("Side-by-side diff")),
        "diff viewport should announce side-by-side mode"
    );
    assert_png_diff(&unified.snap_path, &side_by_side.snap_path)
        .expect("side-by-side mode changes the rendered PNG");
}

/// M1 · Guided merge conflict resolver (UI pending; conflict parsing + resolution exercised).
#[test]
fn m1_conflict_resolver() {
    let fixture = GitFixture::new().expect("fixture");
    let conflict = fixture
        .conflict_fixture("conflict")
        .expect("conflict fixture");
    let repo = conflict.repo;
    assert_eq!(conflict.conflicted, vec!["shared.txt"]);

    let before = capture(
        &repo_app(repo.path(), Some("changes")),
        "m1-conflict-resolver",
        "conflicted",
    );
    assert_snapshot(&before, "m1-conflict-resolver", "conflicted");
    let tree = before.tree().expect("conflicted tree");
    tree.assert_any_text("conflicted")
        .expect("conflicted badge");
    tree.assert_text_contains("changes-notice-text", "Conflicted file")
        .expect("conflict notice");

    // Concrete conflict-marker parsing over the real conflicted file.
    let backend = GitBackend::new();
    let repo_id = block_on(backend.open(repo.path())).expect("open repo").id;
    let conflicts = block_on(backend.conflicts(&repo_id)).expect("parse conflicts");
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].path, "shared.txt");
    assert!(conflicts[0].marker_start.is_some());
    assert!(
        conflicts[0]
            .ours
            .as_deref()
            .is_some_and(|s| s.contains("main change"))
    );
    assert!(
        conflicts[0]
            .theirs
            .as_deref()
            .is_some_and(|s| s.contains("other change"))
    );

    // Resolve the conflict with explicit merged content and commit.
    repo.resolve_conflict(
        "shared.txt",
        b"line 1\nmain change + other change\nline 3\n",
    )
    .expect("resolve conflict");
    repo.commit("resolve: merge shared.txt")
        .expect("commit merge");
    assert!(repo.conflicting_files().expect("conflicts").is_empty());

    let after = capture(
        &repo_app(repo.path(), Some("changes")),
        "m1-conflict-resolver",
        "resolved",
    );
    assert_snapshot(&after, "m1-conflict-resolver", "resolved");
    let resolved_tree = after.tree().expect("resolved tree");
    assert!(!tree_text(&after).contains("conflicted"));
    resolved_tree
        .assert_text("changes-notice-text", "No changes")
        .expect("no remaining conflict notice");
    assert_png_diff(&before.snap_path, &after.snap_path)
        .expect("resolving the conflict changes the rendered PNG");

    skip_planned(
        "M1 guided conflict resolver UI",
        "VcsBackend::conflicts/resolve_conflict are pending (#23); Changes view shows the conflict notice but no resolution controls",
    );
}

/// M1 · Plain-language discard undo.
#[test]
fn m1_plain_language_undo() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("undo").expect("init");
    repo.write_text("a.txt", "one\ntwo\n").expect("write");
    repo.commit_all("base").expect("commit");
    repo.write_text("a.txt", "one\ntwo\nthree\n").expect("edit");

    let before = capture(
        &repo_app(repo.path(), Some("changes")),
        "m1-plain-language-undo",
        "before",
    );
    assert_snapshot(&before, "m1-plain-language-undo", "before");

    // alt+d requests confirmation; alt+y discards and creates a recoverable snapshot.
    let discarded = capture_script(
        &repo_app(repo.path(), Some("changes")),
        "m1-plain-language-undo",
        "discarded",
        "m1_discard.json",
        36,
        6,
    );
    assert_snapshot(&discarded, "m1-plain-language-undo", "discarded");
    assert!(
        repo.status().expect("status").is_empty(),
        "discard left changes: {}",
        repo.status().expect("status")
    );
    discarded
        .tree()
        .expect("discard tree")
        .assert_text_contains("view-status", "Discard changes to a.txt")
        .expect("plain-language discard status");
    assert!(
        hallmark_app::changes::latest_undo_snapshot(&repo.git_dir().expect("git dir")).is_some(),
        "discard should leave an undo snapshot on disk"
    );

    // alt+z restores the discarded changes with a plain-language status.
    let undone = capture_script(
        &repo_app(repo.path(), Some("changes")),
        "m1-plain-language-undo",
        "undone",
        "m1_undo_discard.json",
        36,
        6,
    );
    assert_snapshot(&undone, "m1-plain-language-undo", "undone");
    assert!(
        repo.status().expect("status").contains(" M a.txt"),
        "alt+z did not restore a.txt"
    );
    assert_eq!(
        before
            .tree()
            .expect("before tree")
            .text_for_key("changes-notice-text"),
        undone
            .tree()
            .expect("undone tree")
            .text_for_key("changes-notice-text"),
        "undo restores the prior change entry"
    );
}

/// M1 · Pre-push review, risk flags and the verify step.
#[test]
fn m1_pre_push_review_risk_verify() {
    let fixture = GitFixture::new().expect("fixture");
    let (remote, repo) = setup_upstream(&fixture, "pre-push");

    // Outgoing diff deletes a test file (risk flag) and changes source lines.
    let base: String = (0..40).map(|i| format!("line {i}\n")).collect();
    repo.write_text("src/lib.rs", &base.replace("line 1\n", "line 1 edited\n"))
        .expect("edit source");
    repo.delete_file("tests/legacy.rs").expect("delete test");
    let outgoing = repo.commit_all("remove stale test").expect("commit");
    assert_eq!(repo.ahead_behind().expect("ahead/behind"), (1, 0));
    write_verify_config(&repo, false);

    let blocked = capture(
        &repo_app(repo.path(), Some("review")),
        "m1-pre-push",
        "blocked",
    );
    assert_snapshot(&blocked, "m1-pre-push", "blocked");
    let tree = blocked.tree().expect("blocked tree");
    for key in [
        "pre-push-view",
        "review-summary",
        "review-ahead-behind",
        "review-commit-count",
        "review-flags",
        "review-verify-status",
        "review-push-button",
    ] {
        tree.assert_key(key).expect("review key present");
    }
    tree.assert_text_contains("review-ahead-behind", "↑1 ↓0")
        .expect("one outgoing commit");
    tree.assert_text_contains("review-verify-status", "FAILED")
        .expect("verify failure is shown");
    tree.assert_text_contains("review-risk-status", "risk flag")
        .expect("deleted-test risk flag");
    tree.assert_text_contains("review-push-button", "Push blocked")
        .expect("push blocked by failed verify");
    assert!(
        tree_text(&blocked).contains("[F]"),
        "risk flag gutter marker"
    );

    // Marking every hunk reviewed is not enough while verify fails.
    let still_blocked = capture_script(
        &repo_app(repo.path(), Some("review")),
        "m1-pre-push",
        "still-blocked",
        "m1_review_and_push.json",
        48,
        6,
    );
    assert_snapshot(&still_blocked, "m1-pre-push", "still-blocked");
    still_blocked
        .tree()
        .expect("still blocked tree")
        .assert_text_contains("view-status", "Push blocked")
        .expect("push remains blocked");
    assert_ne!(remote_head(&remote), outgoing, "push must not reach remote");

    // With a passing verify command the same scripted review pushes to the bare remote.
    write_verify_config(&repo, true);
    let pushed = capture_script(
        &repo_app(repo.path(), Some("review")),
        "m1-pre-push",
        "pushed",
        "m1_review_and_push.json",
        48,
        6,
    );
    assert_snapshot(&pushed, "m1-pre-push", "pushed");
    assert_eq!(
        remote_head(&remote),
        outgoing,
        "push reached the bare remote; status: {:?}",
        pushed
            .tree()
            .expect("pushed tree")
            .text_for_key("view-status")
    );
    pushed
        .tree()
        .expect("pushed tree")
        .assert_text_contains("review-ahead-behind", "↑0 ↓0")
        .expect("ahead count cleared after push");
    assert_png_diff(&blocked.snap_path, &pushed.snap_path)
        .expect("review PNG changes after a successful push");
}

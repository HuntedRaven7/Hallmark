//! Headless Rune E2E tests for the pre-push review view (#28) against real fixture repos.
//!
//! These run the built `hallmark-app --snap --tree --script` binary with `HALLMARK_REPO` and
//! `HALLMARK_VIEW=review`, exercising outgoing commit summaries, combined diffs, risk flags,
//! verification results and the guarded push button.

#![forbid(unsafe_code)]

use hallmark_test::git::{GitFixture, GitRepo};
use hallmark_test::headless::{HeadlessApp, InputScript, assert_png_diff, assert_png_size};
use serde_json::json;

fn app() -> HeadlessApp {
    HeadlessApp::discover().expect("built hallmark-app binary")
}

fn review_app(repo: &GitRepo) -> HeadlessApp {
    app()
        .size(900, 640)
        .env("HALLMARK_REPO", repo.path())
        .env("HALLMARK_VIEW", "review")
}

fn write_verify_config(repo: &GitRepo, pass: bool) {
    let args = if pass {
        ["--version"]
    } else {
        ["hallmark-verify-fail"]
    };
    let config = json!({
        "commands": [{
            "name": "check",
            "program": "git",
            "args": args,
        }],
        "stop_on_failure": true,
    });
    repo.write_text(".hallmark/verify.json", &config.to_string())
        .expect("write verify config");
}

fn setup_pushed_repo(fixture: &GitFixture, name: &str) -> (PathBufGitRemote, GitRepo) {
    let remote = fixture
        .bare_remote(&format!("{name}-origin.git"))
        .expect("bare remote");
    let repo = fixture.clone_remote(&remote, name).expect("clone");
    let base: String = (0..40).map(|i| format!("line {i}\n")).collect();
    repo.write_text("src/lib.rs", &base).expect("write");
    repo.write_text("tests/legacy.rs", "#[test] fn old() {}\n")
        .expect("write");
    write_verify_config(&repo, true);
    repo.commit_all("base").expect("commit base");
    repo.push("origin", "main").expect("push base");
    repo.fetch("origin").expect("fetch");
    repo.set_upstream("main", "origin").expect("upstream");
    (PathBufGitRemote(remote), repo)
}

struct PathBufGitRemote(std::path::PathBuf);

impl PathBufGitRemote {
    fn head(&self) -> String {
        let out = std::process::Command::new("git")
            .args(["--git-dir"])
            .arg(&self.0)
            .args(["rev-parse", "refs/heads/main"])
            .output()
            .expect("git rev-parse on remote");
        assert!(out.status.success(), "remote rev-parse failed");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }
}

#[test]
fn pre_push_reports_outgoing_commits_risk_flags_and_failed_verify() {
    let fixture = GitFixture::new().expect("fixture");
    let (remote, repo) = setup_pushed_repo(&fixture, "review-risk");
    write_verify_config(&repo, false);

    let base: String = (0..40).map(|i| format!("line {i}\n")).collect();
    repo.write_text("src/lib.rs", &base.replace("line 1\n", "line 1 edited\n"))
        .expect("edit");
    repo.delete_file("tests/legacy.rs").expect("delete test");
    repo.commit_all("remove stale test").expect("commit");
    repo.write_text("src/lib.rs", &base.replace("line 35\n", "line 35 edited\n"))
        .expect("edit again");
    repo.commit_all("add second change").expect("commit");
    assert_eq!(repo.ahead_behind().expect("ahead/behind"), (2, 0));

    let root = std::env::temp_dir().join(format!("hallmark-pre-push-risk-{}", std::process::id()));
    let run = review_app(&repo)
        .capture(&root)
        .expect("pre-push risk capture");
    assert_png_size(&run.png().expect("PNG").path, 1800, 1280).expect("Rune scale 2");
    let tree = run.tree().expect("element tree");
    if !tree.warnings.is_empty() {
        for key in [
            "shell-main",
            "pre-push-view",
            "review-summary",
            "review-commits",
            "review-controls",
            "review-hunk-marks",
            "review-flags",
            "diff-viewer",
            "diff-viewport",
        ] {
            eprintln!("RECT {key}: {:?}", tree.by_key(key).and_then(|e| e.rect));
        }
    }
    tree.assert_no_warnings().expect("no layout warnings");
    for key in [
        "pre-push-view",
        "review-summary",
        "review-ahead-behind",
        "review-commit-count",
        "review-commit-row-0",
        "review-verify-status",
        "review-controls",
        "review-hunk-status",
        "review-reviewed-count",
        "review-hunk-marks",
        "review-hunk-chip-0",
        "review-flags",
        "review-risk-status",
        "review-push-button",
        "diff-viewport",
        "diff-viewer",
    ] {
        tree.assert_key(key).expect("key present");
    }
    tree.assert_text_contains("review-ahead-behind", "↑2 ↓0")
        .expect("ahead/behind summary");
    tree.assert_text_contains("review-commit-count", "2 outgoing commit(s)")
        .expect("outgoing commit count");
    tree.assert_text_contains("review-verify-status", "FAILED")
        .expect("failed verify result");
    tree.assert_text_contains("review-risk-status", "risk flag")
        .expect("risk flag summary");
    tree.assert_text_contains("review-push-button", "Push blocked")
        .expect("push button blocked");
    tree.assert_any_text("[F]")
        .expect("risk flag anchored in diff gutter");

    // The Changes view renders a visibly different PNG.
    let changes = app()
        .size(900, 640)
        .env("HALLMARK_REPO", repo.path())
        .capture(&root.join("changes"))
        .expect("changes capture");
    assert_png_diff(&changes.snap_path, &run.snap_path).expect("review view differs from changes");

    // A failed verify keeps push blocked even after every hunk is marked reviewed.
    let mut script = InputScript::new();
    script
        .step(json!({"t": 0.1, "type": "key", "name": "m", "alt": true}))
        .step(json!({"t": 0.2, "type": "key", "name": "p", "cmd": true, "shift": true}));
    let blocked = review_app(&repo)
        .run_script(&script, &root.join("blocked"))
        .expect("blocked push capture");
    blocked
        .tree()
        .expect("blocked tree")
        .assert_text_contains("view-status", "Push blocked")
        .expect("push remains blocked");
    assert_ne!(
        remote.head(),
        repo.head().expect("head"),
        "push should not have happened"
    );
}

#[test]
fn pre_push_hunk_review_and_verified_push_against_real_remote() {
    let fixture = GitFixture::new().expect("fixture");
    let (remote, repo) = setup_pushed_repo(&fixture, "review-push");
    write_verify_config(&repo, false);
    let base: String = (0..40).map(|i| format!("line {i}\n")).collect();
    let edited = base
        .replace("line 1\n", "line 1 edited\n")
        .replace("line 35\n", "line 35 edited\n");
    repo.write_text("src/lib.rs", &edited).expect("write");
    repo.commit_all("two hunks").expect("commit");
    let outgoing = repo.head().expect("outgoing oid");
    assert_eq!(repo.ahead_behind().expect("ahead/behind"), (1, 0));

    let root = std::env::temp_dir().join(format!("hallmark-pre-push-push-{}", std::process::id()));

    // Mark the first hunk reviewed via mod+shift+r; verify failure still blocks the push.
    let mut review_one = InputScript::new();
    review_one
        .step(json!({"t": 0.1, "type": "key", "name": "r", "cmd": true, "shift": true}))
        .step(json!({"t": 0.2, "type": "key", "name": "p", "cmd": true, "shift": true}));
    let first = review_app(&repo)
        .run_script(&review_one, &root.join("first"))
        .expect("first review capture");
    first
        .tree()
        .expect("first tree")
        .assert_text_contains("review-reviewed-count", "1/")
        .expect("one hunk marked reviewed");
    assert_ne!(remote.head(), outgoing, "failed verify must block the push");

    // Switch verify config to a passing command; all hunks reviewed allows the push.
    write_verify_config(&repo, true);
    let mut allow = InputScript::new();
    allow
        .step(json!({"t": 0.1, "type": "key", "name": "m", "alt": true}))
        .step(json!({"t": 0.2, "type": "key", "name": "p", "cmd": true, "shift": true}));
    let pushed = review_app(&repo)
        .run_script(&allow, &root.join("pushed"))
        .expect("pushed capture");
    assert_eq!(
        remote.head(),
        outgoing,
        "push did not reach the bare remote"
    );
    pushed
        .tree()
        .expect("pushed tree")
        .assert_text_contains("review-ahead-behind", "↑0 ↓0")
        .expect("ahead count cleared after push");
}

#[test]
fn pre_push_warns_on_unreviewed_hunks_and_requires_confirmation() {
    let fixture = GitFixture::new().expect("fixture");
    let (remote, repo) = setup_pushed_repo(&fixture, "review-warn");
    let base: String = (0..40).map(|i| format!("line {i}\n")).collect();
    repo.write_text("src/lib.rs", &base.replace("line 1\n", "line 1 edited\n"))
        .expect("edit");
    repo.commit_all("single change").expect("commit");
    let outgoing = repo.head().expect("outgoing oid");

    let root = std::env::temp_dir().join(format!("hallmark-pre-push-warn-{}", std::process::id()));
    let mut once = InputScript::new();
    once.step(json!({"t": 0.1, "type": "key", "name": "p", "cmd": true, "shift": true}));
    let warned = review_app(&repo)
        .run_script(&once, &root.join("warned"))
        .expect("warned capture");
    warned
        .tree()
        .expect("warned tree")
        .assert_text_contains("review-push-button", "Push (confirm)")
        .expect("warned push button");
    assert_ne!(remote.head(), outgoing, "first press should only warn");

    let mut twice = InputScript::new();
    twice
        .step(json!({"t": 0.1, "type": "key", "name": "p", "cmd": true, "shift": true}))
        .step(json!({"t": 0.3, "type": "key", "name": "p", "cmd": true, "shift": true}));
    review_app(&repo)
        .run_script(&twice, &root.join("confirmed"))
        .expect("confirmed capture");
    assert_eq!(remote.head(), outgoing, "second press should push");
}

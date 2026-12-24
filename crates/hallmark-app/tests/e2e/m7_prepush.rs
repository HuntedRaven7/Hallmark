//! M7 Workspace UI — per-session pre-push review drawer, risk/verify badges and push gate (#126).
//!
//! Drives the headless `hallmark-app` binary over real fixture repositories with bare remotes.
//! Assertions target PNG dimensions, zero layout warnings, element-tree keys/text and the bare
//! remote's HEAD rather than platform-specific PNG baselines.

#![forbid(unsafe_code)]

use std::path::PathBuf;

use hallmark_test::git::{GitFixture, GitRepo};
use hallmark_test::headless::{HeadlessApp, InputScript, assert_png_size};
use serde_json::json;

use crate::common::{PNG_HEIGHT, PNG_WIDTH, app};

struct Remote(PathBuf);

impl Remote {
    fn head(&self) -> String {
        let out = std::process::Command::new("git")
            .args(["--git-dir"])
            .arg(&self.0)
            .args(["rev-parse", "refs/heads/main"])
            .output()
            .expect("git rev-parse on bare remote");
        assert!(out.status.success(), "remote rev-parse failed");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }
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

fn setup_repo(fixture: &GitFixture, name: &str, pass_verify: bool) -> (Remote, GitRepo) {
    let remote = fixture
        .bare_remote(&format!("{name}-origin.git"))
        .expect("bare remote");
    let repo = fixture.clone_remote(&remote, name).expect("clone");
    let base: String = (0..40).map(|i| format!("line {i}\n")).collect();
    repo.write_text("src/lib.rs", &base).expect("write src");
    repo.write_text("tests/legacy.rs", "#[test] fn old() {}\n")
        .expect("write test");
    write_verify_config(&repo, pass_verify);
    repo.commit_all("base").expect("commit base");
    repo.push("origin", "main").expect("push base");
    repo.fetch("origin").expect("fetch");
    repo.set_upstream("main", "origin").expect("upstream");
    (Remote(remote), repo)
}

fn session_app(repo: &GitRepo) -> HeadlessApp {
    app()
        .env("HALLMARK_REPO", repo.path())
        .arg("--hallmark-tabs")
        .arg("2")
}

fn assert_capture(run: &hallmark_test::headless::HeadlessRun) {
    let tree = run.tree().expect("element tree");
    tree.assert_no_warnings().expect("no layout warnings");
    let png = run.png().expect("PNG");
    assert_png_size(&png.path, PNG_WIDTH, PNG_HEIGHT).expect("Rune scale 2");
}

fn key_press(t: f64, name: &str, cmd: bool, shift: bool, alt: bool) -> serde_json::Value {
    json!({"t": t, "type": "key", "name": name, "cmd": cmd, "shift": shift, "alt": alt})
}

#[test]
fn m7_prepush_tab_badges_drawer_and_blocked_push() {
    let fixture = GitFixture::new().expect("fixture");
    let (remote, repo) = setup_repo(&fixture, "m7-prepush-blocked", false);
    let base: String = (0..40).map(|i| format!("line {i}\n")).collect();
    repo.write_text("src/lib.rs", &base.replace("line 1\n", "line 1 edited\n"))
        .expect("edit src");
    repo.delete_file("tests/legacy.rs").expect("delete test");
    repo.commit_all("delete stale test")
        .expect("commit test removal");
    repo.write_text("src/lib.rs", &base.replace("line 35\n", "line 35 edited\n"))
        .expect("edit src again");
    repo.commit_all("second change").expect("commit second");
    let outgoing = repo.head().expect("local head");
    assert_eq!(repo.ahead_behind().expect("ahead/behind"), (2, 0));

    let builder = session_app(&repo);
    let root = std::env::temp_dir().join(format!(
        "hallmark-m7-prepush-blocked-{}",
        std::process::id()
    ));

    // Risk flags and failed verification appear on the tab before the drawer is opened.
    let initial = builder
        .capture(&root.join("badges"))
        .expect("badges capture");
    assert_capture(&initial);
    let tree = initial.tree().expect("badges tree");
    tree.assert_key("session-tab-demo-00").expect("active tab");
    let risk = tree
        .text_for_key("session-tab-badge-demo-00-risk")
        .expect("risk badge on tab");
    assert!(risk.starts_with('!') && risk != "!0", "risk badge: {risk}");
    tree.assert_text("session-tab-badge-demo-00-verify", "Vx")
        .expect("failed verification badge on tab");
    assert!(
        tree.by_key("pre-push-drawer").is_none(),
        "drawer starts closed"
    );

    // Opening the session's pre-push drawer reuses pre_push.rs views and blocks the push.
    let mut open = InputScript::new();
    open.step(key_press(0.10, "r", true, false, false));
    let drawer = builder
        .run_script(&open, &root.join("drawer"))
        .expect("drawer capture");
    assert_capture(&drawer);
    let tree = drawer.tree().expect("drawer tree");
    for key in [
        "pre-push-drawer",
        "pre-push-drawer-header",
        "pre-push-drawer-close",
        "pre-push-view",
        "review-summary",
        "review-ahead-behind",
        "review-commit-count",
        "review-verify-status",
        "review-controls",
        "review-hunk-marks",
        "review-flags",
        "review-risk-status",
        "review-next-flag",
        "review-suppress-flag",
        "review-push-button",
        "diff-viewport",
    ] {
        tree.assert_key(key).expect("drawer key");
    }
    tree.assert_text_contains("review-ahead-behind", "↑2 ↓0")
        .expect("ahead/behind");
    tree.assert_text_contains("review-commit-count", "2 outgoing commit(s)")
        .expect("outgoing commit count");
    tree.assert_text_contains("review-verify-status", "FAILED")
        .expect("failed verify");
    tree.assert_text_contains("review-risk-status", "risk flag")
        .expect("risk flag summary");
    tree.assert_text_contains("review-push-button", "Push blocked")
        .expect("blocked push button");
    tree.assert_any_text("[F]").expect("risk flag diff anchor");

    // Even after suppressing the high-severity flag and reviewing all hunks, failed verify blocks.
    let mut blocked = InputScript::new();
    blocked
        .step(key_press(0.10, "r", true, false, false))
        .step(key_press(0.20, "x", false, false, true))
        .step(key_press(0.30, "m", false, false, true))
        .step(key_press(0.40, "p", true, true, false));
    let after = builder
        .run_script(&blocked, &root.join("blocked"))
        .expect("blocked capture");
    assert_capture(&after);
    after
        .tree()
        .expect("blocked tree")
        .assert_any_text("Push blocked")
        .expect("push still blocked by failed verify");
    assert_ne!(
        remote.head(),
        outgoing,
        "push must not reach the bare remote"
    );
}

#[test]
fn m7_prepush_session_marks_and_two_step_confirm_push() {
    let fixture = GitFixture::new().expect("fixture");
    let (remote, repo) = setup_repo(&fixture, "m7-prepush-confirm", false);
    let base: String = (0..40).map(|i| format!("line {i}\n")).collect();
    let edited = base
        .replace("line 1\n", "line 1 edited\n")
        .replace("line 35\n", "line 35 edited\n");
    repo.write_text("src/lib.rs", &edited).expect("write");
    repo.delete_file("tests/legacy.rs").expect("delete test");
    repo.commit_all("two hunks and deleted test")
        .expect("commit");
    let outgoing = repo.head().expect("outgoing oid");
    assert_eq!(repo.ahead_behind().expect("ahead/behind"), (1, 0));

    let root = std::env::temp_dir().join(format!(
        "hallmark-m7-prepush-confirm-{}",
        std::process::id()
    ));

    // Mark one hunk in tab 1, switch to tab 2 and back: the drawer and mark are session-scoped.
    let mut session_switch = InputScript::new();
    session_switch
        .step(key_press(0.10, "r", true, false, false))
        .step(key_press(0.20, "r", true, true, false))
        .step(key_press(0.30, "2", true, false, false))
        .step(key_press(0.40, "1", true, false, false));
    let restored = session_app(&repo)
        .run_script(&session_switch, &root.join("session-marks"))
        .expect("session marks capture");
    assert_capture(&restored);
    let tree = restored.tree().expect("session marks tree");
    tree.assert_key("pre-push-drawer")
        .expect("drawer preserved for active session");
    tree.assert_text_contains("review-reviewed-count", "1/")
        .expect("reviewed mark survived the tab switch");

    // Passing verify + suppressed high flag leaves unreviewed hunks: first push warns, second pushes.
    write_verify_config(&repo, true);
    let mut confirmed = InputScript::new();
    confirmed
        .step(key_press(0.10, "r", true, false, false))
        .step(key_press(0.20, "x", false, false, true))
        .step(key_press(0.30, "v", true, true, false))
        .step(key_press(0.40, "p", true, true, false));
    let warned = session_app(&repo)
        .run_script(&confirmed, &root.join("warned"))
        .expect("warned capture");
    assert_capture(&warned);
    warned
        .tree()
        .expect("warned tree")
        .assert_text_contains("review-push-button", "Push (confirm)")
        .expect("two-step confirmation required");
    warned
        .tree()
        .expect("warned tree")
        .assert_text("session-tab-badge-demo-00-verify", "Vok")
        .expect("passing verification badge on tab");
    assert_ne!(remote.head(), outgoing, "first press should only warn");

    let mut twice = confirmed;
    twice.step(key_press(0.55, "p", true, true, false));
    let pushed = session_app(&repo)
        .run_script(&twice, &root.join("pushed"))
        .expect("pushed capture");
    assert_capture(&pushed);
    assert_eq!(remote.head(), outgoing, "second press should push");
    pushed
        .tree()
        .expect("pushed tree")
        .assert_text_contains("review-ahead-behind", "↑0 ↓0")
        .expect("ahead count cleared after push");
}

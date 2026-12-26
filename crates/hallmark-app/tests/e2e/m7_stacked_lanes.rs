//! M7 stacked lanes and dependent branches UI (#121).
//!
//! Drives the headless Rune app against real Git fixtures with dependent branches and a wiremock
//! GitHub server serving stacked PR payloads with CI check runs. Captures assert PNG dimensions,
//! zero layout warnings, stable element-tree keys/text and approval-gated Git state; no host PNG
//! baselines are committed.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hallmark_core::{ForgeProvider, PullRequestFilter, Remote, ReviewState};
use hallmark_forge::accounts::AccountId;
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use hallmark_forge::github::{GitHubConfig, GitHubProvider, detect_stacks};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};
use hallmark_test::git::GitFixture;
use serde_json::json;
use wiremock::matchers::{header, method, path, path_regex, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common::{assert_snapshot, capture_script, has_command, repo_app, tree_text};

const SCENARIO: &str = "m7-stacked-lanes";
const EXAMPLE_TOKEN: &str = "ghu_stacked_ui_example_not_a_secret";
const ACCOUNT: &str = "github/github.com/alice";

fn stacked_repo() -> (GitFixture, hallmark_test::git::GitRepo) {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("stacked-ui").expect("init");
    repo.write_text("README.md", "base\n").expect("write base");
    repo.commit_all("base").expect("commit base");
    for (branch, file) in [("stack/a", "a.txt"), ("stack/b", "b.txt")] {
        repo.git(["checkout", "-q", "-b", branch]).expect("branch");
        repo.write_text(file, &format!("{branch}\n"))
            .expect("write");
        repo.commit_all(&format!("commit {file}")).expect("commit");
    }
    repo.git(["checkout", "-q", "-b", "other/x", "main"])
        .expect("other branch");
    repo.write_text("x.txt", "x\n").expect("write x");
    repo.commit_all("commit x").expect("commit x");
    repo.git(["checkout", "-q", "main"]).expect("checkout main");
    (fixture, repo)
}

fn stacked_builder(repo: &Path) -> hallmark_test::headless::HeadlessApp {
    repo_app(repo, Some("lane-board")).env("HALLMARK_STACK_LANES", "1")
}

#[test]
fn m7_stacked_lanes_commands_and_plus_child_creation_approval() {
    for id in [
        "stack.create_child",
        "stack.restack_stack",
        "stack.move_up",
        "stack.move_down",
        "stack.move_to_stack",
        "stack.confirm",
        "stack.cancel",
    ] {
        assert!(has_command(id), "stack command {id} is registered");
    }
    let (_fixture, repo) = stacked_repo();

    let builder = stacked_builder(repo.path());
    let pending = capture_script(
        &builder,
        SCENARIO,
        "child-approval",
        "m7_stack_create_child.json",
        60,
        5,
    );
    assert_snapshot(&pending, SCENARIO, "child-approval");
    let tree = pending.tree().expect("child approval tree");
    for key in [
        "lane-add-child-2",
        "lane-order-2",
        "stack-approval-bar",
        "stack-approval-description",
        "stack-confirm",
        "stack-cancel",
    ] {
        tree.assert_key(key)
            .unwrap_or_else(|e| panic!("{key}: {e}"));
    }
    let text = tree_text(&pending);
    assert!(text.contains("stack 1/1"), "stack order shown: {text}");
    assert!(
        text.contains("stack-a-child-1"),
        "child branch name in approval: {text}"
    );
    assert!(
        !repo
            .git_raw(["rev-parse", "stack-a-child-1"])
            .expect("check unapproved branch")
            .status
            .success(),
        "branch must not be created before approval"
    );

    let confirmed = capture_script(
        &builder,
        SCENARIO,
        "child-created",
        "m7_stack_confirm_child.json",
        60,
        5,
    );
    assert_snapshot(&confirmed, SCENARIO, "child-created");
    // Confirm ran create_child_branch with base = stack/a's current tip.
    let tip = repo
        .git(["rev-parse", "stack/a"])
        .expect("stack/a tip")
        .stdout
        .trim()
        .to_owned();
    let child = repo
        .git(["rev-parse", "stack-a-child-1"])
        .expect("child branch created")
        .stdout
        .trim()
        .to_owned();
    assert_eq!(child, tip, "child branch base must be the current tip");
    assert!(
        confirmed
            .tree()
            .expect("tree")
            .assert_any_text("Created dependent branch stack-a-child-1")
            .is_ok(),
        "creation status: {}",
        tree_text(&confirmed)
    );
    assert!(
        confirmed
            .tree()
            .expect("tree")
            .by_key("stack-approval-bar")
            .is_none(),
        "approval bar clears after confirmation"
    );
}

#[test]
fn m7_stacked_lanes_drag_between_stacks_records_backup_ref() {
    let (_fixture, repo) = stacked_repo();
    let builder = stacked_builder(repo.path());
    let pending = capture_script(
        &builder,
        SCENARIO,
        "drag-restack",
        "m7_stack_drag_move.json",
        80,
        5,
    );
    assert_snapshot(&pending, SCENARIO, "drag-restack");
    let tree = pending.tree().expect("drag restack tree");
    for key in [
        "lane-drag-handle-2",
        "lane-drop-zone-1",
        "stack-approval-bar",
        "stack-confirm",
        "stack-cancel",
    ] {
        tree.assert_key(key)
            .unwrap_or_else(|e| panic!("{key}: {e}"));
    }
    assert!(
        tree_text(&pending).contains("Restack pending approval"),
        "drag opened approval gate: {}",
        tree_text(&pending)
    );
    assert!(
        repo.git(["for-each-ref", "refs/stack-backup"])
            .expect("backup refs")
            .stdout
            .trim()
            .is_empty()
    );

    let confirmed = capture_script(
        &builder,
        SCENARIO,
        "drag-confirmed",
        "m7_stack_drag_confirm.json",
        80,
        5,
    );
    assert_snapshot(&confirmed, SCENARIO, "drag-confirmed");
    let text = tree_text(&confirmed);
    assert!(
        text.contains("refs/stack-backup/stack/a/"),
        "backup ref surfaced in UI: {text}"
    );
    assert!(
        confirmed
            .tree()
            .expect("tree")
            .by_key("stack-approval-bar")
            .is_none(),
        "approval bar clears after confirmation"
    );
    let backups = repo
        .git(["for-each-ref", "--format=%(refname)", "refs/stack-backup"])
        .expect("backup refs");
    assert!(
        backups.stdout.contains("refs/stack-backup/stack/a/"),
        "backup ref created before rewrite: {}",
        backups.stdout
    );
    let rebased = repo
        .git(["show", "stack/a:x.txt"])
        .expect("stack/a rebased onto other/x");
    assert_eq!(rebased.stdout, "x\n");
}

#[test]
fn m7_stacked_lanes_keyboard_restack_and_cancel() {
    let (_fixture, repo) = stacked_repo();
    let builder = stacked_builder(repo.path());
    let pending = capture_script(
        &builder,
        SCENARIO,
        "keyboard-restack",
        "m7_stack_keyboard_restack.json",
        60,
        5,
    );
    assert_snapshot(&pending, SCENARIO, "keyboard-restack");
    assert!(
        tree_text(&pending).contains("Restack pending approval"),
        "keyboard shortcut opened approval gate: {}",
        tree_text(&pending)
    );
    let cancelled = capture_script(
        &builder,
        SCENARIO,
        "keyboard-cancel",
        "m7_stack_keyboard_cancel.json",
        60,
        5,
    );
    assert_snapshot(&cancelled, SCENARIO, "keyboard-cancel");
    assert!(
        tree_text(&cancelled).contains("Cancelled stack operation"),
        "keyboard cancel cleared pending operation: {}",
        tree_text(&cancelled)
    );
    assert!(
        cancelled
            .tree()
            .expect("tree")
            .by_key("stack-approval-bar")
            .is_none(),
        "approval bar hidden after cancel"
    );
    // Cancel never rewrote any branch or created backup refs.
    assert!(
        repo.git(["for-each-ref", "refs/stack-backup"])
            .expect("backup refs")
            .stdout
            .trim()
            .is_empty()
    );
}

#[tokio::test]
async fn m7_stack_pr_badges_from_wiremock_github_and_no_automatic_push_or_pr() {
    let (_fixture, repo) = stacked_repo();
    let server = MockServer::start().await;
    let auth = format!("Bearer {EXAMPLE_TOKEN}");
    let merged = json!([{
        "id": 1101, "number": 11, "title": "Base", "state": "merged",
        "html_url": "https://github.com/acme/widget/pull/11",
        "user": { "login": "alice", "id": 1 },
        "head": { "ref": "stack/a", "sha": "sha_stack_a", "repo": { "full_name": "acme/widget" } },
        "base": { "ref": "main", "sha": "sha_main", "repo": { "full_name": "acme/widget" } }
    }]);
    let open = json!([
        {
            "id": 1202, "number": 12, "title": "Middle", "state": "open", "mergeable": false,
            "html_url": "https://github.com/acme/widget/pull/12",
            "user": { "login": "alice", "id": 1 },
            "head": { "ref": "stack/b", "sha": "head12", "repo": { "full_name": "acme/widget" } },
            "base": { "ref": "stack/a", "sha": "sha_stack_a_old", "repo": { "full_name": "acme/widget" } }
        },
        {
            "id": 1303, "number": 13, "title": "Top", "state": "open", "mergeable": true,
            "html_url": "https://github.com/acme/widget/pull/13",
            "user": { "login": "alice", "id": 1 },
            "head": { "ref": "stack/c", "sha": "head13", "repo": { "full_name": "acme/widget" } },
            "base": { "ref": "stack/b", "sha": "head12", "repo": { "full_name": "acme/widget" } }
        }
    ]);
    for (state, body) in [("open", open.clone()), ("closed", merged.clone())] {
        Mock::given(method("GET"))
            .and(path("/repos/acme/widget/pulls"))
            .and(query_param("state", state))
            .and(header("authorization", auth.as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .with_priority(1)
            .mount(&server)
            .await;
    }
    for number in [11, 12, 13] {
        let pr = if number == 11 {
            &merged[0]
        } else if number == 12 {
            &open[0]
        } else {
            &open[1]
        };
        Mock::given(method("GET"))
            .and(path(format!("/repos/acme/widget/pulls/{number}")))
            .and(header("authorization", auth.as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(pr.clone()))
            .with_priority(1)
            .mount(&server)
            .await;
    }
    for (sha, conclusion) in [
        ("sha_stack_a", "success"),
        ("head12", "failure"),
        ("head13", "success"),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/repos/acme/widget/commits/{sha}/check-runs")))
            .and(header("authorization", auth.as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "total_count": 1,
                "check_runs": [{
                    "id": 1, "name": "ci", "status": "completed", "conclusion": conclusion,
                    "html_url": "https://github.com/acme/widget/actions/runs/1"
                }]
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/repos/acme/widget/commits/{sha}/status")))
            .and(header("authorization", auth.as_str()))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "state": "pending", "statuses": [] })),
            )
            .with_priority(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path_regex(r"^/repos/acme/widget/.*"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .with_priority(200)
        .mount(&server)
        .await;

    let creds = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    creds
        .set_token(ACCOUNT, SecretToken::new(EXAMPLE_TOKEN))
        .expect("set token");
    let provider = GitHubProvider::new(
        GitHubConfig::default().with_api_base(server.uri()),
        ForgeHttpClient::new(HttpConfig {
            retry: RetryPolicy {
                max_retries: 0,
                ..RetryPolicy::default()
            },
            timeout: Duration::from_secs(5),
            ..HttpConfig::default()
        })
        .expect("http client"),
        creds,
        AccountId::parse(ACCOUNT).expect("account"),
    );
    let remote = Remote {
        name: "origin".to_owned(),
        url: "https://github.com/acme/widget.git".to_owned(),
        forge: Some(hallmark_core::ForgeKind::GitHub),
    };
    let mut prs = Vec::new();
    for state in [ReviewState::Open, ReviewState::Merged] {
        prs.extend(
            provider
                .list_pull_requests(
                    &remote,
                    PullRequestFilter {
                        state: Some(state),
                        ..PullRequestFilter::default()
                    },
                )
                .await
                .expect("list pulls"),
        );
    }
    for number in [11, 12, 13] {
        if let Some(index) = prs.iter().position(|pr| pr.number == number) {
            prs[index].checks = provider
                .pr_detail(&remote, number)
                .await
                .expect("pr detail")
                .pr
                .checks;
        }
    }
    let views = detect_stacks(&prs, &remote);
    assert_eq!(views.len(), 1, "wiremock PRs form one stack");
    let badge = &views[0].prs[1].status;
    assert!(badge.needs_rebase, "base PR merged and head moved");
    assert!(badge.base_merged);
    assert_eq!(badge.ci, hallmark_forge::github::StackCiState::Failing);

    let views_path =
        std::env::temp_dir().join(format!("hallmark-stack-views-{}.json", std::process::id()));
    fs::write(
        &views_path,
        serde_json::to_string(&views).expect("serialize views"),
    )
    .expect("write stack views fixture");
    let captured = capture_script(
        &stacked_builder(repo.path()).env("HALLMARK_STACK_VIEWS", &views_path),
        SCENARIO,
        "pr-badges",
        "m7_stack_pr_badges.json",
        60,
        5,
    );
    assert_snapshot(&captured, SCENARIO, "pr-badges");
    let text = tree_text(&captured);
    assert!(
        text.contains("#12 (base #11 → #12)"),
        "stack PR base/target numbers: {text}"
    );
    assert!(text.contains("CI failing"), "CI state: {text}");
    assert!(text.contains("needs restack"), "restack hint: {text}");
    assert!(text.contains("base merged"), "base merged hint: {text}");

    let requests = server.received_requests().await.expect("received requests");
    assert!(
        !requests.iter().any(|request| request.method != "GET"),
        "UI must not push or create PRs automatically: {:?}",
        requests
            .iter()
            .map(|r| r.method.as_str())
            .collect::<Vec<_>>()
    );
    drop(captured);
    let _ = fs::remove_file(views_path);
}

//! End-to-end tests for #61 (stacked PR support): real git fixture repositories
//! restacked through `hallmark_git::StackOps` plus wiremock GitHub fixtures for
//! stack detection, per-PR status, base updates and child PR creation.
//!
//! No real credentials, network access or keyring writes.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hallmark_core::{CheckStatus, ForgeProvider, PullRequestFilter, Remote, ReviewState};
use hallmark_forge::accounts::AccountId;
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use hallmark_forge::github::{
    CreateStackedPr, GitHubConfig, GitHubProvider, StackApproval, StackCiState, detect_stacks,
};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};
use hallmark_git::{ProcessPool, RestackApproval, StackError, StackOps, short_branch_name};
use hallmark_test::git::GitFixture;
use serde_json::json;
use wiremock::matchers::{body_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const EXAMPLE_TOKEN: &str = "ghu_stacked_example_not_a_secret";
const ACCOUNT: &str = "github/github.com/alice";

fn json_fixture(name: &str) -> ResponseTemplate {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/github/stacked")
        .join(name);
    let body = fs::read(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
    ResponseTemplate::new(200).set_body_raw(body, "application/json")
}

fn credentials() -> Arc<ForgeCredentials> {
    let creds = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    creds
        .set_token(ACCOUNT, SecretToken::new(EXAMPLE_TOKEN))
        .unwrap();
    creds
}

fn provider_for(server: &MockServer) -> GitHubProvider {
    let config = HttpConfig {
        retry: RetryPolicy {
            max_retries: 1,
            base_delay: Duration::from_millis(1),
            ..RetryPolicy::default()
        },
        timeout: Duration::from_secs(5),
        ..HttpConfig::default()
    };
    GitHubProvider::new(
        GitHubConfig::default().with_api_base(server.uri()),
        ForgeHttpClient::new(config).unwrap(),
        credentials(),
        AccountId::parse(ACCOUNT).unwrap(),
    )
}

fn remote() -> Remote {
    Remote {
        name: "origin".to_owned(),
        url: "https://github.com/acme/widget.git".to_owned(),
        forge: Some(hallmark_core::ForgeKind::GitHub),
    }
}

/// Mount the three list pulls calls made by `GitHubProvider::stack_views`.
async fn mount_lists(server: &MockServer, open: ResponseTemplate, merged: ResponseTemplate) {
    let auth = format!("Bearer {EXAMPLE_TOKEN}");
    let empty = ResponseTemplate::new(200).set_body_json(json!([]));
    // GitHub's REST PR list uses `state=closed` for both closed and merged PRs;
    // `list_pull_requests` then filters by the normalized ReviewState.
    for (state, reply) in [("open", open), ("draft", empty.clone()), ("closed", merged)] {
        Mock::given(method("GET"))
            .and(path("/repos/acme/widget/pulls"))
            .and(query_param("state", state))
            .and(header("authorization", auth.clone()))
            .respond_with(reply)
            .mount(server)
            .await;
    }
}

#[tokio::test]
async fn e2e_local_restack_and_pr_base_update() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("stacked").expect("init");
    repo.write_text("README.md", "base\n").expect("write base");
    repo.commit_all("base").expect("commit base");
    let branches = ["stack/a", "stack/b", "stack/c"];
    for (name, file) in branches.iter().zip(["a.txt", "b.txt", "c.txt"]) {
        repo.git(["checkout", "-q", "-b", name]).expect("branch");
        repo.write_text(file, &format!("{name}\n")).expect("write");
        repo.commit_all(&format!("{name}: add {file}"))
            .expect("commit");
    }

    let ops = StackOps::new(Arc::new(ProcessPool::default()));
    let graph = ops
        .local_stack(repo.path(), Some("main"), &[])
        .await
        .expect("local stack");
    assert_eq!(graph.stacks.len(), 1);
    assert_eq!(graph.stacks[0].root, "main");
    assert_eq!(
        graph.stacks[0]
            .branches
            .iter()
            .map(|b| b.name.as_str())
            .collect::<Vec<_>>(),
        vec!["main", "stack/a", "stack/b", "stack/c"]
    );
    assert_eq!(graph.render().lines().count(), 4);
    assert_eq!(short_branch_name("refs/heads/stack/a"), "stack/a");

    // GitHub stack detection from wiremock fixtures.
    let server = MockServer::start().await;
    mount_lists(
        &server,
        json_fixture("pulls_open.json"),
        ResponseTemplate::new(200).set_body_json(json!([])),
    )
    .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/widget/pulls/12"))
        .and(body_json(json!({ "base": "main" })))
        .and(header("authorization", format!("Bearer {EXAMPLE_TOKEN}")))
        .respond_with(json_fixture("pull_updated_base.json"))
        .expect(1)
        .mount(&server)
        .await;
    let provider = provider_for(&server);
    let views = provider.stack_views(&remote()).await.expect("stack views");
    assert_eq!(views.len(), 1);
    let view = &views[0];
    assert_eq!(
        view.prs.iter().map(|p| p.number).collect::<Vec<_>>(),
        vec![11, 12, 13]
    );
    assert!(view.badge(12).unwrap().contains("conflicts"));
    assert_eq!(
        provider
            .stack_view_for_pr(&remote(), 13)
            .await
            .expect("for pr")
            .expect("exists")
            .id,
        view.id
    );

    // Mutations require explicit approval.
    let denied = provider
        .update_pr_base(&remote(), 12, "main", StackApproval::RequireConfirmation)
        .await
        .expect_err("approval gate");
    assert!(denied.to_string().contains("approval"), "{denied}");
    assert!(
        !server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.method == "PATCH")
    );

    // A change lower in the stack: main advances, then restack the chain.
    repo.git(["checkout", "-q", "main"]).expect("checkout main");
    repo.write_text("trunk.txt", "trunk update\n")
        .expect("write trunk");
    repo.commit_all("trunk: update").expect("commit trunk");
    let ordered: Vec<String> = branches.iter().map(|s| (*s).to_owned()).collect();
    let report = ops
        .restack_stack(
            repo.path(),
            &ordered,
            "main",
            RestackApproval::RequireConfirmation,
        )
        .await
        .expect_err("local approval gate");
    assert!(matches!(report, StackError::ApprovalRequired { .. }));

    let report = ops
        .restack_stack(repo.path(), &ordered, "main", RestackApproval::Confirmed)
        .await
        .expect("restack stack");
    assert!(report.is_complete(), "restack failed: {:?}", report.failed);
    assert_eq!(report.completed.len(), 3);
    assert!(report.completed.iter().all(|o| o.rewritten));
    for (name, file) in branches.iter().zip(["a.txt", "b.txt", "c.txt"]) {
        let blob = repo
            .git(["show", &format!("{name}:trunk.txt")])
            .expect("trunk blob")
            .stdout;
        assert_eq!(blob, "trunk update\n");
        let own = repo
            .git(["show", &format!("{name}:{file}")])
            .expect("branch file")
            .stdout;
        assert_eq!(own, format!("{name}\n"));
    }
    assert_eq!(
        repo.git(["symbolic-ref", "--short", "HEAD"])
            .expect("head")
            .stdout_trimmed(),
        "main"
    );

    // Update the PR base on GitHub after restacking.
    let updated = provider
        .update_pr_base(&remote(), 12, "main", StackApproval::Confirmed)
        .await
        .expect("update base");
    assert_eq!(updated.number, 12);
    assert_eq!(updated.target_branch, "main");
    assert_eq!(updated.base_commit.0, "sha_main_new");
    server.verify().await;
}

#[tokio::test]
async fn e2e_conflict_surfacing_preserves_original_commits() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("conflicts").expect("init");
    repo.write_text("shared.txt", "base\n").expect("write base");
    repo.commit_all("base").expect("commit base");

    repo.git(["checkout", "-q", "-b", "stack/a"])
        .expect("branch a");
    repo.write_text("shared.txt", "a\n").expect("write a");
    repo.commit_all("a: edit shared").expect("commit a");
    let first_a_tip = repo
        .git(["rev-parse", "stack/a"])
        .expect("a tip")
        .stdout_trimmed()
        .to_owned();

    repo.git(["checkout", "-q", "-b", "stack/b"])
        .expect("branch b");
    repo.write_text("shared.txt", "b\n").expect("write b");
    repo.commit_all("b: edit shared").expect("commit b");
    let b_tip = repo
        .git(["rev-parse", "stack/b"])
        .expect("b tip")
        .stdout_trimmed()
        .to_owned();

    // Rewrite the parent so replaying stack/b conflicts on shared.txt.
    repo.git(["checkout", "-q", "stack/a"]).expect("checkout a");
    repo.write_text("shared.txt", "a-rewritten\n")
        .expect("rewrite a");
    repo.commit_all("a: rewrite shared")
        .expect("commit rewrite");

    let ops = StackOps::new(Arc::new(ProcessPool::default()));

    // Dirty worktree is refused before any history is rewritten.
    repo.write_text("dirty.txt", "uncommitted\n")
        .expect("dirty file");
    let dirty = ops
        .restack_branch(
            repo.path(),
            "stack/b",
            Some(&first_a_tip),
            "stack/a",
            RestackApproval::Confirmed,
        )
        .await
        .expect_err("dirty worktree");
    assert!(matches!(dirty, StackError::DirtyWorktree), "{dirty}");
    repo.delete_file("dirty.txt").expect("remove dirty file");

    let branches = vec!["stack/b".to_owned()];
    let report = ops
        .restack_stack(
            repo.path(),
            &branches,
            "stack/a",
            RestackApproval::Confirmed,
        )
        .await
        .expect("report");
    assert!(!report.is_complete());
    let failure = report.failed.expect("failure");
    assert_eq!(failure.branch, "stack/b");
    assert_eq!(failure.files, vec!["shared.txt"]);
    let backup = failure.backup_ref.expect("backup ref");
    assert!(backup.starts_with("refs/stack-backup/stack/b/"));

    // Rebase was aborted: branch tip, content, backup ref and worktree are intact.
    assert_eq!(
        repo.git(["rev-parse", "stack/b"])
            .expect("b tip")
            .stdout_trimmed(),
        b_tip
    );
    assert_eq!(
        repo.git(["show", "stack/b:shared.txt"])
            .expect("b blob")
            .stdout,
        "b\n"
    );
    assert_eq!(
        repo.git(["rev-parse", &backup])
            .expect("backup")
            .stdout_trimmed(),
        b_tip
    );
    assert!(
        repo.git(["status", "--porcelain"])
            .expect("status")
            .stdout_trimmed()
            .is_empty()
    );
}

#[tokio::test]
async fn e2e_fork_stack_detection_and_child_pr() {
    let server = MockServer::start().await;
    mount_lists(
        &server,
        json_fixture("pulls_fork.json"),
        ResponseTemplate::new(200).set_body_json(json!([])),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widget/pulls"))
        .and(body_json(json!({
            "title": "Add stack leaf",
            "head": "stack/d",
            "base": "stack/c",
            "body": "",
            "draft": false
        })))
        .and(header("authorization", format!("Bearer {EXAMPLE_TOKEN}")))
        .respond_with(json_fixture("created_child_pr.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/widget/pulls/42"))
        .and(body_json(json!({ "base": "main" })))
        .respond_with(json_fixture("created_child_pr.json").set_body_json(json!({
            "id": 4206,
            "number": 42,
            "title": "Child of upstream feature",
            "state": "open",
            "head": { "ref": "child", "sha": "sha_child", "repo": { "full_name": "acme/widget" } },
            "base": { "ref": "main", "sha": "sha_main", "repo": { "full_name": "acme/widget" } }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let provider = provider_for(&server);
    let views = provider.stack_views(&remote()).await.expect("stack views");
    assert_eq!(views.len(), 1);
    let view = &views[0];
    // Fork PR #40 shares the branch name `feature` with #41 but is not its parent.
    assert_eq!(
        view.prs.iter().map(|p| p.number).collect::<Vec<_>>(),
        vec![41, 42]
    );
    assert!(!view.prs[0].status.is_fork);
    assert!(view.render_text().contains("#41 feature"));
    assert!(view.render_text().contains("└─ #42 child"));
    assert_eq!(view.status(42).expect("status").position, 2);

    // Create a child PR after pushing stack/d, with the correct base.
    let request = CreateStackedPr {
        base: "stack/c".to_owned(),
        head: "stack/d".to_owned(),
        head_repo: None,
        title: "Add stack leaf".to_owned(),
        body: String::new(),
        draft: false,
    };
    let denied = provider
        .create_stacked_pr(
            &remote(),
            request.clone(),
            StackApproval::RequireConfirmation,
        )
        .await
        .expect_err("approval gate");
    assert!(denied.to_string().contains("approval"), "{denied}");

    let created = provider
        .create_stacked_pr(&remote(), request, StackApproval::Confirmed)
        .await
        .expect("create child pr");
    assert_eq!(created.number, 14);
    assert_eq!(created.target_branch, "stack/c");
    assert_eq!(created.source_branch, "stack/d");

    let updated = provider
        .update_pr_base(&remote(), 42, "main", StackApproval::Confirmed)
        .await
        .expect("update fork child base");
    assert_eq!(updated.target_branch, "main");
    server.verify().await;
}

#[tokio::test]
async fn e2e_checks_and_merged_parent_surface_in_stack_view() {
    let server = MockServer::start().await;
    mount_lists(
        &server,
        json_fixture("pulls_open.json"),
        json_fixture("pulls_merged.json"),
    )
    .await;
    let auth = format!("Bearer {EXAMPLE_TOKEN}");
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/pulls/12"))
        .and(header("authorization", auth.clone()))
        .respond_with(json_fixture("pulls_open.json").set_body_json(json!({
            "id": 1202,
            "number": 12,
            "title": "Add stack middle",
            "state": "open",
            "head": { "ref": "stack/b", "sha": "sha_stack_b" },
            "base": { "ref": "stack/a", "sha": "sha_stack_a" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/commits/sha_stack_b/check-runs"))
        .and(header("authorization", auth.clone()))
        .respond_with(json_fixture("check_runs_failing.json"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/commits/sha_stack_b/status"))
        .and(header("authorization", auth))
        .respond_with(json_fixture("combined_status_empty.json"))
        .mount(&server)
        .await;

    let provider = provider_for(&server);
    let merged_views = provider.stack_views(&remote()).await.expect("stack views");
    assert_eq!(merged_views.len(), 1);
    let status = merged_views[0].status(12).expect("status");
    assert!(status.base_merged);
    assert!(status.needs_rebase);
    assert!(merged_views[0].needs_attention());

    // Attach wiremock-sourced CI checks to normalized PRs and re-detect the stack.
    let mut prs = provider
        .list_pull_requests(
            &remote(),
            PullRequestFilter {
                state: Some(ReviewState::Open),
                ..PullRequestFilter::default()
            },
        )
        .await
        .expect("list pulls");
    let checks = provider.check_runs(&remote(), 12).await.expect("checks");
    assert_eq!(checks.len(), 2);
    assert!(checks.iter().any(|c| c.status == CheckStatus::Failure));
    if let Some(pr) = prs.iter_mut().find(|p| p.number == 12) {
        pr.checks = checks;
    }
    let views = detect_stacks(&prs, &remote());
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].status(12).unwrap().ci, StackCiState::Failing);
    assert!(views[0].badge(12).unwrap().contains("CI failing"));
}

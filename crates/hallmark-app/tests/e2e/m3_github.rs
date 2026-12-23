//! M3 GitHub review — inbox, PR detail, checkout, inline comments, CI and since-last-review.
//!
//! Uses the recorded GitHub fixtures under `crates/hallmark-forge/tests/fixtures/github/` served
//! by a local wiremock server with an example-only token and in-memory credentials. The UI for
//! forge review is still planned, so the headless Rune app captures the real git worktree that
//! a PR checkout produces while the normalized forge flows are exercised through `ForgeProvider`.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hallmark_core::{CapabilitySet, ForgeCapabilities, ForgeProvider, Remote};
use hallmark_forge::accounts::{AccountId, AccountSource, AccountStore};
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use hallmark_forge::github::{GitHubConfig, GitHubProvider, InboxOptions};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};
use hallmark_test::git::GitFixture;
use hallmark_test::headless::assert_png_diff;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common::{assert_snapshot, capture, repo_app, skip_planned, tree_text};

const EXAMPLE_TOKEN: &str = "ghu_e2e_example_only_not_a_secret";

fn fixture(name: &str) -> ResponseTemplate {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../hallmark-forge/tests/fixtures/github")
        .join(name);
    let body = fs::read(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
    ResponseTemplate::new(200)
        .set_body_raw(body, "application/json")
        .insert_header("etag", "W/\"e2e-github\"")
}

fn fast_client() -> ForgeHttpClient {
    ForgeHttpClient::new(HttpConfig {
        retry: RetryPolicy {
            max_retries: 0,
            ..RetryPolicy::default()
        },
        timeout: Duration::from_secs(5),
        ..HttpConfig::default()
    })
    .expect("forge HTTP client")
}

#[tokio::test]
async fn m3_github_inbox_pr_detail_checkout_comments_ci_since_review() {
    let server = MockServer::start().await;
    let auth = format!("Bearer {EXAMPLE_TOKEN}");
    for (url_path, fixture_name) in [
        ("/repos/acme/widget/pulls", "pulls_list.json"),
        ("/repos/acme/widget/pulls/7", "pull_detail_7.json"),
        ("/repos/acme/widget/pulls/7/files", "pull_files_7.json"),
        ("/repos/acme/widget/pulls/7/commits", "pull_commits_7.json"),
        ("/repos/acme/widget/pulls/7/reviews", "pull_reviews_7.json"),
        ("/repos/acme/widget/pulls/8/reviews", "reviews_8.json"),
        ("/repos/acme/widget/pulls/9/reviews", "reviews_9.json"),
        (
            "/repos/acme/widget/pulls/7/comments",
            "pull_comments_7.json",
        ),
        (
            "/repos/acme/widget/issues/7/comments",
            "issue_comments_7.json",
        ),
        (
            "/repos/acme/widget/issues/7/timeline",
            "issue_timeline_7.json",
        ),
        (
            "/repos/acme/widget/commits/head7/check-runs",
            "check_runs_head7.json",
        ),
        (
            "/repos/acme/widget/commits/head7/status",
            "combined_status_head7.json",
        ),
        (
            "/repos/acme/widget/commits/head8/check-runs",
            "check_runs_head8.json",
        ),
        (
            "/repos/acme/widget/commits/head8/status",
            "combined_status_head8.json",
        ),
        (
            "/repos/acme/widget/commits/head9/check-runs",
            "check_runs_head9.json",
        ),
        (
            "/repos/acme/widget/commits/head9/status",
            "combined_status_head9.json",
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(url_path))
            .and(header("authorization", auth.as_str()))
            .respond_with(fixture(fixture_name))
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/actions/jobs/42/logs"))
        .and(header("authorization", auth.as_str()))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                fs::read_to_string(
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("../hallmark-forge/tests/fixtures/github/job_logs.txt"),
                )
                .expect("read job_logs.txt"),
                "text/plain",
            ),
        )
        .mount(&server)
        .await;

    let creds = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    let accounts = AccountStore::new(Arc::clone(&creds));
    let alice = AccountId::parse("github/github.com/alice").expect("account id");
    accounts
        .add_account(
            alice.clone(),
            SecretToken::new(EXAMPLE_TOKEN),
            AccountSource::DeviceFlow,
            true,
        )
        .await
        .expect("add account");
    let provider = GitHubProvider::new(
        GitHubConfig::default().with_api_base(server.uri()),
        fast_client(),
        creds,
        alice,
    );
    assert_eq!(
        provider.capabilities(),
        CapabilitySet::forge(ForgeCapabilities::github())
    );
    let widget = Remote {
        name: "origin".to_owned(),
        url: "https://github.com/acme/widget.git".to_owned(),
        forge: None,
    };

    // PR inbox ("waiting on you"), with keyboard triage over the ordered items.
    let inbox = provider
        .inbox_for_repo(&widget, InboxOptions::default())
        .await
        .expect("GitHub inbox");
    assert_eq!(inbox.login, "alice");
    assert_eq!(inbox.items.len(), 3);
    assert_eq!(
        inbox
            .find("acme/widget", 7)
            .expect("PR 7 in inbox")
            .pr
            .title,
        "Fix conditional request caching"
    );

    // PR detail, timeline, inline comments, CI checks/logs and "since last review".
    let detail = provider.pr_detail(&widget, 7).await.expect("PR detail");
    assert_eq!(detail.pr.title, "Fix conditional request caching");
    assert!(detail.timeline.len() >= 10);
    let since = detail.since_last_review("alice");
    assert!(since.changed, "expected activity since last review");
    assert_eq!(since.from.0, "c2");
    let comments = provider.comments(&widget, 7).await.expect("comments");
    assert!(!comments.is_empty(), "expected inline and issue comments");
    let checks = provider.check_runs(&widget, 7).await.expect("check runs");
    assert!(!checks.is_empty(), "expected CI check runs");
    let logs = provider
        .check_logs(&widget, 7, "42")
        .await
        .expect("CI job logs");
    assert!(!logs.is_empty());
    assert!(!logs.contains(EXAMPLE_TOKEN), "logs must never echo tokens");
    let serialized = serde_json::to_string(&detail).expect("serialize detail");
    assert!(!serialized.contains(EXAMPLE_TOKEN));

    // Real git worktree checkout of the PR head branch, opened in the headless Rune app.
    let fixture = GitFixture::new().expect("fixture");
    let main_repo = fixture.init("widget").expect("repo");
    main_repo
        .write_text("src/cache.rs", "base cache\n")
        .expect("write");
    main_repo.commit_all("base: cache").expect("commit");
    main_repo
        .checkout_new("fix-conditional-requests")
        .expect("PR branch");
    main_repo
        .write_text("src/cache.rs", "base cache\nif-none-match fix\n")
        .expect("PR patch");
    main_repo
        .commit_all("Fix conditional request caching")
        .expect("PR commit");
    main_repo.checkout("main").expect("back to main");

    let worktree = main_repo
        .path()
        .parent()
        .expect("fixture root")
        .join("widget-pr-7");
    main_repo
        .git([
            "worktree",
            "add",
            "-q",
            "-b",
            "pr-7-head",
            worktree.to_str().expect("utf8 worktree path"),
            "fix-conditional-requests",
        ])
        .expect("git worktree add");

    let before = capture(
        &repo_app(main_repo.path(), Some("changes")),
        "m3-github",
        "main-checkout",
    );
    assert_snapshot(&before, "m3-github", "main-checkout");
    let checked_out = capture(
        &repo_app(&worktree, Some("history")),
        "m3-github",
        "pr-worktree",
    );
    assert_snapshot(&checked_out, "m3-github", "pr-worktree");
    let tree = checked_out.tree().expect("PR worktree tree");
    tree.assert_key("history-viewport").expect("history view");
    assert!(
        tree_text(&checked_out).contains("Fix conditional request caching"),
        "PR commit missing from checked-out worktree"
    );
    assert_png_diff(&before.snap_path, &checked_out.snap_path)
        .expect("checked-out PR worktree renders differently from main");

    skip_planned(
        "M3 GitHub inbox / PR detail / one-click worktree / inline comments / CI / since-last-review UI",
        "hallmark-app has no forge UI yet (#44-#50); provider flows were exercised against recorded fixtures and the PR checkout was created with real git worktree",
    );
}

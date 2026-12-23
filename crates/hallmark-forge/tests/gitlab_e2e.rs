//! End-to-end tests for #51: account resolution -> GitLab provider -> MR inbox/detail
//! -> discussions -> pipeline jobs/logs -> conditional refresh -> mutations.
//!
//! Runs against a mock GitLab instance with recorded fixtures and example tokens in an
//! in-memory credential store; no real credentials, keyring writes or network access.
//! Set `HALLMARK_GITLAB_E2E_URL`, `HALLMARK_GITLAB_E2E_TOKEN`,
//! `HALLMARK_GITLAB_E2E_REMOTE` and `HALLMARK_GITLAB_E2E_MR` to exercise a live
//! self-hosted GitLab instance instead (the live test is skipped otherwise).

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hallmark_core::{ForgeKind, ForgeProvider, NewComment, PullRequestFilter, Remote, ReviewEvent};
use hallmark_forge::accounts::{AccountId, AccountSource, AccountStore};
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use hallmark_forge::gitlab::{GitLabConfig, GitLabProvider};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};
use serde_json::json;
use wiremock::matchers::{header, header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "glpat-e2e-example-not-a-secret";
const PROJECT: &str = "/api/v4/projects/acme%2Fwidget";

fn fixture(name: &str) -> ResponseTemplate {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/gitlab")
        .join(name);
    let bytes = fs::read(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
    let mime = if name.ends_with(".txt") {
        "text/plain"
    } else {
        "application/json"
    };
    ResponseTemplate::new(200)
        .set_body_raw(bytes, mime)
        .insert_header("etag", format!("W/\"e2e-{name}\""))
}

fn fixture_created(name: &str) -> ResponseTemplate {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/gitlab")
        .join(name);
    let bytes = fs::read(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
    ResponseTemplate::new(201).set_body_raw(bytes, "application/json")
}

fn fast_client() -> ForgeHttpClient {
    ForgeHttpClient::new(HttpConfig {
        retry: RetryPolicy {
            max_retries: 1,
            base_delay: Duration::from_millis(1),
            ..RetryPolicy::default()
        },
        timeout: Duration::from_secs(5),
        ..HttpConfig::default()
    })
    .unwrap()
}

fn remote() -> Remote {
    Remote {
        name: "origin".to_owned(),
        url: "https://gitlab.acme.example.com/acme/widget.git".to_owned(),
        forge: Some(ForgeKind::GitLab),
    }
}

/// Mount one auth-gated endpoint answering `304 Not Modified` on conditional GET.
async fn mount_conditional(server: &MockServer, route: &str, name: &'static str) {
    Mock::given(method("GET"))
        .and(path(route))
        .and(header("private-token", TOKEN))
        .and(header_exists("if-none-match"))
        .respond_with(ResponseTemplate::new(304))
        .with_priority(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(route))
        .and(header("private-token", TOKEN))
        .respond_with(fixture(name))
        .with_priority(2)
        .mount(server)
        .await;
}

#[tokio::test]
async fn full_gitlab_review_workflow_with_conditional_refresh() {
    let server = MockServer::start().await;
    let credentials = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    let accounts = AccountStore::new(Arc::clone(&credentials));
    let account = AccountId::new(ForgeKind::GitLab, "gitlab.acme.example.com", None);
    accounts
        .add_account(
            account.clone(),
            SecretToken::new(TOKEN),
            AccountSource::Manual,
            true,
        )
        .await
        .unwrap();

    let resolved = accounts.account_for_remote(&remote()).expect("account");
    assert_eq!(resolved.id, account);

    mount_conditional(
        &server,
        &format!("{PROJECT}/merge_requests"),
        "mrs_list.json",
    )
    .await;
    mount_conditional(&server, &format!("{PROJECT}/merge_requests/7"), "mr_7.json").await;
    mount_conditional(
        &server,
        &format!("{PROJECT}/merge_requests/7/diffs"),
        "mr_diffs_7.json",
    )
    .await;
    mount_conditional(
        &server,
        &format!("{PROJECT}/merge_requests/7/discussions"),
        "discussions_7.json",
    )
    .await;
    mount_conditional(
        &server,
        &format!("{PROJECT}/pipelines/42/jobs"),
        "jobs_42.json",
    )
    .await;
    mount_conditional(
        &server,
        &format!("{PROJECT}/jobs/500/trace"),
        "job_trace_500.txt",
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/api/v4/user"))
        .and(header("private-token", TOKEN))
        .respond_with(fixture("user.json"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{PROJECT}/merge_requests/7/notes")))
        .and(header("private-token", TOKEN))
        .respond_with(fixture_created("created_note.json"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{PROJECT}/merge_requests/7/approve")))
        .and(header("private-token", TOKEN))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({})))
        .mount(&server)
        .await;

    let provider = GitLabProvider::new(
        GitLabConfig::default().with_base_url(server.uri()),
        fast_client(),
        Arc::clone(&credentials),
        resolved.id.clone(),
    );

    assert_eq!(provider.current_user().await.unwrap(), "alice");
    let list = provider
        .list_pull_requests(&remote(), PullRequestFilter::default())
        .await
        .unwrap();
    assert_eq!(list.len(), 2);

    let mr = provider.pull_request(&remote(), 7).await.unwrap();
    mr.diff.validate().unwrap();
    assert_eq!(mr.comments.len(), 2);
    assert_eq!(mr.checks.len(), 2);

    // Second read is revalidated with conditional GETs and reuses cached payloads.
    let before = server.received_requests().await.unwrap().len();
    let cached = provider.pull_request(&remote(), 7).await.unwrap();
    assert_eq!(cached, mr);
    assert!(provider.http().cache_stats().not_modified >= 4);
    assert_eq!(server.received_requests().await.unwrap().len(), before + 4);

    let comments = provider.comments(&remote(), 7).await.unwrap();
    assert_eq!(comments.len(), 2);
    let logs = provider.check_logs(&remote(), 7, "500").await.unwrap();
    assert!(logs.contains("Job succeeded"));

    let created = provider
        .post_comment(
            &remote(),
            7,
            &NewComment {
                body: "Looks good to me".to_owned(),
                path: None,
                line: None,
                side: None,
                thread_id: None,
                suggestion: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(created.id, "900");
    provider
        .submit_review(&remote(), 7, ReviewEvent::Approve, None)
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    assert!(requests.iter().all(|r| !r.url.path().contains(TOKEN)));
    assert!(!format!("{provider:?}").contains(TOKEN));
}

/// Optional live self-hosted GitLab smoke test. Enable with:
/// `HALLMARK_GITLAB_E2E_URL`, `HALLMARK_GITLAB_E2E_TOKEN`,
/// `HALLMARK_GITLAB_E2E_REMOTE`, `HALLMARK_GITLAB_E2E_MR`.
#[tokio::test]
async fn live_self_hosted_gitlab_current_user_and_mr() {
    let (Ok(base_url), Ok(token), Ok(remote_url), Ok(mr)) = (
        std::env::var("HALLMARK_GITLAB_E2E_URL"),
        std::env::var("HALLMARK_GITLAB_E2E_TOKEN"),
        std::env::var("HALLMARK_GITLAB_E2E_REMOTE"),
        std::env::var("HALLMARK_GITLAB_E2E_MR"),
    ) else {
        return;
    };
    let number: u64 = mr.parse().expect("HALLMARK_GITLAB_E2E_MR must be a number");
    let credentials = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    let account = AccountId::new(ForgeKind::GitLab, "gitlab-e2e", None);
    credentials
        .set_token(account.as_str(), SecretToken::new(token))
        .unwrap();
    let provider = GitLabProvider::new(
        GitLabConfig::default().with_base_url(base_url),
        ForgeHttpClient::new(HttpConfig::default()).unwrap(),
        credentials,
        account,
    );
    let repo = Remote {
        name: "origin".to_owned(),
        url: remote_url,
        forge: Some(ForgeKind::GitLab),
    };
    assert!(!provider.current_user().await.unwrap().is_empty());
    let pr = provider.pull_request(&repo, number).await.unwrap();
    pr.diff.validate().unwrap();
}

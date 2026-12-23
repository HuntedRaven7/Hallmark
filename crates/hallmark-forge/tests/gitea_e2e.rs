//! End-to-end tests for #53: account resolution -> Gitea provider -> PR inbox/detail
//! -> comments -> review decisions -> CI statuses -> conditional refresh.
//!
//! Runs against a mock Gitea instance with recorded fixtures and example tokens in
//! an in-memory credential store. To exercise a local Gitea container, set
//! `HALLMARK_GITEA_E2E_URL`, `HALLMARK_GITEA_E2E_TOKEN`,
//! `HALLMARK_GITEA_E2E_REMOTE` and `HALLMARK_GITEA_E2E_PR`.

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
use hallmark_forge::gitea::{GiteaConfig, GiteaProvider};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};
use wiremock::matchers::{header, header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "gitea_e2e_example_not_a_secret";
const REPO: &str = "/api/v1/repos/acme/widget";

fn fixture(name: &str) -> ResponseTemplate {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/gitea")
        .join(name);
    let bytes = fs::read(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
    let mime = if name.ends_with(".diff") {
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
        .join("tests/fixtures/gitea")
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
        url: "https://gitea.com/acme/widget.git".to_owned(),
        forge: Some(ForgeKind::Gitea),
    }
}

/// Mount one auth-gated endpoint answering `304 Not Modified` on conditional GET.
async fn mount_conditional(server: &MockServer, route: &str, name: &'static str) {
    Mock::given(method("GET"))
        .and(path(route))
        .and(header("authorization", &format!("token {TOKEN}")))
        .and(header_exists("if-none-match"))
        .respond_with(ResponseTemplate::new(304))
        .with_priority(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(route))
        .and(header("authorization", &format!("token {TOKEN}")))
        .respond_with(fixture(name))
        .with_priority(2)
        .mount(server)
        .await;
}

#[tokio::test]
async fn full_gitea_review_workflow_with_conditional_refresh() {
    let server = MockServer::start().await;
    let credentials = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    let accounts = AccountStore::new(Arc::clone(&credentials));
    let account = AccountId::new(ForgeKind::Gitea, "gitea.com", None);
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

    mount_conditional(&server, "/api/v1/user", "user.json").await;
    mount_conditional(&server, &format!("{REPO}/pulls"), "pulls_list.json").await;
    mount_conditional(&server, &format!("{REPO}/pulls/7"), "pull_7.json").await;
    mount_conditional(&server, &format!("{REPO}/pulls/7.diff"), "pull_7.diff").await;
    mount_conditional(
        &server,
        &format!("{REPO}/issues/7/comments"),
        "issue_comments_7.json",
    )
    .await;
    mount_conditional(
        &server,
        &format!("{REPO}/pulls/7/reviews"),
        "reviews_7.json",
    )
    .await;
    mount_conditional(
        &server,
        &format!("{REPO}/pulls/7/reviews/31/comments"),
        "review_comments_31.json",
    )
    .await;
    mount_conditional(
        &server,
        &format!("{REPO}/pulls/7/reviews/32/comments"),
        "review_comments_32.json",
    )
    .await;
    mount_conditional(
        &server,
        &format!("{REPO}/statuses/head7"),
        "statuses_head7.json",
    )
    .await;

    Mock::given(method("POST"))
        .and(path(format!("{REPO}/issues/7/comments")))
        .and(header("authorization", &format!("token {TOKEN}")))
        .respond_with(fixture_created("created_comment.json"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{REPO}/pulls/7/reviews")))
        .respond_with(fixture("created_review.json"))
        .mount(&server)
        .await;

    let provider = GiteaProvider::new(
        GiteaConfig::gitea_com().with_api_base(server.uri()),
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

    let pr = provider.pull_request(&remote(), 7).await.unwrap();
    pr.diff.validate().unwrap();
    assert_eq!(pr.comments.len(), 2);
    assert_eq!(pr.checks.len(), 2);

    let before = server.received_requests().await.unwrap().len();
    let cached = provider.pull_request(&remote(), 7).await.unwrap();
    assert_eq!(cached, pr);
    assert!(provider.http().cache_stats().not_modified >= 7);
    assert_eq!(server.received_requests().await.unwrap().len(), before + 7);

    let note = provider
        .post_comment(
            &remote(),
            7,
            &NewComment {
                body: "Thanks!".to_owned(),
                path: None,
                line: None,
                side: None,
                thread_id: None,
                suggestion: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(note.id, "950");
    provider
        .submit_review(&remote(), 7, ReviewEvent::Approve, Some("LGTM"))
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    assert!(requests.iter().all(|r| !r.url.path().contains(TOKEN)));
    assert!(!format!("{provider:?}").contains(TOKEN));
}

/// Optional live local Gitea container smoke test. Enable with
/// `HALLMARK_GITEA_E2E_URL`, `HALLMARK_GITEA_E2E_TOKEN`,
/// `HALLMARK_GITEA_E2E_REMOTE` and `HALLMARK_GITEA_E2E_PR`.
#[tokio::test]
async fn live_gitea_container_current_user_and_pr() {
    let (Ok(base_url), Ok(token), Ok(remote_url), Ok(pr_number)) = (
        std::env::var("HALLMARK_GITEA_E2E_URL"),
        std::env::var("HALLMARK_GITEA_E2E_TOKEN"),
        std::env::var("HALLMARK_GITEA_E2E_REMOTE"),
        std::env::var("HALLMARK_GITEA_E2E_PR"),
    ) else {
        return;
    };
    let number: u64 = pr_number.parse().expect("PR number");
    let credentials = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    let account = AccountId::new(ForgeKind::Gitea, "gitea-e2e", None);
    credentials
        .set_token(account.as_str(), SecretToken::new(token))
        .unwrap();
    let provider = GiteaProvider::new(
        GiteaConfig::default().with_api_base(format!("{}/api/v1", base_url.trim_end_matches('/'))),
        ForgeHttpClient::new(HttpConfig::default()).unwrap(),
        credentials,
        account,
    );
    let repo = Remote {
        name: "origin".to_owned(),
        url: remote_url,
        forge: Some(ForgeKind::Gitea),
    };
    assert!(!provider.current_user().await.unwrap().is_empty());
    assert!(!provider.server_version().await.unwrap().is_empty());
    let pr = provider.pull_request(&repo, number).await.unwrap();
    pr.diff.validate().unwrap();
}

//! End-to-end tests for #52: account resolution -> Forgejo/Codeberg provider ->
//! PR inbox/detail -> inline comments -> review decisions -> CI statuses ->
//! conditional refresh.
//!
//! Runs against a mock Forgejo instance with recorded fixtures and example tokens
//! in an in-memory credential store. To exercise a local Forgejo container, set
//! `HALLMARK_FORGEJO_E2E_URL`, `HALLMARK_FORGEJO_E2E_TOKEN`,
//! `HALLMARK_FORGEJO_E2E_REMOTE` and `HALLMARK_FORGEJO_E2E_PR`.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hallmark_core::{
    DiffSide, ForgeKind, ForgeProvider, NewComment, PullRequestFilter, Remote, ReviewEvent,
};
use hallmark_forge::accounts::{AccountId, AccountSource, AccountStore};
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use hallmark_forge::forgejo::{ForgejoConfig, ForgejoProvider};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};
use wiremock::matchers::{header, header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "fjo_e2e_example_not_a_secret";
const REPO: &str = "/api/v1/repos/acme/widget";

fn fixture(name: &str) -> ResponseTemplate {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/forgejo")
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
        .join("tests/fixtures/forgejo")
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
        url: "https://codeberg.org/acme/widget.git".to_owned(),
        forge: Some(ForgeKind::Forgejo),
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
async fn full_forgejo_review_workflow_with_conditional_refresh() {
    let server = MockServer::start().await;
    let credentials = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    let accounts = AccountStore::new(Arc::clone(&credentials));
    let account = AccountId::new(ForgeKind::Forgejo, "codeberg.org", None);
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
        &format!("{REPO}/pulls/7/reviews/11/comments"),
        "review_comments_11.json",
    )
    .await;
    mount_conditional(
        &server,
        &format!("{REPO}/pulls/7/reviews/12/comments"),
        "review_comments_12.json",
    )
    .await;
    mount_conditional(
        &server,
        &format!("{REPO}/statuses/head7"),
        "statuses_head7.json",
    )
    .await;

    Mock::given(method("POST"))
        .and(path(format!("{REPO}/pulls/7/reviews")))
        .and(header("authorization", &format!("token {TOKEN}")))
        .respond_with(fixture("created_review_inline.json"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/pulls/7/reviews/50/comments")))
        .respond_with(fixture("created_review_comments.json"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{REPO}/issues/7/comments")))
        .respond_with(fixture_created("created_comment.json"))
        .mount(&server)
        .await;

    let provider = ForgejoProvider::new(
        ForgejoConfig::codeberg().with_api_base(server.uri()),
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
    assert_eq!(pr.checks.len(), 3);

    let before = server.received_requests().await.unwrap().len();
    let cached = provider.pull_request(&remote(), 7).await.unwrap();
    assert_eq!(cached, pr);
    assert!(provider.http().cache_stats().not_modified >= 7);
    assert_eq!(server.received_requests().await.unwrap().len(), before + 7);

    let inline = provider
        .post_comment(
            &remote(),
            7,
            &NewComment {
                body: "Use a constant here".to_owned(),
                path: Some("src/lib.rs".to_owned()),
                line: Some(2),
                side: Some(DiffSide::New),
                thread_id: None,
                suggestion: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(inline.id, "901");
    assert_eq!(inline.path.as_deref(), Some("src/lib.rs"));

    provider
        .submit_review(&remote(), 7, ReviewEvent::Approve, Some("LGTM!"))
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    assert!(requests.iter().all(|r| !r.url.path().contains(TOKEN)));
    assert!(!format!("{provider:?}").contains(TOKEN));
}

/// Optional live local Forgejo container smoke test. Enable with
/// `HALLMARK_FORGEJO_E2E_URL`, `HALLMARK_FORGEJO_E2E_TOKEN`,
/// `HALLMARK_FORGEJO_E2E_REMOTE` and `HALLMARK_FORGEJO_E2E_PR`.
#[tokio::test]
async fn live_forgejo_container_current_user_and_pr() {
    let (Ok(base_url), Ok(token), Ok(remote_url), Ok(pr_number)) = (
        std::env::var("HALLMARK_FORGEJO_E2E_URL"),
        std::env::var("HALLMARK_FORGEJO_E2E_TOKEN"),
        std::env::var("HALLMARK_FORGEJO_E2E_REMOTE"),
        std::env::var("HALLMARK_FORGEJO_E2E_PR"),
    ) else {
        return;
    };
    let number: u64 = pr_number.parse().expect("PR number");
    let credentials = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    let account = AccountId::new(ForgeKind::Forgejo, "forgejo-e2e", None);
    credentials
        .set_token(account.as_str(), SecretToken::new(token))
        .unwrap();
    let provider = ForgejoProvider::new(
        ForgejoConfig::default()
            .with_api_base(format!("{}/api/v1", base_url.trim_end_matches('/'))),
        ForgeHttpClient::new(HttpConfig::default()).unwrap(),
        credentials,
        account,
    );
    let repo = Remote {
        name: "origin".to_owned(),
        url: remote_url,
        forge: Some(ForgeKind::Forgejo),
    };
    assert!(!provider.current_user().await.unwrap().is_empty());
    assert!(!provider.server_version().await.unwrap().is_empty());
    let pr = provider.pull_request(&repo, number).await.unwrap();
    pr.diff.validate().unwrap();
}

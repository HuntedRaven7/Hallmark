//! Contract tests for the Forgejo provider, including Codeberg (issue #52).
//!
//! Replays sanitized recorded fixtures under `tests/fixtures/forgejo/` through
//! `wiremock` and asserts both wire-level behaviour (`Authorization: token`,
//! conditional `If-None-Match` reuse, review payloads) and the normalized
//! `hallmark-core` model (PRs, comments, reviews, CI statuses).

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hallmark_core::{
    CapabilitySet, CheckStatus, CoreError, DiffSide, ForgeCapabilities, ForgeCapability, ForgeKind,
    ForgeProvider, NewComment, PullRequestFilter, Remote, ReviewEvent, ReviewState,
};
use hallmark_forge::accounts::AccountId;
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use hallmark_forge::forgejo::{CODEBERG_API, ForgejoAuth, ForgejoConfig, ForgejoProvider};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};
use serde_json::json;
use wiremock::matchers::{body_json, header, header_exists, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "fjo_example_token_not_a_secret";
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
        .insert_header("etag", format!("W/\"fjo-{name}\""))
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
            max_retries: 0,
            ..RetryPolicy::default()
        },
        timeout: Duration::from_secs(5),
        ..HttpConfig::default()
    })
    .unwrap()
}

fn provider(server: &MockServer) -> ForgejoProvider {
    let credentials = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    let account = AccountId::new(ForgeKind::Forgejo, "codeberg.org", None);
    credentials
        .set_token(account.as_str(), SecretToken::new(TOKEN))
        .unwrap();
    ForgejoProvider::new(
        ForgejoConfig::codeberg().with_api_base(server.uri()),
        fast_client(),
        credentials,
        account,
    )
}

fn remote() -> Remote {
    Remote {
        name: "origin".to_owned(),
        url: "git@codeberg.org:acme/widget.git".to_owned(),
        forge: Some(ForgeKind::Forgejo),
    }
}

#[tokio::test]
async fn codeberg_preset_and_current_user_use_token_auth_and_conditional_cache() {
    assert_eq!(CODEBERG_API, "https://codeberg.org/api/v1");
    let preset = ForgejoConfig::codeberg();
    assert_eq!(preset.api_base, CODEBERG_API);
    assert_eq!(preset.auth_scheme, ForgejoAuth::Token);

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/user"))
        .and(header("authorization", &format!("token {TOKEN}")))
        .and(header_exists("if-none-match"))
        .respond_with(ResponseTemplate::new(304))
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/user"))
        .and(header("authorization", &format!("token {TOKEN}")))
        .respond_with(fixture("user.json"))
        .with_priority(2)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/version"))
        .and(header("authorization", &format!("token {TOKEN}")))
        .respond_with(fixture("version.json"))
        .expect(1)
        .mount(&server)
        .await;

    let p = provider(&server);
    assert_eq!(p.current_user().await.unwrap(), "alice");
    assert_eq!(p.current_user().await.unwrap(), "alice");
    assert_eq!(p.http().cache_stats().not_modified, 1);
    assert_eq!(p.server_version().await.unwrap(), "Forgejo v11.0.0");
    assert!(!format!("{p:?}").contains(TOKEN));
}

#[tokio::test]
async fn lists_pull_requests_with_filters_and_draft_state() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/pulls")))
        .and(header("authorization", &format!("token {TOKEN}")))
        .and(query_param("state", "open"))
        .respond_with(fixture("pulls_list.json"))
        .expect(1)
        .mount(&server)
        .await;

    let p = provider(&server);
    let prs = p
        .list_pull_requests(
            &remote(),
            PullRequestFilter {
                state: Some(ReviewState::Draft),
                ..PullRequestFilter::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(prs.len(), 1);
    assert_eq!(prs[0].number, 8);
    assert_eq!(prs[0].state, ReviewState::Draft);

    let assigned = p
        .list_pull_requests(
            &remote(),
            PullRequestFilter {
                assigned_to: Some("alice".to_owned()),
                ..PullRequestFilter::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(assigned.len(), 1);
    assert_eq!(assigned[0].number, 7);
}

#[tokio::test]
async fn pull_request_normalizes_diff_inline_comments_reviews_and_statuses() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/pulls/7")))
        .respond_with(fixture("pull_7.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/pulls/7.diff")))
        .respond_with(fixture("pull_7.diff"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/issues/7/comments")))
        .respond_with(fixture("issue_comments_7.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/pulls/7/reviews")))
        .respond_with(fixture("reviews_7.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/pulls/7/reviews/11/comments")))
        .respond_with(fixture("review_comments_11.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/pulls/7/reviews/12/comments")))
        .respond_with(fixture("review_comments_12.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/statuses/head7")))
        .respond_with(fixture("statuses_head7.json"))
        .expect(1)
        .mount(&server)
        .await;

    let p = provider(&server);
    let pr = p.pull_request(&remote(), 7).await.unwrap();
    assert_eq!(pr.number, 7);
    assert_eq!(pr.state, ReviewState::Open);
    assert_eq!(pr.author.name, "Bob Builder");
    assert_eq!(pr.source_branch, "feature/etag");
    assert_eq!(pr.mergeable, Some(true));

    pr.diff.validate().expect("normalized diff is valid");
    assert_eq!(pr.diff.files.len(), 2);
    assert_eq!(pr.diff.stats().additions, 4);
    assert_eq!(pr.diff.stats().deletions, 1);

    assert_eq!(pr.comments.len(), 2);
    assert_eq!(pr.comments[0].path, None);
    assert_eq!(pr.comments[1].path.as_deref(), Some("src/lib.rs"));
    assert_eq!(pr.comments[1].line, Some(2));
    assert_eq!(pr.comments[1].side, Some(DiffSide::New));
    assert_eq!(pr.comments[1].thread_id.as_deref(), Some("11"));

    assert_eq!(pr.reviewers.len(), 2);
    assert_eq!(pr.reviewers[0].state, ReviewState::None);
    assert_eq!(pr.reviewers[1].state, ReviewState::Approved);

    assert_eq!(pr.checks.len(), 3);
    assert_eq!(pr.checks[0].name, "ci/unit");
    assert_eq!(pr.checks[0].status, CheckStatus::Success);
    assert_eq!(pr.checks[1].status, CheckStatus::Failure);
    assert_eq!(pr.checks[2].status, CheckStatus::Pending);

    let checks = p.check_runs(&remote(), 7).await.unwrap();
    assert_eq!(checks.len(), 3);
}

#[tokio::test]
async fn posts_top_level_comment_and_submits_review_decisions() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("{REPO}/issues/7/comments")))
        .and(header("authorization", &format!("token {TOKEN}")))
        .and(body_json(json!({ "body": "Looks good to me" })))
        .respond_with(fixture_created("created_comment.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{REPO}/pulls/7/reviews")))
        .and(header("authorization", &format!("token {TOKEN}")))
        .and(body_json(json!({ "event": "APPROVED", "body": "LGTM!" })))
        .respond_with(fixture("created_review.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{REPO}/pulls/7/reviews")))
        .and(body_json(
            json!({ "event": "REQUEST_CHANGES", "body": "Please fix" }),
        ))
        .respond_with(fixture("created_review.json"))
        .expect(1)
        .mount(&server)
        .await;

    let p = provider(&server);
    let note = p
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
    assert_eq!(note.id, "900");
    p.submit_review(&remote(), 7, ReviewEvent::Approve, Some("LGTM!"))
        .await
        .unwrap();
    p.submit_review(
        &remote(),
        7,
        ReviewEvent::RequestChanges,
        Some("Please fix"),
    )
    .await
    .unwrap();

    let requests = server.received_requests().await.unwrap();
    assert!(requests.iter().all(|r| !r.url.path().contains(TOKEN)));
}

#[tokio::test]
async fn conservative_capabilities_reject_logs_threads_and_suggestions() {
    let server = MockServer::start().await;
    let p = provider(&server);
    assert_eq!(
        p.capabilities(),
        CapabilitySet::forge(ForgeCapabilities::forgejo())
    );
    assert!(p.supports(&[
        ForgeCapability::PullRequests,
        ForgeCapability::Approvals,
        ForgeCapability::RequestChanges,
        ForgeCapability::CiStatus,
    ]));
    assert!(!p.supports(&[ForgeCapability::CiLogs, ForgeCapability::ReviewThreads]));
    assert!(matches!(
        p.check_logs(&remote(), 7, "ci/unit").await,
        Err(CoreError::UnsupportedCapability { .. })
    ));
    assert!(matches!(
        p.post_comment(
            &remote(),
            7,
            &NewComment {
                body: "suggestion".to_owned(),
                path: None,
                line: None,
                side: None,
                thread_id: None,
                suggestion: Some("let x = 2;".to_owned()),
            }
        )
        .await,
        Err(CoreError::UnsupportedCapability { .. })
    ));
}

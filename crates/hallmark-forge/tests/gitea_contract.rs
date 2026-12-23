//! Contract tests for the Gitea provider (issue #53).
//!
//! Replays sanitized recorded fixtures under `tests/fixtures/gitea/` through
//! `wiremock`, verifying Gitea's fork labels, `merged` flag, old-side review
//! comments, commit statuses and documented differences from Forgejo.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hallmark_core::{
    CapabilitySet, CheckStatus, CoreError, DiffSide, FileStatus, ForgeCapabilities,
    ForgeCapability, ForgeKind, ForgeProvider, NewComment, PullRequestFilter, Remote, ReviewEvent,
    ReviewState,
};
use hallmark_forge::accounts::AccountId;
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use hallmark_forge::gitea::{GITEA_COM_API, GiteaAuth, GiteaConfig, GiteaProvider};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};
use serde_json::json;
use wiremock::matchers::{body_json, header, header_exists, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "gitea_example_token_not_a_secret";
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
        .insert_header("etag", format!("W/\"gitea-{name}\""))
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
            max_retries: 0,
            ..RetryPolicy::default()
        },
        timeout: Duration::from_secs(5),
        ..HttpConfig::default()
    })
    .unwrap()
}

fn provider(server: &MockServer) -> GiteaProvider {
    let credentials = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    let account = AccountId::new(ForgeKind::Gitea, "gitea.com", None);
    credentials
        .set_token(account.as_str(), SecretToken::new(TOKEN))
        .unwrap();
    GiteaProvider::new(
        GiteaConfig::gitea_com().with_api_base(server.uri()),
        fast_client(),
        credentials,
        account,
    )
}

fn remote() -> Remote {
    Remote {
        name: "origin".to_owned(),
        url: "https://gitea.com/acme/widget.git".to_owned(),
        forge: Some(ForgeKind::Gitea),
    }
}

#[tokio::test]
async fn gitea_cloud_preset_and_current_user_use_token_auth_and_conditional_cache() {
    assert_eq!(GITEA_COM_API, "https://gitea.com/api/v1");
    let preset = GiteaConfig::gitea_com();
    assert_eq!(preset.api_base, GITEA_COM_API);
    assert_eq!(preset.auth_scheme, GiteaAuth::Token);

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
        .respond_with(fixture("version.json"))
        .expect(1)
        .mount(&server)
        .await;

    let p = provider(&server);
    assert_eq!(p.current_user().await.unwrap(), "alice");
    assert_eq!(p.current_user().await.unwrap(), "alice");
    assert_eq!(p.http().cache_stats().not_modified, 1);
    assert_eq!(p.server_version().await.unwrap(), "Gitea 1.24.0");
    assert!(!format!("{p:?}").contains(TOKEN));
}

#[tokio::test]
async fn lists_prs_with_fork_source_and_merged_state() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/pulls")))
        .and(header("authorization", &format!("token {TOKEN}")))
        .and(query_param("state", "closed"))
        .respond_with(fixture("pulls_list.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/pulls")))
        .and(query_param("state", "open"))
        .respond_with(fixture("pulls_list.json"))
        .expect(1)
        .mount(&server)
        .await;

    let p = provider(&server);
    let merged = p
        .list_pull_requests(
            &remote(),
            PullRequestFilter {
                state: Some(ReviewState::Merged),
                ..PullRequestFilter::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].number, 8);
    assert_eq!(merged[0].state, ReviewState::Merged);

    let open = p
        .list_pull_requests(
            &remote(),
            PullRequestFilter {
                assigned_to: Some("alice".to_owned()),
                ..PullRequestFilter::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].source_repo.as_deref(), Some("alice/widget"));
    assert_eq!(open[0].state, ReviewState::Open);
}

#[tokio::test]
async fn pull_request_normalizes_fork_diff_old_side_comment_reviews_and_statuses() {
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
        .and(path(format!("{REPO}/pulls/7/reviews/31/comments")))
        .respond_with(fixture("review_comments_31.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/pulls/7/reviews/32/comments")))
        .respond_with(fixture("review_comments_32.json"))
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
    assert_eq!(pr.source_repo.as_deref(), Some("alice/widget"));
    assert_eq!(pr.diff.files.len(), 2);
    pr.diff.validate().expect("normalized diff is valid");
    assert_eq!(pr.diff.files[0].path, "src/http.rs");
    assert_eq!(pr.diff.files[1].status, FileStatus::Renamed);
    assert_eq!(pr.diff.files[1].rename.as_ref().unwrap().from, "old.txt");

    assert_eq!(pr.comments.len(), 2);
    assert_eq!(pr.comments[1].path.as_deref(), Some("src/http.rs"));
    assert_eq!(pr.comments[1].line, Some(11));
    assert_eq!(pr.comments[1].side, Some(DiffSide::Old));

    assert_eq!(pr.reviewers.len(), 2);
    assert_eq!(pr.reviewers[0].state, ReviewState::ChangesRequested);
    assert_eq!(pr.reviewers[1].state, ReviewState::Approved);

    assert_eq!(pr.checks.len(), 2);
    assert_eq!(pr.checks[0].status, CheckStatus::Success);
    assert_eq!(pr.checks[1].status, CheckStatus::Failure);
}

#[tokio::test]
async fn posts_comment_and_submits_review_decisions() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("{REPO}/issues/7/comments")))
        .and(header("authorization", &format!("token {TOKEN}")))
        .and(body_json(json!({ "body": "Thanks!" })))
        .respond_with(fixture_created("created_comment.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{REPO}/pulls/7/reviews")))
        .and(header("authorization", &format!("token {TOKEN}")))
        .and(body_json(json!({ "event": "APPROVED", "body": "LGTM" })))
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
    p.submit_review(&remote(), 7, ReviewEvent::Approve, Some("LGTM"))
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
}

#[tokio::test]
async fn conservative_capabilities_match_forgejo_and_reject_ci_logs() {
    let server = MockServer::start().await;
    let p = provider(&server);
    assert_eq!(
        p.capabilities(),
        CapabilitySet::forge(ForgeCapabilities::gitea())
    );
    assert_eq!(
        ForgeCapabilities::gitea(),
        ForgeCapabilities::forgejo(),
        "isolated differences are config defaults, kind/name and version only"
    );
    assert!(p.supports(&[ForgeCapability::CiStatus, ForgeCapability::RequestChanges]));
    assert!(matches!(
        p.check_logs(&remote(), 7, "gitea/unit").await,
        Err(CoreError::UnsupportedCapability { .. })
    ));
}

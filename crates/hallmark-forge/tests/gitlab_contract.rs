//! Contract tests for the GitLab REST v4 provider (#51).
//!
//! Replays sanitized recorded fixtures under `tests/fixtures/gitlab/` through
//! `wiremock` and asserts both wire-level behaviour (`PRIVATE-TOKEN` auth,
//! conditional `If-None-Match` reuse, request bodies) and the normalized
//! `hallmark-core` model (merge requests, discussions, diffs, pipeline jobs, logs).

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
use hallmark_forge::gitlab::{GitLabAuthScheme, GitLabConfig, GitLabProvider, server_version};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};
use serde_json::{Value, json};
use wiremock::matchers::{body_json, header, header_exists, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "glpat-example-not-a-secret";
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
        .insert_header("etag", format!("W/\"gl-{name}\""))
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

fn provider(server: &MockServer, scheme: GitLabAuthScheme) -> GitLabProvider {
    let credentials = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    let account = AccountId::new(ForgeKind::GitLab, "gitlab.acme.example.com", None);
    credentials
        .set_token(account.as_str(), SecretToken::new(TOKEN))
        .unwrap();
    let config = GitLabConfig::default()
        .with_base_url(server.uri())
        .with_auth_scheme(scheme);
    GitLabProvider::new(config, fast_client(), credentials, account)
}

fn remote() -> Remote {
    Remote {
        name: "origin".to_owned(),
        url: "git@gitlab.acme.example.com:acme/widget.git".to_owned(),
        forge: Some(ForgeKind::GitLab),
    }
}

#[tokio::test]
async fn current_user_uses_private_token_and_conditional_cache() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v4/user"))
        .and(header("private-token", TOKEN))
        .and(header_exists("if-none-match"))
        .respond_with(ResponseTemplate::new(304))
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v4/user"))
        .and(header("private-token", TOKEN))
        .respond_with(fixture("user.json"))
        .with_priority(2)
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v4/version"))
        .and(header("private-token", TOKEN))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "version": "17.4.0" })))
        .expect(1)
        .mount(&server)
        .await;

    let p = provider(&server, GitLabAuthScheme::PrivateToken);
    assert_eq!(p.current_user().await.unwrap(), "alice");
    assert_eq!(p.current_user().await.unwrap(), "alice");
    assert_eq!(p.http().cache_stats().not_modified, 1);
    assert_eq!(
        server_version(p.config(), p.http(), p.credentials(), p.account())
            .await
            .unwrap(),
        "17.4.0"
    );

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[1].headers.get("if-none-match").unwrap(),
        "W/\"gl-user.json\""
    );
    assert!(!format!("{p:?}").contains(TOKEN));
}

#[tokio::test]
async fn lists_mrs_with_filters_and_maps_normalized_states() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("{PROJECT}/merge_requests")))
        .and(header("private-token", TOKEN))
        .and(query_param("state", "opened"))
        .respond_with(fixture("mrs_list.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{PROJECT}/merge_requests")))
        .and(query_param("state", "merged"))
        .respond_with(fixture("mrs_list.json"))
        .expect(1)
        .mount(&server)
        .await;

    let p = provider(&server, GitLabAuthScheme::PrivateToken);
    let open = p
        .list_pull_requests(
            &remote(),
            PullRequestFilter {
                state: Some(ReviewState::Open),
                assigned_to: Some("alice".to_owned()),
                ..PullRequestFilter::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].number, 7);
    assert_eq!(open[0].state, ReviewState::Open);
    assert_eq!(open[0].source_branch, "feature/etag");
    assert_eq!(open[0].target_branch, "main");
    assert_eq!(open[0].author.name, "Bob Builder");
    assert_eq!(open[0].reviewers.len(), 1);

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
    assert_eq!(merged[0].state, ReviewState::Merged);
}

#[tokio::test]
async fn pull_request_normalizes_diffs_discussions_and_pipeline_jobs() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("{PROJECT}/merge_requests/7")))
        .respond_with(fixture("mr_7.json"))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{PROJECT}/merge_requests/7/diffs")))
        .respond_with(fixture("mr_diffs_7.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{PROJECT}/merge_requests/7/discussions")))
        .respond_with(fixture("discussions_7.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{PROJECT}/pipelines/42/jobs")))
        .respond_with(fixture("jobs_42.json"))
        .expect(1)
        .mount(&server)
        .await;

    let p = provider(&server, GitLabAuthScheme::PrivateToken);
    let mr = p.pull_request(&remote(), 7).await.unwrap();
    assert_eq!(mr.number, 7);
    assert_eq!(mr.state, ReviewState::Open);
    assert_eq!(mr.mergeable, Some(true));

    mr.diff.validate().expect("normalized MR diff is valid");
    assert_eq!(mr.diff.files.len(), 2);
    assert_eq!(mr.diff.stats().additions, 4);
    assert_eq!(mr.diff.stats().deletions, 1);

    // System notes are excluded; thread grouping, inline position and suggestion survive.
    assert_eq!(mr.comments.len(), 2);
    assert_eq!(mr.comments[0].thread_id.as_deref(), Some("disc-7-1"));
    assert_eq!(mr.comments[0].path.as_deref(), Some("src/lib.rs"));
    assert_eq!(mr.comments[0].line, Some(2));
    assert_eq!(mr.comments[0].side, Some(DiffSide::New));
    assert_eq!(
        mr.comments[0].suggestion.as_deref(),
        Some("println!(\"HELLO\");")
    );
    assert_eq!(mr.comments[1].resolved, Some(true));

    assert_eq!(mr.checks.len(), 2);
    assert_eq!(mr.checks[0].name, "test / unit");
    assert_eq!(mr.checks[0].status, CheckStatus::Success);
    assert_eq!(mr.checks[1].status, CheckStatus::Failure);

    let checks = p.check_runs(&remote(), 7).await.unwrap();
    assert_eq!(checks.len(), 2);
}

#[tokio::test]
async fn check_logs_reads_job_trace_with_auth_header() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("{PROJECT}/jobs/500/trace")))
        .and(header("private-token", TOKEN))
        .respond_with(fixture("job_trace_500.txt"))
        .expect(1)
        .mount(&server)
        .await;
    let p = provider(&server, GitLabAuthScheme::PrivateToken);
    let log = p.check_logs(&remote(), 7, "500").await.unwrap();
    assert!(log.contains("Job succeeded"));
}

#[tokio::test]
async fn post_comment_inline_reply_and_approve_send_expected_wire_payloads() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("{PROJECT}/merge_requests/7")))
        .respond_with(fixture("mr_7.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{PROJECT}/merge_requests/7/discussions")))
        .and(header("private-token", TOKEN))
        .and(body_json(json!({
            "body": "Nit: rename this",
            "position": {
                "base_sha": "base7",
                "start_sha": "base7",
                "head_sha": "head7",
                "old_path": "src/lib.rs",
                "new_path": "src/lib.rs",
                "old_line": null,
                "new_line": 2,
                "position_type": "text"
            }
        })))
        .respond_with(fixture("created_discussion.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "{PROJECT}/merge_requests/7/discussions/disc-7-1/notes"
        )))
        .and(body_json(json!({ "body": "Agreed" })))
        .respond_with(fixture("created_note.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{PROJECT}/merge_requests/7/notes")))
        .and(body_json(json!({ "body": "Looks good to me" })))
        .respond_with(fixture("created_note.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{PROJECT}/merge_requests/7/approve")))
        .and(header("private-token", TOKEN))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;

    let p = provider(&server, GitLabAuthScheme::PrivateToken);
    let inline = p
        .post_comment(
            &remote(),
            7,
            &NewComment {
                body: "Nit: rename this".to_owned(),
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
    assert_eq!(inline.thread_id.as_deref(), Some("disc-7-created"));
    assert_eq!(inline.line, Some(2));

    let reply = p
        .post_comment(
            &remote(),
            7,
            &NewComment {
                body: "Agreed".to_owned(),
                path: None,
                line: None,
                side: None,
                thread_id: Some("disc-7-1".to_owned()),
                suggestion: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(reply.id, "900");

    p.submit_review(&remote(), 7, ReviewEvent::Approve, Some("Looks good to me"))
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    assert!(requests.iter().all(|r| !r.url.path().contains(TOKEN)));
}

#[tokio::test]
async fn capability_guards_and_bearer_auth_scheme() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v4/user"))
        .and(header("authorization", &format!("Bearer {TOKEN}")))
        .respond_with(fixture("user.json"))
        .expect(1)
        .mount(&server)
        .await;

    let p = provider(&server, GitLabAuthScheme::Bearer);
    assert_eq!(
        p.capabilities(),
        CapabilitySet::forge(ForgeCapabilities::gitlab())
    );
    assert!(p.supports(&[ForgeCapability::MergeRequests, ForgeCapability::CiLogs]));
    assert!(!p.supports(&[ForgeCapability::RequestChanges]));
    assert_eq!(p.current_user().await.unwrap(), "alice");
    assert!(matches!(
        p.submit_review(&remote(), 7, ReviewEvent::RequestChanges, Some("fix"))
            .await,
        Err(CoreError::UnsupportedCapability { .. })
    ));
}

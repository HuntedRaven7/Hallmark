//! Contract tests for the GitHub PR inbox and PR detail/timeline using recorded fixtures.
//!
//! Every response is replayed through `wiremock` and mapped by `GitHubProvider` onto the
//! shared `hallmark-core` model. No real credentials, network calls or tokens in fixtures.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hallmark_core::{
    CapabilitySet, CheckStatus, DiffSide, ForgeCapabilities, ForgeKind, ForgeProvider, NewComment,
    PullRequestFilter, Remote, ReviewEvent, ReviewState,
};
use hallmark_forge::accounts::AccountId;
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use hallmark_forge::github::{
    GitHubConfig, GitHubProvider, InboxFilter, InboxOptions, InboxReason, InboxSort, InboxTriage,
    TimelineEventKind, TriageIntent, TriageKey,
};
use hallmark_forge::http::{
    BackoffEvent, BackoffReason, FnBackoffObserver, ForgeHttpClient, HttpConfig, RetryPolicy,
};
use wiremock::matchers::{body_json, header, header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const EXAMPLE_TOKEN: &str = "ghu_contract_example_not_a_secret";
const ACCOUNT: &str = "github/github.com/alice";

fn fixture_bytes(name: &str) -> Vec<u8> {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/github")
        .join(name);
    fs::read(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()))
}

fn fixture(name: &str) -> ResponseTemplate {
    let body = fixture_bytes(name);
    let content_type = if name.ends_with(".txt") {
        "text/plain"
    } else {
        "application/json"
    };
    ResponseTemplate::new(200)
        .set_body_raw(body, content_type)
        .insert_header("etag", format!("W/\"{name}\""))
        .insert_header("x-ratelimit-limit", "5000")
        .insert_header("x-ratelimit-remaining", "4999")
}

fn fast_config() -> HttpConfig {
    HttpConfig {
        retry: RetryPolicy {
            max_retries: 2,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(10),
            jitter: 0.1,
            respect_retry_after: true,
        },
        timeout: Duration::from_secs(5),
        ..HttpConfig::default()
    }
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

fn provider_for(server: &MockServer, creds: Arc<ForgeCredentials>) -> GitHubProvider {
    let account = AccountId::parse(ACCOUNT).unwrap();
    GitHubProvider::new(
        GitHubConfig::default().with_api_base(server.uri()),
        ForgeHttpClient::new(fast_config()).unwrap(),
        creds,
        account,
    )
}

fn remote() -> Remote {
    Remote {
        name: "origin".to_owned(),
        url: "https://github.com/acme/widget.git".to_owned(),
        forge: Some(ForgeKind::GitHub),
    }
}

/// Mount a conditional GET: 200 with ETag on the first request, 304 thereafter.
async fn mount_conditional(server: &MockServer, url_path: &str, fixture_name: &str) {
    let etag = format!("W/\"{fixture_name}\"");
    Mock::given(method("GET"))
        .and(path(url_path))
        .and(header_exists("if-none-match"))
        .respond_with(ResponseTemplate::new(304).insert_header("etag", etag))
        .with_priority(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(url_path))
        .respond_with(fixture(fixture_name))
        .with_priority(2)
        .mount(server)
        .await;
}

async fn mount_inbox_endpoints(server: &MockServer) {
    mount_conditional(server, "/repos/acme/widget/pulls", "pulls_list.json").await;
    for number in [7, 8, 9] {
        mount_conditional(
            server,
            &format!("/repos/acme/widget/pulls/{number}/reviews"),
            &format!("reviews_{number}.json"),
        )
        .await;
    }
    for sha in ["head7", "head8", "head9"] {
        mount_conditional(
            server,
            &format!("/repos/acme/widget/commits/{sha}/check-runs"),
            &format!("check_runs_{sha}.json"),
        )
        .await;
        mount_conditional(
            server,
            &format!("/repos/acme/widget/commits/{sha}/status"),
            &format!("combined_status_{sha}.json"),
        )
        .await;
    }
}

async fn mount_detail_endpoints(server: &MockServer) {
    for (url_path, fixture_name) in [
        ("/repos/acme/widget/pulls/7", "pull_detail_7.json"),
        ("/repos/acme/widget/pulls/7/files", "pull_files_7.json"),
        ("/repos/acme/widget/pulls/7/commits", "pull_commits_7.json"),
        ("/repos/acme/widget/pulls/7/reviews", "pull_reviews_7.json"),
        (
            "/repos/acme/widget/issues/7/comments",
            "issue_comments_7.json",
        ),
        (
            "/repos/acme/widget/pulls/7/comments",
            "pull_comments_7.json",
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
    ] {
        mount_conditional(server, url_path, fixture_name).await;
    }
}

#[tokio::test]
async fn inbox_classifies_waiting_on_you_and_refresh_is_incremental_via_etag() {
    let server = MockServer::start().await;
    mount_inbox_endpoints(&server).await;
    let provider = provider_for(&server, credentials());
    let repo = remote();

    let first = provider
        .inbox(std::slice::from_ref(&repo), InboxOptions::default())
        .await
        .unwrap();
    assert_eq!(first.login, "alice");
    assert!(!first.incremental);
    assert_eq!(first.fetched, 10); // list + 3 PRs * (reviews, check-runs, status)
    assert_eq!(first.not_modified, 0);
    assert_eq!(
        first.items.iter().map(|i| i.pr.number).collect::<Vec<_>>(),
        vec![8, 7, 9]
    );
    assert_eq!(
        first.items[0].reasons,
        vec![
            InboxReason::AuthoredFailingCi,
            InboxReason::AuthoredChangesRequested
        ]
    );
    assert!(first.items[0].priority >= 80);
    assert_eq!(first.items[1].reasons, vec![InboxReason::ReviewRequested]);
    assert_eq!(first.items[2].reasons, vec![InboxReason::Assigned]);
    assert!(!first.items.iter().any(|i| i.pr.number == 10)); // draft not waiting
    assert_eq!(
        first.find("acme/widget", 7).unwrap().summary,
        "review requested"
    );

    // Second refresh: every conditional GET gets 304 and reuses the cached body.
    let second = provider
        .inbox(std::slice::from_ref(&repo), InboxOptions::default())
        .await
        .unwrap();
    assert!(second.incremental);
    assert_eq!(second.fetched, 0);
    assert_eq!(second.not_modified, 10);
    let mut cached_items = second.items.clone();
    for item in &mut cached_items {
        item.from_cache = false;
    }
    assert_eq!(cached_items, first.items);
    assert!(second.items.iter().all(|i| i.from_cache));
    assert_eq!(provider.http().cache_stats().not_modified, 10);
    assert_eq!(server.received_requests().await.unwrap().len(), 20);

    // Keyboard triage over the ordered snapshot.
    let mut triage = InboxTriage::new(InboxSort::Priority, Default::default());
    triage.apply_snapshot(second);
    assert_eq!(triage.selected_item().unwrap().pr.number, 8);
    assert_eq!(triage.handle_key(TriageKey::Down), None);
    assert_eq!(triage.selected_item().unwrap().pr.number, 7);
    match triage.handle_key(TriageKey::Open) {
        Some(TriageIntent::Open(opened)) => assert_eq!(opened.pr.number, 7),
        other => panic!("expected Open intent for PR 7, got {other:?}"),
    }

    // A filtered refresh constrains the visible rows.
    let filtered = provider
        .inbox(
            &[repo],
            InboxOptions {
                filter: InboxFilter {
                    reasons: vec![InboxReason::Assigned],
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(filtered.items.len(), 1);
    assert_eq!(filtered.items[0].pr.number, 9);
    assert!(filtered.incremental);
}

#[tokio::test]
async fn pr_detail_normalizes_fields_checks_files_commits_and_timeline_anchors() {
    let server = MockServer::start().await;
    mount_detail_endpoints(&server).await;
    let provider = provider_for(&server, credentials());

    let detail = provider.pr_detail(&remote(), 7).await.unwrap();
    let pr = &detail.pr;
    assert_eq!(pr.number, 7);
    assert_eq!(pr.title, "Fix conditional request caching");
    assert_eq!(
        pr.body,
        "Reuse cached bodies on 304 responses so the inbox is incremental."
    );
    assert_eq!(pr.author.name, "bob");
    assert_eq!(pr.source_branch, "fix/cache");
    assert_eq!(pr.target_branch, "main");
    assert_eq!(pr.base_commit.0, "base7");
    assert_eq!(pr.head_commit.0, "head7");
    assert_eq!(pr.state, ReviewState::Open);
    assert!(!pr.draft);
    assert_eq!(pr.mergeable, Some(true));
    assert_eq!(detail.labels, vec!["bug", "needs-review"]);
    assert_eq!(pr.reviewers.len(), 2);
    assert_eq!(pr.reviewers[0].login, "alice");
    assert_eq!(pr.reviewers[0].state, ReviewState::Approved);
    assert_eq!(pr.reviewers[1].login, "carol");
    assert_eq!(pr.reviewers[1].state, ReviewState::None);

    assert_eq!(detail.changed_files.len(), 3);
    assert_eq!(detail.changed_files[0].path, "src/http/cache.rs");
    assert_eq!(detail.changed_files[0].additions, 3);
    assert_eq!(detail.changed_files[2].path, "assets/icon.png");
    assert!(pr.diff.validate().is_ok());
    assert_eq!(pr.diff.stats().additions, 4);
    assert_eq!(pr.diff.stats().deletions, 1);

    assert_eq!(detail.commits.len(), 3);
    assert_eq!(detail.commits[0].sha.0, "c1");
    assert_eq!(detail.commits[2].sha.0, "head7");
    assert_eq!(pr.checks.len(), 3);
    assert!(
        pr.checks
            .iter()
            .any(|c| c.name == "unit" && c.status == CheckStatus::Success)
    );
    assert!(
        pr.checks
            .iter()
            .any(|c| c.name == "lint" && c.status == CheckStatus::Success)
    );
    assert!(
        pr.checks
            .iter()
            .any(|c| c.name == "legacy/build" && c.status == CheckStatus::Success)
    );

    assert_eq!(pr.comments.len(), 2);
    assert_eq!(pr.comments[0].body, "Does this also respect Last-Modified?");
    assert_eq!(pr.comments[1].path.as_deref(), Some("src/http/cache.rs"));
    assert_eq!(pr.comments[1].line, Some(4));
    assert_eq!(pr.comments[1].side, Some(DiffSide::New));
    assert_eq!(pr.comments[1].suggestion.as_deref(), Some("return cached;"));

    let kinds: Vec<&str> = detail
        .timeline
        .iter()
        .map(|e| match &e.kind {
            TimelineEventKind::Commit { .. } => "commit",
            TimelineEventKind::Review { .. } => "review",
            TimelineEventKind::Comment { .. } => "comment",
            TimelineEventKind::Check { .. } => "check",
            TimelineEventKind::LabelChanged { .. } => "label",
            TimelineEventKind::AssigneeChanged { .. } => "assignee",
            TimelineEventKind::ReviewRequested { .. } => "review_requested",
            TimelineEventKind::ForcePush { .. } => "force_push",
            _ => "other",
        })
        .collect();
    for expected in [
        "commit",
        "review",
        "comment",
        "check",
        "label",
        "assignee",
        "review_requested",
        "force_push",
    ] {
        assert!(
            kinds.contains(&expected),
            "missing timeline event {expected}"
        );
    }
    assert!(
        detail
            .timeline
            .windows(2)
            .all(|w| w[0].timestamp <= w[1].timestamp)
    );

    let alice = detail.since_last_review("alice");
    assert_eq!(alice.from.0, "c2");
    assert_eq!(alice.to.0, "head7");
    assert!(alice.changed);
    assert_eq!(alice.force_pushes, 1);
    assert!(alice.review_event_id.as_deref().is_some());
    assert_eq!(
        detail
            .timeline_since(alice.review_event_id.as_deref().unwrap())
            .len(),
        alice.events.len()
    );
    assert!(detail.anchors.iter().any(|a| a.head.0 == "c2"));
    assert!(detail.anchors.iter().any(|a| a.head.0 == "head7"));
}

#[tokio::test]
async fn provider_trait_methods_and_mutations_use_capabilities_and_invalidate_cache() {
    let server = MockServer::start().await;
    mount_conditional(&server, "/repos/acme/widget/pulls", "pulls_list.json").await;
    mount_detail_endpoints(&server).await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widget/pulls/7/comments"))
        .and(header("authorization", &format!("Bearer {EXAMPLE_TOKEN}")))
        .and(body_json(serde_json::json!({
            "body": "Use a conditional GET here.\n\n```suggestion\nreturn cached;\n```",
            "path": "src/http/cache.rs",
            "line": 4,
            "side": "RIGHT",
            "in_reply_to_id": 901
        })))
        .respond_with(fixture("created_comment.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widget/pulls/7/reviews"))
        .and(body_json(
            serde_json::json!({ "event": "APPROVE", "body": "Ship it" }),
        ))
        .respond_with(fixture("created_review.json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/actions/jobs/5001/logs"))
        .respond_with(fixture("job_logs.txt"))
        .expect(1)
        .mount(&server)
        .await;

    let provider = provider_for(&server, credentials());
    let repo = remote();

    assert_eq!(provider.name(), "github");
    assert_eq!(provider.kind(), ForgeKind::GitHub);
    assert_eq!(
        provider.capabilities(),
        CapabilitySet::forge(ForgeCapabilities::github())
    );
    assert_eq!(provider.current_user().await.unwrap(), "alice");

    let listed = provider
        .list_pull_requests(
            &repo,
            PullRequestFilter {
                author: Some("alice".to_owned()),
                limit: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].number, 8);

    assert_eq!(
        provider.pull_request(&repo, 7).await.unwrap().title,
        "Fix conditional request caching"
    );
    assert_eq!(provider.comments(&repo, 7).await.unwrap().len(), 2);
    assert_eq!(provider.check_runs(&repo, 7).await.unwrap().len(), 3);

    let before = provider.http().cache_stats().entries;
    let created = provider
        .post_comment(
            &repo,
            7,
            &NewComment {
                body: "Use a conditional GET here.".to_owned(),
                path: Some("src/http/cache.rs".to_owned()),
                line: Some(4),
                side: Some(DiffSide::New),
                thread_id: Some("comment:901".to_owned()),
                suggestion: Some("return cached;".to_owned()),
            },
        )
        .await
        .unwrap();
    assert_eq!(created.id, "777");
    assert_eq!(created.suggestion.as_deref(), Some("return cached;"));
    assert!(provider.http().cache_stats().entries < before);

    provider
        .submit_review(&repo, 7, ReviewEvent::Approve, Some("Ship it"))
        .await
        .unwrap();

    let logs = provider.check_logs(&repo, 7, "5001").await.unwrap();
    assert!(logs.contains("2 tests failed"));
    assert!(provider.check_logs(&repo, 7, "not-a-job-id").await.is_err());
}

#[tokio::test]
async fn inbox_respects_rate_limit_backoff_and_emits_visible_events() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/pulls"))
        .and(header("authorization", &format!("Bearer {EXAMPLE_TOKEN}")))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "0")
                .insert_header("x-ratelimit-limit", "5000")
                .insert_header("x-ratelimit-remaining", "0"),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    mount_inbox_endpoints(&server).await; // priority 2 fallback

    let events: Arc<Mutex<Vec<BackoffEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let observer: Arc<dyn hallmark_forge::http::BackoffObserver> =
        Arc::new(FnBackoffObserver::new(move |event: &BackoffEvent| {
            sink.lock().unwrap().push(event.clone())
        }));
    let http = ForgeHttpClient::with_observer(fast_config(), observer).unwrap();
    let provider = GitHubProvider::new(
        GitHubConfig::default().with_api_base(server.uri()),
        http,
        credentials(),
        AccountId::parse(ACCOUNT).unwrap(),
    );

    let snapshot = provider
        .inbox(&[remote()], InboxOptions::default())
        .await
        .unwrap();
    assert_eq!(snapshot.items.len(), 3);
    let recorded = events.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].reason, BackoffReason::RateLimited);
    assert!(!recorded[0].message().is_empty());
}

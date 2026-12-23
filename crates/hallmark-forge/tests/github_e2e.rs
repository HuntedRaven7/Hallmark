//! End-to-end tests for #42 and #43: accounts -> per-repo token resolution -> GitHub
//! inbox (conditional refresh + keyboard triage) -> PR detail/timeline.
//!
//! Runs entirely against a mock GitHub server with example tokens in an in-memory
//! credential store. No real credentials, network access or keyring writes.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hallmark_core::{CapabilitySet, ForgeCapabilities, ForgeProvider, Remote};
use hallmark_forge::accounts::{AccountId, AccountSource, AccountStore, RemoteIdentity};
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use hallmark_forge::github::{
    GitHubConfig, GitHubProvider, InboxOptions, InboxTriage, TimelineEventKind, TriageIntent,
    TriageKey,
};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};
use serde_json::json;
use wiremock::matchers::{header, header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ALICE_TOKEN: &str = "ghu_e2e_alice_example";
const BOB_TOKEN: &str = "ghu_e2e_bob_example";

fn fixture(name: &str) -> ResponseTemplate {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/github")
        .join(name);
    let body = fs::read(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
    ResponseTemplate::new(200)
        .set_body_raw(body, "application/json")
        .insert_header("etag", format!("W/\"e2e-{name}\""))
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

fn credentials() -> Arc<ForgeCredentials> {
    Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ))
}

fn remote(url: &str) -> Remote {
    Remote {
        name: "origin".to_owned(),
        url: url.to_owned(),
        forge: None,
    }
}

/// Mount one auth-gated endpoint that answers `304 Not Modified` to conditional GETs.
async fn mount_conditional_auth(
    server: &MockServer,
    url_path: &str,
    auth: &str,
    reply: ResponseTemplate,
) {
    Mock::given(method("GET"))
        .and(path(url_path))
        .and(header("authorization", auth))
        .and(header_exists("if-none-match"))
        .respond_with(ResponseTemplate::new(304).insert_header("etag", "W/\"e2e\""))
        .with_priority(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(url_path))
        .and(header("authorization", auth))
        .respond_with(reply)
        .with_priority(2)
        .mount(server)
        .await;
}

/// Mount auth-gated conditional endpoints for acme/widget (alice's review inbox).
async fn mount_widget(server: &MockServer) {
    let auth = format!("Bearer {ALICE_TOKEN}");
    for (url_path, fixture_name) in [
        ("/repos/acme/widget/pulls", "pulls_list.json"),
        ("/repos/acme/widget/pulls/8/reviews", "reviews_8.json"),
        ("/repos/acme/widget/pulls/9/reviews", "reviews_9.json"),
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
    ] {
        mount_conditional_auth(server, url_path, &auth, fixture(fixture_name)).await;
    }
}

/// Mount auth-gated endpoints for acme/other (bob's review inbox).
async fn mount_other(server: &MockServer) {
    let auth = format!("Bearer {BOB_TOKEN}");
    mount_conditional_auth(
        server,
        "/repos/acme/other/pulls",
        &auth,
        fixture("pulls_list.json").set_body_json(json!([{
            "id": 4242,
            "number": 42,
            "title": "Bob's PR",
            "body": "Assigned to bob",
            "state": "open",
            "html_url": "https://github.com/acme/other/pull/42",
            "user": {"login": "carol"},
            "head": {"ref": "topic", "sha": "head42"},
            "base": {"ref": "main", "sha": "base42"},
            "updated_at": "2026-12-22T10:00:00Z",
            "assignees": [{"login": "bob"}],
            "requested_reviewers": []
        }])),
    )
    .await;
    for (url_path, body) in [
        ("/repos/acme/other/pulls/42/reviews", json!([])),
        (
            "/repos/acme/other/commits/head42/check-runs",
            json!({"total_count": 0, "check_runs": []}),
        ),
        (
            "/repos/acme/other/commits/head42/status",
            json!({"state": "success", "statuses": []}),
        ),
    ] {
        mount_conditional_auth(
            server,
            url_path,
            &auth,
            ResponseTemplate::new(200)
                .set_body_json(body)
                .insert_header("etag", "W/\"e2e-other\""),
        )
        .await;
    }
}

#[tokio::test]
async fn end_to_end_account_mapping_inbox_triage_and_pr_timeline() {
    let server = MockServer::start().await;
    mount_widget(&server).await;
    mount_other(&server).await;

    let creds = credentials();
    let accounts = AccountStore::new(Arc::clone(&creds));
    let alice = AccountId::parse("github/github.com/alice").unwrap();
    let bob = AccountId::parse("github/github.com/bob").unwrap();
    accounts
        .add_account(
            alice.clone(),
            SecretToken::new(ALICE_TOKEN),
            AccountSource::DeviceFlow,
            true,
        )
        .await
        .unwrap();
    accounts
        .add_account(
            bob.clone(),
            SecretToken::new(BOB_TOKEN),
            AccountSource::GhConfig,
            false,
        )
        .await
        .unwrap();

    let widget = remote("https://github.com/acme/widget.git");
    let other = remote("git@github.com:acme/other.git");
    accounts
        .select_account_for_repo(
            &RemoteIdentity::from_remote(&widget).unwrap(),
            alice.clone(),
        )
        .unwrap();
    accounts
        .select_account_for_repo(&RemoteIdentity::from_remote(&other).unwrap(), bob.clone())
        .unwrap();

    let (alice_info, alice_token) = accounts.token_for_remote(&widget).await.unwrap().unwrap();
    assert_eq!(alice_info.id, alice);
    assert_eq!(alice_token.expose(), ALICE_TOKEN);
    let (bob_info, bob_token) = accounts.token_for_remote(&other).await.unwrap().unwrap();
    assert_eq!(bob_info.id, bob);
    assert_eq!(bob_token.expose(), BOB_TOKEN);

    let config = GitHubConfig::default().with_api_base(server.uri());
    let alice_provider =
        GitHubProvider::new(config.clone(), fast_client(), Arc::clone(&creds), alice);
    let bob_provider = GitHubProvider::new(config, fast_client(), Arc::clone(&creds), bob.clone());

    assert_eq!(
        alice_provider.capabilities(),
        CapabilitySet::forge(ForgeCapabilities::github())
    );
    assert_eq!(alice_provider.current_user().await.unwrap(), "alice");
    assert_eq!(bob_provider.current_user().await.unwrap(), "bob");

    // Per-repo inboxes are scoped to different tokens on the same mock server.
    let alice_inbox = alice_provider
        .inbox_for_repo(&widget, InboxOptions::default())
        .await
        .unwrap();
    assert_eq!(alice_inbox.login, "alice");
    assert_eq!(alice_inbox.items.len(), 3);
    let bob_inbox = bob_provider
        .inbox_for_repo(&other, InboxOptions::default())
        .await
        .unwrap();
    assert_eq!(bob_inbox.login, "bob");
    assert_eq!(bob_inbox.items.len(), 1);
    assert_eq!(bob_inbox.items[0].pr.number, 42);

    // Repeating both refreshes reuses their ETag cache partitions without new bodies.
    let alice_second = alice_provider
        .inbox_for_repo(&widget, InboxOptions::default())
        .await
        .unwrap();
    let bob_second = bob_provider
        .inbox_for_repo(&other, InboxOptions::default())
        .await
        .unwrap();
    assert!(alice_second.incremental);
    assert!(bob_second.incremental);
    assert_eq!(
        alice_second.items.iter().map(|i| &i.pr).collect::<Vec<_>>(),
        alice_inbox.items.iter().map(|i| &i.pr).collect::<Vec<_>>()
    );
    assert_eq!(
        bob_second.items.iter().map(|i| &i.pr).collect::<Vec<_>>(),
        bob_inbox.items.iter().map(|i| &i.pr).collect::<Vec<_>>()
    );

    // Keyboard triage selects PR #7 from the ordered inbox and opens its detail/timeline.
    let mut triage = InboxTriage::new(Default::default(), Default::default());
    triage.apply_snapshot(alice_second.clone());
    assert_eq!(triage.selected_item().unwrap().pr.number, 8);
    assert_eq!(triage.handle_key(TriageKey::Down), None);
    let opened = match triage.handle_key(TriageKey::Open) {
        Some(TriageIntent::Open(item)) => item,
        other => panic!("expected Open intent, got {other:?}"),
    };
    assert_eq!(opened.pr.number, 7);
    assert_eq!(opened.repo_slug, "acme/widget");

    let detail = alice_provider
        .pr_detail(&widget, opened.pr.number)
        .await
        .unwrap();
    assert_eq!(detail.pr.title, "Fix conditional request caching");
    assert!(detail.timeline.len() >= 10);
    assert!(
        detail
            .timeline
            .iter()
            .any(|e| matches!(e.kind, TimelineEventKind::ForcePush { .. }))
    );
    assert!(detail.anchors.iter().any(|a| a.head.0 == "c2"));
    assert!(detail.since_last_review("alice").changed);
    assert_eq!(detail.since_last_review("alice").from.0, "c2");

    // Secret hygiene: neither account metadata, snapshots, details nor Debug leak tokens.
    let serialized = format!(
        "{}{}{}{:?}",
        serde_json::to_string(&accounts.list()).unwrap(),
        serde_json::to_string(&alice_second).unwrap(),
        serde_json::to_string(&detail).unwrap(),
        alice_provider
    );
    assert!(!serialized.contains(ALICE_TOKEN));
    assert!(!serialized.contains(BOB_TOKEN));

    // Removing an account deletes its token; its provider can no longer authenticate.
    assert!(accounts.remove_account(&bob).await.unwrap());
    assert!(
        bob_provider
            .inbox_for_repo(&other, InboxOptions::default())
            .await
            .is_err()
    );
    assert_eq!(alice_provider.current_user().await.unwrap(), "alice");
}

//! Contract, property-based and end-to-end tests for GitHub review (#45, #46, #47).
//!
//! Recorded JSON fixtures are replayed through `wiremock`; no real credentials, network
//! access or keyring writes occur. Example tokens live only in the in-memory credential
//! store and are asserted absent from serialized drafts, errors and fixtures.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hallmark_core::{Comment, DiffSide, ForgeKind, Remote, ReviewEvent};
use hallmark_forge::accounts::{AccountId, AccountSource, AccountStore};
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use hallmark_forge::github::GitHubConfig;
use hallmark_forge::github::review::{
    DraftComment, DraftReview, DraftStore, GitHubReviewClient, LineAnchor, ReviewTransport,
};
use hallmark_forge::github::suggestions::{
    Suggestion, apply_suggestion, apply_suggestions, apply_suggestions_to_files,
    author_suggestion_from_content, parse_suggestion_block, suggestion_patch,
};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};
use proptest::prelude::*;
use wiremock::matchers::{body_string_contains, header, header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ALICE_TOKEN: &str = "ghu_review_alice_example_not_a_secret";
const ACCOUNT: &str = "github/github.com/alice";

fn fixture(name: &str) -> ResponseTemplate {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/github/review")
        .join(name);
    let body = fs::read(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
    ResponseTemplate::new(200)
        .set_body_raw(body, "application/json")
        .insert_header("etag", format!("W/\"review-{name}\""))
        .insert_header("x-ratelimit-limit", "5000")
        .insert_header("x-ratelimit-remaining", "4998")
}

fn fast_config() -> HttpConfig {
    HttpConfig {
        retry: RetryPolicy {
            max_retries: 1,
            base_delay: Duration::from_millis(1),
            ..RetryPolicy::default()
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
        .set_token(ACCOUNT, SecretToken::new(ALICE_TOKEN))
        .unwrap();
    creds
}

fn client_for(server: &MockServer) -> GitHubReviewClient {
    client_with_config(GitHubConfig::default().with_api_base(server.uri()))
}

fn client_with_config(config: GitHubConfig) -> GitHubReviewClient {
    GitHubReviewClient::new(
        config,
        ForgeHttpClient::new(fast_config()).unwrap(),
        credentials(),
        AccountId::parse(ACCOUNT).unwrap(),
    )
}

fn remote() -> Remote {
    Remote {
        name: "origin".to_owned(),
        url: "https://github.com/acme/widget.git".to_owned(),
        forge: Some(ForgeKind::GitHub),
    }
}

fn auth_header() -> String {
    format!("Bearer {ALICE_TOKEN}")
}

async fn mount_graphql(server: &MockServer, contains: &str, fixture_name: &str) {
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(header("authorization", auth_header()))
        .and(body_string_contains(contains))
        .respond_with(fixture(fixture_name))
        .mount(server)
        .await;
}

async fn mount_conditional(server: &MockServer, url_path: &str, fixture_name: &str) {
    let etag = format!("W/\"review-{fixture_name}\"");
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

/// Contract #45: GraphQL review threads normalize suggestions, replies and line ranges.
#[tokio::test]
async fn contract_graphql_threads_normalize() {
    let server = MockServer::start().await;
    mount_graphql(&server, "query ReviewThreads", "threads_graphql.json").await;

    let client = client_for(&server);
    let threads = client.review_threads(&remote(), 7).await.unwrap();
    assert_eq!(threads.len(), 2);
    assert_eq!(threads[0].id, "PRRT_1");
    assert_eq!(threads[0].path, "src/http/cache.rs");
    assert_eq!(threads[0].line, Some(4));
    assert!(!threads[0].is_resolved);
    assert!(!threads[0].is_outdated);
    assert_eq!(threads[0].comments.len(), 2);
    assert_eq!(
        threads[0].suggestions()[0].suggestion.as_deref(),
        Some("return cached;")
    );
    assert_eq!(
        threads[0].anchor().unwrap().key(),
        "src/http/cache.rs:new:0:4"
    );

    assert_eq!(threads[1].id, "PRRT_2");
    assert!(threads[1].is_resolved);
    assert_eq!(threads[1].start_line, Some(10));
    assert_eq!(threads[1].line, Some(12));
}

/// Contract #45: pagination follows `endCursor` across pages.
#[tokio::test]
async fn contract_graphql_threads_follow_cursor() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("cursor_page1"))
        .respond_with(fixture("threads_graphql_page2.json"))
        .with_priority(1)
        .mount(&server)
        .await;
    mount_graphql(&server, "query ReviewThreads", "threads_graphql_page1.json").await;

    let client = client_for(&server);
    let threads = client.review_threads(&remote(), 7).await.unwrap();
    assert_eq!(threads.len(), 2);
    assert_eq!(threads[0].id, "PRRT_1");
    assert_eq!(threads[1].id, "PRRT_9");
}

/// Contract #45: outdated threads after a new push, resolved/unresolved and replies.
#[tokio::test]
async fn contract_outdated_threads_resolve_and_reply() {
    let server = MockServer::start().await;
    mount_graphql(
        &server,
        "query ReviewThreads",
        "threads_graphql_outdated.json",
    )
    .await;
    mount_graphql(&server, "mutation Resolve(", "resolve_thread.json").await;
    mount_graphql(&server, "mutation Unresolve(", "unresolve_thread.json").await;
    mount_graphql(&server, "mutation AddReply(", "add_reply.json").await;

    let client = client_for(&server);
    let outdated = client.outdated_threads(&remote(), 7).await.unwrap();
    assert_eq!(outdated.len(), 1);
    assert_eq!(outdated[0].id, "PRRT_1");
    assert_eq!(outdated[0].line, Some(4)); // falls back to originalLine
    assert!(outdated[0].is_outdated);

    let resolved = client
        .resolve_thread(&remote(), 7, "PRRT_1", true)
        .await
        .unwrap();
    assert!(resolved.is_resolved);
    let unresolved = client
        .resolve_thread(&remote(), 7, "PRRT_1", false)
        .await
        .unwrap();
    assert!(!unresolved.is_resolved);

    let reply = client
        .reply_to_thread(&remote(), 7, "PRRT_1", "Fixed in the latest push.")
        .await
        .unwrap();
    assert_eq!(reply.id, "PRRC_reply1");
    assert_eq!(reply.thread_id.as_deref(), Some("PRRT_1"));
}

/// Contract #45 + #47: pending review with batched comments and submit.
#[tokio::test]
async fn contract_pending_review_batched_submit() {
    let server = MockServer::start().await;
    mount_graphql(&server, "query PullRequestNode", "pr_node.json").await;
    mount_graphql(&server, "mutation BeginReview(", "begin_review.json").await;
    mount_graphql(&server, "mutation AddThread(", "add_thread.json").await;
    mount_graphql(
        &server,
        "mutation SubmitReview(",
        "submit_review_graphql.json",
    )
    .await;

    let client = client_for(&server);
    let pending = client.begin_pending_review(&remote(), 7).await.unwrap();
    assert_eq!(pending, "PRR_pending7");

    let anchor = LineAnchor::range("src/lib.rs", DiffSide::New, 7, 8).unwrap();
    let comment = DraftComment::new(
        anchor,
        "Use a range comment.",
        Some("let total = 0;".to_owned()),
    );
    let thread = client
        .create_thread(&remote(), 7, &comment, Some(&pending))
        .await
        .unwrap();
    assert_eq!(thread.id, "PRRT_new1");
    assert_eq!(thread.start_line, Some(7));
    assert_eq!(thread.line, Some(8));
    assert!(thread.suggestions().len() == 1);

    let submitted = client
        .submit_pending_review(&remote(), 7, &pending, ReviewEvent::Approve, Some("LGTM"))
        .await
        .unwrap();
    assert_eq!(submitted.via, ReviewTransport::GraphQL);
    assert_eq!(submitted.event, ReviewEvent::Approve);
    assert_eq!(submitted.id, "PRR_submitted7");
    assert_eq!(submitted.summary.as_deref(), Some("LGTM"));

    let requests = server.received_requests().await.unwrap();
    let add_thread = requests
        .iter()
        .find(|r| String::from_utf8_lossy(&r.body).contains("mutation AddThread("))
        .unwrap();
    let body = String::from_utf8_lossy(&add_thread.body);
    assert!(body.contains("PRR_pending7"));
    assert!(body.contains("\"startLine\":7"));
    assert!(body.contains("```suggestion"));
    assert!(!body.contains(ALICE_TOKEN));
}

/// Contract #45: REST fallback for threads, creation and replies when GraphQL is unavailable.
#[tokio::test]
async fn contract_rest_fallback_for_threads_and_comments() {
    let server = MockServer::start().await;
    mount_conditional(
        &server,
        "/repos/acme/widget/pulls/7/comments",
        "pull_comments_rest.json",
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widget/pulls/7/comments"))
        .and(header("authorization", auth_header()))
        .respond_with(fixture("created_inline_comment_rest.json"))
        .mount(&server)
        .await;

    let mut config = GitHubConfig::default().with_api_base(server.uri());
    config.graphql_url.clear();
    let client = client_with_config(config);

    let threads = client.review_threads(&remote(), 7).await.unwrap();
    assert_eq!(threads.len(), 2);
    assert_eq!(threads[0].id, "comment:901");
    assert_eq!(threads[0].comments.len(), 2);
    assert!(threads[1].is_outdated);
    assert_eq!(threads[1].line, Some(18));

    let anchor = LineAnchor::range("src/lib.rs", DiffSide::New, 7, 8).unwrap();
    let draft = DraftComment::new(
        anchor,
        "REST fallback suggestion.",
        Some("let total = 0;".to_owned()),
    );
    let created = client
        .create_thread(&remote(), 7, &draft, None)
        .await
        .unwrap();
    assert_eq!(created.id, "comment:991");
    assert_eq!(
        created.comments[0].suggestion.as_deref(),
        Some("let total = 0;")
    );

    let reply = client
        .reply_to_thread(&remote(), 7, "comment:991", "Thanks!")
        .await
        .unwrap();
    assert_eq!(reply.thread_id.as_deref(), Some("comment:991"));

    // Resolving threads requires GraphQL.
    let err = client
        .resolve_thread(&remote(), 7, "comment:991", true)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("GraphQL"));
}

/// Contract: rate-limit errors from GraphQL are surfaced without leaked credentials.
#[tokio::test]
async fn contract_graphql_rate_limit_error_is_scrubbed() {
    let server = MockServer::start().await;
    mount_graphql(&server, "query ReviewThreads", "graphql_rate_limited.json").await;
    let client = client_for(&server);
    let err = client.review_threads(&remote(), 7).await.unwrap_err();
    assert!(err.to_string().contains("RATE_LIMITED"));
    assert!(!err.to_string().contains(ALICE_TOKEN));
    assert_eq!(client.http().consecutive_rate_limits(), 0);
}

/// Contract #47: approve, comment and request changes with summary via REST.
#[tokio::test]
async fn contract_rest_submit_decisions() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widget/pulls/7/reviews"))
        .and(header("authorization", auth_header()))
        .respond_with(fixture("created_review_rest.json"))
        .mount(&server)
        .await;
    let client = client_for(&server);

    for (event, _expected) in [
        (ReviewEvent::Approve, "APPROVE"),
        (ReviewEvent::Comment, "COMMENT"),
        (ReviewEvent::RequestChanges, "REQUEST_CHANGES"),
    ] {
        let submitted = client
            .submit_review(&remote(), 7, event, Some("Summary text"))
            .await
            .unwrap();
        assert_eq!(submitted.via, ReviewTransport::Rest);
        assert_eq!(submitted.event, event);
        assert_eq!(submitted.id, "555");
    }

    let err = client
        .submit_review(&remote(), 7, ReviewEvent::RequestChanges, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("non-empty summary"));

    let requests = server.received_requests().await.unwrap();
    let bodies: Vec<String> = requests
        .iter()
        .take(3)
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect();
    assert!(bodies.iter().any(|b| b.contains("\"event\":\"APPROVE\"")));
    assert!(bodies.iter().any(|b| b.contains("\"event\":\"COMMENT\"")));
    assert!(
        bodies
            .iter()
            .any(|b| b.contains("\"event\":\"REQUEST_CHANGES\""))
    );
}

/// Contract: mutations invalidate cached PR reads so the next GET hits the network.
#[tokio::test]
async fn contract_mutations_invalidate_cache() {
    let server = MockServer::start().await;
    mount_conditional(
        &server,
        "/repos/acme/widget/pulls/7/comments",
        "pull_comments_rest.json",
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widget/pulls/7/reviews"))
        .respond_with(fixture("created_review_rest.json"))
        .mount(&server)
        .await;
    let client = client_for(&server);

    let _ = client.review_threads_rest(&remote(), 7).await.unwrap();
    let _ = client.review_threads_rest(&remote(), 7).await.unwrap();
    assert!(client.http().cache_stats().not_modified >= 1);

    client
        .submit_review(&remote(), 7, ReviewEvent::Approve, Some("ok"))
        .await
        .unwrap();

    let _ = client.review_threads_rest(&remote(), 7).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    let comment_gets: Vec<&wiremock::Request> = requests
        .iter()
        .filter(|r| r.method == "GET" && r.url.path() == "/repos/acme/widget/pulls/7/comments")
        .collect();
    assert_eq!(comment_gets.len(), 3);
    assert!(comment_gets[0].headers.get("if-none-match").is_none());
    assert!(comment_gets[1].headers.get("if-none-match").is_some());
    assert!(comment_gets[2].headers.get("if-none-match").is_none());
}

/// E2E #45 + #47: account resolution -> threads -> outdated after push -> persisted draft
/// across restarts -> batched submission, with no token persisted anywhere.
#[tokio::test]
async fn e2e_review_threads_draft_persistence_and_submission() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("query ReviewThreads"))
        .respond_with(fixture("threads_graphql.json"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    mount_graphql(
        &server,
        "query ReviewThreads",
        "threads_graphql_outdated.json",
    )
    .await;
    mount_graphql(&server, "query PullRequestNode", "pr_node.json").await;
    mount_graphql(&server, "mutation BeginReview(", "begin_review.json").await;
    mount_graphql(&server, "mutation AddThread(", "add_thread.json").await;
    mount_graphql(&server, "mutation AddReply(", "add_reply.json").await;
    mount_graphql(
        &server,
        "mutation SubmitReview(",
        "submit_review_graphql.json",
    )
    .await;

    let creds = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    let account_store = AccountStore::new(creds.clone());
    account_store
        .add_account(
            AccountId::parse(ACCOUNT).unwrap(),
            SecretToken::new(ALICE_TOKEN),
            AccountSource::Manual,
            true,
        )
        .await
        .unwrap();
    let (_, resolved) = account_store
        .token_for_remote(&remote())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.expose(), ALICE_TOKEN);

    let client = GitHubReviewClient::new(
        GitHubConfig::default().with_api_base(server.uri()),
        ForgeHttpClient::new(fast_config()).unwrap(),
        creds,
        AccountId::parse(ACCOUNT).unwrap(),
    );

    let dir = std::env::temp_dir().join(format!("hallmark-e2e-draft-{}", std::process::id()));
    let store_path = dir.join("drafts.json");
    let _ = fs::remove_file(&store_path);

    let threads = client.review_threads(&remote(), 7).await.unwrap();
    assert_eq!(threads.len(), 2);

    let anchor = LineAnchor::range("src/lib.rs", DiffSide::New, 7, 8).unwrap();
    let draft = DraftReview {
        comments: vec![
            DraftComment::new(
                anchor,
                "Use a range comment.",
                Some("let total = 0;".to_owned()),
            ),
            DraftComment {
                id: "draft:reply:1".to_owned(),
                anchor: LineAnchor::new("src/http/cache.rs", DiffSide::New, 4),
                body: "Fixed in the latest push.".to_owned(),
                suggestion: None,
                thread_id: Some("PRRT_1".to_owned()),
            },
        ],
        ..DraftReview::new(
            "acme/widget",
            7,
            ReviewEvent::RequestChanges,
            Some("Please address the inline notes.".to_owned()),
            Some("head7"),
        )
    };
    let key = draft.key();
    {
        let mut store = DraftStore::open(&store_path).unwrap();
        store.upsert(draft.clone()).unwrap();
        assert_eq!(store.get(&key), Some(&draft));
        assert!(store.get(&key).unwrap().is_stale_after_push("head8"));
        assert!(!store.get(&key).unwrap().is_stale_after_push("head7"));
    }
    // Simulate a restart: drafts reload from disk with the same pending state.
    let on_disk = fs::read_to_string(&store_path).unwrap();
    assert!(!on_disk.contains(ALICE_TOKEN));
    assert!(on_disk.contains("PRRT_1"));
    let mut reopened = DraftStore::open(&store_path).unwrap();
    assert_eq!(reopened.get(&key), Some(&draft));

    let submitted = client.submit_draft(&mut reopened, &key).await.unwrap();
    assert_eq!(submitted.event, ReviewEvent::RequestChanges);
    assert_eq!(submitted.via, ReviewTransport::GraphQL);
    assert!(reopened.get(&key).is_none());

    let outdated = client.outdated_threads(&remote(), 7).await.unwrap();
    assert_eq!(outdated.len(), 1);
    assert_eq!(outdated[0].id, "PRRT_1");
    let _ = fs::remove_dir_all(dir);
}

/// E2E #46: author a suggestion from selected lines, fetch others' suggestions from a
/// review thread, apply them locally and produce a commit-ready patch.
#[tokio::test]
async fn e2e_suggestions_author_apply_and_prepare_commit() {
    let server = MockServer::start().await;
    mount_graphql(&server, "query ReviewThreads", "threads_graphql.json").await;
    let client = client_for(&server);

    let file = "use std::collections::HashMap;\n\nfn cached(key: &str) -> Option<i32> {\n    if let Some(v) = cache.get(key) {\n        return Some(*v);\n    }\n    None\n}\n";
    let authored = author_suggestion_from_content(
        "src/http/cache.rs",
        DiffSide::New,
        file,
        4,
        5,
        "    cache.get(key).copied()",
        Some("Return early"),
    )
    .unwrap();
    assert_eq!(authored.anchor.line, 5);
    assert_eq!(authored.anchor.start_line, Some(4));
    assert_eq!(
        parse_suggestion_block(&authored.markdown),
        Some("    cache.get(key).copied()".to_owned())
    );

    let threads = client.review_threads(&remote(), 7).await.unwrap();
    let comments: Vec<Comment> = threads
        .into_iter()
        .flat_map(|thread| thread.comments)
        .collect();
    let suggestions = Suggestion::from_comments(&comments);
    assert_eq!(suggestions.len(), 1);
    assert_eq!(suggestions[0].start_line, 4);
    assert_eq!(suggestions[0].end_line, 4);

    let applied = apply_suggestion(file, &suggestions[0]).unwrap();
    assert!(applied.contains("return cached;"));
    assert!(applied.ends_with('\n'));
    let patch = suggestion_patch(file, &suggestions[0]).unwrap();
    assert_eq!(patch.after, applied);
    assert!(
        patch
            .unified_diff()
            .contains("-    if let Some(v) = cache.get(key) {")
    );
    assert!(patch.unified_diff().contains("+return cached;"));

    let mut files = BTreeMap::new();
    files.insert("src/http/cache.rs".to_owned(), file.to_owned());
    let updated = apply_suggestions_to_files(&files, &suggestions).unwrap();
    assert_eq!(updated.get("src/http/cache.rs"), Some(&applied));
}

proptest! {
    /// Property: applying a suggestion to arbitrary file content yields exactly the
    /// prefix + replacement + suffix, preserving line endings and trailing newline.
    #[test]
    fn prop_apply_suggestion_yields_expected_file(
        prefix_lines in prop::collection::vec("[a-zA-Z0-9_ ]{0,12}", 0..8),
        target_lines in prop::collection::vec("[a-zA-Z0-9_ ]{1,12}", 1..4),
        suffix_lines in prop::collection::vec("[a-zA-Z0-9_ ]{1,12}", 0..8),
        replacement_lines in prop::collection::vec("[a-zA-Z0-9_ ]{1,12}", 0..5),
        crlf in any::<bool>(),
        trailing_newline in any::<bool>(),
    ) {
        let mut all = prefix_lines.clone();
        all.extend(target_lines.iter().cloned());
        all.extend(suffix_lines.iter().cloned());
        // CRLF is only observable when the generated file actually contains a
        // CRLF line ending (between lines or at the end).
        let ending = if crlf && (trailing_newline || all.len() > 1) {
            "\r\n"
        } else {
            "\n"
        };
        let mut content = all.join(ending);
        if trailing_newline && !all.is_empty() {
            content.push_str(ending);
        }
        let start_line = prefix_lines.len() as u64 + 1;
        let end_line = start_line + target_lines.len() as u64 - 1;
        let replacement = replacement_lines.join("\n");
        let suggestion = Suggestion {
            path: "src/sample.rs".to_owned(),
            start_line,
            end_line,
            replacement: replacement.clone(),
            comment_id: Some("42".to_owned()),
        };
        let actual = apply_suggestion(&content, &suggestion).unwrap();
        let mut expected_lines = prefix_lines.clone();
        expected_lines.extend(replacement_lines);
        expected_lines.extend(suffix_lines.clone());
        let mut expected = expected_lines.join(ending);
        if trailing_newline && !expected_lines.is_empty() {
            expected.push_str(ending);
        }
        prop_assert_eq!(actual, expected);

        // Applying several disjoint suggestions matches the sequential result
        // (the batch applies from bottom to top so line numbers stay stable).
        if !suffix_lines.is_empty() {
            let last_line = end_line + suffix_lines.len() as u64;
            let second = Suggestion {
                start_line: last_line,
                end_line: last_line,
                replacement: "extra".to_owned(),
                ..suggestion.clone()
            };
            let after_second = apply_suggestion(&content, &second).unwrap();
            let sequential = apply_suggestion(&after_second, &suggestion).unwrap();
            let both = apply_suggestions(&content, &[suggestion, second]).unwrap();
            prop_assert_eq!(both, sequential);
        }
    }
}

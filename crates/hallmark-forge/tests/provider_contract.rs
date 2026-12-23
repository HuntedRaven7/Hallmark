//! Shared provider contract suite (issue #57).
//!
//! One parameterized contract is executed against all four `ForgeProvider`
//! implementations — GitHub, GitLab, Forgejo and Gitea — using sanitized
//! recorded fixtures under `tests/fixtures/` replayed through `wiremock`.
//!
//! The suite asserts normalized-model invariants: identity and capability flags,
//! `current_user`, `list_pull_requests`, `pull_request`, `comments`, `post_comment`,
//! `submit_review`, `check_runs`, `check_logs`, error mapping, token hygiene and
//! `ETag` conditional refresh with mutation invalidation. Checks that need a
//! capability a provider does not advertise print a `SKIP ...` reason and verify
//! the corresponding `CoreError::UnsupportedCapability` guard instead.
//!
//! When `HALLMARK_FORGEJO_E2E_*` or `HALLMARK_GITEA_E2E_*` are set, the same
//! live-contract assertions run against the local containers from #58.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hallmark_core::{
    CapabilitySet, CheckStatus, CoreError, DiffSide, ForgeCapabilities, ForgeCapability, ForgeKind,
    ForgeProvider, NewComment, PullRequest, PullRequestFilter, Remote, ReviewEvent, ReviewState,
};
use hallmark_forge::accounts::AccountId;
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use hallmark_forge::forgejo::{ForgejoConfig, ForgejoProvider};
use hallmark_forge::gitea::{GiteaConfig, GiteaProvider};
use hallmark_forge::github::{GitHubConfig, GitHubProvider};
use hallmark_forge::gitlab::{GitLabAuthScheme, GitLabConfig, GitLabProvider};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};
use serde_json::{Value, json};
use wiremock::matchers::{header_exists, method, path, path_regex};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const PR_NUMBER: u64 = 7;
const TOP_LEVEL_BODY: &str = "Contract top-level note";
const INLINE_BODY: &str = "Contract inline note";
const SUGGESTION_BODY: &str = "Contract suggestion note";
const SUGGESTION: &str = "let x = 2;";
const REPLY_BODY: &str = "Contract thread reply";
const REVIEW_BODY: &str = "Contract review body";

const GITHUB_TOKEN: &str = "ghu_contract_example_not_a_secret";
const GITLAB_TOKEN: &str = "glpat-contract-example-not-a-secret";
const FORGEJO_TOKEN: &str = "fjo_contract_example_not_a_secret";
const GITEA_TOKEN: &str = "gitea_contract_example_not_a_secret";

const GITHUB_REVIEW_ID: u64 = 50;
const GITEA_REVIEW_ID: u64 = 70;

/// Everything the shared contract needs from one provider implementation.
struct ContractCase {
    name: &'static str,
    kind: ForgeKind,
    caps: ForgeCapabilities,
    token: &'static str,
    auth_header: &'static str,
    auth_value: String,
    login: &'static str,
    remote: Remote,
    provider: Box<dyn ForgeProvider>,
    http: ForgeHttpClient,
    server: MockServer,
    inline_path: &'static str,
    inline_line: u64,
    thread_id: &'static str,
    log_check_id: &'static str,
    log_marker: &'static str,
}

fn fixture_bytes(family: &str, name: &str) -> Vec<u8> {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(family)
        .join(name);
    fs::read(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()))
}

fn fixture(family: &str, name: &str) -> ResponseTemplate {
    let bytes = fixture_bytes(family, name);
    let mime = if name.ends_with(".diff") || name.ends_with(".txt") {
        "text/plain"
    } else {
        "application/json"
    };
    ResponseTemplate::new(200)
        .set_body_raw(bytes, mime)
        .insert_header("etag", format!("W/\"contract-{family}-{name}\""))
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

fn credentials(account: &AccountId, token: &str) -> Arc<ForgeCredentials> {
    let store = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    store
        .set_token(account.as_str(), SecretToken::new(token))
        .unwrap();
    store
}

/// Mount a conditional GET: 200 with an `ETag` on first read, 304 with
/// `If-None-Match` on every subsequent read.
async fn mount_conditional(server: &MockServer, route: &str, family: &str, name: &str) {
    let etag = format!("W/\"contract-{family}-{name}\"");
    Mock::given(method("GET"))
        .and(path(route))
        .and(header_exists("if-none-match"))
        .respond_with(ResponseTemplate::new(304).insert_header("etag", etag))
        .with_priority(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(route))
        .respond_with(fixture(family, name))
        .with_priority(2)
        .mount(server)
        .await;
}

async fn mount_error_routes(server: &MockServer) {
    // Error probes use distinctive PR numbers so they never collide with fixtures.
    Mock::given(path_regex(r".*9999.*"))
        .respond_with(ResponseTemplate::new(404).set_body_string("not found"))
        .mount(server)
        .await;
    Mock::given(path_regex(r".*9998.*"))
        .respond_with(ResponseTemplate::new(503).set_body_string("service unavailable"))
        .mount(server)
        .await;
}

fn request_field(req: &Request, key: &str) -> String {
    serde_json::from_slice::<Value>(&req.body)
        .ok()
        .and_then(|v| v.get(key).and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default()
}

async fn github_case() -> ContractCase {
    let server = MockServer::start().await;
    let account = AccountId::new(ForgeKind::GitHub, "github.com", None);
    let creds = credentials(&account, GITHUB_TOKEN);
    let http = fast_client();
    let provider = GitHubProvider::new(
        GitHubConfig::default().with_api_base(server.uri()),
        http.clone(),
        creds,
        account,
    );

    mount_conditional(&server, "/user", "auth", "user_alice.json").await;
    for (route, name) in [
        ("/repos/acme/widget/pulls", "pulls_list.json"),
        ("/repos/acme/widget/pulls/7", "pull_detail_7.json"),
        ("/repos/acme/widget/pulls/7/files", "pull_files_7.json"),
        ("/repos/acme/widget/pulls/7/commits", "pull_commits_7.json"),
        ("/repos/acme/widget/pulls/7/reviews", "pull_reviews_7.json"),
        (
            "/repos/acme/widget/issues/7/timeline",
            "issue_timeline_7.json",
        ),
        (
            "/repos/acme/widget/issues/7/comments",
            "issue_comments_7.json",
        ),
        (
            "/repos/acme/widget/pulls/7/comments",
            "pull_comments_7.json",
        ),
        (
            "/repos/acme/widget/commits/head7/check-runs",
            "check_runs_head7.json",
        ),
        (
            "/repos/acme/widget/commits/head7/status",
            "combined_status_head7.json",
        ),
        ("/repos/acme/widget/actions/jobs/5001/logs", "job_logs.txt"),
    ] {
        mount_conditional(&server, route, "github", name).await;
    }

    // Echo the submitted `body` in a GitHub comment wire payload so the shared
    // contract can assert the normalized `Comment` rather than a canned fixture.
    let gh_comment = |path: Option<&'static str>, line: Option<u64>| {
        move |req: &Request| {
            let body = request_field(req, "body");
            let mut wire = json!({
                "id": 777,
                "user": { "login": "alice", "id": 1 },
                "body": body,
                "created_at": "2026-12-22T11:00:00Z",
                "pull_request_review_id": 302
            });
            if let Some(p) = path {
                wire["path"] = json!(p);
            }
            if let Some(l) = line {
                wire["line"] = json!(l);
                wire["side"] = json!("RIGHT");
            }
            ResponseTemplate::new(201).set_body_json(wire)
        }
    };
    Mock::given(method("POST"))
        .and(path("/repos/acme/widget/issues/7/comments"))
        .respond_with(gh_comment(None, None))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widget/pulls/7/comments"))
        .respond_with(gh_comment(Some("src/http/cache.rs"), Some(4)))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widget/pulls/7/reviews"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": 888,
            "user": { "login": "alice", "id": 1 },
            "state": "APPROVED",
            "body": REVIEW_BODY,
            "submitted_at": "2026-12-22T11:05:00Z"
        })))
        .mount(&server)
        .await;
    mount_error_routes(&server).await;

    ContractCase {
        name: "github",
        kind: ForgeKind::GitHub,
        caps: ForgeCapabilities::github(),
        token: GITHUB_TOKEN,
        auth_header: "authorization",
        auth_value: format!("Bearer {GITHUB_TOKEN}"),
        login: "alice",
        remote: Remote {
            name: "origin".to_owned(),
            url: "https://github.com/acme/widget.git".to_owned(),
            forge: Some(ForgeKind::GitHub),
        },
        provider: Box::new(provider),
        http,
        server,
        inline_path: "src/http/cache.rs",
        inline_line: 4,
        thread_id: "comment:901",
        log_check_id: "5001",
        log_marker: "2 tests failed",
    }
}

async fn gitlab_case() -> ContractCase {
    let server = MockServer::start().await;
    let account = AccountId::new(ForgeKind::GitLab, "gitlab.acme.example.com", None);
    let creds = credentials(&account, GITLAB_TOKEN);
    let http = fast_client();
    let provider = GitLabProvider::new(
        GitLabConfig::default()
            .with_base_url(server.uri())
            .with_auth_scheme(GitLabAuthScheme::PrivateToken),
        http.clone(),
        creds,
        account,
    );
    const P: &str = "/api/v4/projects/acme%2Fwidget";

    mount_conditional(&server, "/api/v4/user", "gitlab", "user.json").await;
    for (route, name) in [
        (&format!("{P}/merge_requests"), "mrs_list.json"),
        (&format!("{P}/merge_requests/7"), "mr_7.json"),
        (&format!("{P}/merge_requests/7/diffs"), "mr_diffs_7.json"),
        (
            &format!("{P}/merge_requests/7/discussions"),
            "discussions_7.json",
        ),
        (&format!("{P}/pipelines/42/jobs"), "jobs_42.json"),
        (&format!("{P}/jobs/500/trace"), "job_trace_500.txt"),
    ] {
        mount_conditional(&server, route, "gitlab", name).await;
    }

    let note = |req: &Request| {
        ResponseTemplate::new(201).set_body_json(json!({
            "id": 900,
            "body": request_field(req, "body"),
            "author": { "id": 11, "username": "alice", "name": "Alice Example" },
            "created_at": "2026-12-21T15:00:00Z",
            "system": false
        }))
    };
    Mock::given(method("POST"))
        .and(path(format!("{P}/merge_requests/7/notes")))
        .respond_with(note)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "{P}/merge_requests/7/discussions/disc-7-1/notes"
        )))
        .respond_with(note)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{P}/merge_requests/7/discussions")))
        .respond_with(|req: &Request| {
            ResponseTemplate::new(201).set_body_json(json!({
                "id": "disc-7-created",
                "individual_note": false,
                "notes": [{
                    "id": 901,
                    "body": request_field(req, "body"),
                    "author": { "id": 11, "username": "alice", "name": "Alice Example" },
                    "created_at": "2026-12-21T15:01:00Z",
                    "position": {
                        "base_sha": "base7",
                        "start_sha": "base7",
                        "head_sha": "head7",
                        "old_path": "src/lib.rs",
                        "new_path": "src/lib.rs",
                        "new_line": 2,
                        "position_type": "text"
                    },
                    "resolvable": true,
                    "resolved": false,
                    "system": false
                }]
            }))
        })
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{P}/merge_requests/7/approve")))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({})))
        .mount(&server)
        .await;
    mount_error_routes(&server).await;

    ContractCase {
        name: "gitlab",
        kind: ForgeKind::GitLab,
        caps: ForgeCapabilities::gitlab(),
        token: GITLAB_TOKEN,
        auth_header: "private-token",
        auth_value: GITLAB_TOKEN.to_owned(),
        login: "alice",
        remote: Remote {
            name: "origin".to_owned(),
            url: "git@gitlab.acme.example.com:acme/widget.git".to_owned(),
            forge: Some(ForgeKind::GitLab),
        },
        provider: Box::new(provider),
        http,
        server,
        inline_path: "src/lib.rs",
        inline_line: 2,
        thread_id: "disc-7-1",
        log_check_id: "500",
        log_marker: "Job succeeded",
    }
}

/// Common fixture mounting for the shared Forgejo / Gitea REST surface.
#[allow(clippy::too_many_arguments)]
async fn gitea_family_case(
    name: &'static str,
    kind: ForgeKind,
    caps: ForgeCapabilities,
    token: &'static str,
    family: &'static str,
    account: AccountId,
    remote: Remote,
    review_id: u64,
) -> ContractCase {
    let server = MockServer::start().await;
    let creds = credentials(&account, token);
    let http = fast_client();
    let provider: Box<dyn ForgeProvider> = match kind {
        ForgeKind::Forgejo => Box::new(ForgejoProvider::new(
            ForgejoConfig::for_host("codeberg.org").with_api_base(server.uri()),
            http.clone(),
            creds,
            account,
        )),
        ForgeKind::Gitea => Box::new(GiteaProvider::new(
            GiteaConfig::gitea_com().with_api_base(server.uri()),
            http.clone(),
            creds,
            account,
        )),
        _ => unreachable!("gitea_family_case is only used for Forgejo and Gitea"),
    };
    const R: &str = "/api/v1/repos/acme/widget";

    mount_conditional(&server, "/api/v1/user", family, "user.json").await;
    let mut routes: Vec<(String, &'static str)> = vec![
        (format!("{R}/pulls"), "pulls_list.json"),
        (format!("{R}/pulls/{PR_NUMBER}"), "pull_7.json"),
        (format!("{R}/pulls/{PR_NUMBER}.diff"), "pull_7.diff"),
        (
            format!("{R}/issues/{PR_NUMBER}/comments"),
            "issue_comments_7.json",
        ),
        (format!("{R}/pulls/{PR_NUMBER}/reviews"), "reviews_7.json"),
        (format!("{R}/statuses/head7"), "statuses_head7.json"),
    ];
    if family == "forgejo" {
        routes.extend([
            (
                format!("{R}/pulls/{PR_NUMBER}/reviews/11/comments"),
                "review_comments_11.json",
            ),
            (
                format!("{R}/pulls/{PR_NUMBER}/reviews/12/comments"),
                "review_comments_12.json",
            ),
        ]);
    } else {
        routes.extend([
            (
                format!("{R}/pulls/{PR_NUMBER}/reviews/31/comments"),
                "review_comments_31.json",
            ),
            (
                format!("{R}/pulls/{PR_NUMBER}/reviews/32/comments"),
                "review_comments_32.json",
            ),
        ]);
    }
    for (route, fixture_name) in routes {
        mount_conditional(&server, &route, family, fixture_name).await;
    }

    Mock::given(method("POST"))
        .and(path(format!("{R}/issues/{PR_NUMBER}/comments")))
        .respond_with(|req: &Request| {
            ResponseTemplate::new(201).set_body_json(json!({
                "id": 900,
                "user": { "id": 11, "login": "alice", "full_name": "Alice Example" },
                "body": request_field(req, "body"),
                "created_at": "2026-12-21T15:00:00Z"
            }))
        })
        .mount(&server)
        .await;

    let last_inline: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let inline_writer = Arc::clone(&last_inline);
    Mock::given(method("POST"))
        .and(path(format!("{R}/pulls/{PR_NUMBER}/reviews")))
        .respond_with(move |req: &Request| {
            let payload = serde_json::from_slice::<Value>(&req.body).unwrap_or_default();
            if let Some(first) = payload
                .get("comments")
                .and_then(Value::as_array)
                .and_then(|list| list.first())
            {
                *inline_writer.lock().unwrap_or_else(|e| e.into_inner()) = Some(first.clone());
            }
            let event = payload
                .get("event")
                .and_then(Value::as_str)
                .unwrap_or("COMMENT");
            ResponseTemplate::new(201).set_body_json(json!({
                "id": review_id,
                "user": { "id": 11, "login": "alice", "full_name": "Alice Example" },
                "body": payload.get("body").and_then(Value::as_str).unwrap_or_default(),
                "state": event,
                "submitted_at": "2026-12-21T15:05:00Z"
            }))
        })
        .mount(&server)
        .await;
    let inline_reader = Arc::clone(&last_inline);
    Mock::given(method("GET"))
        .and(path(format!(
            "{R}/pulls/{PR_NUMBER}/reviews/{review_id}/comments"
        )))
        .respond_with(move |_req: &Request| {
            let note = inline_reader
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .unwrap_or_else(|| {
                    json!({ "path": "src/lib.rs", "body": "",
                    "new_line_num": 2, "old_line_num": 0 })
                });
            ResponseTemplate::new(200).set_body_json(json!([{
                "id": 901,
                "user": { "id": 11, "login": "alice", "full_name": "Alice Example" },
                "body": note.get("body").and_then(Value::as_str).unwrap_or_default(),
                "created_at": "2026-12-21T15:10:00Z",
                "path": note.get("path").and_then(Value::as_str).unwrap_or_default(),
                "line_num": note.get("new_line_num").cloned().unwrap_or(Value::Null),
                "old_line_num": note.get("old_line_num").cloned().unwrap_or(Value::Null),
                "pull_request_review_id": review_id
            }]))
        })
        .mount(&server)
        .await;
    mount_error_routes(&server).await;

    ContractCase {
        name,
        kind,
        caps,
        token,
        auth_header: "authorization",
        auth_value: format!("token {token}"),
        login: "alice",
        remote,
        provider,
        http,
        server,
        inline_path: "src/lib.rs",
        inline_line: 2,
        thread_id: "50",
        log_check_id: if kind == ForgeKind::Forgejo {
            "501"
        } else {
            "701"
        },
        log_marker: "",
    }
}

async fn forgejo_case() -> ContractCase {
    gitea_family_case(
        "forgejo",
        ForgeKind::Forgejo,
        ForgeCapabilities::forgejo(),
        FORGEJO_TOKEN,
        "forgejo",
        AccountId::new(ForgeKind::Forgejo, "codeberg.org", None),
        Remote {
            name: "origin".to_owned(),
            url: "git@codeberg.org:acme/widget.git".to_owned(),
            forge: Some(ForgeKind::Forgejo),
        },
        GITHUB_REVIEW_ID,
    )
    .await
}

async fn gitea_case() -> ContractCase {
    gitea_family_case(
        "gitea",
        ForgeKind::Gitea,
        ForgeCapabilities::gitea(),
        GITEA_TOKEN,
        "gitea",
        AccountId::new(ForgeKind::Gitea, "gitea.com", None),
        Remote {
            name: "origin".to_owned(),
            url: "https://gitea.com/acme/widget.git".to_owned(),
            forge: Some(ForgeKind::Gitea),
        },
        GITEA_REVIEW_ID,
    )
    .await
}

fn skip(label: &str, check: &str, cap: ForgeCapability) {
    println!("SKIP {check} for {label}: lacks capability {cap}");
}

fn assert_pr_invariants(label: &str, token: &str, pr: &PullRequest, full: bool) {
    assert!(pr.number > 0, "{label}: PR number");
    assert!(!pr.title.is_empty(), "{label}: PR title");
    assert!(!pr.author.name.is_empty(), "{label}: PR author");
    assert!(
        !pr.source_branch.is_empty() && !pr.target_branch.is_empty(),
        "{label}: PR branches"
    );
    assert!(
        !pr.base_commit.0.is_empty() && !pr.head_commit.0.is_empty(),
        "{label}: PR commits"
    );
    assert!(!pr.url.is_empty(), "{label}: PR url");
    assert_ne!(pr.state, ReviewState::None, "{label}: PR state");
    if !token.is_empty() {
        assert!(!pr.url.contains(token), "{label}: PR url hygiene");
    }
    if full {
        pr.diff
            .validate()
            .unwrap_or_else(|e| panic!("{label}: normalized diff invalid: {e}"));
        assert!(!pr.diff.files.is_empty(), "{label}: diff files");
        assert!(pr.diff.stats().additions > 0, "{label}: diff additions");
        for comment in &pr.comments {
            assert!(
                !comment.id.is_empty() && !comment.body.is_empty(),
                "{label}: comment fields"
            );
            if let Some(path) = &comment.path {
                assert!(!path.is_empty(), "{label}: inline comment path");
                assert!(comment.line.is_some(), "{label}: inline comment line");
                assert!(comment.side.is_some(), "{label}: inline comment side");
            }
            if !token.is_empty() {
                assert!(!comment.body.contains(token), "{label}: comment hygiene");
            }
        }
        for check in &pr.checks {
            assert!(
                !check.id.is_empty() && !check.name.is_empty(),
                "{label}: check fields"
            );
            assert!(
                matches!(
                    check.status,
                    CheckStatus::Pending
                        | CheckStatus::Running
                        | CheckStatus::Success
                        | CheckStatus::Failure
                        | CheckStatus::Cancelled
                        | CheckStatus::Skipped
                        | CheckStatus::TimedOut
                ),
                "{label}: check status"
            );
        }
    }
}

/// Capability flags, identity, user endpoint and conditional refresh of `current_user`.
async fn contract_identity_and_user(case: &ContractCase) {
    assert_eq!(case.provider.name(), case.name);
    assert_eq!(case.provider.kind(), case.kind);
    assert_eq!(
        case.provider.capabilities(),
        CapabilitySet::forge(case.caps),
        "{}: capability profile",
        case.name
    );
    for cap in ForgeCapability::all() {
        assert_eq!(
            case.provider.supports(&[*cap]),
            case.caps.get(*cap),
            "{}: supports({cap})",
            case.name
        );
    }
    assert!(
        case.caps.get(ForgeCapability::PullRequests)
            ^ case.caps.get(ForgeCapability::MergeRequests),
        "{}: exactly one PR/MR capability",
        case.name
    );
    for required in [
        ForgeCapability::InlineComments,
        ForgeCapability::CiStatus,
        ForgeCapability::Approvals,
    ] {
        assert!(
            case.provider.supports(&[required]),
            "{}: {required}",
            case.name
        );
    }
    println!(
        "CONTRACT {}: enabled capabilities = {:?}",
        case.name,
        case.caps.enabled()
    );

    let before = case.http.cache_stats().not_modified;
    assert_eq!(case.provider.current_user().await.unwrap(), case.login);
    assert_eq!(case.provider.current_user().await.unwrap(), case.login);
    assert!(
        case.http.cache_stats().not_modified > before,
        "{}: current_user conditional refresh",
        case.name
    );
    assert!(
        !format!("{:?}", case.provider).contains(case.token),
        "{}: provider Debug leaks token",
        case.name
    );
    assert!(
        !format!("{:?}", case.http).contains(case.token),
        "{}: http Debug leaks token",
        case.name
    );
}

/// List filtering, PR detail, comments, checks, logs and ETag refresh.
async fn contract_reads(case: &ContractCase) -> PullRequest {
    let all = case
        .provider
        .list_pull_requests(&case.remote, PullRequestFilter::default())
        .await
        .unwrap_or_else(|e| panic!("{}: list_pull_requests: {e}", case.name));
    assert!(!all.is_empty(), "{}: list_pull_requests empty", case.name);
    for pr in &all {
        assert_pr_invariants(case.name, case.token, pr, false);
    }
    assert!(
        all.iter().any(|pr| pr.number == PR_NUMBER),
        "{}: expected PR {PR_NUMBER} in list",
        case.name
    );

    let assigned = case
        .provider
        .list_pull_requests(
            &case.remote,
            PullRequestFilter {
                assigned_to: Some(case.login.to_owned()),
                ..PullRequestFilter::default()
            },
        )
        .await
        .unwrap();
    assert!(
        assigned.iter().any(|pr| pr.number == PR_NUMBER),
        "{}: assigned_to filter",
        case.name
    );
    let none = case
        .provider
        .list_pull_requests(
            &case.remote,
            PullRequestFilter {
                author: Some("no-such-author".to_owned()),
                ..PullRequestFilter::default()
            },
        )
        .await
        .unwrap();
    assert!(none.is_empty(), "{}: unknown author filter", case.name);
    let limited = case
        .provider
        .list_pull_requests(
            &case.remote,
            PullRequestFilter {
                limit: Some(1),
                ..PullRequestFilter::default()
            },
        )
        .await
        .unwrap();
    assert!(limited.len() <= 1, "{}: limit filter", case.name);
    let open = case
        .provider
        .list_pull_requests(
            &case.remote,
            PullRequestFilter {
                state: Some(ReviewState::Open),
                ..PullRequestFilter::default()
            },
        )
        .await
        .unwrap();
    assert!(
        open.iter().all(|pr| pr.state == ReviewState::Open),
        "{}: state filter",
        case.name
    );

    let pr = case
        .provider
        .pull_request(&case.remote, PR_NUMBER)
        .await
        .unwrap_or_else(|e| panic!("{}: pull_request: {e}", case.name));
    assert_eq!(pr.number, PR_NUMBER);
    assert_pr_invariants(case.name, case.token, &pr, true);
    assert!(!pr.comments.is_empty(), "{}: PR comments", case.name);
    assert!(!pr.checks.is_empty(), "{}: PR checks", case.name);

    if case.caps.get(ForgeCapability::InlineComments) {
        let comments = case
            .provider
            .comments(&case.remote, PR_NUMBER)
            .await
            .unwrap();
        assert_eq!(
            comments, pr.comments,
            "{}: comments == pr.comments",
            case.name
        );
    } else {
        skip(case.name, "comments", ForgeCapability::InlineComments);
        assert!(matches!(
            case.provider.comments(&case.remote, PR_NUMBER).await,
            Err(CoreError::UnsupportedCapability { .. })
        ));
    }

    if case.caps.get(ForgeCapability::CiStatus) {
        let runs = case
            .provider
            .check_runs(&case.remote, PR_NUMBER)
            .await
            .unwrap();
        assert_eq!(runs, pr.checks, "{}: check_runs == pr.checks", case.name);
    } else {
        skip(case.name, "check_runs", ForgeCapability::CiStatus);
        assert!(matches!(
            case.provider.check_runs(&case.remote, PR_NUMBER).await,
            Err(CoreError::UnsupportedCapability { .. })
        ));
    }

    if case.caps.get(ForgeCapability::CiLogs) {
        let log = case
            .provider
            .check_logs(&case.remote, PR_NUMBER, case.log_check_id)
            .await
            .unwrap_or_else(|e| panic!("{}: check_logs: {e}", case.name));
        assert!(log.contains(case.log_marker), "{}: log marker", case.name);
        assert!(!log.contains(case.token), "{}: log hygiene", case.name);
    } else {
        skip(case.name, "check_logs", ForgeCapability::CiLogs);
        assert!(matches!(
            case.provider
                .check_logs(&case.remote, PR_NUMBER, case.log_check_id)
                .await,
            Err(CoreError::UnsupportedCapability { .. })
        ));
    }

    // Conditional ETag refresh: the second read sends If-None-Match, receives 304
    // and returns an identical normalized PR without re-downloading bodies.
    let before = case.http.cache_stats().not_modified;
    let requests_before = case.server.received_requests().await.unwrap().len();
    let refreshed = case
        .provider
        .pull_request(&case.remote, PR_NUMBER)
        .await
        .unwrap();
    assert_eq!(refreshed, pr, "{}: conditional refresh equality", case.name);
    assert!(
        case.http.cache_stats().not_modified > before,
        "{}: conditional refresh produced 304 responses",
        case.name
    );
    assert!(
        case.server.received_requests().await.unwrap().len() > requests_before,
        "{}: conditional refresh still sent requests",
        case.name
    );
    pr
}

/// Comment posting, review decisions and capability guards for mutations.
async fn contract_mutations(case: &ContractCase) {
    if !case.caps.get(ForgeCapability::InlineComments) {
        skip(case.name, "post_comment", ForgeCapability::InlineComments);
        assert!(matches!(
            case.provider
                .post_comment(
                    &case.remote,
                    PR_NUMBER,
                    &NewComment {
                        body: TOP_LEVEL_BODY.to_owned(),
                        path: None,
                        line: None,
                        side: None,
                        thread_id: None,
                        suggestion: None,
                    }
                )
                .await,
            Err(CoreError::UnsupportedCapability { .. })
        ));
    }

    let entries_before = case.http.cache_stats().entries;
    let top = case
        .provider
        .post_comment(
            &case.remote,
            PR_NUMBER,
            &NewComment {
                body: TOP_LEVEL_BODY.to_owned(),
                path: None,
                line: None,
                side: None,
                thread_id: None,
                suggestion: None,
            },
        )
        .await
        .unwrap_or_else(|e| panic!("{}: post_comment (top-level): {e}", case.name));
    assert!(!top.id.is_empty(), "{}: created comment id", case.name);
    assert!(
        !top.author.name.is_empty(),
        "{}: created comment author",
        case.name
    );
    assert!(
        top.body.contains(TOP_LEVEL_BODY),
        "{}: created comment body",
        case.name
    );
    assert!(top.path.is_none(), "{}: top-level comment path", case.name);
    assert!(
        top.suggestion.is_none(),
        "{}: top-level suggestion",
        case.name
    );
    assert!(
        case.http.cache_stats().entries < entries_before,
        "{}: mutation invalidated PR cache",
        case.name
    );

    if case.caps.get(ForgeCapability::InlineComments) {
        let inline = case
            .provider
            .post_comment(
                &case.remote,
                PR_NUMBER,
                &NewComment {
                    body: INLINE_BODY.to_owned(),
                    path: Some(case.inline_path.to_owned()),
                    line: Some(case.inline_line),
                    side: Some(DiffSide::New),
                    thread_id: None,
                    suggestion: None,
                },
            )
            .await
            .unwrap_or_else(|e| panic!("{}: post_comment (inline): {e}", case.name));
        assert_eq!(inline.path.as_deref(), Some(case.inline_path));
        assert_eq!(inline.line, Some(case.inline_line));
        assert_eq!(inline.side, Some(DiffSide::New));
        assert!(inline.body.contains(INLINE_BODY));
    }

    if case.caps.get(ForgeCapability::SuggestedChanges) {
        let suggested = case
            .provider
            .post_comment(
                &case.remote,
                PR_NUMBER,
                &NewComment {
                    body: SUGGESTION_BODY.to_owned(),
                    path: Some(case.inline_path.to_owned()),
                    line: Some(case.inline_line),
                    side: Some(DiffSide::New),
                    thread_id: None,
                    suggestion: Some(SUGGESTION.to_owned()),
                },
            )
            .await
            .unwrap_or_else(|e| panic!("{}: post_comment (suggestion): {e}", case.name));
        assert!(
            suggested.suggestion.as_deref() == Some(SUGGESTION),
            "{}: suggestion preserved",
            case.name
        );
    } else {
        skip(
            case.name,
            "post_comment(suggestion)",
            ForgeCapability::SuggestedChanges,
        );
        let err = case
            .provider
            .post_comment(
                &case.remote,
                PR_NUMBER,
                &NewComment {
                    body: SUGGESTION_BODY.to_owned(),
                    path: None,
                    line: None,
                    side: None,
                    thread_id: None,
                    suggestion: Some(SUGGESTION.to_owned()),
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, CoreError::UnsupportedCapability { .. }),
            "{}: suggestion guard: {err}",
            case.name
        );
    }

    if case.caps.get(ForgeCapability::ReviewThreads) {
        let reply = case
            .provider
            .post_comment(
                &case.remote,
                PR_NUMBER,
                &NewComment {
                    body: REPLY_BODY.to_owned(),
                    path: Some(case.inline_path.to_owned()),
                    line: Some(case.inline_line),
                    side: Some(DiffSide::New),
                    thread_id: Some(case.thread_id.to_owned()),
                    suggestion: None,
                },
            )
            .await
            .unwrap_or_else(|e| panic!("{}: post_comment (thread reply): {e}", case.name));
        assert!(reply.body.contains(REPLY_BODY));
    } else {
        skip(
            case.name,
            "post_comment(thread reply)",
            ForgeCapability::ReviewThreads,
        );
        let err = case
            .provider
            .post_comment(
                &case.remote,
                PR_NUMBER,
                &NewComment {
                    body: REPLY_BODY.to_owned(),
                    path: None,
                    line: None,
                    side: None,
                    thread_id: Some(case.thread_id.to_owned()),
                    suggestion: None,
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, CoreError::UnsupportedCapability { .. }),
            "{}: thread reply guard: {err}",
            case.name
        );
    }

    case.provider
        .submit_review(
            &case.remote,
            PR_NUMBER,
            ReviewEvent::Comment,
            Some(REVIEW_BODY),
        )
        .await
        .unwrap_or_else(|e| panic!("{}: submit_review(Comment): {e}", case.name));

    if case.caps.get(ForgeCapability::Approvals) {
        case.provider
            .submit_review(
                &case.remote,
                PR_NUMBER,
                ReviewEvent::Approve,
                Some(REVIEW_BODY),
            )
            .await
            .unwrap_or_else(|e| panic!("{}: submit_review(Approve): {e}", case.name));
    } else {
        skip(
            case.name,
            "submit_review(Approve)",
            ForgeCapability::Approvals,
        );
        assert!(matches!(
            case.provider
                .submit_review(&case.remote, PR_NUMBER, ReviewEvent::Approve, None)
                .await,
            Err(CoreError::UnsupportedCapability { .. })
        ));
    }

    if case.caps.get(ForgeCapability::RequestChanges) {
        case.provider
            .submit_review(
                &case.remote,
                PR_NUMBER,
                ReviewEvent::RequestChanges,
                Some(REVIEW_BODY),
            )
            .await
            .unwrap_or_else(|e| panic!("{}: submit_review(RequestChanges): {e}", case.name));
    } else {
        skip(
            case.name,
            "submit_review(RequestChanges)",
            ForgeCapability::RequestChanges,
        );
        assert!(matches!(
            case.provider
                .submit_review(&case.remote, PR_NUMBER, ReviewEvent::RequestChanges, None)
                .await,
            Err(CoreError::UnsupportedCapability { .. })
        ));
    }
}

/// Error mapping and token hygiene across every recorded HTTP request.
async fn contract_errors_and_hygiene(case: &ContractCase) {
    let not_found = case
        .provider
        .pull_request(&case.remote, 9999)
        .await
        .unwrap_err();
    assert!(
        matches!(not_found, CoreError::NotFound { .. }),
        "{}: 404 should map to NotFound, got {not_found}",
        case.name
    );
    assert!(
        !not_found.to_string().contains(case.token),
        "{}: 404 error leaked token",
        case.name
    );

    let unavailable = case
        .provider
        .pull_request(&case.remote, 9998)
        .await
        .unwrap_err();
    assert!(
        matches!(unavailable, CoreError::Backend(_)),
        "{}: 503 should map to Backend, got {unavailable}",
        case.name
    );
    assert!(
        !unavailable.to_string().contains(case.token),
        "{}: 503 error leaked token",
        case.name
    );

    let bad_remote = Remote {
        name: "origin".to_owned(),
        url: "not-a-remote-url".to_owned(),
        forge: Some(case.kind),
    };
    let bad = case
        .provider
        .list_pull_requests(&bad_remote, PullRequestFilter::default())
        .await
        .unwrap_err();
    assert!(
        matches!(bad, CoreError::Backend(_)),
        "{}: invalid remote should map to Backend, got {bad}",
        case.name
    );

    let requests = case.server.received_requests().await.unwrap();
    assert!(!requests.is_empty(), "{}: no recorded requests", case.name);
    for req in &requests {
        let url = req.url.to_string();
        assert!(
            !url.contains(case.token),
            "{}: token in URL: {url}",
            case.name
        );
        let body = String::from_utf8_lossy(&req.body);
        assert!(
            !body.contains(case.token),
            "{}: token in request body",
            case.name
        );
        assert_eq!(
            req.headers
                .get(case.auth_header)
                .and_then(|v| v.to_str().ok()),
            Some(case.auth_value.as_str()),
            "{}: auth header on {}",
            case.name,
            req.url.path()
        );
    }
}

/// The single shared contract run for one provider implementation.
async fn verify_contract(case: &ContractCase) {
    println!("=== provider contract: {} ===", case.name);
    contract_identity_and_user(case).await;
    contract_reads(case).await;
    contract_mutations(case).await;
    contract_errors_and_hygiene(case).await;
    println!("=== provider contract passed: {} ===", case.name);
}

#[tokio::test]
async fn contract_github() {
    verify_contract(&github_case().await).await;
}

#[tokio::test]
async fn contract_gitlab() {
    verify_contract(&gitlab_case().await).await;
}

#[tokio::test]
async fn contract_forgejo() {
    verify_contract(&forgejo_case().await).await;
}

#[tokio::test]
async fn contract_gitea() {
    verify_contract(&gitea_case().await).await;
}

// ---------------------------------------------------------------------------
// Live-container modes (#57 + #58)
// ---------------------------------------------------------------------------

/// Read the optional live-instance configuration for `HALLMARK_<PREFIX>_E2E_*`.
fn live_env(prefix: &str, label: &str) -> Option<(String, String, Remote, u64)> {
    let get = |suffix: &str| std::env::var(format!("HALLMARK_{prefix}_E2E_{suffix}")).ok();
    let (Some(base_url), Some(token), Some(remote_url), Some(pr)) =
        (get("URL"), get("TOKEN"), get("REMOTE"), get("PR"))
    else {
        println!(
            "SKIP live {label} contract: HALLMARK_{prefix}_E2E_URL/TOKEN/REMOTE/PR not set \
             (run scripts/forge-containers.sh up to launch local containers)"
        );
        return None;
    };
    let number = pr
        .parse()
        .unwrap_or_else(|e| panic!("HALLMARK_{prefix}_E2E_PR must be numeric: {e}"));
    let kind = if prefix == "FORGEJO" {
        ForgeKind::Forgejo
    } else {
        ForgeKind::Gitea
    };
    Some((
        base_url,
        token,
        Remote {
            name: "origin".to_owned(),
            url: remote_url,
            forge: Some(kind),
        },
        number,
    ))
}

fn host_of(base_url: &str) -> String {
    base_url
        .trim()
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .split('/')
        .next()
        .unwrap_or("localhost")
        .to_owned()
}

/// Shared normalized-model contract executed against a live Forgejo/Gitea instance.
async fn verify_live_forge_family(
    label: &str,
    provider: &dyn ForgeProvider,
    http: &ForgeHttpClient,
    remote: &Remote,
    pr_number: u64,
    token: &str,
) {
    println!("=== live contract: {label} ===");
    let expected_caps = if remote.forge == Some(ForgeKind::Forgejo) {
        ForgeCapabilities::forgejo()
    } else {
        ForgeCapabilities::gitea()
    };
    assert_eq!(
        provider.capabilities(),
        CapabilitySet::forge(expected_caps),
        "{label}: capability profile"
    );
    let user = provider.current_user().await.unwrap();
    assert!(!user.is_empty(), "{label}: current_user");

    let listed = provider
        .list_pull_requests(remote, PullRequestFilter::default())
        .await
        .unwrap();
    assert!(
        listed.iter().any(|pr| pr.number == pr_number),
        "{label}: seeded PR {pr_number} missing from list"
    );
    for pr in &listed {
        assert_pr_invariants(label, token, pr, false);
    }

    let pr = provider.pull_request(remote, pr_number).await.unwrap();
    assert_eq!(pr.number, pr_number, "{label}: PR number");
    assert_pr_invariants(label, token, &pr, true);
    assert!(!pr.comments.is_empty(), "{label}: seeded comments missing");
    assert!(!pr.checks.is_empty(), "{label}: seeded checks missing");

    let comments = provider.comments(remote, pr_number).await.unwrap();
    assert_eq!(comments, pr.comments, "{label}: comments == pr.comments");
    let checks = provider.check_runs(remote, pr_number).await.unwrap();
    assert_eq!(checks, pr.checks, "{label}: check_runs == pr.checks");

    let before = http.cache_stats().not_modified;
    let refreshed = provider.pull_request(remote, pr_number).await.unwrap();
    assert_eq!(refreshed, pr, "{label}: conditional refresh equality");
    if http.cache_stats().not_modified > before {
        println!("LIVE {label}: conditional ETag refresh verified");
    } else {
        println!("SKIP conditional ETag assertion for live {label}: server sent no validator");
    }

    skip(label, "check_logs", ForgeCapability::CiLogs);
    assert!(matches!(
        provider.check_logs(remote, pr_number, "ci/unit").await,
        Err(CoreError::UnsupportedCapability { .. })
    ));

    let created = provider
        .post_comment(
            remote,
            pr_number,
            &NewComment {
                body: "Live contract top-level note".to_owned(),
                path: None,
                line: None,
                side: None,
                thread_id: None,
                suggestion: None,
            },
        )
        .await
        .unwrap();
    assert!(!created.id.is_empty(), "{label}: posted comment id");
    assert!(
        created.body.contains("Live contract top-level note"),
        "{label}: posted comment body"
    );

    provider
        .submit_review(
            remote,
            pr_number,
            ReviewEvent::Approve,
            Some("Contract approval"),
        )
        .await
        .unwrap();
    assert!(
        !format!("{provider:?}").contains(token),
        "{label}: provider Debug leaks token"
    );
    assert!(
        !format!("{http:?}").contains(token),
        "{label}: http Debug leaks token"
    );
    println!("=== live contract passed: {label} ===");
}

#[tokio::test]
async fn live_forgejo_contract() {
    let Some((base_url, token, remote, pr_number)) = live_env("FORGEJO", "Forgejo") else {
        return;
    };
    let kind = ForgeKind::Forgejo;
    let account = AccountId::new(kind, &host_of(&base_url), None);
    let creds = credentials(&account, &token);
    let http = ForgeHttpClient::new(HttpConfig::default()).unwrap();
    let provider = ForgejoProvider::new(
        ForgejoConfig::for_host(&base_url)
            .with_api_base(format!("{}/api/v1", base_url.trim_end_matches('/'))),
        http.clone(),
        creds,
        account,
    );
    verify_live_forge_family("forgejo", &provider, &http, &remote, pr_number, &token).await;
}

#[tokio::test]
async fn live_gitea_contract() {
    let Some((base_url, token, remote, pr_number)) = live_env("GITEA", "Gitea") else {
        return;
    };
    let kind = ForgeKind::Gitea;
    let account = AccountId::new(kind, &host_of(&base_url), None);
    let creds = credentials(&account, &token);
    let http = ForgeHttpClient::new(HttpConfig::default()).unwrap();
    let provider = GiteaProvider::new(
        GiteaConfig::for_host(&base_url)
            .with_api_base(format!("{}/api/v1", base_url.trim_end_matches('/'))),
        http.clone(),
        creds,
        account,
    );
    verify_live_forge_family("gitea", &provider, &http, &remote, pr_number, &token).await;
}

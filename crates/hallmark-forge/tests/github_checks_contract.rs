//! Contract tests for #48 and #49 using recorded GitHub fixtures replayed over wiremock.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hallmark_core::{CheckStatus, Diff, FileDiff, FileStatus, Hunk, LineKind, Remote};
use hallmark_forge::accounts::AccountId;
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use hallmark_forge::github::checks::{
    AnnotationLevel, CheckFetchOptions, CheckRequirement, ChecksClient, LogOptions, LogViewport,
    SearchOptions,
};
use hallmark_forge::github::{GitHubConfig, GitHubProvider};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "ghu_e2e_contract_example_not_a_secret";
const ACCOUNT: &str = "github/github.com/alice";

fn fixture(name: &str) -> Vec<u8> {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/github/checks")
        .join(name);
    fs::read(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()))
}

fn response(name: &str) -> ResponseTemplate {
    let content_type = if name.ends_with(".txt") {
        "text/plain"
    } else {
        "application/json"
    };
    ResponseTemplate::new(200).set_body_raw(fixture(name), content_type)
}

fn credentials() -> Arc<ForgeCredentials> {
    let creds = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    creds.set_token(ACCOUNT, SecretToken::new(TOKEN)).unwrap();
    creds
}

fn client(server: &MockServer) -> ChecksClient {
    let http = ForgeHttpClient::new(HttpConfig {
        retry: RetryPolicy {
            max_retries: 1,
            base_delay: Duration::from_millis(1),
            ..RetryPolicy::default()
        },
        timeout: Duration::from_secs(5),
        ..HttpConfig::default()
    })
    .unwrap();
    let provider = GitHubProvider::new(
        GitHubConfig::default().with_api_base(server.uri()),
        http,
        credentials(),
        AccountId::parse(ACCOUNT).unwrap(),
    );
    provider.checks_client(credentials())
}

fn repo() -> Remote {
    Remote {
        name: "origin".to_owned(),
        url: "https://github.com/acme/widget.git".to_owned(),
        forge: None,
    }
}

async fn mount_all(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/pulls/7"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                fs::read(
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("tests/fixtures/github/pull_detail_7.json"),
                )
                .unwrap(),
                "application/json",
            ),
        )
        .mount(server)
        .await;
    for (url_path, name) in [
        (
            "/repos/acme/widget/commits/head7/check-runs",
            "check_runs_head.json",
        ),
        (
            "/repos/acme/widget/commits/head7/status",
            "combined_status_head.json",
        ),
        (
            "/repos/acme/widget/branches/main/protection/required_status_checks",
            "required_status_checks.json",
        ),
        (
            "/repos/acme/widget/check-runs/7001/annotations",
            "annotations_7001.json",
        ),
        (
            "/repos/acme/widget/actions/jobs/7001/logs",
            "job_logs_ansi.txt",
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(url_path))
            .respond_with(response(name))
            .mount(server)
            .await;
    }
}

fn pr_diff() -> Diff {
    Diff {
        files: vec![FileDiff {
            path: "src/http/cache.rs".to_owned(),
            status: FileStatus::Modified,
            old_mode: None,
            new_mode: None,
            rename: None,
            binary: None,
            hunks: vec![Hunk::from_parts(
                1,
                1,
                Some("@@ -1,10 +1,10 @@".to_owned()),
                &[
                    (LineKind::Context, "fn get() {"),
                    (LineKind::Added, "    cached()"),
                    (LineKind::Context, "    let mut etag = None;"),
                    (LineKind::Context, "    if let Some(tag) = etag {"),
                    (LineKind::Context, "        return tag;"),
                    (LineKind::Context, "    }"),
                    (LineKind::Context, "    None"),
                    (LineKind::Context, "}"),
                    (LineKind::Context, "    // end of cache lookup"),
                    (LineKind::Context, ""),
                ],
            )],
            mode_change_only: false,
        }],
        truncated: false,
    }
}

#[tokio::test]
async fn checks_report_maps_states_durations_links_and_required_policy() {
    let server = MockServer::start().await;
    mount_all(&server).await;
    let client = client(&server);

    let report = client
        .checks_report(&repo(), 7, CheckFetchOptions::default())
        .await
        .unwrap();
    assert_eq!(report.total, 5);
    assert_eq!(report.passed, 2);
    assert_eq!(report.failed, 2);
    assert_eq!(report.running, 1);
    assert_eq!(report.required, 3);
    assert_eq!(report.optional, 2);
    assert!(!report.required_passed);

    let unit = report
        .checks
        .iter()
        .find(|c| c.check.name == "unit (Linux)")
        .unwrap();
    assert_eq!(unit.check.status, CheckStatus::Failure);
    assert_eq!(unit.requirement, CheckRequirement::Required);
    assert_eq!(unit.duration_secs, Some(150));
    assert_eq!(
        unit.url(),
        Some("https://github.com/acme/widget/actions/runs/7001")
    );
    assert_eq!(unit.annotations.len(), 3);
    assert_eq!(unit.annotations[0].level, AnnotationLevel::Failure);
    assert_eq!(unit.annotations[0].path, "docs/config.md");

    let e2e = report
        .checks
        .iter()
        .find(|c| c.check.name == "e2e (optional)")
        .unwrap();
    assert_eq!(e2e.requirement, CheckRequirement::Optional);
    assert_eq!(e2e.check.status, CheckStatus::Running);
    assert_eq!(e2e.duration_secs, None);

    let security = report
        .checks
        .iter()
        .find(|c| c.check.name == "security/scan")
        .unwrap();
    assert_eq!(security.requirement, CheckRequirement::Required);
    assert_eq!(security.duration_secs, Some(90));

    let by_path = report.failing_annotations_by_path();
    assert_eq!(by_path["src/http/cache.rs"][0].start_line, 4);
    assert_eq!(by_path["docs/config.md"][0].start_line, 2);
    let links = report.diff_links(&pr_diff());
    assert_eq!(
        links.len(),
        2,
        "failure + warning annotations from failing check"
    );
    assert_eq!(links[0].path, "src/http/cache.rs");
    assert_eq!(links[0].line, 4);
    assert_eq!(links[1].line, 9);
    assert_eq!(links[0].check_name, "unit (Linux)");

    assert_eq!(
        client
            .check_annotations(&repo(), "7001")
            .await
            .unwrap()
            .len(),
        3
    );
    assert!(client.check_annotations(&repo(), "status:1").await.is_err());
}

#[tokio::test]
async fn ci_logs_parse_ansi_steps_search_and_redact_secrets() {
    let server = MockServer::start().await;
    mount_all(&server).await;
    let client = client(&server);

    let mut view = client
        .ci_logs(
            &repo(),
            "7001",
            LogOptions {
                extra_secrets: vec!["ghu_e2e_example_not_a_secret".to_owned()],
                collapse_steps: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(view.lines.len(), 9);
    assert_eq!(view.steps.len(), 2);
    assert_eq!(view.steps[0].title, "Run cargo test");
    assert!(view.steps[1].failed);
    assert_eq!(view.lines[1].plain_text(), "test inbox::etag_reuse ... ok");
    assert_eq!(view.lines[1].foreground(), Some(2));
    assert_eq!(view.lines[0].plain_text(), "Run cargo test");

    let serialized = format!("{:?} {}", view, serde_json::to_string(&view).unwrap());
    assert!(!serialized.contains(TOKEN));
    assert!(!serialized.contains("ghu_e2e_example_not_a_secret"));
    assert!(serialized.contains("<redacted>"));

    let hits = view.search("etag_reuse", SearchOptions::default());
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].line, 2);
    assert_eq!(view.search("cache.rs:4", SearchOptions::default()).len(), 1);
    assert!(view.toggle_step(0, true));
    assert_eq!(view.viewport_rows(LogViewport::new(0, 6)).len(), 6);
    assert!(
        view.lines
            .iter()
            .any(|line| { line.level == hallmark_forge::github::checks::LogLevel::Error })
    );
}

#[tokio::test]
async fn missing_branch_protection_marks_all_checks_optional() {
    let server = MockServer::start().await;
    mount_all(&server).await;
    Mock::given(method("GET"))
        .and(path(
            "/repos/acme/widget/branches/main/protection/required_status_checks",
        ))
        .respond_with(ResponseTemplate::new(404))
        .with_priority(1)
        .mount(&server)
        .await;

    let report = client(&server)
        .checks_report(&repo(), 7, CheckFetchOptions::default())
        .await
        .unwrap();
    assert_eq!(report.required, 0);
    assert_eq!(report.optional, 5);
    assert!(report.required_passed);
}

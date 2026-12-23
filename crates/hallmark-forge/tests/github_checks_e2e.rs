//! End-to-end tests for #48/#49: account -> provider -> CI status -> live streamed logs.
//!
//! Runs against a mock GitHub server with synthetic example tokens in an in-memory
//! credential store. No real credentials or network access.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use hallmark_core::{CheckStatus, ForgeProvider, Remote};
use hallmark_forge::accounts::{AccountId, AccountSource, AccountStore, RemoteIdentity};
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use hallmark_forge::github::checks::{
    CheckFetchOptions, LogOptions, LogStreamOptions, SearchOptions,
};
use hallmark_forge::github::{GitHubConfig, GitHubProvider};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "ghu_e2e_stream_example_not_a_secret";
const ACCOUNT: &str = "github/github.com/alice";

fn fixture(name: &str) -> Vec<u8> {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/github/checks")
        .join(name);
    fs::read(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()))
}

fn text_response(name: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(fixture(name), "text/plain")
}

fn json_response(name: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(fixture(name), "application/json")
}

#[tokio::test]
async fn end_to_end_status_and_incremental_log_streaming_with_redaction() {
    let server = MockServer::start().await;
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
        .mount(&server)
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
    ] {
        Mock::given(method("GET"))
            .and(path(url_path))
            .respond_with(json_response(name))
            .mount(&server)
            .await;
    }

    // First poll sees a partial in-progress log; subsequent polls see appended lines.
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/actions/jobs/7001/logs"))
        .respond_with(text_response("job_log_stream_1.txt"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/actions/jobs/7001/logs"))
        .respond_with(text_response("job_log_stream_2.txt"))
        .with_priority(2)
        .mount(&server)
        .await;

    let creds = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    let accounts = AccountStore::new(Arc::clone(&creds));
    let account = AccountId::parse(ACCOUNT).unwrap();
    accounts
        .add_account(
            account.clone(),
            SecretToken::new(TOKEN),
            AccountSource::DeviceFlow,
            true,
        )
        .await
        .unwrap();
    let remote = Remote {
        name: "origin".to_owned(),
        url: "https://github.com/acme/widget.git".to_owned(),
        forge: None,
    };
    accounts
        .select_account_for_repo(
            &RemoteIdentity::from_remote(&remote).unwrap(),
            account.clone(),
        )
        .unwrap();
    let (resolved, token) = accounts.token_for_remote(&remote).await.unwrap().unwrap();
    assert_eq!(resolved.id, account);
    assert_eq!(token.expose(), TOKEN);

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
        Arc::clone(&creds),
        account,
    );
    let client = provider.checks_client(Arc::clone(&creds));

    // CI status next to the diff, including required policy and failing annotations.
    let report = provider
        .pr_checks_report(Arc::clone(&creds), &remote, 7)
        .await
        .unwrap();
    assert_eq!(report.required, 3);
    assert!(!report.required_passed);
    let failing = report.failing_checks();
    assert!(
        failing
            .iter()
            .any(|c| c.check.status == CheckStatus::Failure)
    );
    assert_eq!(report.annotations.len(), 3);

    // Live incremental log stream with ANSI colours, steps, search and token redaction.
    let (tx, rx) = mpsc::channel::<hallmark_forge::github::checks::LogChunk>();
    let mut view = client
        .stream_logs(
            &remote,
            "7001",
            tx.clone(),
            LogStreamOptions {
                poll_interval: Duration::from_millis(1),
                max_polls: 4,
                stop_when_idle: 1,
                extra_secrets: vec!["ghu_e2e_example_not_a_secret".to_owned()],
            },
        )
        .await
        .unwrap();
    drop(tx);
    let chunks: Vec<_> = rx.into_iter().collect();
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[0].lines.len(), 4);
    assert!(!chunks[0].done);
    assert_eq!(chunks[1].lines.len(), 3);
    assert_eq!(chunks[1].lines[0].number, 5);
    assert!(!chunks[1].done);
    assert!(chunks[2].done);
    assert_eq!(view.lines.len(), 7);
    assert_eq!(view.steps.len(), 2);
    assert_eq!(view.steps[0].title, "Run cargo test");
    assert!(view.steps[1].failed);
    assert_eq!(view.lines[1].foreground(), Some(3));
    assert_eq!(
        view.search("2 tests failed", SearchOptions::default())
            .len(),
        1
    );
    assert!(view.toggle_step(0, true));
    assert_eq!(view.visible_rows().len(), 3);

    let serialized = format!("{:?} {}", view, serde_json::to_string(&chunks).unwrap());
    assert!(!serialized.contains(TOKEN));
    assert!(!serialized.contains("ghu_e2e_example_not_a_secret"));
    assert!(serialized.contains("<redacted>"));

    // One-shot fetch with every step initially collapsed.
    let collapsed = client
        .ci_logs(
            &remote,
            "7001",
            LogOptions {
                extra_secrets: Vec::new(),
                collapse_steps: true,
            },
        )
        .await
        .unwrap();
    assert!(collapsed.steps.iter().all(|s| s.collapsed));
    assert_eq!(collapsed.visible_rows().len(), 2);
    assert_eq!(
        client
            .checks_report(&remote, 7, CheckFetchOptions::default())
            .await
            .unwrap()
            .total,
        5
    );
}

#[tokio::test]
async fn streaming_pr_job_logs_stops_when_check_is_terminal() {
    let server = MockServer::start().await;
    let detail = fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/github/pull_detail_7.json"),
    )
    .unwrap();
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/pulls/7"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(detail, "application/json"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/commits/head7/check-runs"))
        .respond_with(json_response("check_runs_head.json"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/commits/head7/status"))
        .respond_with(json_response("combined_status_head.json"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/actions/jobs/7001/logs"))
        .respond_with(text_response("job_logs_ansi.txt"))
        .mount(&server)
        .await;

    let creds = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    creds.set_token(ACCOUNT, SecretToken::new(TOKEN)).unwrap();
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
        Arc::clone(&creds),
        AccountId::parse(ACCOUNT).unwrap(),
    );
    let client = provider.checks_client(creds);
    let remote = Remote {
        name: "origin".to_owned(),
        url: "https://github.com/acme/widget.git".to_owned(),
        forge: None,
    };
    let runs = provider
        .check_runs(&remote, 7)
        .await
        .expect("provider check_runs");
    assert!(
        runs.iter().any(|run| run.id == "7001"),
        "missing check 7001 in {runs:?}"
    );

    let (tx, rx) = mpsc::channel();
    let view = client
        .stream_pr_job_logs(
            &provider,
            &remote,
            7,
            "7001",
            tx.clone(),
            LogStreamOptions {
                poll_interval: Duration::from_millis(1),
                max_polls: 5,
                stop_when_idle: 2,
                extra_secrets: Vec::new(),
            },
        )
        .await
        .unwrap();
    drop(tx);
    let chunks: Vec<_> = rx.into_iter().collect();
    assert_eq!(chunks.len(), 1);
    assert!(chunks[0].done, "terminal check should finish on first poll");
    assert_eq!(view.lines.len(), 9);
    assert!(!view.lines.iter().any(|l| l.plain_text().contains(TOKEN)));
}

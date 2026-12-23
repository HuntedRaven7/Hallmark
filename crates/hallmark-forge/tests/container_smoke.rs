//! Docker-gated E2E smoke tests for the local Forgejo and Gitea containers (issue #58).
//!
//! The containers are launched and seeded by `scripts/forge-containers.sh up`.
//! Tests skip cleanly with a printed reason when Docker / `docker compose` is
//! unavailable, on non-Linux runners by default, or when the live-instance
//! `HALLMARK_*_E2E_*` environment variables are absent.
//!
//! Enable on another OS explicitly with `HALLMARK_FORGE_CONTAINER_E2E=1`.

#![forbid(unsafe_code)]

use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use hallmark_core::{
    CoreError, ForgeCapability, ForgeKind, ForgeProvider, NewComment, PullRequestFilter, Remote,
    ReviewEvent, ReviewState,
};
use hallmark_forge::accounts::AccountId;
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use hallmark_forge::forgejo::{ForgejoConfig, ForgejoProvider};
use hallmark_forge::gitea::{GiteaConfig, GiteaProvider};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};

struct LiveConfig {
    base_url: String,
    token: String,
    user: String,
    remote: Remote,
    pr_number: u64,
}

/// Return a skip reason when this environment cannot run Docker-backed E2E tests.
fn docker_gate() -> Option<&'static str> {
    let override_flag = std::env::var("HALLMARK_FORGE_CONTAINER_E2E").unwrap_or_default();
    if override_flag == "0" {
        return Some("HALLMARK_FORGE_CONTAINER_E2E=0");
    }
    if !cfg!(target_os = "linux") && override_flag != "1" {
        return Some(
            "container E2E runs on Linux CI by default; set HALLMARK_FORGE_CONTAINER_E2E=1 to opt in elsewhere",
        );
    }
    let docker_ok = Command::new("docker")
        .arg("info")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if !docker_ok {
        return Some("Docker daemon is not available");
    }
    let compose_ok = Command::new("docker")
        .args(["compose", "version"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if !compose_ok {
        return Some("docker compose plugin is not available");
    }
    None
}

fn live_env(prefix: &str, label: &str) -> Option<LiveConfig> {
    let get = |suffix: &str| std::env::var(format!("HALLMARK_{prefix}_E2E_{suffix}")).ok();
    let (Some(base_url), Some(token), Some(remote_url), Some(pr)) =
        (get("URL"), get("TOKEN"), get("REMOTE"), get("PR"))
    else {
        println!(
            "SKIP {label} container smoke: HALLMARK_{prefix}_E2E_* not set \
             (run scripts/forge-containers.sh up)"
        );
        return None;
    };
    let pr_number = pr
        .parse()
        .unwrap_or_else(|e| panic!("HALLMARK_{prefix}_E2E_PR must be numeric: {e}"));
    let kind = if prefix == "FORGEJO" {
        ForgeKind::Forgejo
    } else {
        ForgeKind::Gitea
    };
    Some(LiveConfig {
        base_url,
        token,
        user: get("USER").unwrap_or_else(|| "alice".to_owned()),
        remote: Remote {
            name: "origin".to_owned(),
            url: remote_url,
            forge: Some(kind),
        },
        pr_number,
    })
}

fn credentials(config: &LiveConfig, kind: ForgeKind) -> (AccountId, Arc<ForgeCredentials>) {
    let host = config
        .base_url
        .trim()
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .split('/')
        .next()
        .unwrap_or("127.0.0.1");
    let account = AccountId::new(kind, host, None);
    let creds = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    creds
        .set_token(account.as_str(), SecretToken::new(&config.token))
        .unwrap();
    (account, creds)
}

fn http_client() -> ForgeHttpClient {
    ForgeHttpClient::new(HttpConfig {
        retry: RetryPolicy {
            max_retries: 1,
            base_delay: Duration::from_millis(20),
            ..RetryPolicy::default()
        },
        timeout: Duration::from_secs(15),
        ..HttpConfig::default()
    })
    .unwrap()
}

async fn smoke_seeded_instance(
    label: &str,
    provider: &dyn ForgeProvider,
    http: &ForgeHttpClient,
    config: &LiveConfig,
) {
    println!("=== container smoke: {label} ===");
    assert_eq!(provider.kind(), config.remote.forge.unwrap());
    assert_eq!(
        provider.current_user().await.unwrap(),
        config.user,
        "{label}: seeded reviewer login"
    );

    let listed = provider
        .list_pull_requests(&config.remote, PullRequestFilter::default())
        .await
        .unwrap();
    assert!(
        listed
            .iter()
            .any(|pr| pr.number == config.pr_number && pr.state == ReviewState::Open),
        "{label}: seeded open PR #{} missing",
        config.pr_number
    );

    let pr = provider
        .pull_request(&config.remote, config.pr_number)
        .await
        .unwrap();
    pr.diff
        .validate()
        .unwrap_or_else(|e| panic!("{label}: normalized diff invalid: {e}"));
    assert!(!pr.diff.files.is_empty(), "{label}: seeded diff files");
    assert!(!pr.comments.is_empty(), "{label}: seeded PR comment");
    assert!(!pr.checks.is_empty(), "{label}: seeded CI status");
    assert!(
        pr.reviewers
            .iter()
            .any(|r| r.state == ReviewState::Approved),
        "{label}: seeded APPROVED review missing"
    );

    let comments = provider
        .comments(&config.remote, config.pr_number)
        .await
        .unwrap();
    assert_eq!(comments, pr.comments, "{label}: comments == pr.comments");
    let checks = provider
        .check_runs(&config.remote, config.pr_number)
        .await
        .unwrap();
    assert_eq!(checks, pr.checks, "{label}: check_runs == pr.checks");

    let before = http.cache_stats().not_modified;
    let refreshed = provider
        .pull_request(&config.remote, config.pr_number)
        .await
        .unwrap();
    assert_eq!(refreshed, pr, "{label}: conditional refresh equality");
    if http.cache_stats().not_modified > before {
        println!("OK {label}: ETag conditional refresh returned 304");
    } else {
        println!("SKIP {label} ETag assertion: instance did not send a validator");
    }

    if provider.supports(&[ForgeCapability::CiLogs]) {
        println!("SKIP {label} check_logs: not part of Forgejo/Gitea baseline");
    } else {
        println!("SKIP {label} check_logs: lacks capability ci_logs (guard verified)");
        assert!(matches!(
            provider
                .check_logs(&config.remote, config.pr_number, "ci/unit")
                .await,
            Err(CoreError::UnsupportedCapability { .. })
        ));
    }

    let body = "Container smoke review note";
    let created = provider
        .post_comment(
            &config.remote,
            config.pr_number,
            &NewComment {
                body: body.to_owned(),
                path: None,
                line: None,
                side: None,
                thread_id: None,
                suggestion: None,
            },
        )
        .await
        .unwrap();
    assert!(!created.id.is_empty(), "{label}: created comment id");
    assert!(created.body.contains(body), "{label}: created comment body");

    provider
        .submit_review(
            &config.remote,
            config.pr_number,
            ReviewEvent::Approve,
            Some("Container smoke approval"),
        )
        .await
        .unwrap();

    assert!(
        !format!("{provider:?}").contains(&config.token),
        "{label}: provider Debug leaked token"
    );
    assert!(
        !format!("{http:?}").contains(&config.token),
        "{label}: http Debug leaked token"
    );
    println!("=== container smoke passed: {label} ===");
}

#[tokio::test]
async fn forgejo_container_seeded_review_workflow() {
    if let Some(reason) = docker_gate() {
        println!("SKIP Forgejo container smoke: {reason}");
        return;
    }
    let Some(config) = live_env("FORGEJO", "Forgejo") else {
        return;
    };
    let (account, creds) = credentials(&config, ForgeKind::Forgejo);
    let http = http_client();
    let provider = ForgejoProvider::new(
        ForgejoConfig::for_host(&config.base_url)
            .with_api_base(format!("{}/api/v1", config.base_url.trim_end_matches('/'))),
        http.clone(),
        creds,
        account,
    );
    smoke_seeded_instance("forgejo", &provider, &http, &config).await;
}

#[tokio::test]
async fn gitea_container_seeded_review_workflow() {
    if let Some(reason) = docker_gate() {
        println!("SKIP Gitea container smoke: {reason}");
        return;
    }
    let Some(config) = live_env("GITEA", "Gitea") else {
        return;
    };
    let (account, creds) = credentials(&config, ForgeKind::Gitea);
    let http = http_client();
    let provider = GiteaProvider::new(
        GiteaConfig::for_host(&config.base_url)
            .with_api_base(format!("{}/api/v1", config.base_url.trim_end_matches('/'))),
        http.clone(),
        creds,
        account,
    );
    smoke_seeded_instance("gitea", &provider, &http, &config).await;
}

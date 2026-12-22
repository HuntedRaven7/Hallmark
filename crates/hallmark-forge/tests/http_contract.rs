//! Contract tests for the shared HTTP layer using recorded fixtures and a mock HTTP server.
//!
//! Fixtures under `tests/fixtures/http/` are sanitized recordings (no real credentials).
//! Each test replays them through `wiremock` and asserts the wire-level behaviour of
//! [`ForgeHttpClient`]: conditional requests, rate-limit backoff, retries, timeouts and
//! explicit proxy routing.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hallmark_forge::http::{
    BackoffEvent, BackoffReason, CacheMode, FnBackoffObserver, ForgeHttpClient, HttpConfig,
    HttpError, HttpResponse, ProxyConfig, Request, ResponseSource, RetryPolicy,
};
use serde::Deserialize;
use wiremock::matchers::{header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PR_PATH: &str = "/repos/acme/widget/pulls/7";
const EXAMPLE_TOKEN: &str = "example-test-token-not-a-secret";

#[derive(Deserialize)]
struct RecordedFixture {
    status: u16,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    body: Option<serde_json::Value>,
}

fn fixture(name: &str) -> RecordedFixture {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/http")
        .join(name);
    let text = fs::read_to_string(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", file.display()))
}

fn reply(fixture: &RecordedFixture) -> ResponseTemplate {
    let mut template = ResponseTemplate::new(fixture.status);
    for (name, value) in &fixture.headers {
        template = template.insert_header(name.as_str(), value.as_str());
    }
    if let Some(body) = &fixture.body {
        let bytes = serde_json::to_vec(body).expect("encode recorded body");
        template = template.set_body_raw(bytes, "application/json");
    }
    template
}

fn fast_config() -> HttpConfig {
    HttpConfig {
        retry: RetryPolicy {
            max_retries: 2,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(20),
            jitter: 0.25,
            respect_retry_after: true,
        },
        timeout: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(2),
        ..HttpConfig::default()
    }
}

fn recording_observer() -> (
    Arc<dyn hallmark_forge::http::BackoffObserver>,
    Arc<Mutex<Vec<BackoffEvent>>>,
) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let observer: Arc<dyn hallmark_forge::http::BackoffObserver> =
        Arc::new(FnBackoffObserver::new(move |event: &BackoffEvent| {
            sink.lock().unwrap().push(event.clone());
        }));
    (observer, events)
}

#[tokio::test]
async fn etag_conditional_request_reuses_cached_body_on_304() {
    let server = MockServer::start().await;
    let url = format!("{}{PR_PATH}", server.uri());
    let first = fixture("github_pr_v1.json");
    let second = fixture("github_pr_304.json");

    Mock::given(method("GET"))
        .and(path(PR_PATH))
        .respond_with(reply(&first))
        .up_to_n_times(1)
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(PR_PATH))
        .and(header_exists("if-none-match"))
        .respond_with(reply(&second))
        .with_priority(2)
        .expect(1)
        .mount(&server)
        .await;

    let client = ForgeHttpClient::new(fast_config()).unwrap();
    let first_response: HttpResponse<serde_json::Value> = client
        .send(Request::get(&url).bearer_token(EXAMPLE_TOKEN))
        .await
        .unwrap();
    assert_eq!(first_response.status, 200);
    assert_eq!(first_response.source, ResponseSource::Network);
    assert!(!first_response.from_cache());
    assert_eq!(first_response.etag.as_deref(), Some("W/\"pr-7-v1\""));
    assert_eq!(
        first_response.body["title"],
        "Fix conditional request caching"
    );
    let limit = first_response.rate_limit.unwrap();
    assert_eq!(limit.limit, Some(5000));
    assert_eq!(limit.remaining, Some(4999));
    assert_eq!(client.rate_limit().unwrap().remaining, Some(4999));

    let second_response: HttpResponse<serde_json::Value> = client
        .send(Request::get(&url).bearer_token(EXAMPLE_TOKEN))
        .await
        .unwrap();
    assert_eq!(second_response.status, 304);
    assert!(second_response.from_cache());
    assert_eq!(second_response.attempts, 1);
    assert_eq!(second_response.body, first_response.body);
    assert_eq!(second_response.rate_limit.unwrap().remaining, Some(4998));

    let stats = client.cache_stats();
    assert_eq!(stats.conditional_requests, 1);
    assert_eq!(stats.not_modified, 1);
    assert_eq!(stats.entries, 1);

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].headers.get("if-none-match").is_none());
    assert_eq!(
        requests[1].headers.get("if-none-match").unwrap(),
        "W/\"pr-7-v1\""
    );
    assert_eq!(
        requests[1]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap(),
        format!("Bearer {EXAMPLE_TOKEN}")
    );
}

#[tokio::test]
async fn rate_limited_response_emits_user_visible_backoff_and_recovers() {
    let server = MockServer::start().await;
    let url = format!("{}{PR_PATH}", server.uri());
    let limited = fixture("github_rate_limit_429.json");
    let ok = fixture("github_pr_ok.json");

    Mock::given(method("GET"))
        .and(path(PR_PATH))
        .respond_with(reply(&limited))
        .up_to_n_times(1)
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(PR_PATH))
        .respond_with(reply(&ok))
        .with_priority(2)
        .expect(1)
        .mount(&server)
        .await;

    let (observer, events) = recording_observer();
    let client = ForgeHttpClient::with_observer(fast_config(), observer).unwrap();
    let response: HttpResponse<serde_json::Value> = client.send(Request::get(&url)).await.unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.attempts, 2);
    assert!(!client.rate_limit().unwrap().is_exhausted());
    assert_eq!(client.consecutive_rate_limits(), 0);

    let events = events.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].reason, BackoffReason::RateLimited);
    assert_eq!(events[0].delay, Duration::ZERO, "`Retry-After: 0` honoured");
    assert!(events[0].message().contains("rate limit reached"));
    assert_eq!(events[0].rate_limit.as_ref().unwrap().remaining, Some(0));
}

#[tokio::test]
async fn exhausted_rate_limit_retries_return_a_descriptive_error() {
    let server = MockServer::start().await;
    let url = format!("{}{PR_PATH}", server.uri());
    Mock::given(method("GET"))
        .and(path(PR_PATH))
        .respond_with(reply(&fixture("github_rate_limit_429.json")))
        .expect(1)
        .mount(&server)
        .await;

    let config = HttpConfig {
        retry: RetryPolicy {
            max_retries: 0,
            ..fast_config().retry
        },
        ..fast_config()
    };
    let client = ForgeHttpClient::new(config).unwrap();
    let error = client
        .send::<serde_json::Value>(Request::get(&url))
        .await
        .unwrap_err();
    match error {
        HttpError::RateLimited {
            retry_after,
            remaining,
            ..
        } => {
            assert_eq!(retry_after, Duration::ZERO);
            assert_eq!(remaining, Some(0));
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert!(client.rate_limit().unwrap().is_exhausted());
    assert_eq!(client.consecutive_rate_limits(), 1);
}

#[tokio::test]
async fn server_error_retries_with_jittered_backoff() {
    let server = MockServer::start().await;
    let endpoint_path = "/repos/acme/widget/checks";
    let url = format!("{}{endpoint_path}", server.uri());
    let unavailable = fixture("github_server_error_503.json");
    let ok = fixture("github_pr_ok.json");

    Mock::given(method("GET"))
        .and(path(endpoint_path))
        .respond_with(reply(&unavailable))
        .up_to_n_times(1)
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(endpoint_path))
        .respond_with(reply(&ok))
        .with_priority(2)
        .expect(1)
        .mount(&server)
        .await;

    let (observer, events) = recording_observer();
    let client = ForgeHttpClient::with_observer(fast_config(), observer).unwrap();
    let response: HttpResponse<serde_json::Value> = client.send(Request::get(&url)).await.unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.attempts, 2);

    let events = events.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].reason, BackoffReason::ServerError);
    assert!(events[0].delay >= fast_config().retry.base_delay);
    assert!(events[0].message().contains("forge server error"));
}

#[tokio::test]
async fn timeouts_and_errors_never_leak_credentials() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(400)))
        .mount(&server)
        .await;

    let config = HttpConfig {
        timeout: Duration::from_millis(40),
        retry: RetryPolicy {
            max_retries: 0,
            ..RetryPolicy::default()
        },
        ..HttpConfig::default()
    };
    let client = ForgeHttpClient::new(config).unwrap();
    let url = format!(
        "http://alice:s3cr3t@{}/repos?access_token=tok_987654",
        server.address()
    );
    let error = client
        .get::<serde_json::Value>(&url)
        .await
        .expect_err("timeout expected");
    let debug = format!("{error:?}");
    let display = format!("{error}");
    assert!(matches!(error, HttpError::Timeout { .. }));
    assert!(!debug.contains("s3cr3t"), "password leaked in error");
    assert!(!debug.contains("tok_987654"), "query token leaked in error");
    assert!(!display.contains("s3cr3t"));
    assert!(!display.contains("tok_987654"));
}

#[tokio::test]
async fn explicit_proxy_routes_requests_through_configured_proxy() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let proxy_task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = socket.read(&mut buf).await.unwrap();
        let request_line = String::from_utf8_lossy(&buf[..n]).to_string();
        let body = b"{\"proxied\":true}";
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        socket.write_all(body).await.unwrap();
        request_line
    });

    let config = HttpConfig {
        proxy: ProxyConfig::Explicit {
            url: format!("http://{addr}"),
            no_proxy: vec![],
        },
        ..fast_config()
    };
    let client = ForgeHttpClient::new(config).unwrap();
    let result: HttpResponse<serde_json::Value> = client
        .get("http://forge.invalid/api/proxy-check")
        .await
        .unwrap()
        .body;
    assert!(result["proxied"].as_bool().unwrap());

    let request_line = proxy_task.await.unwrap();
    assert!(
        request_line.starts_with("GET http://forge.invalid/api/proxy-check "),
        "expected absolute-form proxy request, got: {request_line}"
    );
}

#[tokio::test]
async fn proxy_config_validation_and_cache_modes() {
    let invalid = HttpConfig {
        proxy: ProxyConfig::Explicit {
            url: "not a proxy url".to_owned(),
            no_proxy: vec![],
        },
        ..fast_config()
    };
    assert!(matches!(
        ForgeHttpClient::new(invalid),
        Err(HttpError::Config(_))
    ));

    let none = HttpConfig {
        proxy: ProxyConfig::None,
        ..fast_config()
    };
    assert!(ForgeHttpClient::new(none).is_ok());
    assert!(
        ForgeHttpClient::new(HttpConfig {
            proxy: ProxyConfig::PerScheme {
                http: Some("http://127.0.0.1:8080".to_owned()),
                https: None,
                no_proxy: vec!["localhost".to_owned()],
            },
            ..fast_config()
        })
        .is_ok()
    );

    let server = MockServer::start().await;
    let endpoint_path = PR_PATH;
    let url = format!("{}{endpoint_path}", server.uri());
    let first = fixture("github_pr_v1.json");
    Mock::given(method("GET"))
        .and(path(endpoint_path))
        .respond_with(reply(&first))
        .expect(3)
        .mount(&server)
        .await;

    let client = ForgeHttpClient::new(fast_config()).unwrap();
    // Different scopes do not share cached entries.
    let _: HttpResponse<serde_json::Value> = client
        .send(Request::get(&url).scope("alice"))
        .await
        .unwrap();
    let _: HttpResponse<serde_json::Value> =
        client.send(Request::get(&url).scope("bob")).await.unwrap();
    // Bypass skips the cache.
    let _: HttpResponse<serde_json::Value> = client
        .send(
            Request::get(&url)
                .scope("alice")
                .cache_mode(CacheMode::Bypass),
        )
        .await
        .unwrap();
    assert_eq!(client.cache_stats().entries, 1);
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

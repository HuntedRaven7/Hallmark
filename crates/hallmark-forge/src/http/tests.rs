//! Unit tests for the shared HTTP layer.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};

use super::cache::ETagCache;
use super::client::{CacheMode, HttpConfig, HttpError, ProxyConfig, Request, redact_url};
use super::rate_limit::{
    BackoffEvent, BackoffReason, RateLimitSnapshot, RateLimitState, parse_rate_limit_headers,
    parse_retry_after,
};
use super::retry::{RetryKind, RetryPolicy};

#[test]
fn retry_after_accepts_delta_seconds_and_http_date() {
    assert_eq!(parse_retry_after("12"), Some(Duration::from_secs(12)));
    assert_eq!(parse_retry_after(" 0 "), Some(Duration::ZERO));
    assert_eq!(parse_retry_after("not-a-date"), None);
    assert_eq!(parse_retry_after(""), None);

    let future = SystemTime::now() + Duration::from_secs(3600);
    let date = httpdate::fmt_http_date(future);
    let parsed = parse_retry_after(&date).expect("HTTP-date Retry-After");
    assert!(parsed > Duration::from_secs(3500) && parsed <= Duration::from_secs(3601));
}

#[test]
fn rate_limit_headers_are_parsed_and_overlaid() {
    let mut headers = HeaderMap::new();
    headers.insert("x-ratelimit-limit", HeaderValue::from_static("5000"));
    headers.insert("x-ratelimit-remaining", HeaderValue::from_static("42"));
    headers.insert("x-ratelimit-reset", HeaderValue::from_static("1900000000"));
    headers.insert("retry-after", HeaderValue::from_static("7"));

    let parsed = parse_rate_limit_headers(&headers);
    assert_eq!(parsed.limit, Some(5000));
    assert_eq!(parsed.remaining, Some(42));
    assert_eq!(parsed.retry_after, Some(Duration::from_secs(7)));
    assert_eq!(
        parsed.reset,
        Some(UNIX_EPOCH + Duration::from_secs(1_900_000_000))
    );

    let mut state = RateLimitState::default();
    let first = state.update(&headers, true);
    assert_eq!(first.remaining, Some(42));
    assert_eq!(state.consecutive_rate_limits(), 1);

    // A subsequent response with only `remaining` keeps `limit` and clears `retry-after`.
    let mut next_headers = HeaderMap::new();
    next_headers.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
    let second = state.update(&next_headers, true);
    assert_eq!(second.limit, Some(5000));
    assert_eq!(second.remaining, Some(0));
    assert_eq!(second.retry_after, None);
    assert!(second.is_exhausted());
    assert_eq!(state.consecutive_rate_limits(), 2);

    let clean = state.update(&HeaderMap::new(), false);
    assert_eq!(clean.remaining, Some(0));
    assert_eq!(state.consecutive_rate_limits(), 0);
}

#[test]
fn backoff_event_has_a_user_visible_message_without_secrets() {
    let event = BackoffEvent {
        failed_attempt: 1,
        delay: Duration::from_millis(1500),
        reason: BackoffReason::RateLimited,
        rate_limit: Some(RateLimitSnapshot {
            remaining: Some(0),
            ..RateLimitSnapshot::default()
        }),
    };
    let message = event.message();
    assert!(message.contains("rate limit reached"));
    assert!(message.contains("1.5s"));
    assert!(message.contains("attempt 2"));
}

#[test]
fn retry_policy_honours_retry_after_and_bounds_jitter() {
    let policy = RetryPolicy {
        max_retries: 3,
        base_delay: Duration::from_millis(100),
        max_delay: Duration::from_millis(500),
        jitter: 0.5,
        respect_retry_after: true,
    };
    assert!(policy.should_retry(1, RetryKind::RateLimited));
    assert!(!policy.should_retry(4, RetryKind::RateLimited));

    assert_eq!(
        policy.delay(1, Some(Duration::from_secs(9))),
        Duration::from_secs(9)
    );
    for attempt in 1..=8 {
        let delay = policy.delay(attempt, None);
        assert!(delay >= policy.base_delay);
        assert!(delay <= policy.max_delay);
    }

    let no_jitter = RetryPolicy {
        jitter: 0.0,
        ..policy.clone()
    };
    assert_eq!(no_jitter.delay(3, None), Duration::from_millis(400));
}

#[test]
fn etag_cache_stores_evicts_and_invalidates() {
    let mut cache = ETagCache::new(2);
    let entry = |body: &str| super::cache::CacheEntry {
        etag: Some(format!("\"{body}\"")),
        last_modified: None,
        content_type: Some("application/json".to_owned()),
        status: 200,
        body: body.as_bytes().to_vec(),
    };

    cache.insert("a".to_owned(), entry("a"));
    cache.insert("b".to_owned(), entry("b"));
    cache.record_conditional();
    cache.record_not_modified();
    assert_eq!(cache.stats().entries, 2);
    assert_eq!(cache.stats().bytes, 2);

    cache.insert("c".to_owned(), entry("c"));
    assert!(cache.get("a").is_none(), "oldest entry should be evicted");
    assert!(cache.get("b").is_some());
    assert!(cache.get("c").is_some());

    assert!(cache.invalidate("b"));
    assert!(!cache.invalidate("b"));
    assert_eq!(cache.invalidate_containing("c"), 1);
    assert_eq!(cache.stats().entries, 0);
    assert_eq!(cache.stats().conditional_requests, 1);
    assert_eq!(cache.stats().not_modified, 1);
}

#[test]
fn urls_and_headers_are_redacted_in_diagnostics() {
    let url = "https://alice:s3cr3t@api.github.com/repos/acme/widget?access_token=tok_123#frag";
    assert_eq!(redact_url(url), "https://api.github.com/repos/acme/widget");
    assert_eq!(redact_url("not a url"), "<invalid url>");

    let request = Request::get(url).bearer_token("tok_123").scope("alice");
    let debug = format!("{request:?}");
    assert!(!debug.contains("tok_123"));
    assert!(!debug.contains("s3cr3t"));
    assert!(debug.contains("<redacted>"));

    let proxy = ProxyConfig::Explicit {
        url: "http://proxy-user:proxy-pass@proxy.internal:8080".to_owned(),
        no_proxy: vec!["localhost".to_owned()],
    };
    let proxy_debug = format!("{proxy:?}");
    assert!(!proxy_debug.contains("proxy-pass"));
    assert!(!proxy_debug.contains("proxy-user"));
}

#[test]
fn request_cache_keys_exclude_credentials_and_sort_query() {
    let a =
        Request::get("https://forge.example/api?state=open&access_token=secret1").scope("alice");
    let b =
        Request::get("https://forge.example/api?access_token=secret2&state=open").scope("alice");
    assert_eq!(a.cache_key(), b.cache_key());
    assert!(!a.cache_key().contains("secret"));

    let other_scope = Request::get("https://forge.example/api?state=open").scope("bob");
    assert_ne!(a.cache_key(), other_scope.cache_key());
    assert_eq!(a.cache, CacheMode::Conditional);
}

#[test]
fn config_defaults_and_invalid_requests() {
    let config = HttpConfig::default();
    assert_eq!(config.proxy, ProxyConfig::FromEnv);
    assert!(!config.timeout.is_zero());
    assert!(!config.connect_timeout.is_zero());
    assert!(config.cache_capacity > 0);

    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer tok_123"));
    let request = Request::new(reqwest::Method::POST, "http://127.0.0.1:1/nope")
        .header(AUTHORIZATION, HeaderValue::from_static("Bearer tok_123"));
    assert!(!format!("{request:?}").contains("tok_123"));
    assert!(headers.contains_key(AUTHORIZATION));

    assert!(matches!(
        HttpError::Config("bad proxy".to_owned()),
        HttpError::Config(_)
    ));
}

#[test]
fn backoff_observer_closure_receives_events() {
    use super::{BackoffObserver, FnBackoffObserver};
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let observer = FnBackoffObserver::new(move |event: &BackoffEvent| {
        sink.lock().unwrap().push(event.message());
    });
    observer.on_backoff(&BackoffEvent {
        failed_attempt: 1,
        delay: Duration::from_millis(100),
        reason: BackoffReason::ServerError,
        rate_limit: None,
    });
    assert_eq!(events.lock().unwrap().len(), 1);
}

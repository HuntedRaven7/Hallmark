//! Rate-limit header parsing and user-visible backoff events.
//!
//! Forges advertise their quota in different ways. GitHub sends `x-ratelimit-limit`,
//! `x-ratelimit-remaining` and `x-ratelimit-reset` (Unix seconds) on every response,
//! plus `retry-after` on primary/secondary rate limits. GitLab, Forgejo and Gitea use
//! `ratelimit-*` and `retry-after`. This module normalises those headers into a single
//! [`RateLimitSnapshot`] and emits [`BackoffEvent`]s so the UI can tell the person why
//! a request is waiting instead of appearing hung.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::HeaderMap;

/// Common rate-limit header names, exposed for provider-specific parsing.
pub const RATELIMIT_LIMIT: &str = "x-ratelimit-limit";
pub const RATELIMIT_REMAINING: &str = "x-ratelimit-remaining";
pub const RATELIMIT_RESET: &str = "x-ratelimit-reset";
pub const RATELIMIT_USED: &str = "x-ratelimit-used";
pub const RETRY_AFTER: &str = "retry-after";

/// The latest known rate-limit state for one HTTP client.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RateLimitSnapshot {
    /// Total requests permitted in the current window, when advertised.
    pub limit: Option<u64>,
    /// Requests still permitted in the current window, when advertised.
    pub remaining: Option<u64>,
    /// Requests already used in the current window, when advertised.
    pub used: Option<u64>,
    /// When the current quota window resets, as reported by the server.
    pub reset: Option<SystemTime>,
    /// Explicit delay requested by the server for the most recent response.
    pub retry_after: Option<Duration>,
}

impl RateLimitSnapshot {
    /// Whether the server explicitly reported an exhausted quota.
    pub fn is_exhausted(&self) -> bool {
        self.remaining == Some(0)
    }

    /// Time left until the quota resets, if the reset time is still in the future.
    pub fn reset_in(&self) -> Option<Duration> {
        self.reset?.duration_since(SystemTime::now()).ok()
    }

    /// How long the UI should suggest waiting before making another request.
    ///
    /// Prefers an explicit `Retry-After`, then the reset time when the quota is exhausted.
    pub fn suggested_wait(&self) -> Option<Duration> {
        self.retry_after.or_else(|| {
            if self.is_exhausted() {
                self.reset_in()
            } else {
                None
            }
        })
    }

    /// Whether this snapshot carries any rate-limit information.
    pub fn is_empty(&self) -> bool {
        self.limit.is_none()
            && self.remaining.is_none()
            && self.used.is_none()
            && self.reset.is_none()
            && self.retry_after.is_none()
    }
}

/// Accumulated rate-limit state for one [`crate::http::ForgeHttpClient`].
#[derive(Clone, Debug, Default)]
pub struct RateLimitState {
    latest: Option<RateLimitSnapshot>,
    consecutive_429: usize,
}

impl RateLimitState {
    /// The most recent snapshot, if the forge has sent any rate-limit headers.
    pub fn snapshot(&self) -> Option<RateLimitSnapshot> {
        self.latest.clone()
    }

    /// Number of consecutive HTTP 429 responses seen.
    pub fn consecutive_rate_limits(&self) -> usize {
        self.consecutive_429
    }

    /// Overlay the headers from one response onto the running state and return the
    /// resulting snapshot. Missing headers keep their previous values, except
    /// `retry-after`, which only applies to the response that carried it.
    pub fn update(&mut self, headers: &HeaderMap, rate_limited: bool) -> RateLimitSnapshot {
        let parsed = parse_rate_limit_headers(headers);
        let mut merged = self.latest.clone().unwrap_or_default();
        if parsed.limit.is_some() {
            merged.limit = parsed.limit;
        }
        if parsed.remaining.is_some() {
            merged.remaining = parsed.remaining;
        }
        if parsed.used.is_some() {
            merged.used = parsed.used;
        }
        if parsed.reset.is_some() {
            merged.reset = parsed.reset;
        }
        merged.retry_after = parsed.retry_after;

        if rate_limited {
            self.consecutive_429 += 1;
        } else {
            self.consecutive_429 = 0;
        }
        self.latest = Some(merged.clone());
        merged
    }
}

/// Parse `Retry-After` (delta-seconds or an IMF-fixdate HTTP-date).
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    httpdate::parse_http_date(value)
        .ok()
        .and_then(|date| date.duration_since(SystemTime::now()).ok())
}

/// Parse GitHub/GitLab/Forgejo/Gitea rate-limit headers into a snapshot.
pub fn parse_rate_limit_headers(headers: &HeaderMap) -> RateLimitSnapshot {
    fn num(headers: &HeaderMap, name: &str) -> Option<u64> {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
    }

    let reset = num(headers, RATELIMIT_RESET).map(|secs| UNIX_EPOCH + Duration::from_secs(secs));
    let retry_after = headers
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_retry_after);

    RateLimitSnapshot {
        limit: num(headers, RATELIMIT_LIMIT),
        remaining: num(headers, RATELIMIT_REMAINING),
        used: num(headers, RATELIMIT_USED),
        reset,
        retry_after,
    }
}

/// Why the HTTP client is pausing before another attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackoffReason {
    /// HTTP 429, primary or secondary rate limit.
    RateLimited,
    /// HTTP 5xx from the forge.
    ServerError,
    /// Timeout, dropped connection, DNS failure or similar transient transport error.
    TransientTransport,
}

impl BackoffReason {
    /// Short user-facing description of the reason.
    pub fn label(self) -> &'static str {
        match self {
            Self::RateLimited => "rate limit reached",
            Self::ServerError => "forge server error",
            Self::TransientTransport => "temporary connection problem",
        }
    }
}

/// A single backoff pause, suitable for rendering in a status bar or notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackoffEvent {
    /// 1-based number of the attempt that failed.
    pub failed_attempt: usize,
    /// How long the client will wait before trying again.
    pub delay: Duration,
    /// Classification of the failure.
    pub reason: BackoffReason,
    /// Rate-limit state known at the time of the failure.
    pub rate_limit: Option<RateLimitSnapshot>,
}

impl BackoffEvent {
    /// A short, user-visible message explaining the pause (never contains tokens).
    pub fn message(&self) -> String {
        format!(
            "Forge {}: waiting {:.1}s before retry (attempt {})",
            self.reason.label(),
            self.delay.as_secs_f64().max(0.0),
            self.failed_attempt + 1
        )
    }
}

/// Receives backoff and quota updates from [`crate::http::ForgeHttpClient`].
///
/// The UI can install an observer that surfaces [`BackoffEvent::message`] to the person
/// and displays [`RateLimitSnapshot`] in a quota indicator. Observers must never receive
/// credentials or request bodies.
pub trait BackoffObserver: fmt::Debug + Send + Sync {
    /// Called before each retry pause.
    fn on_backoff(&self, _event: &BackoffEvent) {}

    /// Called when a response carries rate-limit headers.
    fn on_rate_limit(&self, _snapshot: &RateLimitSnapshot) {}
}

/// Observer that discards all events.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopBackoffObserver;

impl BackoffObserver for NoopBackoffObserver {}

/// Adapt a closure into a [`BackoffObserver`].
#[derive(Clone)]
pub struct FnBackoffObserver<F> {
    f: F,
}

impl<F> fmt::Debug for FnBackoffObserver<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FnBackoffObserver")
    }
}

impl<F> FnBackoffObserver<F>
where
    F: Fn(&BackoffEvent) + Send + Sync,
{
    /// Wrap `f` as a backoff observer.
    pub fn new(f: F) -> Self {
        Self { f }
    }
}

impl<F> BackoffObserver for FnBackoffObserver<F>
where
    F: Fn(&BackoffEvent) + Send + Sync,
{
    fn on_backoff(&self, event: &BackoffEvent) {
        (self.f)(event);
    }
}

/// Convenience alias for sharing an observer with an HTTP client.
pub type SharedBackoffObserver = Arc<dyn BackoffObserver>;

//! Shared HTTP layer for all forge providers (issues #38).
//!
//! Providers construct one [`ForgeHttpClient`] and use it for every API call. The client
//! owns the conditional-request cache, rate-limit state, retry policy and proxy
//! configuration so providers only map native API payloads onto `hallmark-core` types.
//!
//! ```no_run
//! use std::sync::Arc;
//! use hallmark_forge::http::{FnBackoffObserver, ForgeHttpClient, HttpConfig, Request};
//!
//! # async fn example() -> Result<(), hallmark_forge::http::HttpError> {
//! let observer = Arc::new(FnBackoffObserver::new(|event| {
//!     eprintln!("{}", event.message());
//! }));
//! let client = ForgeHttpClient::with_observer(HttpConfig::default(), observer)?;
//! let req = Request::get("https://api.github.com/repos/acme/widget/pulls/7")
//!     .bearer_token("example-not-a-real-token");
//! let pr: serde_json::Value = client.send(req).await?.body;
//! # let _ = pr;
//! # Ok(())
//! # }
//! ```

mod cache;
mod client;
mod rate_limit;
mod retry;

pub use cache::{CacheEntry, CacheStats, ETagCache};
pub use client::{
    CacheMode, ForgeHttpClient, HttpConfig, HttpError, HttpResponse, ProxyConfig, Request,
    ResponseSource,
};
pub use rate_limit::{
    BackoffEvent, BackoffObserver, BackoffReason, FnBackoffObserver, NoopBackoffObserver,
    RATELIMIT_LIMIT, RATELIMIT_REMAINING, RATELIMIT_RESET, RATELIMIT_USED, RETRY_AFTER,
    RateLimitSnapshot, RateLimitState, SharedBackoffObserver, parse_rate_limit_headers,
    parse_retry_after,
};
pub use retry::{RetryKind, RetryPolicy};

#[cfg(test)]
mod tests;

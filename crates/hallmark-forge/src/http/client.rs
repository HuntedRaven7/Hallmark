//! Shared async HTTP client for all forge providers.
//!
//! One [`ForgeHttpClient`] can be cloned and shared by the GitHub, GitLab, Forgejo and
//! Gitea providers. It provides:
//!
//! - conditional `GET` requests with `ETag` / `If-None-Match` caching and `304` reuse;
//! - rate-limit tracking (`x-ratelimit-*`, `Retry-After`) and user-visible backoff via
//!   a [`BackoffObserver`];
//! - jittered exponential retries on 429, 5xx and transient transport errors;
//! - total and connect timeouts;
//! - proxy support from the environment (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`,
//!   `NO_PROXY`) or explicit configuration.
//!
//! Credentials are supplied per request via [`Request::bearer_token`] and are never
//! stored in the cache, in error messages, or in `Debug` output.

use std::borrow::Cow;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use reqwest::header::{
    ACCEPT, CONTENT_TYPE, ETAG, HeaderMap, HeaderName, HeaderValue, IF_MODIFIED_SINCE,
    IF_NONE_MATCH, LAST_MODIFIED,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

use super::cache::{CacheEntry, CacheStats, ETagCache};
use super::rate_limit::{
    BackoffEvent, BackoffReason, NoopBackoffObserver, RateLimitSnapshot, RateLimitState,
    SharedBackoffObserver,
};
use super::retry::{RetryKind, RetryPolicy};

/// Errors returned by [`ForgeHttpClient`]. None of them contain credentials.
#[derive(Debug, Error)]
pub enum HttpError {
    /// Invalid client, proxy or request configuration.
    #[error("invalid HTTP configuration: {0}")]
    Config(String),
    /// The total request deadline elapsed.
    #[error("HTTP request to {url} timed out after {timeout:?}")]
    Timeout { url: String, timeout: Duration },
    /// A transport-level failure (DNS, TLS, connection reset, body read).
    #[error("HTTP transport error: {0}")]
    Transport(String),
    /// The forge returned HTTP 429 and retries were exhausted.
    #[error("forge rate limit exceeded; retry after {retry_after:?}")]
    RateLimited {
        retry_after: Duration,
        remaining: Option<u64>,
        reset: Option<SystemTime>,
    },
    /// A non-success HTTP status that was not retried to success.
    #[error("HTTP {status}: {body_excerpt}")]
    Status { status: u16, body_excerpt: String },
    /// A successful response body could not be decoded as JSON.
    #[error("invalid response JSON: {0}")]
    Decode(String),
}

/// Proxy configuration for a [`ForgeHttpClient`].
#[derive(Clone, PartialEq, Eq)]
pub enum ProxyConfig {
    /// Read `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY` from the environment.
    FromEnv,
    /// Disable all proxies, including environment proxies.
    None,
    /// One explicit proxy URL for all schemes, with optional bypass hosts.
    Explicit { url: String, no_proxy: Vec<String> },
    /// Separate explicit proxies for HTTP and HTTPS, with optional bypass hosts.
    PerScheme {
        http: Option<String>,
        https: Option<String>,
        no_proxy: Vec<String>,
    },
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self::FromEnv
    }
}

impl fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FromEnv => f.write_str("FromEnv"),
            Self::None => f.write_str("None"),
            Self::Explicit { url, no_proxy } => f
                .debug_struct("Explicit")
                .field("url", &redact_url(url))
                .field("no_proxy", no_proxy)
                .finish(),
            Self::PerScheme {
                http,
                https,
                no_proxy,
            } => f
                .debug_struct("PerScheme")
                .field("http", &http.as_deref().map(redact_url))
                .field("https", &https.as_deref().map(redact_url))
                .field("no_proxy", no_proxy)
                .finish(),
        }
    }
}

impl ProxyConfig {
    fn apply(&self, builder: reqwest::ClientBuilder) -> Result<reqwest::ClientBuilder, HttpError> {
        let no_proxy = |list: &[String]| -> Option<reqwest::NoProxy> {
            if list.is_empty() {
                None
            } else {
                reqwest::NoProxy::from_string(&list.join(","))
            }
        };
        match self {
            Self::FromEnv => Ok(builder),
            Self::None => Ok(builder.no_proxy()),
            Self::Explicit {
                url,
                no_proxy: bypass,
            } => {
                let proxy = reqwest::Proxy::all(url)
                    .map_err(|e| HttpError::Config(format!("invalid proxy URL: {e}")))?
                    .no_proxy(no_proxy(bypass));
                Ok(builder.no_proxy().proxy(proxy))
            }
            Self::PerScheme {
                http,
                https,
                no_proxy: bypass,
            } => {
                let mut builder = builder.no_proxy();
                if let Some(url) = http {
                    builder = builder.proxy(
                        reqwest::Proxy::http(url)
                            .map_err(|e| HttpError::Config(format!("invalid HTTP proxy URL: {e}")))?
                            .no_proxy(no_proxy(bypass)),
                    );
                }
                if let Some(url) = https {
                    builder = builder.proxy(
                        reqwest::Proxy::https(url)
                            .map_err(|e| {
                                HttpError::Config(format!("invalid HTTPS proxy URL: {e}"))
                            })?
                            .no_proxy(no_proxy(bypass)),
                    );
                }
                Ok(builder)
            }
        }
    }
}

/// Configuration for [`ForgeHttpClient`].
#[derive(Clone, Debug)]
pub struct HttpConfig {
    /// `User-Agent` sent on every request.
    pub user_agent: String,
    /// Default `Accept` header (overridable per request).
    pub accept: String,
    /// Total deadline for one attempt, including reading the response body.
    pub timeout: Duration,
    /// Deadline for establishing a connection.
    pub connect_timeout: Duration,
    /// Retry and backoff policy.
    pub retry: RetryPolicy,
    /// Proxy behaviour.
    pub proxy: ProxyConfig,
    /// Maximum number of cached validated responses.
    pub cache_capacity: usize,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            user_agent: format!("hallmark/{}", env!("CARGO_PKG_VERSION")),
            accept: "application/json".to_owned(),
            timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(10),
            retry: RetryPolicy::default(),
            proxy: ProxyConfig::default(),
            cache_capacity: 512,
        }
    }
}

/// How a request interacts with the conditional-request cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CacheMode {
    /// For `GET`: send validators when a cached entry exists and store validated responses.
    #[default]
    Conditional,
    /// Never read or write the cache.
    Bypass,
    /// Store validated responses without sending conditional validators.
    StoreOnly,
}

/// A single HTTP request to a forge API.
#[derive(Clone)]
pub struct Request {
    /// HTTP method.
    pub method: reqwest::Method,
    /// Absolute URL.
    pub url: String,
    /// Extra headers (authentication, content type, etc.).
    pub headers: HeaderMap,
    /// Optional request body.
    pub body: Option<Vec<u8>>,
    /// Cache participation.
    pub cache: CacheMode,
    /// Optional cache partition (e.g. account or forge host) to avoid cross-account hits.
    pub scope: Option<String>,
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("url", &redact_url(&self.url))
            .field("headers", &RedactedHeaders(&self.headers))
            .field("body_bytes", &self.body.as_ref().map(Vec::len))
            .field("cache", &self.cache)
            .field("scope", &self.scope)
            .finish()
    }
}

impl Request {
    /// Construct a `GET` request.
    pub fn get(url: impl Into<String>) -> Self {
        Self::new(reqwest::Method::GET, url)
    }

    /// Construct a `POST` request.
    pub fn post(url: impl Into<String>) -> Self {
        Self::new(reqwest::Method::POST, url)
    }

    /// Construct a `PATCH` request.
    pub fn patch(url: impl Into<String>) -> Self {
        Self::new(reqwest::Method::PATCH, url)
    }

    /// Construct a `DELETE` request.
    pub fn delete(url: impl Into<String>) -> Self {
        Self::new(reqwest::Method::DELETE, url)
    }

    /// Construct a request with an explicit method.
    pub fn new(method: reqwest::Method, url: impl Into<String>) -> Self {
        Self {
            method,
            url: url.into(),
            headers: HeaderMap::new(),
            body: None,
            cache: CacheMode::default(),
            scope: None,
        }
    }

    /// Set an `Authorization: Bearer <token>` header without exposing the token in logs.
    pub fn bearer_token(mut self, token: &str) -> Self {
        if let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}")) {
            self.headers.insert(reqwest::header::AUTHORIZATION, value);
        }
        self
    }

    /// Set a header.
    pub fn header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.headers.insert(name, value);
        self
    }

    /// Set a raw body.
    pub fn body(mut self, body: Vec<u8>) -> Self {
        self.body = Some(body);
        self
    }

    /// Serialize `value` as a JSON body and set `Content-Type: application/json`.
    pub fn json<T: Serialize>(mut self, value: &T) -> Result<Self, HttpError> {
        let bytes = serde_json::to_vec(value)
            .map_err(|e| HttpError::Config(format!("could not encode JSON body: {e}")))?;
        self.headers
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        self.body = Some(bytes);
        Ok(self)
    }

    /// Override cache participation for this request.
    pub fn cache_mode(mut self, mode: CacheMode) -> Self {
        self.cache = mode;
        self
    }

    /// Partition the cache for this request (e.g. by account).
    pub fn scope(mut self, scope: impl Into<String>) -> Self {
        self.scope = Some(scope.into());
        self
    }

    /// Cache key for this request. Credentials in the URL are stripped.
    pub fn cache_key(&self) -> String {
        format!(
            "{}|{}|{}",
            self.method.as_str(),
            cache_url(&self.url),
            self.scope.as_deref().unwrap_or("")
        )
    }
}

/// Whether a response came from the network or was served from the ETag cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResponseSource {
    /// A fresh HTTP response.
    Network,
    /// A `304 Not Modified` response revalidated against the cached body.
    NotModified,
}

/// Response metadata plus the decoded body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse<T> {
    /// HTTP status code.
    pub status: u16,
    /// Response `ETag`, when present.
    pub etag: Option<String>,
    /// Response `Last-Modified`, when present.
    pub last_modified: Option<String>,
    /// Rate-limit state known after this response.
    pub rate_limit: Option<RateLimitSnapshot>,
    /// Whether the body came from the conditional cache.
    pub source: ResponseSource,
    /// Total number of attempts made (1 for the first successful attempt).
    pub attempts: usize,
    /// Decoded body.
    pub body: T,
}

impl<T> HttpResponse<T> {
    /// Whether this response was served from the conditional-request cache.
    pub fn from_cache(&self) -> bool {
        matches!(self.source, ResponseSource::NotModified)
    }
}

/// Shared HTTP client used by all forge providers.
#[derive(Clone, Debug)]
pub struct ForgeHttpClient {
    inner: reqwest::Client,
    config: HttpConfig,
    cache: Arc<Mutex<ETagCache>>,
    rate_limit: Arc<Mutex<RateLimitState>>,
    observer: SharedBackoffObserver,
}

impl ForgeHttpClient {
    /// Build a client with a no-op backoff observer.
    pub fn new(config: HttpConfig) -> Result<Self, HttpError> {
        Self::with_observer(config, Arc::new(NoopBackoffObserver))
    }

    /// Build a client with an observer for user-visible backoff and quota updates.
    pub fn with_observer(
        config: HttpConfig,
        observer: SharedBackoffObserver,
    ) -> Result<Self, HttpError> {
        let cache_capacity = config.cache_capacity;
        let builder = reqwest::Client::builder()
            .user_agent(&config.user_agent)
            .timeout(config.timeout)
            .connect_timeout(config.connect_timeout)
            .redirect(reqwest::redirect::Policy::limited(5));
        let builder = config.proxy.apply(builder)?;
        let inner = builder
            .build()
            .map_err(|e| HttpError::Config(format!("HTTP client setup failed: {e}")))?;
        Ok(Self {
            inner,
            config,
            cache: Arc::new(Mutex::new(ETagCache::new(cache_capacity))),
            rate_limit: Arc::new(Mutex::new(RateLimitState::default())),
            observer,
        })
    }

    /// The client's configuration.
    pub fn config(&self) -> &HttpConfig {
        &self.config
    }

    /// Latest rate-limit snapshot observed by this client.
    pub fn rate_limit(&self) -> Option<RateLimitSnapshot> {
        self.lock_rate_limit().snapshot()
    }

    /// Number of consecutive 429 responses seen by this client.
    pub fn consecutive_rate_limits(&self) -> usize {
        self.lock_rate_limit().consecutive_rate_limits()
    }

    /// Cache counters for diagnostics and UI indicators.
    pub fn cache_stats(&self) -> CacheStats {
        self.lock_cache().stats()
    }

    /// Remove a single cached response by its [`Request::cache_key`].
    pub fn invalidate_cache_key(&self, key: &str) -> bool {
        self.lock_cache().invalidate(key)
    }

    /// Remove cached entries whose URL matches `url_fragment`.
    pub fn invalidate_cache_url(&self, url_fragment: &str) -> usize {
        self.lock_cache()
            .invalidate_containing(&cache_url(url_fragment))
    }

    /// Drop every cached response.
    pub fn clear_cache(&self) {
        self.lock_cache().clear();
    }

    /// Send a `GET` request and deserialize the JSON response.
    pub async fn get<T: DeserializeOwned>(&self, url: &str) -> Result<HttpResponse<T>, HttpError> {
        self.send(Request::get(url)).await
    }

    /// Send a `GET` request and return the raw response bytes.
    pub async fn get_bytes(&self, url: &str) -> Result<HttpResponse<Vec<u8>>, HttpError> {
        self.send_bytes(Request::get(url)).await
    }

    /// Send a request and deserialize the JSON response.
    pub async fn send<T: DeserializeOwned>(
        &self,
        request: Request,
    ) -> Result<HttpResponse<T>, HttpError> {
        let response = self.send_bytes(request).await?;
        let body =
            serde_json::from_slice(&response.body).map_err(|e| HttpError::Decode(e.to_string()))?;
        Ok(HttpResponse {
            status: response.status,
            etag: response.etag,
            last_modified: response.last_modified,
            rate_limit: response.rate_limit,
            source: response.source,
            attempts: response.attempts,
            body,
        })
    }

    /// Send a request and return the raw response bytes, applying caching, rate-limit
    /// tracking and retries.
    pub async fn send_bytes(&self, request: Request) -> Result<HttpResponse<Vec<u8>>, HttpError> {
        let cacheable =
            request.cache == CacheMode::Conditional && request.method == reqwest::Method::GET;
        let cache_key = request.cache_key();
        let cached = if cacheable {
            let mut cache = self.lock_cache();
            let entry = cache.get(&cache_key).cloned();
            if entry.is_some() {
                cache.record_conditional();
            }
            entry
        } else {
            None
        };

        let mut headers = request.headers.clone();
        if let Some(entry) = &cached {
            if let Some(etag) = &entry.etag {
                if let Ok(value) = HeaderValue::from_str(etag) {
                    headers.insert(IF_NONE_MATCH, value);
                }
            } else if let Some(last_modified) = &entry.last_modified {
                if let Ok(value) = HeaderValue::from_str(last_modified) {
                    headers.insert(IF_MODIFIED_SINCE, value);
                }
            }
        }

        let max_retries = self.config.retry.max_retries;
        for attempt in 0..=max_retries {
            let failed_attempt = (attempt + 1) as usize;
            let url = reqwest::Url::parse(&request.url).map_err(|e| {
                HttpError::Config(format!(
                    "invalid request URL: {}",
                    sanitize_error_message(&e.to_string())
                ))
            })?;
            let mut builder = self.inner.request(request.method.clone(), url);
            builder = builder.header(ACCEPT, &self.config.accept);
            for (name, value) in &headers {
                builder = builder.header(name.clone(), value.clone());
            }
            if let Some(body) = &request.body {
                builder = builder.body(body.clone());
            }
            let built = builder.build().map_err(|e| {
                HttpError::Config(format!(
                    "invalid request: {}",
                    sanitize_error_message(&e.to_string())
                ))
            })?;

            match self.inner.execute(built).await {
                Ok(response) => {
                    let status = response.status();
                    let snapshot = {
                        let mut state = self.lock_rate_limit();
                        state.update(response.headers(), status.as_u16() == 429)
                    };
                    if !snapshot.is_empty() {
                        self.observer.on_rate_limit(&snapshot);
                    }

                    if status.as_u16() == 304 {
                        return self.reuse_cached(cached.as_ref(), snapshot, failed_attempt);
                    }

                    let retry_kind = if status.as_u16() == 429 {
                        Some(RetryKind::RateLimited)
                    } else if status.is_server_error() {
                        Some(RetryKind::ServerError)
                    } else {
                        None
                    };

                    if let Some(kind) = retry_kind {
                        if self.config.retry.should_retry(attempt, kind) {
                            let delay = self.config.retry.delay(attempt + 1, snapshot.retry_after);
                            self.pause(failed_attempt, delay, kind.into(), Some(snapshot))
                                .await;
                            continue;
                        }
                        if kind == RetryKind::RateLimited {
                            return Err(HttpError::RateLimited {
                                retry_after: snapshot
                                    .retry_after
                                    .or_else(|| snapshot.suggested_wait())
                                    .unwrap_or_default(),
                                remaining: snapshot.remaining,
                                reset: snapshot.reset,
                            });
                        }
                        let excerpt = read_excerpt(response).await;
                        return Err(HttpError::Status {
                            status: status.as_u16(),
                            body_excerpt: excerpt,
                        });
                    }

                    if !status.is_success() {
                        let excerpt = read_excerpt(response).await;
                        return Err(HttpError::Status {
                            status: status.as_u16(),
                            body_excerpt: excerpt,
                        });
                    }

                    let etag = header_string(response.headers(), ETAG);
                    let last_modified = header_string(response.headers(), LAST_MODIFIED);
                    let content_type = header_string(response.headers(), CONTENT_TYPE);
                    let bytes = response.bytes().await.map_err(|e| {
                        HttpError::Transport(sanitize_error_message(&e.to_string()))
                    })?;
                    let body = bytes.to_vec();

                    if request.cache != CacheMode::Bypass
                        && (etag.is_some() || last_modified.is_some())
                    {
                        self.lock_cache().insert(
                            cache_key.clone(),
                            CacheEntry {
                                etag: etag.clone(),
                                last_modified: last_modified.clone(),
                                content_type: content_type.clone(),
                                status: status.as_u16(),
                                body: body.clone(),
                            },
                        );
                    } else if request.method != reqwest::Method::GET {
                        self.lock_cache()
                            .invalidate_containing(&cache_url(&request.url));
                    }

                    return Ok(HttpResponse {
                        status: status.as_u16(),
                        etag,
                        last_modified,
                        rate_limit: Some(snapshot),
                        source: ResponseSource::Network,
                        attempts: failed_attempt,
                        body,
                    });
                }
                Err(error) => {
                    let kind = RetryKind::TransientTransport;
                    if self.config.retry.should_retry(attempt, kind) {
                        let delay = self.config.retry.delay(attempt + 1, None);
                        self.pause(failed_attempt, delay, kind.into(), self.rate_limit())
                            .await;
                        continue;
                    }
                    if error.is_timeout() {
                        return Err(HttpError::Timeout {
                            url: redact_url(&request.url),
                            timeout: self.config.timeout,
                        });
                    }
                    return Err(HttpError::Transport(sanitize_error_message(
                        &error.to_string(),
                    )));
                }
            }
        }

        Err(HttpError::Transport("retries exhausted".to_owned()))
    }

    fn reuse_cached(
        &self,
        cached: Option<&CacheEntry>,
        rate_limit: RateLimitSnapshot,
        attempts: usize,
    ) -> Result<HttpResponse<Vec<u8>>, HttpError> {
        let Some(entry) = cached else {
            return Err(HttpError::Status {
                status: 304,
                body_excerpt: "304 Not Modified without a cached body".to_owned(),
            });
        };
        self.lock_cache().record_not_modified();
        Ok(HttpResponse {
            status: 304,
            etag: entry.etag.clone(),
            last_modified: entry.last_modified.clone(),
            rate_limit: Some(rate_limit),
            source: ResponseSource::NotModified,
            attempts,
            body: entry.body.clone(),
        })
    }

    async fn pause(
        &self,
        failed_attempt: usize,
        delay: Duration,
        reason: BackoffReason,
        rate_limit: Option<RateLimitSnapshot>,
    ) {
        self.observer.on_backoff(&BackoffEvent {
            failed_attempt,
            delay,
            reason,
            rate_limit,
        });
        tokio::time::sleep(delay).await;
    }

    fn lock_cache(&self) -> std::sync::MutexGuard<'_, ETagCache> {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_rate_limit(&self) -> std::sync::MutexGuard<'_, RateLimitState> {
        self.rate_limit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn header_string(headers: &HeaderMap, name: HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

async fn read_excerpt(response: reqwest::Response) -> String {
    let bytes = response.bytes().await.unwrap_or_default();
    String::from_utf8_lossy(&bytes)
        .chars()
        .take(256)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

const SENSITIVE_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-auth-token",
    "private-token",
    "x-github-token",
];

fn is_sensitive_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SENSITIVE_HEADERS.contains(&lower.as_str())
}

fn is_sensitive_query(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    ["token", "key", "secret", "password", "auth"]
        .iter()
        .any(|word| lower.contains(word))
}

/// Strip userinfo, query and fragment from a URL before printing it in diagnostics.
pub(crate) fn redact_url(raw: &str) -> String {
    match reqwest::Url::parse(raw) {
        Ok(mut url) => {
            let _ = url.set_password(None);
            let _ = url.set_username("");
            url.set_query(None);
            url.set_fragment(None);
            url.to_string()
        }
        Err(_) => "<invalid url>".to_owned(),
    }
}

/// Normalise a URL for use as a cache key: strip credentials and sensitive query
/// parameters, and sort the remaining query parameters.
fn cache_url(raw: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(raw) else {
        return redact_url(raw);
    };
    let _ = url.set_password(None);
    let _ = url.set_username("");
    url.set_fragment(None);

    let mut pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !is_sensitive_query(k))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    pairs.sort();
    {
        let mut query = url.query_pairs_mut();
        query.clear();
        for (key, value) in &pairs {
            query.append_pair(key, value);
        }
    }
    url.to_string()
}

/// Redact URLs embedded in third-party error messages (e.g. reqwest's Display).
fn sanitize_error_message(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(idx) = rest.find("http") {
        out.push_str(&rest[..idx]);
        let after = &rest[idx..];
        if !(after.starts_with("http://") || after.starts_with("https://")) {
            out.push_str("http");
            rest = &after[4..];
            continue;
        }
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '"' | '\'' | ',' | ';'))
            .unwrap_or(after.len());
        let (candidate, tail) = after.split_at(end);
        let trimmed = candidate.trim_end_matches(['.', ',']);
        out.push_str(&redact_url(trimmed));
        out.push_str(&candidate[trimmed.len()..]);
        rest = tail;
    }
    out.push_str(rest);
    out
}

struct RedactedHeaders<'a>(&'a HeaderMap);

impl fmt::Debug for RedactedHeaders<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = f.debug_map();
        for (name, value) in self.0.iter() {
            let shown: Cow<'_, str> = if is_sensitive_header(name.as_str()) {
                Cow::Borrowed("<redacted>")
            } else {
                match value.to_str() {
                    Ok(text) => Cow::Borrowed(text),
                    Err(_) => Cow::Borrowed("<binary>"),
                }
            };
            map.entry(&name.as_str(), &shown);
        }
        map.finish()
    }
}

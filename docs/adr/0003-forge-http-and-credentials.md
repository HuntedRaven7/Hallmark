# ADR 0003: Shared forge HTTP layer and OS credential storage

- Status: Accepted (M3, issues #38 and #40)
- Date: 2026-12-22
- Crate: `crates/hallmark-forge`

## Context

M3 (#39–#57) adds GitHub, GitLab, Forgejo and Gitea providers. All four need the same
HTTP concerns — conditional requests to avoid re-downloading large PR payloads,
rate-limit handling with visible backoff, jittered retries, timeouts and proxy support —
plus a single way to store OAuth/PAT tokens in the OS keyring without ever putting a
token on disk, in a log or in a crash report.

## Decision

### HTTP layer (`hallmark_forge::http`)

One `ForgeHttpClient` is shared by every provider, built from `HttpConfig`
(`user_agent`, `accept`, `timeout`, `connect_timeout`, `retry: RetryPolicy`,
`proxy: ProxyConfig`, `cache_capacity`). Requests use `Request` / `HttpResponse<T>`;
providers set their auth header with `Request::bearer_token` and never handle raw
`reqwest` clients.

- **Conditional cache**: validated `GET` responses (`ETag` or `Last-Modified`) are
  cached in memory by `(method, sanitized URL, scope)` up to `cache_capacity` entries.
  Subsequent requests send `If-None-Match` / `If-Modified-Since`; `304 Not Modified`
  returns the cached body with `ResponseSource::NotModified`. Mutation methods
  invalidate cached entries for the same URL. `CacheMode::Bypass` opts out.
- **Rate limits**: `x-ratelimit-limit`, `x-ratelimit-remaining`, `x-ratelimit-used`,
  `x-ratelimit-reset` and `Retry-After` (delta-seconds or HTTP-date) are normalised
  into `RateLimitSnapshot` and accumulated in `RateLimitState`, queryable by the UI
  via `ForgeHttpClient::rate_limit()`. A `BackoffObserver` receives `BackoffEvent`s
  with a user-visible `message()` before every retry pause.
- **Retries**: `RetryPolicy` retries 429, 5xx and transient transport errors with
  exponential backoff plus random jitter, unless a server-supplied `Retry-After` is
  present (honoured verbatim). Non-retryable failures return `HttpError::RateLimited`,
  `HttpError::Status`, `HttpError::Timeout`, `HttpError::Transport` or
  `HttpError::Decode`.
- **Timeouts and proxies**: total and connect timeouts are configured on the reqwest
  client. `ProxyConfig::{FromEnv, None, Explicit, PerScheme}` uses reqwest's
  `system-proxy` feature for `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`/`NO_PROXY` by
  default, or explicit `reqwest::Proxy` entries with bypass lists. TLS uses rustls
  with native root certificates (`rustls-tls-native-roots`), avoiding an OpenSSL
  dependency and respecting enterprise CA bundles.
- **Secret hygiene**: URLs and headers are redacted in `Debug` output and error
  messages; cache keys strip userinfo and sensitive query parameters.

HTTP transport is `reqwest` 0.12 (MIT/Apache-2.0) and contract tests replay recorded
JSON fixtures through `wiremock` 0.6 (MIT/Apache-2.0).

### Credential storage (`hallmark_forge::credentials`)

**Decision: use `rune::credentials::Credentials::system()` behind Hallmark's own
`CredentialStore` trait, with no additional keyring crate.**

Its API fits a non-UI crate: `write_account`, `read_account`, `delete_account`,
`is_persistent` and `Credentials::memory()` are plain synchronous methods with no
UI-thread requirement beyond their blocking nature. Per ADR 0001, Rune maps this to
Keychain on macOS, Credential Manager on Windows and Secret Service over D-Bus on
Linux, redacts secrets in `Debug`, zeroizes secret copies on drop, and gives headless
runs an in-memory store (`RUNE_CREDENTIALS=memory`). Adding `keyring` or another
platform wrapper would duplicate that work and risk divergent target names.

- `CredentialStore` is a blocking, object-safe trait (`set_token`, `get_token`,
  `delete_token`, `clear`, `accounts`, `backend`, `is_persistent`). Tokens are wrapped
  in `SecretToken` (`Zeroizing<String>`, redacted `Debug`, no `Display`/`Serialize`).
- `OsCredentialStore::system()` probes the keyring once. If it is unavailable, it
  emits a `CredentialWarning::NoSystemKeyring` and falls back to
  `Credentials::memory()`; headless runs emit `CredentialWarning::HeadlessMemoryStore`.
- The only persistent non-secret metadata is a JSON list of account names under a
  separate `.accounts` service entry so `clear()` can delete exact-account targets on
  Windows as well as Keychain/Secret Service items created in earlier launches.
- `AsyncCredentialStore` runs every blocking call through `rune::task::spawn` as
  required by ADR 0001.
- `ForgeCredentials` adds `sign_out` (clears all Hallmark tokens) and
  `revoke_token` (sends the forge's revocation request via `ForgeHttpClient`, then
  deletes the local token even if remote revocation failed, emitting a warning).

## Testing

- Unit tests validate rate-limit parsing, jitter bounds, ETag cache eviction, URL and
  header redaction, secret redaction and credential store round-trips.
- Contract tests replay recorded fixtures against `wiremock` for conditional 304
  reuse, 429 rate-limit backoff, 503 retries with jitter, timeouts, credential
  redaction and explicit proxy routing.
- E2E credential tests run on every OS in the CI matrix, exercising the native keyring
  where available and the graceful fallback + warning otherwise, plus revocation and
  the off-thread `rune::task::spawn` path.

## Consequences

- Positive: providers share one HTTP stack and one secret-storage contract; rate
  limits and backoff are visible to the UI; no token ever reaches disk, fixtures,
  logs or `Debug` output.
- Negative: `hallmark-forge` depends on `rune` for its credential store, sharing the
  pinned Rune revision from ADR 0001. In-memory fallback means tokens are lost on
  exit when no keyring is available; Hallmark warns the person instead of failing
  silently.

//! GitHub OAuth 2.0 device flow with a public client ID (issue #39).
//!
//! GitHub's device flow does **not** require a `client_secret`: the person
//! configuring Hallmark supplies only a public `client_id` (for example via
//! `HALLMARK_GITHUB_CLIENT_ID`), and the OAuth App must have device flow enabled
//! in its GitHub settings. See
//! [ADR 0004](../../../../docs/adr/0004-github-auth-and-accounts.md).
//!
//! The exact minimal scopes and the user code are returned in
//! [`DeviceAuthorizationPrompt`] so the UI can show them **before** the person
//! authorizes. The secret `device_code` never leaves [`DeviceFlowSession`] and
//! no secret is serialized or printed in `Debug`.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use hallmark_core::ForgeKind;

use crate::accounts::AccountId;
use crate::credentials::{ForgeCredentials, SecretToken};
use crate::http::{CacheMode, ForgeHttpClient, HttpError, Request};

use super::scopes::{GitHubScope, ScopeConsentItem, ScopeRequest};

/// Default GitHub.com device authorization endpoint.
pub const DEFAULT_DEVICE_CODE_URL: &str = "https://github.com/login/device/code";
/// Default GitHub.com device token endpoint.
pub const DEFAULT_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
/// Default GitHub.com REST API base URL.
pub const DEFAULT_API_URL: &str = "https://api.github.com";
/// RFC 8628 / GitHub device-code grant type.
pub const DEVICE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";
const SLOW_DOWN_INCREMENT: Duration = Duration::from_secs(5);
const DEFAULT_POLL_TIMEOUT: Duration = Duration::from_secs(900);

/// Errors from the GitHub device flow. Never contain a token or device code.
#[derive(Debug, Error)]
pub enum DeviceFlowError {
    /// Configuration is missing or invalid (for example no public client ID).
    #[error("invalid device flow configuration: {0}")]
    Config(String),
    /// The HTTP request failed.
    #[error("device flow HTTP error: {0}")]
    Http(#[from] HttpError),
    /// GitHub returned a malformed response body.
    #[error("malformed device flow response: {0}")]
    InvalidResponse(String),
    /// The person cancelled the authorization at GitHub.
    #[error("GitHub authorization was denied")]
    Denied,
    /// The device/user code expired before authorization completed.
    #[error("GitHub authorization code expired; start sign-in again")]
    Expired,
    /// Sign-in was cancelled locally.
    #[error("sign-in cancelled")]
    Cancelled,
    /// The OAuth App has not enabled device flow.
    #[error(
        "device flow is disabled for this GitHub OAuth App; enable device flow in the app settings"
    )]
    DeviceFlowDisabled,
    /// The configured public `client_id` was rejected by GitHub.
    #[error("GitHub rejected the OAuth client ID")]
    IncorrectClientCredentials,
    /// The device code was invalid or already used.
    #[error("GitHub rejected the device code; start sign-in again")]
    IncorrectDeviceCode,
    /// GitHub returned another recognized OAuth error code.
    #[error("GitHub device flow returned error '{0}'")]
    ServerError(String),
}

/// Configuration for a public-client GitHub device flow.
///
/// There is deliberately **no `client_secret` field**; GitHub's device flow
/// authenticates with `client_id` alone.
#[derive(Clone, Debug)]
pub struct DeviceFlowConfig {
    /// Public OAuth App client ID, supplied by the person building/running Hallmark.
    pub client_id: String,
    /// Host used for account IDs (e.g. `github.com` or `github.acme.com`).
    pub host: String,
    /// Device authorization endpoint.
    pub device_code_url: String,
    /// Device token polling endpoint.
    pub token_url: String,
    /// REST API base URL used to resolve the signed-in login.
    pub api_base_url: String,
    /// Exact minimal scopes shown to the user before authorizing.
    pub scopes: ScopeRequest,
    /// Upper bound on the entire polling phase.
    pub poll_timeout: Duration,
    /// Consecutive `slow_down` responses tolerated before failing.
    pub max_slow_downs: u32,
}

impl DeviceFlowConfig {
    /// Construct a configuration for `host` with a public `client_id`.
    ///
    /// For `github.com` this uses the standard GitHub.com endpoints; for other
    /// hosts it uses GitHub Enterprise Server paths (`/login/device/code`,
    /// `/login/oauth/access_token`, `/api/v3`).
    pub fn for_host(host: impl Into<String>, client_id: impl Into<String>) -> Self {
        let host = host.into();
        let (device_code_url, token_url, api_base_url) = if host.eq_ignore_ascii_case("github.com")
        {
            (
                DEFAULT_DEVICE_CODE_URL.to_owned(),
                DEFAULT_TOKEN_URL.to_owned(),
                DEFAULT_API_URL.to_owned(),
            )
        } else {
            (
                format!("https://{host}/login/device/code"),
                format!("https://{host}/login/oauth/access_token"),
                format!("https://{host}/api/v3"),
            )
        };
        Self {
            client_id: client_id.into(),
            host,
            device_code_url,
            token_url,
            api_base_url,
            scopes: ScopeRequest::default(),
            poll_timeout: DEFAULT_POLL_TIMEOUT,
            max_slow_downs: 5,
        }
    }

    /// Read configuration from the environment.
    ///
    /// Required: `HALLMARK_GITHUB_CLIENT_ID`. Optional:
    /// `HALLMARK_GITHUB_HOST`, `HALLMARK_GITHUB_DEVICE_CODE_URL`,
    /// `HALLMARK_GITHUB_TOKEN_URL`, `HALLMARK_GITHUB_API_URL` and
    /// `HALLMARK_GITHUB_SCOPES` (space/comma-separated subset of
    /// `read:user`, `public_repo`, `repo`, `read:org`).
    pub fn from_env() -> Result<Self, DeviceFlowError> {
        let client_id = std::env::var("HALLMARK_GITHUB_CLIENT_ID").map_err(|_| {
            DeviceFlowError::Config(
                "HALLMARK_GITHUB_CLIENT_ID is required for GitHub device-flow sign-in".to_owned(),
            )
        })?;
        let host =
            std::env::var("HALLMARK_GITHUB_HOST").unwrap_or_else(|_| "github.com".to_owned());
        let mut config = Self::for_host(host, client_id);
        if let Ok(url) = std::env::var("HALLMARK_GITHUB_DEVICE_CODE_URL") {
            config.device_code_url = url;
        }
        if let Ok(url) = std::env::var("HALLMARK_GITHUB_TOKEN_URL") {
            config.token_url = url;
        }
        if let Ok(url) = std::env::var("HALLMARK_GITHUB_API_URL") {
            config.api_base_url = url;
        }
        if let Ok(raw) = std::env::var("HALLMARK_GITHUB_SCOPES") {
            let mut scopes = Vec::new();
            for part in raw.split([',', ' ']) {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                let scope = GitHubScope::parse(part).ok_or_else(|| {
                    DeviceFlowError::Config(format!("unsupported OAuth scope '{part}'"))
                })?;
                if !scopes.contains(&scope) {
                    scopes.push(scope);
                }
            }
            config.scopes = ScopeRequest::new(scopes);
        }
        config.validate()?;
        Ok(config)
    }

    /// Validate the configuration before making any network request.
    pub fn validate(&self) -> Result<(), DeviceFlowError> {
        if self.client_id.is_empty()
            || self.client_id.contains(char::is_whitespace)
            || self.client_id.contains('\0')
        {
            return Err(DeviceFlowError::Config(
                "client_id must be a non-empty token without whitespace".to_owned(),
            ));
        }
        if self.host.is_empty()
            || self.host.contains('/')
            || self.host.contains(char::is_whitespace)
        {
            return Err(DeviceFlowError::Config("invalid forge host".to_owned()));
        }
        for url in [&self.device_code_url, &self.token_url, &self.api_base_url] {
            if !url.starts_with("https://")
                && !url.starts_with("http://localhost")
                && !url.starts_with("http://127.0.0.1")
            {
                return Err(DeviceFlowError::Config(
                    "device flow endpoints must use https (or a loopback mock server)".to_owned(),
                ));
            }
        }
        if self.scopes.is_empty() {
            return Err(DeviceFlowError::Config(
                "at least one minimal OAuth scope is required".to_owned(),
            ));
        }
        if self.poll_timeout.is_zero() {
            return Err(DeviceFlowError::Config(
                "poll_timeout must be positive".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Non-secret prompt shown to the person **before** they authorize at GitHub.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceAuthorizationPrompt {
    /// Forge host being signed in to.
    pub host: String,
    /// URL where the person enters `user_code`.
    pub verification_uri: String,
    /// Optional URL with the code already embedded.
    pub verification_uri_complete: Option<String>,
    /// Short code the person enters at GitHub.
    pub user_code: String,
    /// Exact minimal scopes that will be requested.
    pub scopes: ScopeRequest,
    /// Plain-language consent rows for the UI.
    pub consent_items: Vec<ScopeConsentItem>,
    /// Lifetime of the device/user code.
    pub expires_in: Duration,
    /// Server-requested minimum polling interval.
    pub interval: Duration,
}

/// State of one in-flight device authorization.
///
/// `Debug` is redacted and there is no `Serialize` implementation: the
/// `device_code` is a secret and must never reach disk, logs or UI state.
pub struct DeviceFlowSession {
    http: ForgeHttpClient,
    config: DeviceFlowConfig,
    prompt: DeviceAuthorizationPrompt,
    device_code: SecretToken,
    deadline: Instant,
    slow_downs: u32,
}

impl fmt::Debug for DeviceFlowSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceFlowSession")
            .field("config", &self.config)
            .field("prompt", &self.prompt)
            .field("device_code", &self.device_code)
            .finish()
    }
}

impl DeviceFlowSession {
    /// The prompt to display to the person before authorizing.
    pub fn prompt(&self) -> &DeviceAuthorizationPrompt {
        &self.prompt
    }

    /// Whether the device code has expired locally.
    pub fn is_expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    /// Perform one token poll. Callers must wait at least `prompt().interval`
    /// between polls (and increase the wait on [`DevicePollOutcome::SlowDown`]).
    pub async fn poll(&mut self) -> Result<DevicePollOutcome, DeviceFlowError> {
        if self.is_expired() {
            return Ok(DevicePollOutcome::Expired);
        }
        let body = form_encode(&[
            ("client_id", self.config.client_id.as_str()),
            ("device_code", self.device_code.expose()),
            ("grant_type", DEVICE_GRANT_TYPE),
        ]);
        let request = Request::post(self.config.token_url.clone())
            .header(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static("application/x-www-form-urlencoded"),
            )
            .header(
                reqwest::header::ACCEPT,
                reqwest::header::HeaderValue::from_static("application/json"),
            )
            .body(body.into_bytes())
            .cache_mode(CacheMode::Bypass);

        // RFC 8628 polling errors use HTTP 400 while GitHub uses HTTP 200 with an
        // `error` field. Decode the JSON error body from either status.
        let value: serde_json::Value = match self.http.send_bytes(request).await {
            Ok(response) => serde_json::from_slice(&response.body)
                .map_err(|e| DeviceFlowError::InvalidResponse(format!("invalid JSON: {e}")))?,
            Err(HttpError::Status {
                status: 400,
                body_excerpt,
                ..
            }) => serde_json::from_str(&body_excerpt)
                .map_err(|_| DeviceFlowError::InvalidResponse("invalid JSON error".to_owned()))?,
            Err(error) => return Err(error.into()),
        };
        self.interpret_poll_json(&value)
    }

    fn interpret_poll_json(
        &mut self,
        value: &serde_json::Value,
    ) -> Result<DevicePollOutcome, DeviceFlowError> {
        if let Some(error) = value.get("error").and_then(serde_json::Value::as_str) {
            return match error {
                "authorization_pending" => Ok(DevicePollOutcome::Pending),
                "slow_down" => {
                    self.slow_downs += 1;
                    if self.slow_downs > self.config.max_slow_downs {
                        return Err(DeviceFlowError::ServerError(
                            "too_many_slow_downs".to_owned(),
                        ));
                    }
                    self.prompt.interval += SLOW_DOWN_INCREMENT;
                    Ok(DevicePollOutcome::SlowDown {
                        interval: self.prompt.interval,
                    })
                }
                "access_denied" => Ok(DevicePollOutcome::Denied),
                "expired_token" => Ok(DevicePollOutcome::Expired),
                "device_flow_disabled" => Err(DeviceFlowError::DeviceFlowDisabled),
                "incorrect_client_credentials" => Err(DeviceFlowError::IncorrectClientCredentials),
                "incorrect_device_code" => Err(DeviceFlowError::IncorrectDeviceCode),
                other => Err(DeviceFlowError::ServerError(other.to_owned())),
            };
        }

        let token = value
            .get("access_token")
            .and_then(serde_json::Value::as_str)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| DeviceFlowError::InvalidResponse("missing access_token".to_owned()))?;
        let granted_scopes = value
            .get("scope")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        Ok(DevicePollOutcome::Authorized {
            token: SecretToken::new(token),
            granted_scopes,
        })
    }
}

/// Result of a single device-flow poll.
#[derive(Clone, Debug)]
pub enum DevicePollOutcome {
    /// The person authorized the app and a token was issued.
    Authorized {
        /// The new OAuth token (redacted in `Debug`).
        token: SecretToken,
        /// Scopes GitHub reports as granted, for display only.
        granted_scopes: Option<String>,
    },
    /// The person has not yet entered the code.
    Pending,
    /// GitHub asked to slow polling; use the returned interval.
    SlowDown {
        /// New minimum interval between polls.
        interval: Duration,
    },
    /// The person denied the authorization request.
    Denied,
    /// The code expired.
    Expired,
}

/// A completed GitHub sign-in (secret token; `Debug` redacted).
#[derive(Clone)]
pub struct SignedInAccount {
    /// Canonical keyring/account identifier (`github/{host}/{login}`).
    pub account_id: AccountId,
    /// GitHub login resolved from `GET /user`.
    pub login: String,
    /// Forge host.
    pub host: String,
    /// The OAuth token, to be stored in `ForgeCredentials`.
    pub token: SecretToken,
    /// Scopes GitHub reported as granted, for display only.
    pub granted_scopes: Option<String>,
}

impl fmt::Debug for SignedInAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignedInAccount")
            .field("account_id", &self.account_id)
            .field("login", &self.login)
            .field("host", &self.host)
            .field("token", &self.token)
            .field("granted_scopes", &self.granted_scopes)
            .finish()
    }
}

/// Public-client GitHub device-flow driver.
#[derive(Clone, Debug)]
pub struct GitHubDeviceFlow {
    config: DeviceFlowConfig,
    http: ForgeHttpClient,
}

impl GitHubDeviceFlow {
    /// Construct a validated device-flow driver using the shared HTTP client.
    pub fn new(config: DeviceFlowConfig, http: ForgeHttpClient) -> Result<Self, DeviceFlowError> {
        config.validate()?;
        Ok(Self { config, http })
    }

    /// The driver's configuration.
    pub fn config(&self) -> &DeviceFlowConfig {
        &self.config
    }

    /// Step 1: request a device/user code and return the user-facing prompt.
    pub async fn begin(&self) -> Result<DeviceFlowSession, DeviceFlowError> {
        let body = form_encode(&[
            ("client_id", self.config.client_id.as_str()),
            ("scope", self.config.scopes.as_space_delimited().as_str()),
        ]);
        let request = Request::post(self.config.device_code_url.clone())
            .header(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static("application/x-www-form-urlencoded"),
            )
            .header(
                reqwest::header::ACCEPT,
                reqwest::header::HeaderValue::from_static("application/json"),
            )
            .body(body.into_bytes())
            .cache_mode(CacheMode::Bypass);
        let response = self.http.send_bytes(request).await?;
        let value: serde_json::Value = serde_json::from_slice(&response.body)
            .map_err(|e| DeviceFlowError::InvalidResponse(format!("invalid JSON: {e}")))?;

        if let Some(error) = value.get("error").and_then(serde_json::Value::as_str) {
            return Err(match error {
                "device_flow_disabled" => DeviceFlowError::DeviceFlowDisabled,
                "incorrect_client_credentials" => DeviceFlowError::IncorrectClientCredentials,
                other => DeviceFlowError::ServerError(other.to_owned()),
            });
        }

        let required = |field: &'static str| -> Result<String, DeviceFlowError> {
            value
                .get(field)
                .and_then(serde_json::Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| {
                    DeviceFlowError::InvalidResponse(format!(
                        "missing '{field}' in device code response"
                    ))
                })
        };
        let device_code = required("device_code")?;
        let user_code = required("user_code")?;
        let verification_uri = required("verification_uri")?;
        let expires_in = value
            .get("expires_in")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(900);
        let interval = value
            .get("interval")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(5);
        let verification_uri_complete = value
            .get("verification_uri_complete")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);

        let prompt = DeviceAuthorizationPrompt {
            host: self.config.host.clone(),
            verification_uri,
            verification_uri_complete,
            user_code,
            scopes: self.config.scopes.clone(),
            consent_items: self.config.scopes.consent_items(),
            expires_in: Duration::from_secs(expires_in),
            interval: Duration::from_secs(interval),
        };
        Ok(DeviceFlowSession {
            http: self.http.clone(),
            config: self.config.clone(),
            prompt,
            device_code: SecretToken::new(device_code),
            deadline: Instant::now() + Duration::from_secs(expires_in),
            slow_downs: 0,
        })
    }

    /// Run the full device flow: prompt the person, poll until authorized, then
    /// resolve their login from the GitHub API.
    ///
    /// `on_prompt` is invoked once with the exact scopes and user code before any
    /// polling happens. `cancel` lets the UI abort the loop promptly.
    pub async fn authorize<F>(
        &self,
        on_prompt: F,
        cancel: &AtomicBool,
    ) -> Result<SignedInAccount, DeviceFlowError>
    where
        F: FnOnce(&DeviceAuthorizationPrompt),
    {
        let mut session = self.begin().await?;
        on_prompt(session.prompt());
        let started = Instant::now();
        let mut interval = session.prompt().interval;

        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(DeviceFlowError::Cancelled);
            }
            if started.elapsed() >= self.config.poll_timeout || session.is_expired() {
                return Err(DeviceFlowError::Expired);
            }
            let remaining = self.config.poll_timeout.saturating_sub(started.elapsed());
            tokio::time::sleep(interval.min(remaining)).await;
            if cancel.load(Ordering::Relaxed) {
                return Err(DeviceFlowError::Cancelled);
            }
            match session.poll().await? {
                DevicePollOutcome::Authorized {
                    token,
                    granted_scopes,
                } => {
                    let login = self.current_user(&token).await?;
                    return Ok(SignedInAccount {
                        account_id: AccountId::new(
                            ForgeKind::GitHub,
                            &self.config.host,
                            Some(&login),
                        ),
                        login,
                        host: self.config.host.clone(),
                        token,
                        granted_scopes,
                    });
                }
                DevicePollOutcome::Pending => {}
                DevicePollOutcome::SlowDown { interval: next } => interval = next,
                DevicePollOutcome::Denied => return Err(DeviceFlowError::Denied),
                DevicePollOutcome::Expired => return Err(DeviceFlowError::Expired),
            }
        }
    }

    /// Authorize and save the token in `creds` under the resolved `AccountId`.
    pub async fn sign_in<F>(
        &self,
        on_prompt: F,
        creds: &ForgeCredentials,
        cancel: &AtomicBool,
    ) -> Result<SignedInAccount, super::AuthError>
    where
        F: FnOnce(&DeviceAuthorizationPrompt),
    {
        let signed_in = self.authorize(on_prompt, cancel).await?;
        creds
            .async_store()
            .set_token(
                signed_in.account_id.as_str().to_owned(),
                signed_in.token.clone(),
            )
            .await?;
        Ok(signed_in)
    }

    async fn current_user(&self, token: &SecretToken) -> Result<String, DeviceFlowError> {
        let url = format!("{}/user", self.config.api_base_url.trim_end_matches('/'));
        let request = Request::get(url)
            .bearer_token(token.expose())
            .cache_mode(CacheMode::Bypass);
        let response: serde_json::Value = self.http.send(request).await?.body;
        let login = response
            .get("login")
            .and_then(serde_json::Value::as_str)
            .filter(|login| !login.is_empty())
            .ok_or_else(|| {
                DeviceFlowError::InvalidResponse("missing 'login' in /user".to_owned())
            })?;
        Ok(login.to_owned())
    }
}

/// `application/x-www-form-urlencoded` encoding for the small set of OAuth fields.
pub(super) fn form_encode(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (index, (key, value)) in pairs.iter().enumerate() {
        if index > 0 {
            out.push('&');
        }
        out.push_str(&form_escape(key));
        out.push('=');
        out.push_str(&form_escape(value));
    }
    out
}

fn form_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

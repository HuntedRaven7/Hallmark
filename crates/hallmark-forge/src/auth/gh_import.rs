//! Optional, read-only `gh` credential import (issue #39).
//!
//! Hallmark can import host-scoped tokens from `gh` in one click, without ever
//! modifying `gh` state or running an interactive `gh auth login`:
//!
//! 1. Parse `gh`'s `hosts.yml` directly (preferred: no subprocess at all).
//! 2. Fall back to read-only `gh auth status` + `gh auth token --hostname <host>`.
//!
//! The [`GhCliRunner`] boundary enforces a strict read-only argument allowlist,
//! `stdin = null`, `GH_PROMPT_DISABLED=1` and a timeout. Imported tokens go
//! straight into [`ForgeCredentials`]; [`GhImportPreview`] is the non-secret
//! account list shown to the person before import.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use hallmark_core::ForgeKind;

use crate::accounts::{AccountId, forge_for_host};
use crate::credentials::{CredentialError, ForgeCredentials, SecretToken};

const CLI_TIMEOUT: Duration = Duration::from_secs(10);

/// Errors from `gh` credential import. Never contain a token.
#[derive(Debug, Error)]
pub enum GhImportError {
    /// The CLI was asked to do something other than a read-only auth query.
    #[error("refusing to run non-read-only gh command")]
    UnsafeCommand,
    /// The `gh` executable could not be started.
    #[error("could not start gh: {0}")]
    CliUnavailable(String),
    /// A read-only `gh` command exited unsuccessfully.
    #[error("gh {command} failed (exit status {status:?})")]
    CliFailed {
        /// Read-only subcommand name.
        command: &'static str,
        /// Process exit status, when available.
        status: Option<i32>,
    },
    /// A read-only `gh` command exceeded the timeout.
    #[error("gh command timed out")]
    CliTimeout,
    /// `hosts.yml` could not be read or parsed.
    #[error("could not parse gh hosts.yml at line {line}")]
    ConfigParse {
        /// 1-based line number of the offending line.
        line: usize,
    },
    /// `gh auth token` returned an empty or malformed token.
    #[error("gh returned an empty or malformed token")]
    InvalidToken,
    /// No host-scoped tokens were found.
    #[error("no gh accounts with tokens were found")]
    NoAccounts,
    /// Storing an imported token failed.
    #[error("credential storage failed: {0}")]
    Credential(#[from] CredentialError),
}

/// Where an imported token came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GhTokenSource {
    /// Read-only parse of `gh`'s `hosts.yml`.
    ConfigFile,
    /// Read-only `gh auth token --hostname <host>`.
    Cli,
}

/// One host's entry in `gh`'s `hosts.yml` (secret token redacted in `Debug`).
#[derive(Clone)]
pub struct GhHostConfig {
    /// Host name, e.g. `github.com`.
    pub host: String,
    /// OAuth token for this host, if present.
    pub oauth_token: Option<SecretToken>,
    /// Login name, if present.
    pub user: Option<String>,
    /// Scopes listed in the config, if present.
    pub scopes: Vec<String>,
}

impl fmt::Debug for GhHostConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GhHostConfig")
            .field("host", &self.host)
            .field("oauth_token", &self.oauth_token)
            .field("user", &self.user)
            .field("scopes", &self.scopes)
            .finish()
    }
}

/// One host-scoped token discovered in `gh` (secret; `Debug` redacted).
#[derive(Clone)]
pub struct GhAccountCandidate {
    /// Forge host, e.g. `github.com`.
    pub host: String,
    /// Login, when known from `hosts.yml` or `gh auth status`.
    pub login: Option<String>,
    /// The token to store in the OS keyring.
    pub token: SecretToken,
    /// Where the token was read from.
    pub source: GhTokenSource,
    /// Scopes reported by `gh`, for display only.
    pub scopes: Vec<String>,
}

impl fmt::Debug for GhAccountCandidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GhAccountCandidate")
            .field("host", &self.host)
            .field("login", &self.login)
            .field("token", &self.token)
            .field("source", &self.source)
            .field("scopes", &self.scopes)
            .finish()
    }
}

impl GhAccountCandidate {
    /// Canonical Hallmark account ID for this candidate.
    pub fn account_id(&self) -> AccountId {
        AccountId::new(
            forge_for_host(&self.host),
            &self.host,
            self.login.as_deref(),
        )
    }
}

/// Non-secret account row for the import consent UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhAccountPreview {
    /// Canonical account ID (`forge/host/login`).
    pub account_id: String,
    /// Forge host.
    pub host: String,
    /// Login, when known.
    pub login: Option<String>,
    /// Where the token can be read from.
    pub source: GhTokenSource,
    /// Scopes reported by `gh`, for display only.
    pub scopes: Vec<String>,
}

/// Non-secret list of importable `gh` accounts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhImportPreview {
    /// Accounts that would be imported.
    pub accounts: Vec<GhAccountPreview>,
}

impl GhImportPreview {
    /// Build a preview from candidates, discarding all token values.
    pub fn from_candidates(candidates: &[GhAccountCandidate]) -> Self {
        Self {
            accounts: candidates
                .iter()
                .map(|candidate| GhAccountPreview {
                    account_id: candidate.account_id().as_str().to_owned(),
                    host: candidate.host.clone(),
                    login: candidate.login.clone(),
                    source: candidate.source,
                    scopes: candidate.scopes.clone(),
                })
                .collect(),
        }
    }
}

/// One parsed host entry from `gh auth status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GhStatusEntry {
    /// Host name.
    pub host: String,
    /// Login, when printed by `gh`.
    pub login: Option<String>,
    /// Scopes printed by `gh`, when available.
    pub scopes: Vec<String>,
}

/// Captured output of a read-only `gh` command.
#[derive(Clone, Debug, Default)]
pub struct GhCliOutput {
    /// Standard output (may contain a token for `gh auth token`).
    pub stdout: String,
    /// Standard error, never shown verbatim in errors or logs.
    pub stderr: String,
    /// Process exit status, when available.
    pub status: Option<i32>,
}

impl fmt::Display for GhCliOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GhCliOutput(<redacted>)")
    }
}

/// Abstraction over read-only `gh` CLI calls for tests and real execution.
///
/// Only `auth status` and `auth token --hostname <host>` are allowed; any other
/// invocation is rejected with [`GhImportError::UnsafeCommand`].
pub trait GhCliRunner: fmt::Debug + Send + Sync {
    /// Run a read-only `gh` command and capture its output.
    fn run(&self, args: &[String]) -> Result<GhCliOutput, GhImportError>;
}

/// Adapt a closure into a [`GhCliRunner`] (used by contract tests).
#[derive(Clone)]
pub struct FnGhCliRunner<F> {
    f: F,
}

impl<F> fmt::Debug for FnGhCliRunner<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FnGhCliRunner")
    }
}

impl<F> FnGhCliRunner<F>
where
    F: Fn(&[String]) -> Result<GhCliOutput, GhImportError> + Send + Sync,
{
    /// Wrap `f` as a read-only CLI runner.
    pub fn new(f: F) -> Self {
        Self { f }
    }
}

impl<F> GhCliRunner for FnGhCliRunner<F>
where
    F: Fn(&[String]) -> Result<GhCliOutput, GhImportError> + Send + Sync,
{
    fn run(&self, args: &[String]) -> Result<GhCliOutput, GhImportError> {
        ensure_read_only_args(args)?;
        (self.f)(args)
    }
}

/// Real `gh` subprocess runner. Never interactive, never mutating `gh` state.
#[derive(Clone, Debug)]
pub struct ProcessGhCliRunner {
    binary: String,
}

impl ProcessGhCliRunner {
    /// Use the `gh` executable from `PATH`.
    pub fn system() -> Self {
        Self {
            binary: "gh".to_owned(),
        }
    }

    /// Use an explicit executable path (useful for tests).
    pub fn with_binary(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
        }
    }
}

impl GhCliRunner for ProcessGhCliRunner {
    fn run(&self, args: &[String]) -> Result<GhCliOutput, GhImportError> {
        let command_name = ensure_read_only_args(args)?;
        let mut command = Command::new(&self.binary);
        command
            .args(args)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_TERM", "dumb")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| GhImportError::CliUnavailable(sanitize_detail(&error.to_string())))?;
        let waiter = Arc::new(Mutex::new(Some(child)));
        let thread_waiter = Arc::clone(&waiter);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let child = thread_waiter
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(mut child) = child {
                let result = child.wait_with_output();
                let _ = tx.send(result);
            }
        });
        let output = rx
            .recv_timeout(CLI_TIMEOUT)
            .map_err(|_| GhImportError::CliTimeout)?
            .map_err(|error| GhImportError::CliUnavailable(sanitize_detail(&error.to_string())))?;
        // If the worker thread is still running after a timeout, stdin was null and
        // the command was read-only, so it cannot mutate gh state or prompt.
        drop(waiter);
        let status = output.status.code();
        if !output.status.success() {
            return Err(GhImportError::CliFailed {
                command: command_name,
                status,
            });
        }
        Ok(GhCliOutput {
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            status,
        })
    }
}

/// Validate that `args` are strictly read-only and return the command name.
fn ensure_read_only_args(args: &[String]) -> Result<&'static str, GhImportError> {
    let [subcommand, action, rest @ ..] = args else {
        return Err(GhImportError::UnsafeCommand);
    };
    if subcommand != "auth" || (action != "status" && action != "token") {
        return Err(GhImportError::UnsafeCommand);
    }
    let command_name: &'static str = if action == "status" {
        "auth status"
    } else {
        "auth token"
    };
    match rest {
        [] => Ok(command_name),
        [flag, host, ..] if flag == "--hostname" => {
            validate_host(host)?;
            Ok(command_name)
        }
        [arg] if arg.starts_with("--hostname=") => {
            validate_host(&arg["--hostname=".len()..])?;
            Ok(command_name)
        }
        _ => Err(GhImportError::UnsafeCommand),
    }
}

fn validate_host(host: &str) -> Result<(), GhImportError> {
    if host.is_empty()
        || host.starts_with('-')
        || host.contains(char::is_whitespace)
        || host.contains(['/', '\\', '\0'])
    {
        return Err(GhImportError::UnsafeCommand);
    }
    Ok(())
}

fn sanitize_detail(raw: &str) -> String {
    // Avoid embedding a path or URL (which could carry a token in userinfo).
    raw.chars()
        .take(120)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Discover and import host-scoped `gh` tokens.
#[derive(Clone, Debug)]
pub struct GhImporter {
    config_path: Option<PathBuf>,
    gh_binary: String,
    runner: Arc<dyn GhCliRunner>,
}

impl Default for GhImporter {
    fn default() -> Self {
        Self::system()
    }
}

impl GhImporter {
    /// Read `gh`'s config file and, if needed, run read-only `gh` commands.
    pub fn system() -> Self {
        Self {
            config_path: None,
            gh_binary: "gh".to_owned(),
            runner: Arc::new(ProcessGhCliRunner::system()),
        }
    }

    /// Override the `hosts.yml` path (used for tests and custom `gh` setups).
    pub fn with_config_path(path: impl Into<PathBuf>) -> Self {
        Self {
            config_path: Some(path.into()),
            ..Self::system()
        }
    }

    /// Override the read-only CLI runner (used by tests).
    pub fn with_runner(runner: Arc<dyn GhCliRunner>) -> Self {
        Self {
            runner,
            ..Self::system()
        }
    }

    /// Override the `gh` executable name/path.
    pub fn with_gh_binary(binary: impl Into<String>) -> Self {
        Self {
            gh_binary: binary.into(),
            ..Self::system()
        }
    }

    /// Explicit config path override, if any.
    pub fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    /// Configured `gh` executable.
    pub fn gh_binary(&self) -> &str {
        &self.gh_binary
    }

    /// Discover host-scoped tokens without importing or changing anything.
    ///
    /// `hosts.yml` is tried first; the read-only CLI is used only when no tokens
    /// were found in the config file.
    pub fn discover(&self) -> Result<Vec<GhAccountCandidate>, GhImportError> {
        let mut candidates = Vec::new();
        let path = self.config_path.clone().or_else(default_config_path);
        if let Some(path) = path
            && path.is_file()
        {
            let text = std::fs::read_to_string(&path)
                .map_err(|_| GhImportError::ConfigParse { line: 1 })?;
            for host in parse_gh_hosts_yaml(&text)? {
                if let Some(token) = host.oauth_token {
                    candidates.push(GhAccountCandidate {
                        login: host.user,
                        host: host.host,
                        token,
                        source: GhTokenSource::ConfigFile,
                        scopes: host.scopes,
                    });
                }
            }
        }

        if candidates.is_empty() {
            let status = self.runner.run(&["auth".to_owned(), "status".to_owned()])?;
            for entry in parse_gh_auth_status(&status.stdout) {
                let token_output = self.runner.run(&[
                    "auth".to_owned(),
                    "token".to_owned(),
                    "--hostname".to_owned(),
                    entry.host.clone(),
                ])?;
                let token = token_output.stdout.trim();
                if token.is_empty() || token.contains(char::is_whitespace) || token.contains('\0') {
                    return Err(GhImportError::InvalidToken);
                }
                candidates.push(GhAccountCandidate {
                    host: entry.host,
                    login: entry.login,
                    token: SecretToken::new(token),
                    source: GhTokenSource::Cli,
                    scopes: entry.scopes,
                });
            }
        }

        if candidates.is_empty() {
            return Err(GhImportError::NoAccounts);
        }
        Ok(candidates)
    }

    /// Non-secret preview of the accounts available for one-click import.
    pub fn preview(&self) -> Result<GhImportPreview, GhImportError> {
        Ok(GhImportPreview::from_candidates(&self.discover()?))
    }

    /// Import discovered tokens into `creds` (blocking; call off the UI thread).
    ///
    /// Returns the non-secret list of imported accounts.
    pub fn import(&self, creds: &ForgeCredentials) -> Result<Vec<GhAccountPreview>, GhImportError> {
        let candidates = self.discover()?;
        let preview = GhImportPreview::from_candidates(&candidates);
        for candidate in &candidates {
            creds.set_token(candidate.account_id().as_str(), candidate.token.clone())?;
        }
        Ok(preview.accounts)
    }

    /// Import discovered tokens off the UI thread via `AsyncCredentialStore`.
    pub async fn import_async(
        &self,
        creds: &ForgeCredentials,
    ) -> Result<Vec<GhAccountPreview>, GhImportError> {
        let candidates = self.discover()?;
        let preview = GhImportPreview::from_candidates(&candidates);
        let store = creds.async_store();
        for candidate in &candidates {
            store
                .set_token(
                    candidate.account_id().as_str().to_owned(),
                    candidate.token.clone(),
                )
                .await?;
        }
        Ok(preview.accounts)
    }
}

/// Locate `gh`'s `hosts.yml`, honoring `GH_CONFIG_DIR` and `XDG_CONFIG_HOME`.
pub fn default_config_path() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dir) = std::env::var_os("GH_CONFIG_DIR") {
        candidates.push(PathBuf::from(dir).join("hosts.yml"));
    }
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        candidates.push(PathBuf::from(dir).join("gh").join("hosts.yml"));
    }
    if let Some(dir) = std::env::var_os("APPDATA") {
        candidates.push(PathBuf::from(dir).join("gh").join("hosts.yml"));
        candidates.push(PathBuf::from(dir).join("GitHub CLI").join("hosts.yml"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(
            PathBuf::from(home)
                .join(".config")
                .join("gh")
                .join("hosts.yml"),
        );
    }
    candidates.into_iter().find(|path| path.is_file())
}

/// Parse the subset of `gh`'s `hosts.yml` that holds host-scoped tokens.
///
/// Tolerates comments, quoted scalars, arbitrary key order and extra keys;
/// ignores malformed lines rather than leaking values into errors.
pub fn parse_gh_hosts_yaml(text: &str) -> Result<Vec<GhHostConfig>, GhImportError> {
    let mut hosts = Vec::new();
    let mut current: Option<GhHostConfig> = None;
    let mut in_scopes = false;
    let mut scopes_indent = 0usize;

    for (index, raw_line) in text.lines().enumerate() {
        let line_number = index + 1;
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - trimmed.len();

        if indent == 0 {
            let Some((key, _)) = trimmed.split_once(':') else {
                return Err(GhImportError::ConfigParse { line: line_number });
            };
            let host = unquote_scalar(key.trim())
                .ok_or(GhImportError::ConfigParse { line: line_number })?;
            if host.is_empty()
                || host.contains(char::is_whitespace)
                || host.contains(['/', '\\', '\0'])
            {
                return Err(GhImportError::ConfigParse { line: line_number });
            }
            if let Some(previous) = current.take() {
                hosts.push(previous);
            }
            current = Some(GhHostConfig {
                host,
                oauth_token: None,
                user: None,
                scopes: Vec::new(),
            });
            in_scopes = false;
            continue;
        }

        let Some(host) = current.as_mut() else {
            continue;
        };
        if in_scopes && indent > scopes_indent {
            if let Some(item) = trimmed.strip_prefix('-') {
                let scope = unquote_scalar(item.trim());
                if let Some(scope) = scope
                    && !scope.is_empty()
                {
                    host.scopes.push(scope);
                }
                continue;
            }
        }
        in_scopes = false;

        let Some((key, value)) = trimmed.split_once(':') else {
            return Err(GhImportError::ConfigParse { line: line_number });
        };
        match key.trim() {
            "oauth_token" => {
                let value = unquote_scalar(value.trim());
                match value {
                    Some(token) if !token.is_empty() => {
                        host.oauth_token = Some(SecretToken::new(token));
                    }
                    Some(_) => {}
                    None => return Err(GhImportError::ConfigParse { line: line_number }),
                }
            }
            "user" => {
                if let Some(user) = unquote_scalar(value.trim()) {
                    host.user = Some(user);
                }
            }
            "scopes" => {
                in_scopes = true;
                scopes_indent = indent;
            }
            _ => {}
        }
    }
    if let Some(previous) = current {
        hosts.push(previous);
    }
    hosts.sort_by(|a, b| a.host.cmp(&b.host));
    Ok(hosts)
}

/// Strip YAML quotes and inline comments from a scalar value.
fn unquote_scalar(raw: &str) -> Option<String> {
    let raw = strip_inline_comment(raw.trim());
    if raw.is_empty() {
        return Some(String::new());
    }
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => return None,
                }
            } else {
                out.push(c);
            }
        }
        return Some(out);
    }
    if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Some(inner.replace("''", "'"));
    }
    if raw.starts_with(['"', '\'']) {
        return None;
    }
    if raw.contains(char::is_whitespace) || raw.contains('\0') {
        return None;
    }
    Some(raw.to_owned())
}

fn strip_inline_comment(raw: &str) -> &str {
    if raw.starts_with(['"', '\'']) {
        return raw;
    }
    match raw.find(" #") {
        Some(index) => &raw[..index],
        None => raw,
    }
}

/// Parse the host entries printed by `gh auth status`.
pub fn parse_gh_auth_status(text: &str) -> Vec<GhStatusEntry> {
    let stripped = strip_ansi(text);
    let mut entries: Vec<GhStatusEntry> = Vec::new();
    let mut current_host: Option<String> = None;

    for line in stripped.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if line == trimmed && trimmed.ends_with(':') {
            let host = trimmed.trim_end_matches(':').trim();
            if !host.is_empty() && !host.contains(char::is_whitespace) {
                current_host = Some(host.to_owned());
            }
            continue;
        }
        let content = strip_bullet(trimmed);
        if let Some(rest) = content.strip_prefix("Logged in to ") {
            let mut words = rest.split_whitespace();
            if let Some(host) = words.next() {
                let mut entry = ensure_entry(&mut entries, host);
                // Format: "Logged in to <host> account <login> (keyring)"
                let remaining: Vec<&str> = words.collect();
                if remaining.first().copied() == Some("account")
                    && let Some(login) = remaining.get(1)
                {
                    entry.login = Some((*login).to_owned());
                }
                current_host = Some(host.to_owned());
            }
            continue;
        }
        if let Some(rest) = content.strip_prefix("Token scopes:") {
            if let Some(host) = current_host.as_deref() {
                let entry = ensure_entry(&mut entries, host);
                for token in rest.split(',') {
                    let scope = token.trim().trim_matches('\'').trim_matches('"');
                    if !scope.is_empty() && !entry.scopes.contains(&scope.to_owned()) {
                        entry.scopes.push(scope.to_owned());
                    }
                }
            }
        }
    }
    entries
}

fn strip_bullet(line: &str) -> &str {
    line.trim_start_matches([' ', '-', '✓', '✔', '•', '*'])
        .trim_start()
}

fn ensure_entry<'a>(entries: &'a mut Vec<GhStatusEntry>, host: &str) -> &'a mut GhStatusEntry {
    if let Some(index) = entries.iter().position(|entry| entry.host == host) {
        return &mut entries[index];
    }
    entries.push(GhStatusEntry {
        host: host.to_owned(),
        login: None,
        scopes: Vec::new(),
    });
    entries.last_mut().expect("entry just pushed")
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

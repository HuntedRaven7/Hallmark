//! Optional, read-only `glab` credential import (issue #54).
//!
//! Hallmark can import host-scoped GitLab tokens from `glab` in one click without
//! modifying `glab` state or launching an interactive login:
//!
//! 1. Parse `glab`'s `config.yml` directly (preferred: no subprocess at all).
//! 2. Fall back to read-only `glab auth status` plus `glab auth token --hostname <host>`.
//!
//! The [`GlabCliRunner`] boundary accepts **only** those two read-only argv shapes,
//! runs subprocesses with `stdin = null` and a timeout, and never reports command
//! output in errors or logs. Import requires explicit user confirmation of a
//! non-secret [`GlabImportPreview`] (see [`GlabImportPreview::confirm`]); tokens go
//! straight into [`ForgeCredentials`] and are never serialized into UI state.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::accounts::AccountId;
use crate::credentials::{CredentialError, ForgeCredentials, SecretToken};
use hallmark_core::ForgeKind;

const CLI_TIMEOUT: Duration = Duration::from_secs(10);

/// Errors from `glab` credential import. Never contain a token or raw CLI output.
#[derive(Debug, Error)]
pub enum GlabImportError {
    /// The CLI was asked to run anything other than a read-only auth query.
    #[error("refusing to run non-read-only glab command")]
    UnsafeCommand,
    /// The `glab` executable could not be started.
    #[error("could not start glab: {0}")]
    CliUnavailable(String),
    /// A read-only `glab` command exited unsuccessfully.
    #[error("glab {command} failed (exit status {status:?})")]
    CliFailed {
        /// Read-only subcommand name.
        command: &'static str,
        /// Process exit status, when available.
        status: Option<i32>,
    },
    /// A read-only `glab` command exceeded the timeout.
    #[error("glab command timed out")]
    CliTimeout,
    /// `config.yml` could not be read or parsed.
    #[error("could not parse glab config.yml at line {line}")]
    ConfigParse {
        /// 1-based line number of the offending line.
        line: usize,
    },
    /// `glab auth token` returned an empty or malformed token.
    #[error("glab returned an empty or malformed token")]
    InvalidToken,
    /// No host-scoped tokens were found.
    #[error("no glab accounts with tokens were found")]
    NoAccounts,
    /// Import was attempted without confirming the displayed preview.
    #[error("glab import was not confirmed by the user")]
    ImportNotConfirmed,
    /// Credential storage failed.
    #[error("credential storage failed: {0}")]
    Credential(#[from] CredentialError),
}

/// Where an imported `glab` token came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlabTokenSource {
    /// Read-only parse of `glab`'s `config.yml`.
    ConfigFile,
    /// Read-only `glab auth token --hostname <host>`.
    Cli,
}

/// One host's entry in `glab`'s `config.yml`. `Debug` redacts the token.
#[derive(Clone)]
pub struct GlabHostConfig {
    /// Host name, e.g. `gitlab.com`.
    pub host: String,
    /// Token for this host, if present in the config file.
    pub token: Option<SecretToken>,
    /// Login name, if present.
    pub user: Option<String>,
    /// API host override, if present.
    pub api_host: Option<String>,
}

impl fmt::Debug for GlabHostConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GlabHostConfig")
            .field("host", &self.host)
            .field("token", &self.token)
            .field("user", &self.user)
            .field("api_host", &self.api_host)
            .finish()
    }
}

/// One host-scoped token discovered from `glab` (secret; `Debug` redacted).
#[derive(Clone)]
pub struct GlabAccountCandidate {
    /// GitLab host, e.g. `gitlab.com` or `gitlab.example.com:8443`.
    pub host: String,
    /// Login, when known from config or `glab auth status`.
    pub login: Option<String>,
    /// Token to store in the OS keyring.
    pub token: SecretToken,
    /// Where the token was read from.
    pub source: GlabTokenSource,
    /// Scopes reported by `glab`, for display only.
    pub scopes: Vec<String>,
}

impl fmt::Debug for GlabAccountCandidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GlabAccountCandidate")
            .field("host", &self.host)
            .field("login", &self.login)
            .field("token", &self.token)
            .field("source", &self.source)
            .field("scopes", &self.scopes)
            .finish()
    }
}

impl GlabAccountCandidate {
    /// Canonical Hallmark account ID (`gitlab/{host}/{login}`).
    pub fn account_id(&self) -> AccountId {
        AccountId::new(ForgeKind::GitLab, &self.host, self.login.as_deref())
    }
}

/// Non-secret account row for the import consent UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlabAccountPreview {
    /// Canonical account ID.
    pub account_id: String,
    /// GitLab host.
    pub host: String,
    /// Login, when known.
    pub login: Option<String>,
    /// Where the token can be read from.
    pub source: GlabTokenSource,
    /// Scopes reported by `glab`, for display only.
    pub scopes: Vec<String>,
}

/// Non-secret list of importable `glab` accounts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlabImportPreview {
    /// Accounts that would be imported.
    pub accounts: Vec<GlabAccountPreview>,
}

impl GlabImportPreview {
    /// Build a preview from candidates, discarding every token value.
    pub fn from_candidates(candidates: &[GlabAccountCandidate]) -> Self {
        Self {
            accounts: candidates
                .iter()
                .map(|candidate| GlabAccountPreview {
                    account_id: candidate.account_id().as_str().to_owned(),
                    host: candidate.host.clone(),
                    login: candidate.login.clone(),
                    source: candidate.source,
                    scopes: candidate.scopes.clone(),
                })
                .collect(),
        }
    }

    /// Confirm importing every account in this preview.
    pub fn confirm(&self) -> GlabImportConfirmation {
        GlabImportConfirmation {
            account_ids: self
                .accounts
                .iter()
                .map(|account| account.account_id.clone())
                .collect(),
        }
    }

    /// Confirm importing a subset of this preview's accounts.
    pub fn confirm_selected(&self, account_ids: &[&str]) -> GlabImportConfirmation {
        GlabImportConfirmation {
            account_ids: self
                .accounts
                .iter()
                .filter(|account| account_ids.contains(&account.account_id.as_str()))
                .map(|account| account.account_id.clone())
                .collect(),
        }
    }
}

/// Proof that the person saw a [`GlabImportPreview`] and approved import.
///
/// The field is private so callers cannot construct one without a preview; the
/// importer verifies the confirmed IDs against the freshly discovered candidates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlabImportConfirmation {
    account_ids: Vec<String>,
}

impl GlabImportConfirmation {
    /// Canonical IDs the person approved.
    pub fn account_ids(&self) -> &[String] {
        &self.account_ids
    }

    pub(crate) fn allows(&self, preview: &GlabImportPreview) -> bool {
        !self.account_ids.is_empty()
            && self.account_ids.iter().all(|id| {
                preview
                    .accounts
                    .iter()
                    .any(|account| &account.account_id == id)
            })
    }
}

/// One parsed host entry from `glab auth status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlabStatusEntry {
    /// Host name.
    pub host: String,
    /// Login, when printed by `glab`.
    pub login: Option<String>,
    /// Scopes printed by `glab`, when available.
    pub scopes: Vec<String>,
}

/// Captured output of a read-only `glab` command.
#[derive(Clone, Debug, Default)]
pub struct GlabCliOutput {
    /// Standard output (may contain a token for `glab auth token`).
    pub stdout: String,
    /// Standard error, never shown verbatim in errors or logs.
    pub stderr: String,
    /// Process exit status, when available.
    pub status: Option<i32>,
}

impl fmt::Display for GlabCliOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GlabCliOutput(<redacted>)")
    }
}

/// Abstraction over read-only `glab` CLI calls for tests and real execution.
///
/// Only `auth status` and `auth token --hostname <host>` are permitted; any other
/// invocation fails with [`GlabImportError::UnsafeCommand`].
pub trait GlabCliRunner: fmt::Debug + Send + Sync {
    /// Run a read-only `glab` command and capture its output.
    fn run(&self, args: &[String]) -> Result<GlabCliOutput, GlabImportError>;
}

/// Adapt a closure into a [`GlabCliRunner`] (used by tests).
#[derive(Clone)]
pub struct FnGlabCliRunner<F> {
    f: F,
}

impl<F> fmt::Debug for FnGlabCliRunner<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FnGlabCliRunner")
    }
}

impl<F> FnGlabCliRunner<F>
where
    F: Fn(&[String]) -> Result<GlabCliOutput, GlabImportError> + Send + Sync,
{
    /// Wrap `f` as a read-only CLI runner.
    pub fn new(f: F) -> Self {
        Self { f }
    }
}

impl<F> GlabCliRunner for FnGlabCliRunner<F>
where
    F: Fn(&[String]) -> Result<GlabCliOutput, GlabImportError> + Send + Sync,
{
    fn run(&self, args: &[String]) -> Result<GlabCliOutput, GlabImportError> {
        ensure_read_only_args(args)?;
        (self.f)(args)
    }
}

/// Real `glab` subprocess runner. Never interactive, never mutating `glab` state.
#[derive(Clone, Debug)]
pub struct ProcessGlabCliRunner {
    binary: String,
}

impl ProcessGlabCliRunner {
    /// Use the `glab` executable from `PATH`.
    pub fn system() -> Self {
        Self {
            binary: "glab".to_owned(),
        }
    }

    /// Use an explicit executable path (useful for tests).
    pub fn with_binary(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
        }
    }
}

impl GlabCliRunner for ProcessGlabCliRunner {
    fn run(&self, args: &[String]) -> Result<GlabCliOutput, GlabImportError> {
        let command_name = ensure_read_only_args(args)?;
        let mut command = Command::new(&self.binary);
        command
            .args(args)
            .env("CI", "true")
            .env("NO_COLOR", "1")
            .env("TERM", "dumb")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = command.spawn().map_err(|error| {
            GlabImportError::CliUnavailable(sanitize_detail(&error.to_string()))
        })?;
        let waiter = Arc::new(Mutex::new(Some(child)));
        let thread_waiter = Arc::clone(&waiter);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let child = thread_waiter
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(child) = child {
                let result = child.wait_with_output();
                let _ = tx.send(result);
            }
        });
        let output = rx
            .recv_timeout(CLI_TIMEOUT)
            .map_err(|_| GlabImportError::CliTimeout)?
            .map_err(|error| {
                GlabImportError::CliUnavailable(sanitize_detail(&error.to_string()))
            })?;
        drop(waiter);
        let status = output.status.code();
        if !output.status.success() {
            return Err(GlabImportError::CliFailed {
                command: command_name,
                status,
            });
        }
        Ok(GlabCliOutput {
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            status,
        })
    }
}

/// Validate that `args` is strictly read-only and return its command name.
fn ensure_read_only_args(args: &[String]) -> Result<&'static str, GlabImportError> {
    match args {
        [subcommand, action] if subcommand == "auth" && action == "status" => Ok("auth status"),
        [subcommand, action, flag, host]
            if subcommand == "auth" && action == "token" && flag == "--hostname" =>
        {
            validate_host(host)?;
            Ok("auth token")
        }
        [subcommand, action, arg]
            if subcommand == "auth" && action == "token" && arg.starts_with("--hostname=") =>
        {
            validate_host(&arg["--hostname=".len()..])?;
            Ok("auth token")
        }
        _ => Err(GlabImportError::UnsafeCommand),
    }
}

fn validate_host(host: &str) -> Result<(), GlabImportError> {
    if host.is_empty()
        || host.starts_with('-')
        || host.contains(char::is_whitespace)
        || host.contains(['/', '\\', '\0'])
    {
        return Err(GlabImportError::UnsafeCommand);
    }
    Ok(())
}

fn sanitize_detail(raw: &str) -> String {
    raw.chars()
        .take(120)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Discover and import host-scoped `glab` tokens.
#[derive(Clone, Debug)]
pub struct GlabImporter {
    config_path: Option<PathBuf>,
    glab_binary: String,
    runner: Arc<dyn GlabCliRunner>,
}

impl Default for GlabImporter {
    fn default() -> Self {
        Self::system()
    }
}

impl GlabImporter {
    /// Read `glab`'s config file and, if needed, run read-only `glab` commands.
    pub fn system() -> Self {
        Self {
            config_path: None,
            glab_binary: "glab".to_owned(),
            runner: Arc::new(ProcessGlabCliRunner::system()),
        }
    }

    /// Override the `config.yml` path (used for tests and custom setups).
    pub fn with_config_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.config_path = Some(path.into());
        self
    }

    /// Override the read-only CLI runner (used by tests).
    pub fn with_runner(mut self, runner: Arc<dyn GlabCliRunner>) -> Self {
        self.runner = runner;
        self
    }

    /// Override the `glab` executable name/path.
    pub fn with_glab_binary(mut self, binary: impl Into<String>) -> Self {
        self.glab_binary = binary.into();
        self
    }

    /// Explicit config path override, if any.
    pub fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    /// Configured `glab` executable.
    pub fn glab_binary(&self) -> &str {
        &self.glab_binary
    }

    /// Discover host-scoped tokens without importing or changing anything.
    ///
    /// `config.yml` is preferred; the read-only CLI is used only when no tokens
    /// were found in the config file.
    pub fn discover(&self) -> Result<Vec<GlabAccountCandidate>, GlabImportError> {
        let mut candidates = Vec::new();
        let path = self.config_path.clone().or_else(default_config_path);
        if let Some(path) = path
            && path.is_file()
        {
            let text = std::fs::read_to_string(&path)
                .map_err(|_| GlabImportError::ConfigParse { line: 1 })?;
            for host in parse_glab_config_yaml(&text)? {
                if let Some(token) = host.token {
                    candidates.push(GlabAccountCandidate {
                        host: host.host,
                        login: host.user,
                        token,
                        source: GlabTokenSource::ConfigFile,
                        scopes: Vec::new(),
                    });
                }
            }
        }

        if candidates.is_empty() {
            let status = self.runner.run(&["auth".to_owned(), "status".to_owned()])?;
            for entry in parse_glab_auth_status(&status.stdout) {
                let token_output = self.runner.run(&[
                    "auth".to_owned(),
                    "token".to_owned(),
                    "--hostname".to_owned(),
                    entry.host.clone(),
                ])?;
                let token = token_output.stdout.trim();
                if token.is_empty() || token.contains(char::is_whitespace) || token.contains('\0') {
                    return Err(GlabImportError::InvalidToken);
                }
                candidates.push(GlabAccountCandidate {
                    host: entry.host,
                    login: entry.login,
                    token: SecretToken::new(token),
                    source: GlabTokenSource::Cli,
                    scopes: entry.scopes,
                });
            }
        }

        if candidates.is_empty() {
            return Err(GlabImportError::NoAccounts);
        }
        Ok(candidates)
    }

    /// Non-secret preview of the accounts available for one-click import.
    pub fn preview(&self) -> Result<GlabImportPreview, GlabImportError> {
        Ok(GlabImportPreview::from_candidates(&self.discover()?))
    }

    /// Import tokens into `creds` after the person confirmed `confirmation`.
    ///
    /// Returns the non-secret list of imported accounts. Blocking; call off the
    /// UI thread.
    pub fn import_confirmed(
        &self,
        creds: &ForgeCredentials,
        confirmation: GlabImportConfirmation,
    ) -> Result<Vec<GlabAccountPreview>, GlabImportError> {
        let candidates = self.discover()?;
        let preview = GlabImportPreview::from_candidates(&candidates);
        if !confirmation.allows(&preview) {
            return Err(GlabImportError::ImportNotConfirmed);
        }
        let selected: Vec<&GlabAccountCandidate> = candidates
            .iter()
            .filter(|candidate| {
                confirmation
                    .account_ids
                    .iter()
                    .any(|id| id == candidate.account_id().as_str())
            })
            .collect();
        for candidate in &selected {
            creds.set_token(candidate.account_id().as_str(), candidate.token.clone())?;
        }
        Ok(selected
            .into_iter()
            .map(|candidate| preview_row(candidate, &preview))
            .collect())
    }

    /// Import confirmed tokens off the UI thread via `AsyncCredentialStore`.
    pub async fn import_confirmed_async(
        &self,
        creds: &ForgeCredentials,
        confirmation: GlabImportConfirmation,
    ) -> Result<Vec<GlabAccountPreview>, GlabImportError> {
        let candidates = self.discover()?;
        let preview = GlabImportPreview::from_candidates(&candidates);
        if !confirmation.allows(&preview) {
            return Err(GlabImportError::ImportNotConfirmed);
        }
        let selected: Vec<&GlabAccountCandidate> = candidates
            .iter()
            .filter(|candidate| {
                confirmation
                    .account_ids
                    .iter()
                    .any(|id| id == candidate.account_id().as_str())
            })
            .collect();
        let store = creds.async_store();
        for candidate in &selected {
            store
                .set_token(
                    candidate.account_id().as_str().to_owned(),
                    candidate.token.clone(),
                )
                .await?;
        }
        Ok(selected
            .into_iter()
            .map(|candidate| preview_row(candidate, &preview))
            .collect())
    }
}

fn preview_row(
    candidate: &GlabAccountCandidate,
    preview: &GlabImportPreview,
) -> GlabAccountPreview {
    let account_id = candidate.account_id();
    let id = account_id.as_str();
    preview
        .accounts
        .iter()
        .find(|row| row.account_id == id)
        .cloned()
        .unwrap_or(GlabAccountPreview {
            account_id: id.to_owned(),
            host: candidate.host.clone(),
            login: candidate.login.clone(),
            source: candidate.source,
            scopes: candidate.scopes.clone(),
        })
}

/// Locate `glab`'s `config.yml`, honoring `GLAB_CONFIG_DIR` and `XDG_CONFIG_HOME`.
pub fn default_config_path() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dir) = std::env::var_os("GLAB_CONFIG_DIR") {
        candidates.push(PathBuf::from(dir).join("config.yml"));
    }
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        candidates.push(PathBuf::from(dir).join("glab-cli").join("config.yml"));
    }
    if let Some(dir) = std::env::var_os("APPDATA") {
        candidates.push(PathBuf::from(dir).join("glab-cli").join("config.yml"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(
            PathBuf::from(home)
                .join(".config")
                .join("glab-cli")
                .join("config.yml"),
        );
    }
    candidates.into_iter().find(|path| path.is_file())
}

/// Parse the `hosts:` section (or legacy root-level token) of `glab`'s `config.yml`.
///
/// Tolerates comments, quoted scalars, arbitrary key order and extra keys; never
/// embeds a token value in error messages.
pub fn parse_glab_config_yaml(text: &str) -> Result<Vec<GlabHostConfig>, GlabImportError> {
    let mut hosts: Vec<GlabHostConfig> = Vec::new();
    let mut in_hosts = false;
    let mut host_indent: Option<usize> = None;
    let mut current: Option<GlabHostConfig> = None;
    let mut root_token: Option<SecretToken> = None;
    let mut root_user: Option<String> = None;
    let mut root_api_host: Option<String> = None;

    for (index, raw_line) in text.lines().enumerate() {
        let line_number = index + 1;
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - trimmed.len();
        let Some((key, value)) = split_yaml_key_value(trimmed) else {
            return Err(GlabImportError::ConfigParse { line: line_number });
        };

        if indent == 0 {
            if let Some(previous) = current.take() {
                hosts.push(previous);
            }
            in_hosts = key == "hosts";
            host_indent = None;
            if !in_hosts {
                match key {
                    "token" => root_token = parse_token(value, line_number)?,
                    "user" => root_user = unquote_scalar(value),
                    "api_host" => root_api_host = unquote_scalar(value),
                    _ => {}
                }
            }
            continue;
        }

        if !in_hosts {
            continue;
        }

        let is_host_line = value.is_empty() && host_indent.is_none_or(|h| indent <= h);
        if is_host_line {
            if let Some(previous) = current.take() {
                hosts.push(previous);
            }
            let host = unquote_scalar(key)
                .filter(|host| valid_host(host))
                .ok_or(GlabImportError::ConfigParse { line: line_number })?;
            host_indent = Some(indent);
            current = Some(GlabHostConfig {
                host,
                token: None,
                user: None,
                api_host: None,
            });
            continue;
        }

        if let Some(host) = current.as_mut() {
            match key {
                "token" => host.token = parse_token(value, line_number)?,
                "user" | "username" => host.user = unquote_scalar(value),
                "api_host" => host.api_host = unquote_scalar(value),
                _ => {}
            }
        }
    }

    if let Some(previous) = current {
        hosts.push(previous);
    }
    if let Some(token) = root_token {
        let host = root_api_host.unwrap_or_else(|| "gitlab.com".to_owned());
        if valid_host(&host) {
            hosts.push(GlabHostConfig {
                host,
                token: Some(token),
                user: root_user,
                api_host: None,
            });
        }
    }
    hosts.sort_by(|a, b| a.host.cmp(&b.host));
    Ok(hosts)
}

/// Split `key: value` on the first colon outside single/double quotes.
///
/// Needed for quoted host keys containing ports, e.g. `'gitlab.example:8443':`.
pub(crate) fn split_yaml_key_value(line: &str) -> Option<(&str, &str)> {
    let mut quote: Option<char> = None;
    for (index, c) in line.char_indices() {
        match (quote, c) {
            (Some('"'), '"') | (Some('\''), '\'') => quote = None,
            (None, '"' | '\'') => quote = Some(c),
            (None, ':') => return Some((line[..index].trim(), line[index + 1..].trim())),
            _ => {}
        }
    }
    None
}

fn valid_host(host: &str) -> bool {
    !host.is_empty() && !host.contains(char::is_whitespace) && !host.contains(['/', '\\', '\0'])
}

fn parse_token(raw: &str, line: usize) -> Result<Option<SecretToken>, GlabImportError> {
    match unquote_scalar(raw) {
        Some(token) if !token.is_empty() => Ok(Some(SecretToken::new(token))),
        Some(_) => Ok(None),
        None => Err(GlabImportError::ConfigParse { line }),
    }
}

/// Strip YAML quotes and inline comments from a scalar value.
pub(crate) fn unquote_scalar(raw: &str) -> Option<String> {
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

/// Parse the host entries printed by `glab auth status`.
pub fn parse_glab_auth_status(text: &str) -> Vec<GlabStatusEntry> {
    let stripped = strip_ansi(text);
    let mut entries: Vec<GlabStatusEntry> = Vec::new();
    let mut current_host: Option<String> = None;

    for raw_line in stripped.lines() {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let content = strip_bullet(trimmed);

        if indent == 0 && !content.contains(char::is_whitespace) {
            let host = content.trim_end_matches(':').trim();
            if valid_host(host) && !host.is_empty() {
                current_host = Some(host.to_owned());
            }
            continue;
        }

        if let Some(rest) = content.strip_prefix("Logged in to ") {
            let mut words = rest.split_whitespace();
            if let Some(host) = words.next() {
                let entry = ensure_entry(&mut entries, host);
                // Format: "Logged in to gitlab.com as alice (keyring)"
                let remaining: Vec<&str> = words.collect();
                if remaining.first().copied() == Some("as")
                    && let Some(login) = remaining.get(1)
                {
                    entry.login = Some((*login).to_owned());
                }
                current_host = Some(host.to_owned());
            }
            continue;
        }
        if let Some(rest) = content.strip_prefix("Token scopes:")
            && let Some(host) = current_host.as_deref()
        {
            let entry = ensure_entry(&mut entries, host);
            for token in rest.split(',') {
                let scope = token.trim().trim_matches('\'').trim_matches('"');
                if !scope.is_empty() && !entry.scopes.contains(&scope.to_owned()) {
                    entry.scopes.push(scope.to_owned());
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

fn ensure_entry<'a>(entries: &'a mut Vec<GlabStatusEntry>, host: &str) -> &'a mut GlabStatusEntry {
    if let Some(index) = entries.iter().position(|entry| entry.host == host) {
        return &mut entries[index];
    }
    entries.push(GlabStatusEntry {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::{MemoryCredentialStore, NoopCredentialObserver};

    const EXAMPLE_TOKEN: &str = "glpat-EXAMPLE_NOT_A_SECRET";
    const EXAMPLE_TOKEN_2: &str = "glpat-SECOND_EXAMPLE_ONLY";

    #[test]
    fn argv_allowlist_rejects_everything_except_read_only_status_and_token() {
        let allowed: &[&[&str]] = &[
            &["auth", "status"],
            &["auth", "token", "--hostname", "gitlab.com"],
            &["auth", "token", "--hostname=gitlab.example.com:8443"],
        ];
        for args in allowed {
            let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            assert!(
                ensure_read_only_args(&owned).is_ok(),
                "expected allowed: {args:?}"
            );
        }
        let rejected: &[&[&str]] = &[
            &[],
            &["auth"],
            &["auth", "login"],
            &["auth", "logout"],
            &["auth", "set"],
            &["auth", "refresh"],
            &["config", "get", "token"],
            &["auth", "token", "--hostname", "--evil"],
            &["auth", "token", "--hostname", "gitlab.com", "--write"],
            &["auth", "status", "--extra"],
        ];
        for args in rejected {
            let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            assert!(
                matches!(
                    ensure_read_only_args(&owned),
                    Err(GlabImportError::UnsafeCommand)
                ),
                "expected rejection: {args:?}"
            );
        }
    }

    #[test]
    fn fn_runner_enforces_allowlist_before_calling_closure() {
        let runner = FnGlabCliRunner::new(|args| {
            assert_eq!(args, &["auth", "status"]);
            Ok(GlabCliOutput::default())
        });
        assert!(runner.run(&["auth".into(), "status".into()]).is_ok());
        assert!(matches!(
            runner.run(&["auth".into(), "login".into()]),
            Err(GlabImportError::UnsafeCommand)
        ));
    }

    #[test]
    fn cli_output_display_is_redacted() {
        let output = GlabCliOutput {
            stdout: format!("secret {EXAMPLE_TOKEN}"),
            stderr: "some failure".to_owned(),
            status: Some(1),
        };
        assert_eq!(output.to_string(), "GlabCliOutput(<redacted>)");
        assert!(!format!("{output:?}").is_empty());
    }

    #[test]
    fn parse_nested_hosts_config_and_legacy_root_token() {
        let yaml = format!(
            "hosts:\n  gitlab.com:\n    token: {EXAMPLE_TOKEN} # inline comment\n    user: alice\n    api_host: gitlab.com\n    git_protocol: ssh\n  'gitlab.example.com:8443':\n    token: \"{EXAMPLE_TOKEN_2}\"\n    user: bob\n"
        );
        let hosts = parse_glab_config_yaml(&yaml).unwrap();
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].host, "gitlab.com");
        assert_eq!(hosts[0].token.as_ref().unwrap().expose(), EXAMPLE_TOKEN);
        assert_eq!(hosts[0].user.as_deref(), Some("alice"));
        assert_eq!(hosts[1].host, "gitlab.example.com:8443");
        assert_eq!(hosts[1].token.as_ref().unwrap().expose(), EXAMPLE_TOKEN_2);
        assert_eq!(hosts[1].user.as_deref(), Some("bob"));
        assert!(!format!("{hosts:?}").contains(EXAMPLE_TOKEN));
        assert!(!format!("{hosts:?}").contains(EXAMPLE_TOKEN_2));

        let legacy = format!(
            "api_protocol: https\napi_host: gitlab.corp.example\ntoken: {EXAMPLE_TOKEN}\nuser: carol\n"
        );
        let hosts = parse_glab_config_yaml(&legacy).unwrap();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].host, "gitlab.corp.example");
        assert_eq!(hosts[0].user.as_deref(), Some("carol"));
    }

    #[test]
    fn parse_glab_auth_status_with_ansi_and_bullets() {
        let status = "\x1b[32mgitlab.com\x1b[0m\n  ✓ Logged in to gitlab.com as alice (keyring)\n  ✓ Token scopes: api, read_user\n\ngitlab.corp.example\n  ✓ Logged in to gitlab.corp.example as carol (keyring)\n";
        let entries = parse_glab_auth_status(status);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].host, "gitlab.com");
        assert_eq!(entries[0].login.as_deref(), Some("alice"));
        assert_eq!(entries[0].scopes, vec!["api", "read_user"]);
        assert_eq!(entries[1].host, "gitlab.corp.example");
        assert_eq!(entries[1].login.as_deref(), Some("carol"));
    }

    #[test]
    fn discovery_prefers_config_then_falls_back_to_read_only_cli() {
        let config = std::env::temp_dir().join(format!(
            "hallmark-glab-unit-config-{}.yml",
            std::process::id()
        ));
        std::fs::write(
            &config,
            format!("hosts:\n  gitlab.com:\n    token: {EXAMPLE_TOKEN}\n    user: alice\n"),
        )
        .unwrap();
        let runner = Arc::new(FnGlabCliRunner::new(|_| {
            panic!("config file should avoid spawning glab")
        }));
        let importer = GlabImporter::system()
            .with_config_path(&config)
            .with_runner(runner.clone());
        let candidates = importer.discover().unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].source, GlabTokenSource::ConfigFile);
        assert_eq!(
            candidates[0].account_id(),
            AccountId::new(ForgeKind::GitLab, "gitlab.com", Some("alice"))
        );
        assert!(!format!("{candidates:?}").contains(EXAMPLE_TOKEN));

        // With no config tokens, only the read-only CLI is used.
        let cli_runner = Arc::new(FnGlabCliRunner::new(|args| {
            let parts: Vec<&str> = args.iter().map(String::as_str).collect();
            match parts.as_slice() {
                ["auth", "status"] => Ok(GlabCliOutput {
                    stdout:
                        "gitlab.corp.example\n  ✓ Logged in to gitlab.corp.example as bob (keyring)\n"
                            .to_owned(),
                    ..GlabCliOutput::default()
                }),
                ["auth", "token", "--hostname", host] => {
                    assert_eq!(*host, "gitlab.corp.example");
                    Ok(GlabCliOutput {
                        stdout: format!("{EXAMPLE_TOKEN_2}\n"),
                        ..GlabCliOutput::default()
                    })
                }
                _ => panic!("unexpected args: {args:?}"),
            }
        }));
        let importer = GlabImporter::system()
            .with_config_path(config.with_extension("missing"))
            .with_runner(cli_runner);
        let preview = importer.preview().unwrap();
        assert_eq!(preview.accounts.len(), 1);
        assert_eq!(preview.accounts[0].source, GlabTokenSource::Cli);
        assert_eq!(
            preview.accounts[0].account_id,
            "gitlab/gitlab.corp.example/bob"
        );
        assert!(
            !serde_json::to_string(&preview)
                .unwrap()
                .contains(EXAMPLE_TOKEN_2)
        );

        let creds = ForgeCredentials::new(
            Arc::new(MemoryCredentialStore::new()),
            Arc::new(NoopCredentialObserver),
        );
        assert!(matches!(
            importer.import_confirmed(&creds, preview.confirm_selected(&[])),
            Err(GlabImportError::ImportNotConfirmed)
        ));
        let imported = importer
            .import_confirmed(&creds, preview.confirm())
            .unwrap();
        assert_eq!(imported.len(), 1);
        assert_eq!(
            creds
                .token("gitlab/gitlab.corp.example/bob")
                .unwrap()
                .unwrap()
                .expose(),
            EXAMPLE_TOKEN_2
        );
        let _ = std::fs::remove_file(&config);
    }
}

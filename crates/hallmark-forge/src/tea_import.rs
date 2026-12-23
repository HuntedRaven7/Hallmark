//! Optional, read-only `tea` (Gitea CLI) credential import (issue #54).
//!
//! `tea` keeps host-scoped tokens in `config.yml` under a `default:` (or `hosts:`)
//! section, or as top-level `host: { user, token }` blocks. Hallmark parses that
//! file without ever writing to it, and can optionally call read-only `tea whoami`
//! to resolve a login when the config has a token without a `user` field.
//!
//! The [`TeaCliRunner`] boundary permits **only** the argv `["whoami"]`; no
//! interactive login or config mutation is possible. Import requires explicit
//! confirmation of a non-secret [`TeaImportPreview`] (see
//! [`TeaImportPreview::confirm`]) before tokens are placed in [`ForgeCredentials`].

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::accounts::AccountId;
use crate::credentials::{CredentialError, ForgeCredentials, SecretToken};
use crate::glab_import::unquote_scalar;
use hallmark_core::ForgeKind;

const CLI_TIMEOUT: Duration = Duration::from_secs(10);

/// Errors from `tea` credential import. Never contain a token or raw CLI output.
#[derive(Debug, Error)]
pub enum TeaImportError {
    /// The CLI was asked to run anything other than read-only `tea whoami`.
    #[error("refusing to run non-read-only tea command")]
    UnsafeCommand,
    /// The `tea` executable could not be started.
    #[error("could not start tea: {0}")]
    CliUnavailable(String),
    /// Read-only `tea whoami` exited unsuccessfully.
    #[error("tea whoami failed (exit status {status:?})")]
    CliFailed {
        /// Process exit status, when available.
        status: Option<i32>,
    },
    /// Read-only `tea whoami` exceeded the timeout.
    #[error("tea command timed out")]
    CliTimeout,
    /// `config.yml` could not be read or parsed.
    #[error("could not parse tea config.yml at line {line}")]
    ConfigParse {
        /// 1-based line number of the offending line.
        line: usize,
    },
    /// `tea` returned an empty or malformed token.
    #[error("tea returned an empty or malformed token")]
    InvalidToken,
    /// No host-scoped tokens were found.
    #[error("no tea accounts with tokens were found")]
    NoAccounts,
    /// Import was attempted without confirming the displayed preview.
    #[error("tea import was not confirmed by the user")]
    ImportNotConfirmed,
    /// Credential storage failed.
    #[error("credential storage failed: {0}")]
    Credential(#[from] CredentialError),
}

/// Where an imported `tea` token came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeaTokenSource {
    /// Read-only parse of `tea`'s `config.yml`.
    ConfigFile,
    /// Login resolved via read-only `tea whoami`.
    Cli,
}

/// Infer the forge kind for a host configured in `tea`.
///
/// Codeberg (and `forgejo.org`) run Forgejo; all other `tea` hosts default to
/// Gitea (including `gitea.com` and self-hosted instances).
pub fn forge_for_tea_host(host: &str) -> ForgeKind {
    match crate::accounts::normalize_host(host).as_str() {
        "codeberg.org" | "forgejo.org" => ForgeKind::Forgejo,
        _ => ForgeKind::Gitea,
    }
}

/// One host's entry in `tea`'s `config.yml`. `Debug` redacts the token.
#[derive(Clone)]
pub struct TeaHostConfig {
    /// Host name, e.g. `gitea.com` or `codeberg.org`.
    pub host: String,
    /// Token for this host, if present in the config file.
    pub token: Option<SecretToken>,
    /// Login name, if present.
    pub user: Option<String>,
}

impl fmt::Debug for TeaHostConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TeaHostConfig")
            .field("host", &self.host)
            .field("token", &self.token)
            .field("user", &self.user)
            .finish()
    }
}

/// One host-scoped token discovered from `tea` (secret; `Debug` redacted).
#[derive(Clone)]
pub struct TeaAccountCandidate {
    /// Forge host.
    pub host: String,
    /// Login, when known from config or `tea whoami`.
    pub login: Option<String>,
    /// Token to store in the OS keyring.
    pub token: SecretToken,
    /// Where the login/token was read from.
    pub source: TeaTokenSource,
}

impl fmt::Debug for TeaAccountCandidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TeaAccountCandidate")
            .field("host", &self.host)
            .field("login", &self.login)
            .field("token", &self.token)
            .field("source", &self.source)
            .finish()
    }
}

impl TeaAccountCandidate {
    /// Canonical Hallmark account ID (`gitea/{host}/{login}` or
    /// `forgejo/{host}/{login}` for Codeberg).
    pub fn account_id(&self) -> AccountId {
        AccountId::new(
            forge_for_tea_host(&self.host),
            &self.host,
            self.login.as_deref(),
        )
    }
}

/// Non-secret account row for the import consent UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeaAccountPreview {
    /// Canonical account ID.
    pub account_id: String,
    /// Forge kind.
    pub forge: ForgeKind,
    /// Forge host.
    pub host: String,
    /// Login, when known.
    pub login: Option<String>,
    /// Where the token/login was read from.
    pub source: TeaTokenSource,
}

/// Non-secret list of importable `tea` accounts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeaImportPreview {
    /// Accounts that would be imported.
    pub accounts: Vec<TeaAccountPreview>,
}

impl TeaImportPreview {
    /// Build a preview from candidates, discarding every token value.
    pub fn from_candidates(candidates: &[TeaAccountCandidate]) -> Self {
        Self {
            accounts: candidates
                .iter()
                .map(|candidate| TeaAccountPreview {
                    account_id: candidate.account_id().as_str().to_owned(),
                    forge: forge_for_tea_host(&candidate.host),
                    host: candidate.host.clone(),
                    login: candidate.login.clone(),
                    source: candidate.source,
                })
                .collect(),
        }
    }

    /// Confirm importing every account in this preview.
    pub fn confirm(&self) -> TeaImportConfirmation {
        TeaImportConfirmation {
            account_ids: self
                .accounts
                .iter()
                .map(|account| account.account_id.clone())
                .collect(),
        }
    }

    /// Confirm importing a subset of this preview's accounts.
    pub fn confirm_selected(&self, account_ids: &[&str]) -> TeaImportConfirmation {
        TeaImportConfirmation {
            account_ids: self
                .accounts
                .iter()
                .filter(|account| account_ids.contains(&account.account_id.as_str()))
                .map(|account| account.account_id.clone())
                .collect(),
        }
    }
}

/// Proof that the person saw a [`TeaImportPreview`] and approved import.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TeaImportConfirmation {
    account_ids: Vec<String>,
}

impl TeaImportConfirmation {
    /// Canonical IDs the person approved.
    pub fn account_ids(&self) -> &[String] {
        &self.account_ids
    }

    pub(crate) fn allows(&self, preview: &TeaImportPreview) -> bool {
        !self.account_ids.is_empty()
            && self.account_ids.iter().all(|id| {
                preview
                    .accounts
                    .iter()
                    .any(|account| &account.account_id == id)
            })
    }
}

/// Captured output of a read-only `tea` command.
#[derive(Clone, Debug, Default)]
pub struct TeaCliOutput {
    /// Standard output (may contain user metadata, never logged verbatim).
    pub stdout: String,
    /// Standard error, never shown verbatim in errors or logs.
    pub stderr: String,
    /// Process exit status, when available.
    pub status: Option<i32>,
}

impl fmt::Display for TeaCliOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TeaCliOutput(<redacted>)")
    }
}

/// Abstraction over read-only `tea` CLI calls for tests and real execution.
///
/// Only the exact argv `["whoami"]` is permitted; every other invocation is
/// rejected with [`TeaImportError::UnsafeCommand`].
pub trait TeaCliRunner: fmt::Debug + Send + Sync {
    /// Run read-only `tea whoami` and capture its output.
    fn run(&self, args: &[String]) -> Result<TeaCliOutput, TeaImportError>;
}

/// Adapt a closure into a [`TeaCliRunner`] (used by tests).
#[derive(Clone)]
pub struct FnTeaCliRunner<F> {
    f: F,
}

impl<F> fmt::Debug for FnTeaCliRunner<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FnTeaCliRunner")
    }
}

impl<F> FnTeaCliRunner<F>
where
    F: Fn(&[String]) -> Result<TeaCliOutput, TeaImportError> + Send + Sync,
{
    /// Wrap `f` as a read-only CLI runner.
    pub fn new(f: F) -> Self {
        Self { f }
    }
}

impl<F> TeaCliRunner for FnTeaCliRunner<F>
where
    F: Fn(&[String]) -> Result<TeaCliOutput, TeaImportError> + Send + Sync,
{
    fn run(&self, args: &[String]) -> Result<TeaCliOutput, TeaImportError> {
        ensure_read_only_args(args)?;
        (self.f)(args)
    }
}

/// Real `tea` subprocess runner. Never interactive, never mutating `tea` state.
#[derive(Clone, Debug)]
pub struct ProcessTeaCliRunner {
    binary: String,
}

impl ProcessTeaCliRunner {
    /// Use the `tea` executable from `PATH`.
    pub fn system() -> Self {
        Self {
            binary: "tea".to_owned(),
        }
    }

    /// Use an explicit executable path (useful for tests).
    pub fn with_binary(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
        }
    }
}

impl TeaCliRunner for ProcessTeaCliRunner {
    fn run(&self, args: &[String]) -> Result<TeaCliOutput, TeaImportError> {
        ensure_read_only_args(args)?;
        let mut command = Command::new(&self.binary);
        command
            .args(args)
            .env("CI", "true")
            .env("NO_COLOR", "1")
            .env("TERM", "dumb")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = command
            .spawn()
            .map_err(|error| TeaImportError::CliUnavailable(sanitize_detail(&error.to_string())))?;
        let waiter = Arc::new(Mutex::new(Some(child)));
        let thread_waiter = Arc::clone(&waiter);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let child = thread_waiter
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(child) = child {
                let _ = tx.send(child.wait_with_output());
            }
        });
        let output = rx
            .recv_timeout(CLI_TIMEOUT)
            .map_err(|_| TeaImportError::CliTimeout)?
            .map_err(|error| TeaImportError::CliUnavailable(sanitize_detail(&error.to_string())))?;
        drop(waiter);
        let status = output.status.code();
        if !output.status.success() {
            return Err(TeaImportError::CliFailed { status });
        }
        Ok(TeaCliOutput {
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            status,
        })
    }
}

/// Validate that `args` is strictly the read-only `whoami` query.
fn ensure_read_only_args(args: &[String]) -> Result<(), TeaImportError> {
    match args {
        [subcommand] if subcommand == "whoami" => Ok(()),
        _ => Err(TeaImportError::UnsafeCommand),
    }
}

fn sanitize_detail(raw: &str) -> String {
    raw.chars()
        .take(120)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Discover and import host-scoped `tea` tokens.
#[derive(Clone, Debug)]
pub struct TeaImporter {
    config_path: Option<PathBuf>,
    tea_binary: String,
    runner: Arc<dyn TeaCliRunner>,
}

impl Default for TeaImporter {
    fn default() -> Self {
        Self::system()
    }
}

impl TeaImporter {
    /// Read `tea`'s config file and, when needed, run read-only `tea whoami`.
    pub fn system() -> Self {
        Self {
            config_path: None,
            tea_binary: "tea".to_owned(),
            runner: Arc::new(ProcessTeaCliRunner::system()),
        }
    }

    /// Override the `config.yml` path (used for tests and custom setups).
    pub fn with_config_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.config_path = Some(path.into());
        self
    }

    /// Override the read-only CLI runner (used by tests).
    pub fn with_runner(mut self, runner: Arc<dyn TeaCliRunner>) -> Self {
        self.runner = runner;
        self
    }

    /// Override the `tea` executable name/path.
    pub fn with_tea_binary(mut self, binary: impl Into<String>) -> Self {
        self.tea_binary = binary.into();
        self
    }

    /// Explicit config path override, if any.
    pub fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    /// Configured `tea` executable.
    pub fn tea_binary(&self) -> &str {
        &self.tea_binary
    }

    /// Discover host-scoped tokens without importing or changing anything.
    ///
    /// Config entries without a `user` are enriched via read-only `tea whoami`
    /// (if the runner is available); any CLI failure is ignored so a missing
    /// `tea` binary is never a requirement.
    pub fn discover(&self) -> Result<Vec<TeaAccountCandidate>, TeaImportError> {
        let path = self.config_path.clone().or_else(default_config_path);
        let Some(path) = path.filter(|path| path.is_file()) else {
            return Err(TeaImportError::NoAccounts);
        };
        let text =
            std::fs::read_to_string(&path).map_err(|_| TeaImportError::ConfigParse { line: 1 })?;
        let hosts = parse_tea_config_yaml(&text)?;
        let mut candidates: Vec<TeaAccountCandidate> = hosts
            .into_iter()
            .filter_map(|host| {
                host.token.map(|token| TeaAccountCandidate {
                    host: host.host,
                    login: host.user,
                    token,
                    source: TeaTokenSource::ConfigFile,
                })
            })
            .collect();
        if candidates.is_empty() {
            return Err(TeaImportError::NoAccounts);
        }
        if candidates.iter().any(|candidate| candidate.login.is_none())
            && let Ok(output) = self.runner.run(&["whoami".to_owned()])
            && let Some(login) = parse_tea_whoami(&output.stdout)
        {
            for candidate in &mut candidates {
                if candidate.login.is_none() {
                    candidate.login = Some(login.clone());
                    candidate.source = TeaTokenSource::Cli;
                }
            }
        }
        Ok(candidates)
    }

    /// Non-secret preview of the accounts available for one-click import.
    pub fn preview(&self) -> Result<TeaImportPreview, TeaImportError> {
        Ok(TeaImportPreview::from_candidates(&self.discover()?))
    }

    /// Import tokens into `creds` after the person confirmed `confirmation`.
    ///
    /// Returns the non-secret list of imported accounts. Blocking; call off the
    /// UI thread.
    pub fn import_confirmed(
        &self,
        creds: &ForgeCredentials,
        confirmation: TeaImportConfirmation,
    ) -> Result<Vec<TeaAccountPreview>, TeaImportError> {
        let candidates = self.discover()?;
        let preview = TeaImportPreview::from_candidates(&candidates);
        if !confirmation.allows(&preview) {
            return Err(TeaImportError::ImportNotConfirmed);
        }
        let selected: Vec<&TeaAccountCandidate> = candidates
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
            .iter()
            .map(|candidate| preview_row(candidate, &preview))
            .collect())
    }

    /// Import confirmed tokens off the UI thread via `AsyncCredentialStore`.
    pub async fn import_confirmed_async(
        &self,
        creds: &ForgeCredentials,
        confirmation: TeaImportConfirmation,
    ) -> Result<Vec<TeaAccountPreview>, TeaImportError> {
        let candidates = self.discover()?;
        let preview = TeaImportPreview::from_candidates(&candidates);
        if !confirmation.allows(&preview) {
            return Err(TeaImportError::ImportNotConfirmed);
        }
        let selected: Vec<&TeaAccountCandidate> = candidates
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
            .iter()
            .map(|candidate| preview_row(candidate, &preview))
            .collect())
    }
}

fn preview_row(candidate: &TeaAccountCandidate, preview: &TeaImportPreview) -> TeaAccountPreview {
    let account_id = candidate.account_id();
    let id = account_id.as_str();
    preview
        .accounts
        .iter()
        .find(|row| row.account_id == id)
        .cloned()
        .unwrap_or(TeaAccountPreview {
            account_id: id.to_owned(),
            forge: forge_for_tea_host(&candidate.host),
            host: candidate.host.clone(),
            login: candidate.login.clone(),
            source: candidate.source,
        })
}

/// Locate `tea`'s `config.yml`, honoring `TEA_CONFIG_DIR` and `XDG_CONFIG_HOME`.
pub fn default_config_path() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dir) = std::env::var_os("TEA_CONFIG_DIR") {
        candidates.push(PathBuf::from(dir).join("config.yml"));
    }
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        candidates.push(PathBuf::from(dir).join("tea").join("config.yml"));
    }
    if let Some(dir) = std::env::var_os("APPDATA") {
        candidates.push(PathBuf::from(dir).join("tea").join("config.yml"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(
            PathBuf::from(home)
                .join(".config")
                .join("tea")
                .join("config.yml"),
        );
    }
    candidates.into_iter().find(|path| path.is_file())
}

/// Parse `tea`'s `config.yml`: either a `default:`/`hosts:` wrapper containing
/// host blocks, or top-level `host:` blocks alongside scalar settings.
pub fn parse_tea_config_yaml(text: &str) -> Result<Vec<TeaHostConfig>, TeaImportError> {
    let mut hosts: Vec<TeaHostConfig> = Vec::new();
    let mut wrapper: Option<String> = None;
    let mut wrapper_indent: Option<usize> = None;
    let mut current: Option<TeaHostConfig> = None;
    let mut host_indent: Option<usize> = None;

    for (index, raw_line) in text.lines().enumerate() {
        let line_number = index + 1;
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - trimmed.len();
        let Some((key, value)) = trimmed.split_once(':') else {
            return Err(TeaImportError::ConfigParse { line: line_number });
        };
        let key =
            unquote_scalar(key.trim()).ok_or(TeaImportError::ConfigParse { line: line_number })?;
        let value = value.trim();

        if indent == 0 {
            if let Some(previous) = current.take() {
                hosts.push(previous);
            }
            host_indent = None;
            if value.is_empty() && (key == "default" || key == "hosts") {
                wrapper = Some(key);
                wrapper_indent = Some(0);
                continue;
            }
            wrapper = None;
            if value.is_empty() && valid_host(&key) {
                current = Some(TeaHostConfig {
                    host: key,
                    token: None,
                    user: None,
                });
                host_indent = Some(0);
            }
            continue;
        }

        // Inside a `default:` or `hosts:` wrapper: host keys sit at the first
        // indented level, fields sit deeper.
        if let Some(wrapper_key) = wrapper.as_deref() {
            if wrapper_indent.is_some_and(|w| indent <= w) {
                continue;
            }
            let is_host_line =
                value.is_empty() && host_indent.is_none_or(|h| indent <= h) && valid_host(&key);
            if is_host_line {
                if let Some(previous) = current.take() {
                    hosts.push(previous);
                }
                host_indent = Some(indent);
                current = Some(TeaHostConfig {
                    host: key,
                    token: None,
                    user: None,
                });
                continue;
            }
            let _ = wrapper_key;
        }

        if let Some(host) = current.as_mut() {
            match key.as_str() {
                "token" | "access_token" => host.token = parse_token(value, line_number)?,
                "user" | "username" => host.user = unquote_scalar(value),
                _ => {}
            }
        }
    }
    if let Some(previous) = current {
        hosts.push(previous);
    }
    hosts.sort_by(|a, b| a.host.cmp(&b.host));
    Ok(hosts)
}

/// Parse the login printed by read-only `tea whoami` (JSON or plain text).
pub fn parse_tea_whoami(stdout: &str) -> Option<String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        for key in ["login", "username", "user"] {
            if let Some(login) = value.get(key).and_then(|v| v.as_str()) {
                let login = login.trim();
                if !login.is_empty() && !login.contains(char::is_whitespace) {
                    return Some(login.to_owned());
                }
            }
        }
    }
    let login = trimmed.lines().next()?.trim();
    (!login.is_empty() && !login.contains(char::is_whitespace)).then(|| login.to_owned())
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && !host.contains(char::is_whitespace)
        && !host.contains(['/', '\\', '\0'])
        && (host.contains('.') || host.contains(':') || host.eq_ignore_ascii_case("localhost"))
}

fn parse_token(raw: &str, line: usize) -> Result<Option<SecretToken>, TeaImportError> {
    match unquote_scalar(raw) {
        Some(token) if !token.is_empty() => Ok(Some(SecretToken::new(token))),
        Some(_) => Ok(None),
        None => Err(TeaImportError::ConfigParse { line }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::{MemoryCredentialStore, NoopCredentialObserver};

    const EXAMPLE_TOKEN: &str = "tea_EXAMPLE_NOT_A_SECRET";
    const EXAMPLE_TOKEN_2: &str = "tea_SECOND_EXAMPLE_ONLY";

    #[test]
    fn argv_allowlist_permits_only_read_only_whoami() {
        assert!(ensure_read_only_args(&["whoami".to_owned()]).is_ok());
        for bad in [
            vec![],
            vec!["login".to_owned()],
            vec!["logout".to_owned()],
            vec!["config".to_owned(), "set".to_owned()],
            vec!["whoami".to_owned(), "--token".to_owned()],
        ] {
            assert!(matches!(
                ensure_read_only_args(&bad),
                Err(TeaImportError::UnsafeCommand)
            ));
        }
        let runner = FnTeaCliRunner::new(|args| {
            assert_eq!(args, &["whoami"]);
            Ok(TeaCliOutput::default())
        });
        assert!(runner.run(&["whoami".into()]).is_ok());
        assert!(matches!(
            runner.run(&["login".into()]),
            Err(TeaImportError::UnsafeCommand)
        ));
    }

    #[test]
    fn parse_default_wrapper_and_top_level_host_blocks() {
        let wrapped = format!(
            "default:\n  codeberg.org:\n    user: alice\n    token: {EXAMPLE_TOKEN}\n  gitea.com:\n    username: bob\n    access_token: \"{EXAMPLE_TOKEN_2}\"\n"
        );
        let hosts = parse_tea_config_yaml(&wrapped).unwrap();
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].host, "codeberg.org");
        assert_eq!(hosts[0].user.as_deref(), Some("alice"));
        assert_eq!(hosts[0].token.as_ref().unwrap().expose(), EXAMPLE_TOKEN);
        assert_eq!(hosts[1].host, "gitea.com");
        assert_eq!(hosts[1].user.as_deref(), Some("bob"));
        assert_eq!(hosts[1].token.as_ref().unwrap().expose(), EXAMPLE_TOKEN_2);
        assert!(!format!("{hosts:?}").contains(EXAMPLE_TOKEN));

        let flat = format!(
            "editor: vim\ngit.example.com:\n  user: carol\n  token: {EXAMPLE_TOKEN} # comment\n"
        );
        let hosts = parse_tea_config_yaml(&flat).unwrap();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].host, "git.example.com");
        assert_eq!(hosts[0].user.as_deref(), Some("carol"));
        assert_eq!(hosts[0].token.as_ref().unwrap().expose(), EXAMPLE_TOKEN);
    }

    #[test]
    fn forge_kind_distinguishes_codeberg_from_gitea() {
        assert_eq!(forge_for_tea_host("codeberg.org"), ForgeKind::Forgejo);
        assert_eq!(forge_for_tea_host("gitea.com"), ForgeKind::Gitea);
        assert_eq!(forge_for_tea_host("git.example.com"), ForgeKind::Gitea);
    }

    #[test]
    fn whoami_parsing_accepts_json_and_plain_text() {
        assert_eq!(
            parse_tea_whoami(r#"{"login":"alice"}"#).as_deref(),
            Some("alice")
        );
        assert_eq!(parse_tea_whoami("bob\n").as_deref(), Some("bob"));
        assert_eq!(parse_tea_whoami(""), None);
    }

    #[test]
    fn cli_output_display_is_redacted() {
        let output = TeaCliOutput {
            stdout: format!("secret {EXAMPLE_TOKEN}"),
            stderr: "failure".to_owned(),
            status: Some(1),
        };
        assert_eq!(output.to_string(), "TeaCliOutput(<redacted>)");
    }

    #[test]
    fn discovery_and_confirmed_import_into_credentials() {
        let config = std::env::temp_dir().join(format!(
            "hallmark-tea-unit-config-{}.yml",
            std::process::id()
        ));
        std::fs::write(
            &config,
            format!("default:\n  codeberg.org:\n    token: {EXAMPLE_TOKEN}\n  gitea.com:\n    user: bob\n    token: {EXAMPLE_TOKEN_2}\n"),
        )
        .unwrap();
        let runner = Arc::new(FnTeaCliRunner::new(|_| {
            Ok(TeaCliOutput {
                stdout: r#"{"login":"alice"}"#.to_owned(),
                ..TeaCliOutput::default()
            })
        }));
        let importer = TeaImporter::system()
            .with_config_path(&config)
            .with_runner(runner);
        let preview = importer.preview().unwrap();
        assert_eq!(preview.accounts.len(), 2);
        let alice = preview
            .accounts
            .iter()
            .find(|row| row.host == "codeberg.org")
            .unwrap();
        assert_eq!(alice.forge, ForgeKind::Forgejo);
        assert_eq!(alice.login.as_deref(), Some("alice"));
        assert_eq!(alice.source, TeaTokenSource::Cli);
        assert!(
            !serde_json::to_string(&preview)
                .unwrap()
                .contains(EXAMPLE_TOKEN)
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
            Err(TeaImportError::ImportNotConfirmed)
        ));
        let imported = importer
            .import_confirmed(&creds, preview.confirm())
            .unwrap();
        assert_eq!(imported.len(), 2);
        assert_eq!(
            creds
                .token("forgejo/codeberg.org/alice")
                .unwrap()
                .unwrap()
                .expose(),
            EXAMPLE_TOKEN
        );
        assert_eq!(
            creds
                .token("gitea/gitea.com/bob")
                .unwrap()
                .unwrap()
                .expose(),
            EXAMPLE_TOKEN_2
        );
        let _ = std::fs::remove_file(&config);
    }
}

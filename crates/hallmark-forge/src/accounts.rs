//! Multiple forge accounts and per-repo account selection (issue #41).
//!
//! Account IDs are canonical, token-free strings of the form
//! `{forge}/{host}/{login}` (e.g. `github/github.com/alice`). Tokens live only in
//! `ForgeCredentials`/the OS keyring; [`AccountStore::list`] returns
//! [`AccountInfo`] values that can be serialized directly to UI state.
//!
//! See [ADR 0004](../../docs/adr/0004-github-auth-and-accounts.md) for the
//! remote-to-account resolution precedence.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use hallmark_core::{ForgeKind, Remote};

use crate::auth::{GhImportError, GhImporter, GhTokenSource};
use crate::credentials::{CredentialError, ForgeCredentials, SecretToken};

/// Errors from account management. Never contain token values.
#[derive(Debug, Error)]
pub enum AccountError {
    /// An account ID could not be parsed or is malformed.
    #[error("invalid account ID: {0}")]
    InvalidAccountId(String),
    /// The account is not signed in.
    #[error("unknown account: {0}")]
    UnknownAccount(String),
    /// Credential storage failed.
    #[error("credential storage failed: {0}")]
    Credential(#[from] CredentialError),
    /// `gh` credential import failed.
    #[error("gh credential import failed: {0}")]
    GhImport(#[from] GhImportError),
}

/// Infer a forge kind from a well-known host.
///
/// For self-hosted instances the kind is carried explicitly in [`AccountId`] or
/// [`Remote::forge`]; unknown hosts default to GitHub for M3.
pub fn forge_for_host(host: &str) -> ForgeKind {
    match normalize_host(host).as_str() {
        "github.com" | "api.github.com" | "gist.github.com" => ForgeKind::GitHub,
        "gitlab.com" => ForgeKind::GitLab,
        "codeberg.org" => ForgeKind::Forgejo,
        "gitea.com" => ForgeKind::Gitea,
        _ => ForgeKind::GitHub,
    }
}

/// Canonical identifier for a signed-in forge account: `{forge}/{host}/{login}`.
///
/// For example `github/github.com/alice` or `github/github.acme.com:8443/bob`.
/// Logins are optional when a token was imported without user metadata, in which
/// case the ID is `{forge}/{host}`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AccountId(String);

impl AccountId {
    /// Construct a validated account ID.
    pub fn new(forge: ForgeKind, host: &str, login: Option<&str>) -> Self {
        let host = normalize_host(host);
        let slug = forge_slug(forge);
        match login.map(str::trim).filter(|login| !login.is_empty()) {
            Some(login) => Self(format!("{slug}/{host}/{login}")),
            None => Self(format!("{slug}/{host}")),
        }
    }

    /// Parse and validate an account ID from the keyring index or config.
    pub fn parse(raw: &str) -> Result<Self, AccountError> {
        let parts: Vec<&str> = raw.split('/').collect();
        let (forge, host, login) = match parts.as_slice() {
            [forge, host] => (parse_forge_slug(forge)?, *host, None),
            [forge, host, login] => (parse_forge_slug(forge)?, *host, Some(*login)),
            _ => return Err(AccountError::InvalidAccountId(raw.to_owned())),
        };
        if host.is_empty()
            || host.contains(char::is_whitespace)
            || host.contains('\0')
            || login.is_some_and(|login| {
                login.is_empty() || login.contains(char::is_whitespace) || login.contains('\0')
            })
        {
            return Err(AccountError::InvalidAccountId(raw.to_owned()));
        }
        Ok(Self::new(forge, host, login))
    }

    /// The canonical string used as the keyring account name.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Forge kind encoded in the ID.
    pub fn forge(&self) -> ForgeKind {
        let first = self.0.split('/').next().unwrap_or_default();
        parse_forge_slug(first).unwrap_or(ForgeKind::GitHub)
    }

    /// Normalized host encoded in the ID.
    pub fn host(&self) -> &str {
        self.0.split('/').nth(1).unwrap_or_default()
    }

    /// Login encoded in the ID, when known.
    pub fn login(&self) -> Option<&str> {
        self.0.split('/').nth(2).filter(|login| !login.is_empty())
    }
}

impl std::fmt::Display for AccountId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn forge_slug(forge: ForgeKind) -> &'static str {
    match forge {
        ForgeKind::GitHub => "github",
        ForgeKind::GitLab => "gitlab",
        ForgeKind::Forgejo => "forgejo",
        ForgeKind::Gitea => "gitea",
    }
}

fn parse_forge_slug(slug: &str) -> Result<ForgeKind, AccountError> {
    match slug {
        "github" => Ok(ForgeKind::GitHub),
        "gitlab" => Ok(ForgeKind::GitLab),
        "forgejo" => Ok(ForgeKind::Forgejo),
        "gitea" => Ok(ForgeKind::Gitea),
        _ => Err(AccountError::InvalidAccountId(slug.to_owned())),
    }
}

fn normalize_host(host: &str) -> String {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.starts_with('[') {
        // IPv6 literal: keep it intact, including an optional port.
        return host;
    }
    if let Some((hostpart, port)) = host.rsplit_once(':')
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
    {
        return hostpart.to_owned();
    }
    host
}

/// How an account was authenticated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountSource {
    /// Public-client GitHub OAuth device flow.
    #[default]
    DeviceFlow,
    /// Imported from `gh`'s `hosts.yml`.
    GhConfig,
    /// Imported from `gh auth token`.
    GhCli,
    /// Added programmatically (for example from a fine-grained token).
    Manual,
}

impl From<GhTokenSource> for AccountSource {
    fn from(source: GhTokenSource) -> Self {
        match source {
            GhTokenSource::ConfigFile => Self::GhConfig,
            GhTokenSource::Cli => Self::GhCli,
        }
    }
}

/// UI-serializable account metadata. Never contains a token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountInfo {
    /// Canonical account ID / keyring key.
    pub id: AccountId,
    /// Forge kind.
    pub forge: ForgeKind,
    /// Normalized host.
    pub host: String,
    /// Login, when known.
    pub login: Option<String>,
    /// How the account was signed in.
    pub source: AccountSource,
    /// Whether this is the active account.
    pub is_active: bool,
    /// Whether this is the default account for its host and forge.
    pub is_default: bool,
}

/// Parsed Git remote identity used for account matching.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteIdentity {
    /// Normalized host (lowercase, default port stripped).
    pub host: String,
    /// Owner / organization / user segment of the path.
    pub owner: String,
    /// Repository name.
    pub name: String,
    /// Forge inferred from the host (or explicitly set on the remote).
    pub forge: ForgeKind,
    /// URL user, when it identifies a person (e.g. `https://alice@github.com/...`).
    pub user: Option<String>,
}

impl RemoteIdentity {
    /// Parse a Git remote URL (HTTPS, HTTP, SSH, `git://`, or scp-like syntax).
    ///
    /// Returns `None` for local paths and malformed URLs.
    pub fn parse(url: &str) -> Option<Self> {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (user, host, path) = if let Some((scheme, rest)) = trimmed.split_once("://") {
            if !matches!(scheme, "https" | "http" | "ssh" | "git") {
                return None;
            }
            let (authority, path) = rest.split_once('/')?;
            let (user, hostport) = match authority.rsplit_once('@') {
                Some((user, hostport)) => (Some(user), hostport),
                None => (None, authority),
            };
            (user, hostport, path)
        } else {
            // scp-like syntax: [user@]host:owner/name.git
            let (prefix, path) = trimmed.split_once(':')?;
            if prefix.contains('/') || prefix.contains('\\') {
                return None;
            }
            let (user, host) = match prefix.rsplit_once('@') {
                Some((user, host)) => (Some(user), host),
                None => (None, prefix),
            };
            (user, host, path)
        };

        let host = normalize_host(host);
        if host.is_empty()
            || host.contains(char::is_whitespace)
            || host.contains(['/', '\\', '\0', '@'])
        {
            return None;
        }
        let path = path.trim_end_matches('/');
        let path = path
            .strip_suffix(".git")
            .or_else(|| path.strip_suffix(".GIT"))
            .unwrap_or(path)
            .trim_end_matches('/');
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if segments.len() < 2 || segments.iter().any(|s| *s == "." || *s == "..") {
            return None;
        }
        let user = user
            .filter(|user| !user.is_empty() && !user.eq_ignore_ascii_case("git"))
            .map(str::to_owned);
        Some(Self {
            forge: forge_for_host(&host),
            host,
            owner: segments[0].to_owned(),
            name: segments[1].to_owned(),
            user,
        })
    }

    /// Parse a `hallmark_core::Remote`, honoring its explicit `forge` hint.
    pub fn from_remote(remote: &Remote) -> Option<Self> {
        let mut identity = Self::parse(&remote.url)?;
        if let Some(forge) = remote.forge {
            identity.forge = forge;
        }
        Some(identity)
    }

    /// Canonical `owner/name` comparison key (lowercase).
    pub fn repo(&self) -> String {
        format!(
            "{}/{}",
            self.owner.to_ascii_lowercase(),
            self.name.to_ascii_lowercase()
        )
    }

    /// Canonical organization/owner comparison key (lowercase).
    pub fn org(&self) -> String {
        self.owner.to_ascii_lowercase()
    }
}

/// A configurable account mapping rule for a repo, org or host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum AccountMappingRule {
    /// Exact repository: `host` + `owner/name`.
    Repo {
        /// Normalized host.
        host: String,
        /// `owner/name` (case-insensitive).
        repo: String,
        /// Account to use.
        account: AccountId,
    },
    /// Every repository owned by an org/user on a host.
    Org {
        /// Normalized host.
        host: String,
        /// Organization or user name (case-insensitive).
        org: String,
        /// Account to use.
        account: AccountId,
    },
    /// Every repository on a host.
    Host {
        /// Normalized host.
        host: String,
        /// Account to use.
        account: AccountId,
    },
}

impl AccountMappingRule {
    /// The account this rule selects.
    pub fn account(&self) -> &AccountId {
        match self {
            Self::Repo { account, .. } | Self::Org { account, .. } | Self::Host { account, .. } => {
                account
            }
        }
    }

    /// The normalized host this rule applies to.
    pub fn host(&self) -> &str {
        match self {
            Self::Repo { host, .. } | Self::Org { host, .. } | Self::Host { host, .. } => host,
        }
    }

    /// Whether this rule matches `identity`.
    pub fn matches(&self, identity: &RemoteIdentity) -> bool {
        if normalize_host(self.host()) != identity.host {
            return false;
        }
        match self {
            Self::Repo { repo, .. } => repo.eq_ignore_ascii_case(&identity.repo()),
            Self::Org { org, .. } => org.eq_ignore_ascii_case(&identity.org()),
            Self::Host { .. } => true,
        }
    }
}

type HostKey = (String, String); // (forge slug, normalized host)

#[derive(Debug, Default)]
struct AccountState {
    active: Option<AccountId>,
    defaults: BTreeMap<HostKey, AccountId>,
    sources: BTreeMap<AccountId, AccountSource>,
    mappings: Vec<AccountMappingRule>,
}

fn host_key(forge: ForgeKind, host: &str) -> HostKey {
    (forge_slug(forge).to_owned(), normalize_host(host))
}

/// Multiple accounts per forge with automatic and explicit remote mapping.
#[derive(Clone, Debug)]
pub struct AccountStore {
    credentials: Arc<ForgeCredentials>,
    state: Arc<RwLock<AccountState>>,
}

impl AccountStore {
    /// Create a store backed by `credentials` (the OS keyring in production).
    pub fn new(credentials: Arc<ForgeCredentials>) -> Self {
        Self {
            credentials,
            state: Arc::new(RwLock::new(AccountState::default())),
        }
    }

    /// The underlying credential store.
    pub fn credentials(&self) -> &Arc<ForgeCredentials> {
        &self.credentials
    }

    /// Add or replace an account's token (off the UI thread).
    ///
    /// `set_active` switches the active account; otherwise the first account for
    /// a given host and forge becomes its default automatically.
    pub async fn add_account(
        &self,
        id: AccountId,
        token: SecretToken,
        source: AccountSource,
        set_active: bool,
    ) -> Result<AccountInfo, AccountError> {
        self.credentials
            .async_store()
            .set_token(id.as_str().to_owned(), token)
            .await?;
        let mut state = self.write_state();
        state.sources.insert(id.clone(), source);
        if set_active {
            state.active = Some(id.clone());
        }
        let key = host_key(id.forge(), id.host());
        state.defaults.entry(key).or_insert_with(|| id.clone());
        Ok(account_info(&id, &self.known_ids(), &state))
    }

    /// Remove an account, its token, its default/active selection and every
    /// mapping rule that points to it. Returns whether a token was removed.
    pub async fn remove_account(&self, id: &AccountId) -> Result<bool, AccountError> {
        let removed = self
            .credentials
            .async_store()
            .delete_token(id.as_str().to_owned())
            .await?;
        let mut state = self.write_state();
        state.sources.remove(id);
        state.mappings.retain(|rule| rule.account() != id);
        state.defaults.retain(|_, value| value != id);
        if state.active.as_ref() == Some(id) {
            state.active = None;
        }
        Ok(removed)
    }

    /// Switch the active account (or set `None` for automatic selection).
    pub fn set_active(&self, id: Option<AccountId>) -> Result<(), AccountError> {
        let mut state = self.write_state();
        if let Some(id) = &id
            && !self.known_ids().contains(id)
        {
            return Err(AccountError::UnknownAccount(id.to_string()));
        }
        state.active = id;
        Ok(())
    }

    /// Set the default account for the given account's host and forge.
    pub fn set_default(&self, id: &AccountId) -> Result<(), AccountError> {
        let mut state = self.write_state();
        if !self.known_ids().contains(id) {
            return Err(AccountError::UnknownAccount(id.to_string()));
        }
        state
            .defaults
            .insert(host_key(id.forge(), id.host()), id.clone());
        Ok(())
    }

    /// Accounts currently signed in, with no secrets, ready for UI serialization.
    pub fn list(&self) -> Vec<AccountInfo> {
        let ids = self.known_ids();
        let state = self.read_state();
        let active = effective_active(&ids, &state);
        ids.iter()
            .map(|id| {
                let mut info = account_info(id, &ids, &state);
                info.is_active = active.as_ref() == Some(id);
                info
            })
            .collect()
    }

    /// Look up a single account's metadata.
    pub fn account(&self, id: &AccountId) -> Option<AccountInfo> {
        self.list().into_iter().find(|info| &info.id == id)
    }

    /// Currently active account (or the first signed-in account when unset).
    pub fn active_account(&self) -> Option<AccountInfo> {
        let ids = self.known_ids();
        let state = self.read_state();
        let active = effective_active(&ids, &state)?;
        Some(account_info(&active, &ids, &state))
    }

    /// All configured per-repo/org/host mapping rules.
    pub fn mappings(&self) -> Vec<AccountMappingRule> {
        self.read_state().mappings.clone()
    }

    /// Replace all mapping rules, validating that every referenced account exists.
    pub fn set_mappings(&self, rules: Vec<AccountMappingRule>) -> Result<(), AccountError> {
        let known = self.known_ids();
        for rule in &rules {
            if !known.contains(rule.account()) {
                return Err(AccountError::UnknownAccount(rule.account().to_string()));
            }
        }
        self.write_state().mappings = rules;
        Ok(())
    }

    /// Select a specific account for one repository (highest-precedence rule).
    pub fn select_account_for_repo(
        &self,
        identity: &RemoteIdentity,
        account: AccountId,
    ) -> Result<(), AccountError> {
        let rule = AccountMappingRule::Repo {
            host: identity.host.clone(),
            repo: identity.repo(),
            account,
        };
        self.upsert_rule(rule)
    }

    /// Select an account for every repository owned by `org` on `host`.
    pub fn select_account_for_org(
        &self,
        host: &str,
        org: &str,
        account: AccountId,
    ) -> Result<(), AccountError> {
        self.upsert_rule(AccountMappingRule::Org {
            host: normalize_host(host),
            org: org.to_ascii_lowercase(),
            account,
        })
    }

    /// Select an account for every repository on `host`.
    pub fn select_account_for_host(
        &self,
        host: &str,
        account: AccountId,
    ) -> Result<(), AccountError> {
        self.upsert_rule(AccountMappingRule::Host {
            host: normalize_host(host),
            account,
        })
    }

    fn upsert_rule(&self, rule: AccountMappingRule) -> Result<(), AccountError> {
        if !self.known_ids().contains(rule.account()) {
            return Err(AccountError::UnknownAccount(rule.account().to_string()));
        }
        let mut state = self.write_state();
        state
            .mappings
            .retain(|existing| !same_target(existing, &rule));
        state.mappings.push(rule);
        Ok(())
    }

    /// Remove an exact rule.
    pub fn remove_mapping(&self, rule: &AccountMappingRule) -> bool {
        let mut state = self.write_state();
        let before = state.mappings.len();
        state.mappings.retain(|existing| existing != rule);
        state.mappings.len() != before
    }

    /// Resolve which account should be used for `remote`.
    ///
    /// Precedence: explicit repo rule > org rule > host rule > URL-user match >
    /// host default > host active > sole account on that host and forge.
    /// Returns `None` when the host is ambiguous and nothing is selected.
    pub fn account_for_remote(&self, remote: &Remote) -> Option<AccountInfo> {
        let identity = RemoteIdentity::from_remote(remote)?;
        let ids = self.known_ids();
        if ids.is_empty() {
            return None;
        }
        let state = self.read_state();
        let known = account_infos(&ids, &state);
        let host = identity.host.as_str();
        let forge = remote.forge.unwrap_or(identity.forge);

        for kind in [0, 1, 2] {
            for rule in &state.mappings {
                let matches_kind = matches!(
                    (kind, rule),
                    (0, AccountMappingRule::Repo { .. })
                        | (1, AccountMappingRule::Org { .. })
                        | (2, AccountMappingRule::Host { .. })
                );
                if matches_kind
                    && rule.matches(&identity)
                    && let Some(info) = known.iter().find(|info| info.id == *rule.account())
                {
                    return Some(info.clone());
                }
            }
        }

        let candidates: Vec<&AccountInfo> = known
            .iter()
            .filter(|info| info.forge == forge && normalize_host(&info.host) == host)
            .collect();
        if let Some(user) = identity.user.as_deref()
            && let Some(info) = candidates.iter().find(|info| {
                info.login
                    .as_ref()
                    .is_some_and(|login| login.eq_ignore_ascii_case(user))
            })
        {
            return Some((*info).clone());
        }
        let default = state.defaults.get(&host_key(forge, host));
        if let Some(default) = default
            && let Some(info) = candidates.iter().find(|info| &info.id == default)
        {
            return Some((*info).clone());
        }
        let active = effective_active(&ids, &state);
        if let Some(active) = active
            && let Some(info) = candidates.iter().find(|info| info.id == active)
        {
            return Some((*info).clone());
        }
        if candidates.len() == 1 {
            return Some((*candidates[0]).clone());
        }
        None
    }

    /// Resolve the account and its token for `remote`, off the UI thread.
    pub async fn token_for_remote(
        &self,
        remote: &Remote,
    ) -> Result<Option<(AccountInfo, SecretToken)>, AccountError> {
        let Some(info) = self.account_for_remote(remote) else {
            return Ok(None);
        };
        let token = self
            .credentials
            .async_store()
            .get_token(info.id.as_str().to_owned())
            .await?;
        Ok(token.map(|token| (info, token)))
    }

    /// One-click read-only `gh` import into this account store.
    pub async fn import_gh(&self, importer: &GhImporter) -> Result<Vec<AccountInfo>, AccountError> {
        let candidates = importer.discover()?;
        for candidate in &candidates {
            self.add_account(
                candidate.account_id(),
                candidate.token.clone(),
                candidate.source.into(),
                false,
            )
            .await?;
        }
        Ok(self.list())
    }

    /// Sign out of every forge and clear all mappings and selections.
    pub async fn sign_out(&self) -> Result<(), AccountError> {
        self.credentials.async_store().clear().await?;
        *self.write_state() = AccountState::default();
        Ok(())
    }

    /// Known account IDs parsed from the credential store's non-secret index.
    fn known_ids(&self) -> Vec<AccountId> {
        let mut ids: Vec<AccountId> = self
            .credentials
            .store()
            .accounts()
            .into_iter()
            .filter_map(|raw| AccountId::parse(&raw).ok())
            .collect();
        ids.sort();
        ids
    }

    fn read_state(&self) -> std::sync::RwLockReadGuard<'_, AccountState> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_state(&self) -> std::sync::RwLockWriteGuard<'_, AccountState> {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn same_target(a: &AccountMappingRule, b: &AccountMappingRule) -> bool {
    match (a, b) {
        (
            AccountMappingRule::Repo {
                host: h1, repo: r1, ..
            },
            AccountMappingRule::Repo {
                host: h2, repo: r2, ..
            },
        ) => normalize_host(h1) == normalize_host(h2) && r1.eq_ignore_ascii_case(r2),
        (
            AccountMappingRule::Org {
                host: h1, org: o1, ..
            },
            AccountMappingRule::Org {
                host: h2, org: o2, ..
            },
        ) => normalize_host(h1) == normalize_host(h2) && o1.eq_ignore_ascii_case(o2),
        (AccountMappingRule::Host { host: h1, .. }, AccountMappingRule::Host { host: h2, .. }) => {
            normalize_host(h1) == normalize_host(h2)
        }
        _ => false,
    }
}

fn effective_active(ids: &[AccountId], state: &AccountState) -> Option<AccountId> {
    state
        .active
        .clone()
        .filter(|id| ids.contains(id))
        .or_else(|| ids.first().cloned())
}

fn account_infos(ids: &[AccountId], state: &AccountState) -> Vec<AccountInfo> {
    ids.iter().map(|id| account_info(id, ids, state)).collect()
}

fn account_info(id: &AccountId, ids: &[AccountId], state: &AccountState) -> AccountInfo {
    let key = host_key(id.forge(), id.host());
    let active = effective_active(ids, state);
    AccountInfo {
        id: id.clone(),
        forge: id.forge(),
        host: id.host().to_owned(),
        login: id.login().map(str::to_owned),
        source: state.sources.get(id).copied().unwrap_or_default(),
        is_active: active.as_ref() == Some(id),
        is_default: state.defaults.get(&key) == Some(id),
    }
}

#[cfg(test)]
mod tests;

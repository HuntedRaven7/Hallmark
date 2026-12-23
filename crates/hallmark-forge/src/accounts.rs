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
use crate::glab_import::{GlabImportConfirmation, GlabImportError, GlabImporter, GlabTokenSource};
use crate::tea_import::{TeaImportConfirmation, TeaImportError, TeaImporter, TeaTokenSource};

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
    /// `glab` credential import failed.
    #[error("glab credential import failed: {0}")]
    GlabImport(#[from] GlabImportError),
    /// `tea` credential import failed.
    #[error("tea credential import failed: {0}")]
    TeaImport(#[from] TeaImportError),
    /// No account is mapped to a repository.
    #[error("no account available for remote {0}")]
    NoAccountForRemote(String),
    /// The selected account does not grant a required permission.
    #[error("permission denied: requires {required}, granted {granted}")]
    PermissionDenied {
        /// Plain-language description of the granted permissions.
        granted: String,
        /// Plain-language name of the required permission.
        required: &'static str,
    },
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

pub(crate) fn normalize_host(host: &str) -> String {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.starts_with('[') {
        // IPv6 literal: keep it intact, including an optional port.
        return host;
    }
    if let Some((hostpart, port)) = host.rsplit_once(':')
        && matches!(port, "80" | "443" | "22")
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
    /// Imported from `glab`'s `config.yml`.
    GlabConfig,
    /// Imported via read-only `glab auth token`.
    GlabCli,
    /// Imported from `tea`'s `config.yml`.
    TeaConfig,
    /// Login resolved via read-only `tea whoami`.
    TeaCli,
}

impl From<GhTokenSource> for AccountSource {
    fn from(source: GhTokenSource) -> Self {
        match source {
            GhTokenSource::ConfigFile => Self::GhConfig,
            GhTokenSource::Cli => Self::GhCli,
        }
    }
}

impl From<GlabTokenSource> for AccountSource {
    fn from(source: GlabTokenSource) -> Self {
        match source {
            GlabTokenSource::ConfigFile => Self::GlabConfig,
            GlabTokenSource::Cli => Self::GlabCli,
        }
    }
}

impl From<TeaTokenSource> for AccountSource {
    fn from(source: TeaTokenSource) -> Self {
        match source {
            TeaTokenSource::ConfigFile => Self::TeaConfig,
            TeaTokenSource::Cli => Self::TeaCli,
        }
    }
}

/// A single permission Hallmark may exercise on a forge.
///
/// Ordered from least to most privileged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    /// Read PRs/MRs, diffs, comments and CI status.
    Read,
    /// Post review comments and inline suggestions.
    Comment,
    /// Submit approvals (implies `Comment`).
    Approve,
    /// Push branches via local Git (implies `Approve`; never granted by default).
    Push,
}

impl Permission {
    /// Plain-language label for permission errors and UI display.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Read => "read-only review",
            Self::Comment => "comment",
            Self::Approve => "approve",
            Self::Push => "push",
        }
    }
}

/// A named least-privilege level, used as a user-facing override.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum PermissionLevel {
    /// Read PRs/MRs and diffs only (the default for every account and forge).
    #[default]
    ReadOnly,
    /// Read and comment.
    Comment,
    /// Read, comment and approve.
    Approve,
    /// Read, comment, approve and push (explicit opt-in only).
    Push,
}

impl PermissionLevel {
    /// Expand this level into explicit permission flags.
    pub const fn grants(self) -> PermissionGrants {
        match self {
            Self::ReadOnly => PermissionGrants::least_privilege(),
            Self::Comment => PermissionGrants {
                read: true,
                comment: true,
                approve: false,
                push: false,
            },
            Self::Approve => PermissionGrants {
                read: true,
                comment: true,
                approve: true,
                push: false,
            },
            Self::Push => PermissionGrants::all(),
        }
    }

    /// Smallest level that satisfies `permission`.
    pub const fn for_permission(permission: Permission) -> Self {
        match permission {
            Permission::Read => Self::ReadOnly,
            Permission::Comment => Self::Comment,
            Permission::Approve => Self::Approve,
            Permission::Push => Self::Push,
        }
    }

    /// Tightest level that grants every flag in `grants`.
    pub const fn from_grants(grants: PermissionGrants) -> Self {
        if grants.push {
            Self::Push
        } else if grants.approve {
            Self::Approve
        } else if grants.comment {
            Self::Comment
        } else {
            Self::ReadOnly
        }
    }
}

/// Explicit permission flags for one account, forge or mapping rule.
///
/// `read` is always required for inbox review; write flags default to `false`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PermissionGrants {
    /// Read PRs/MRs, diffs, comments and CI status.
    pub read: bool,
    /// Post review comments.
    pub comment: bool,
    /// Approve a review.
    pub approve: bool,
    /// Push local branches to the forge.
    pub push: bool,
}

impl PermissionGrants {
    /// Least-privilege default: read-only review.
    pub const fn least_privilege() -> Self {
        Self {
            read: true,
            comment: false,
            approve: false,
            push: false,
        }
    }

    /// Every permission enabled (only after explicit opt-in).
    pub const fn all() -> Self {
        Self {
            read: true,
            comment: true,
            approve: true,
            push: true,
        }
    }

    /// Whether `permission` is granted. Higher permissions imply lower ones.
    pub const fn allows(self, permission: Permission) -> bool {
        match permission {
            Permission::Read => self.read,
            Permission::Comment => self.read && self.comment,
            Permission::Approve => self.read && self.comment && self.approve,
            Permission::Push => self.read && self.comment && self.approve && self.push,
        }
    }

    /// Plain-language list of granted permissions for UI display.
    pub fn labels(self) -> Vec<&'static str> {
        let mut labels = Vec::new();
        if self.read {
            labels.push(if self.comment || self.approve || self.push {
                "review"
            } else {
                "read-only review"
            });
        }
        if self.comment {
            labels.push("comment");
        }
        if self.approve {
            labels.push("approve");
        }
        if self.push {
            labels.push("push");
        }
        labels
    }

    /// One-line summary of the granted permissions for the account switcher.
    pub fn summary(self) -> String {
        self.labels().join(" + ")
    }

    /// Intersect two grant sets (used to clamp an account to a forge's ceiling).
    pub const fn intersect(self, other: Self) -> Self {
        Self {
            read: self.read && other.read,
            comment: self.comment && other.comment,
            approve: self.approve && other.approve,
            push: self.push && other.push,
        }
    }
}

/// Where an effective permission grant came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOrigin {
    /// An explicit mapping rule for this repo, org, host or remote.
    Rule,
    /// An explicit per-account override.
    Account,
    /// An explicit per-forge override.
    Forge,
    /// Least-privilege default.
    Default,
}

impl PermissionOrigin {
    /// Plain-language explanation for the UI.
    pub const fn explanation(self) -> &'static str {
        match self {
            Self::Rule => "mapping rule",
            Self::Account => "account override",
            Self::Forge => "forge override",
            Self::Default => "least-privilege default",
        }
    }
}

/// UI-serializable row explaining one account's granted permissions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountPermissionRow {
    /// Canonical account ID.
    pub account_id: AccountId,
    /// Forge kind.
    pub forge: ForgeKind,
    /// Normalized host.
    pub host: String,
    /// Login, when known.
    pub login: Option<String>,
    /// Effective granted flags.
    pub grants: PermissionGrants,
    /// Effective named level.
    pub level: PermissionLevel,
    /// Where the effective grant came from.
    pub origin: PermissionOrigin,
    /// Plain-language display of granted permissions.
    pub summary: String,
}

/// UI-serializable row explaining the default granted permissions for a forge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgePermissionRow {
    /// Forge kind.
    pub forge: ForgeKind,
    /// Effective granted flags for accounts with no explicit override.
    pub grants: PermissionGrants,
    /// Plain-language display of granted permissions.
    pub summary: String,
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

/// A configurable account mapping rule for a remote, repo, org or host.
///
/// Every rule can carry an explicit [`PermissionLevel`] override; when absent,
/// the account's or forge's configured permissions apply. Rules are ordered by
/// precedence: `Remote` > `Repo` > `Org` > `Host`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum AccountMappingRule {
    /// One exact remote URL (HTTPS, SSH or scp-like), normalized for comparison.
    Remote {
        /// Normalized host.
        host: String,
        /// Remote URL or `owner/name`; compared by parsed host and repository.
        remote: String,
        /// Account to use.
        account: AccountId,
        /// Explicit permission override for this remote.
        #[serde(default)]
        permissions: Option<PermissionLevel>,
    },
    /// Exact repository: `host` + `owner/name`.
    Repo {
        /// Normalized host.
        host: String,
        /// `owner/name` (case-insensitive).
        repo: String,
        /// Account to use.
        account: AccountId,
        /// Explicit permission override for this repository.
        #[serde(default)]
        permissions: Option<PermissionLevel>,
    },
    /// Every repository owned by an org/user on a host.
    Org {
        /// Normalized host.
        host: String,
        /// Organization or user name (case-insensitive).
        org: String,
        /// Account to use.
        account: AccountId,
        /// Explicit permission override for this org.
        #[serde(default)]
        permissions: Option<PermissionLevel>,
    },
    /// Every repository on a host.
    Host {
        /// Normalized host.
        host: String,
        /// Account to use.
        account: AccountId,
        /// Explicit permission override for this host.
        #[serde(default)]
        permissions: Option<PermissionLevel>,
    },
}

impl AccountMappingRule {
    /// The account this rule selects.
    pub fn account(&self) -> &AccountId {
        match self {
            Self::Remote { account, .. }
            | Self::Repo { account, .. }
            | Self::Org { account, .. }
            | Self::Host { account, .. } => account,
        }
    }

    /// The normalized host this rule applies to.
    pub fn host(&self) -> &str {
        match self {
            Self::Remote { host, .. }
            | Self::Repo { host, .. }
            | Self::Org { host, .. }
            | Self::Host { host, .. } => host,
        }
    }

    /// Explicit permission override carried by this rule, if any.
    pub fn permissions(&self) -> Option<PermissionLevel> {
        match self {
            Self::Remote { permissions, .. }
            | Self::Repo { permissions, .. }
            | Self::Org { permissions, .. }
            | Self::Host { permissions, .. } => *permissions,
        }
    }

    /// Whether this rule matches `identity`.
    pub fn matches(&self, identity: &RemoteIdentity) -> bool {
        if normalize_host(self.host()) != identity.host {
            return false;
        }
        match self {
            Self::Remote { remote, .. } => RemoteIdentity::parse(remote)
                .map(|parsed| parsed.host == identity.host && parsed.repo() == identity.repo())
                .unwrap_or_else(|| remote.eq_ignore_ascii_case(&identity.repo())),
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
    /// Explicit per-account permission overrides (least privilege by default).
    account_permissions: BTreeMap<AccountId, PermissionGrants>,
    /// Explicit per-forge permission overrides, keyed by [`forge_slug`].
    forge_permissions: BTreeMap<&'static str, PermissionGrants>,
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
        state.account_permissions.remove(id);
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
            permissions: None,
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
            permissions: None,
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
            permissions: None,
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

        for kind in [0, 1, 2, 3] {
            for rule in &state.mappings {
                let matches_kind = matches!(
                    (kind, rule),
                    (0, AccountMappingRule::Remote { .. })
                        | (1, AccountMappingRule::Repo { .. })
                        | (2, AccountMappingRule::Org { .. })
                        | (3, AccountMappingRule::Host { .. })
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

    /// One-click read-only `glab` import after the person confirmed the preview.
    pub async fn import_glab(
        &self,
        importer: &GlabImporter,
        confirmation: GlabImportConfirmation,
    ) -> Result<Vec<AccountInfo>, AccountError> {
        let candidates = importer.discover()?;
        let preview = crate::glab_import::GlabImportPreview::from_candidates(&candidates);
        if !confirmation.allows(&preview) {
            return Err(GlabImportError::ImportNotConfirmed.into());
        }
        for candidate in &candidates {
            if !confirmation
                .account_ids()
                .iter()
                .any(|id| id == candidate.account_id().as_str())
            {
                continue;
            }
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

    /// One-click read-only `tea` import after the person confirmed the preview.
    pub async fn import_tea(
        &self,
        importer: &TeaImporter,
        confirmation: TeaImportConfirmation,
    ) -> Result<Vec<AccountInfo>, AccountError> {
        let candidates = importer.discover()?;
        let preview = crate::tea_import::TeaImportPreview::from_candidates(&candidates);
        if !confirmation.allows(&preview) {
            return Err(TeaImportError::ImportNotConfirmed.into());
        }
        for candidate in &candidates {
            if !confirmation
                .account_ids()
                .iter()
                .any(|id| id == candidate.account_id().as_str())
            {
                continue;
            }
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

    /// Set an explicit permission override for one account.
    pub fn set_account_permissions(
        &self,
        id: &AccountId,
        level: PermissionLevel,
    ) -> Result<(), AccountError> {
        let mut state = self.write_state();
        if !self.known_ids().contains(id) {
            return Err(AccountError::UnknownAccount(id.to_string()));
        }
        state.account_permissions.insert(id.clone(), level.grants());
        Ok(())
    }

    /// Set explicit permission flags for one account.
    pub fn set_account_permission_flags(
        &self,
        id: &AccountId,
        grants: PermissionGrants,
    ) -> Result<(), AccountError> {
        let mut state = self.write_state();
        if !self.known_ids().contains(id) {
            return Err(AccountError::UnknownAccount(id.to_string()));
        }
        state.account_permissions.insert(id.clone(), grants);
        Ok(())
    }

    /// Set an explicit permission override for every account on one forge.
    pub fn set_forge_permissions(&self, forge: ForgeKind, level: PermissionLevel) {
        self.write_state()
            .forge_permissions
            .insert(forge_slug(forge), level.grants());
    }

    /// Set explicit permission flags for every account on one forge.
    pub fn set_forge_permission_flags(&self, forge: ForgeKind, grants: PermissionGrants) {
        self.write_state()
            .forge_permissions
            .insert(forge_slug(forge), grants);
    }

    /// Effective grants for one account when no remote-specific rule applies.
    pub fn account_permissions(&self, id: &AccountId) -> PermissionGrants {
        let state = self.read_state();
        self.base_grants(&state, id).0
    }

    /// Effective grants for accounts on `forge` with no explicit account override.
    pub fn forge_permissions(&self, forge: ForgeKind) -> PermissionGrants {
        self.read_state()
            .forge_permissions
            .get(forge_slug(forge))
            .copied()
            .unwrap_or_else(PermissionGrants::least_privilege)
    }

    /// Resolve the account for `remote` and its effective permissions.
    pub fn permission_details_for_remote(
        &self,
        remote: &Remote,
    ) -> Option<(AccountInfo, PermissionGrants, PermissionOrigin)> {
        let identity = RemoteIdentity::from_remote(remote)?;
        let info = self.account_for_remote(remote)?;
        let state = self.read_state();
        let (grants, origin) = self.effective_grants(&state, &identity, &info.id);
        Some((info, grants, origin))
    }

    /// Effective grants for the account that would be selected for `remote`.
    pub fn permissions_for_remote(&self, remote: &Remote) -> Option<PermissionGrants> {
        self.permission_details_for_remote(remote)
            .map(|(_, grants, _)| grants)
    }

    /// Check that the account selected for `remote` grants `required`.
    pub fn check_permission(
        &self,
        remote: &Remote,
        required: Permission,
    ) -> Result<PermissionGrants, AccountError> {
        let Some((_, grants, _)) = self.permission_details_for_remote(remote) else {
            return Err(AccountError::NoAccountForRemote(remote.url.clone()));
        };
        if grants.allows(required) {
            Ok(grants)
        } else {
            Err(AccountError::PermissionDenied {
                granted: grants.summary(),
                required: required.label(),
            })
        }
    }

    /// Select an account for one remote URL with an optional explicit permission
    /// override (highest-precedence mapping rule).
    pub fn select_account_for_remote(
        &self,
        remote_url: &str,
        account: AccountId,
        permissions: Option<PermissionLevel>,
    ) -> Result<(), AccountError> {
        let identity = RemoteIdentity::parse(remote_url)
            .ok_or_else(|| AccountError::NoAccountForRemote(remote_url.to_owned()))?;
        self.upsert_rule(AccountMappingRule::Remote {
            host: identity.host.clone(),
            remote: remote_url.to_owned(),
            account,
            permissions,
        })
    }

    /// Override permissions for the account currently mapped to `remote`.
    pub fn override_permissions_for_remote(
        &self,
        remote: &Remote,
        permissions: PermissionLevel,
    ) -> Result<(), AccountError> {
        let info = self
            .account_for_remote(remote)
            .ok_or_else(|| AccountError::NoAccountForRemote(remote.url.clone()))?;
        let rule = AccountMappingRule::Remote {
            host: info.host.clone(),
            remote: remote.url.clone(),
            account: info.id,
            permissions: Some(permissions),
        };
        self.upsert_rule(rule)
    }

    /// Pick the least-privilege account matching `remote` that grants `required`.
    ///
    /// When the default account is already sufficient it is returned unchanged;
    /// otherwise this searches other accounts on the same host and forge and
    /// chooses the narrowest one that satisfies the requirement.
    pub fn account_for_remote_with_permission(
        &self,
        remote: &Remote,
        required: Permission,
    ) -> Option<(AccountInfo, PermissionGrants)> {
        let identity = RemoteIdentity::from_remote(remote)?;
        let (default, state) = self.account_and_state_for_remote(remote)?;
        let default_grants = self.effective_grants(&state, &identity, &default.id);
        if default_grants.0.allows(required) {
            return Some((default, default_grants.0));
        }
        let ids = self.known_ids();
        let forge = remote.forge.unwrap_or(identity.forge);
        let mut eligible: Vec<(PermissionGrants, AccountInfo)> = ids
            .iter()
            .filter(|id| {
                id.forge() == forge
                    && normalize_host(id.host()) == identity.host
                    && **id != default.id
            })
            .filter_map(|id| {
                let grants = self.effective_grants(&state, &identity, id).0;
                grants
                    .allows(required)
                    .then_some((grants, account_info(id, &ids, &state)))
            })
            .collect();
        eligible.sort_by(|a, b| {
            PermissionLevel::from_grants(a.0)
                .cmp(&PermissionLevel::from_grants(b.0))
                .then_with(|| a.1.id.cmp(&b.1.id))
        });
        eligible
            .into_iter()
            .next()
            .map(|(grants, info)| (info, grants))
    }

    /// Display rows for every signed-in account's granted permissions.
    pub fn permission_rows(&self) -> Vec<AccountPermissionRow> {
        let ids = self.known_ids();
        let state = self.read_state();
        ids.iter()
            .map(|id| {
                let (base, base_origin) = self.base_grants(&state, id);
                // Surface rule-level permission overrides so the UI clearly shows
                // the widest grant an account can receive through a mapping rule.
                let rule_level = state
                    .mappings
                    .iter()
                    .filter(|rule| rule.account() == id)
                    .filter_map(AccountMappingRule::permissions)
                    .max();
                let (grants, origin) = match rule_level {
                    Some(level)
                        if base_origin == PermissionOrigin::Default
                            || level > PermissionLevel::from_grants(base) =>
                    {
                        (level.grants(), PermissionOrigin::Rule)
                    }
                    _ => (base, base_origin),
                };
                AccountPermissionRow {
                    account_id: id.clone(),
                    forge: id.forge(),
                    host: id.host().to_owned(),
                    login: id.login().map(str::to_owned),
                    level: PermissionLevel::from_grants(grants),
                    grants,
                    origin,
                    summary: grants.summary(),
                }
            })
            .collect()
    }

    /// Display rows describing the default granted permissions per forge.
    pub fn forge_permission_rows(&self) -> Vec<ForgePermissionRow> {
        [
            ForgeKind::GitHub,
            ForgeKind::GitLab,
            ForgeKind::Forgejo,
            ForgeKind::Gitea,
        ]
        .into_iter()
        .map(|forge| {
            let grants = self.forge_permissions(forge);
            ForgePermissionRow {
                forge,
                grants,
                summary: grants.summary(),
            }
        })
        .collect()
    }

    fn account_and_state_for_remote(
        &self,
        remote: &Remote,
    ) -> Option<(AccountInfo, std::sync::RwLockReadGuard<'_, AccountState>)> {
        let info = self.account_for_remote(remote)?;
        let state = self.read_state();
        Some((info, state))
    }

    fn base_grants(
        &self,
        state: &AccountState,
        id: &AccountId,
    ) -> (PermissionGrants, PermissionOrigin) {
        if let Some(grants) = state.account_permissions.get(id) {
            return (*grants, PermissionOrigin::Account);
        }
        if let Some(grants) = state.forge_permissions.get(forge_slug(id.forge())) {
            return (*grants, PermissionOrigin::Forge);
        }
        (
            PermissionGrants::least_privilege(),
            PermissionOrigin::Default,
        )
    }

    fn effective_grants(
        &self,
        state: &AccountState,
        identity: &RemoteIdentity,
        id: &AccountId,
    ) -> (PermissionGrants, PermissionOrigin) {
        if let Some(rule) = self.matching_rule(state, identity)
            && rule.account() == id
            && let Some(level) = rule.permissions()
        {
            return (level.grants(), PermissionOrigin::Rule);
        }
        self.base_grants(state, id)
    }

    fn matching_rule<'a>(
        &self,
        state: &'a AccountState,
        identity: &RemoteIdentity,
    ) -> Option<&'a AccountMappingRule> {
        for kind in [0, 1, 2, 3] {
            for rule in &state.mappings {
                let matches_kind = matches!(
                    (kind, rule),
                    (0, AccountMappingRule::Remote { .. })
                        | (1, AccountMappingRule::Repo { .. })
                        | (2, AccountMappingRule::Org { .. })
                        | (3, AccountMappingRule::Host { .. })
                );
                if matches_kind && rule.matches(identity) {
                    return Some(rule);
                }
            }
        }
        None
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
            AccountMappingRule::Remote {
                host: h1,
                remote: r1,
                ..
            },
            AccountMappingRule::Remote {
                host: h2,
                remote: r2,
                ..
            },
        ) => {
            normalize_host(h1) == normalize_host(h2)
                && RemoteIdentity::parse(r1)
                    .zip(RemoteIdentity::parse(r2))
                    .is_some_and(|(l, r)| l.host == r.host && l.repo() == r.repo())
        }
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

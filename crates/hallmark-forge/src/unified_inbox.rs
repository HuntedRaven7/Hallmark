//! Cross-forge "waiting on you" inbox (issue #56).
//!
//! One ranked list across GitHub, GitLab, Forgejo and Gitea accounts, built on the
//! shared normalized [`PullRequest`] and [`InboxItem`] model from `hallmark-core` and
//! `crate::github::inbox`. Key properties:
//!
//! - **Multi-account / multi-forge**: each [`UnifiedInboxSource`] is scoped to one
//!   [`AccountId`] and one forge; rows carry forge + account badges.
//! - **Failure isolation**: an error from one source is recorded in
//!   [`UnifiedSnapshot::failures`] and never hides rows from other sources.
//! - **Capability gating**: each [`InboxReason`] requires a [`ForgeCapability`];
//!   unsupported reasons are dropped with a human-readable explanation in
//!   [`UnifiedSnapshot::skipped`] rather than guessed.
//! - **Incremental refresh**: all GETs go through [`ForgeHttpClient`]'s conditional
//!   ETag cache partitioned by account, so an unchanged inbox reuses cached bodies
//!   after `304 Not Modified` responses.
//! - **Consistent triage**: [`UnifiedInboxTriage`] mirrors `github::inbox::InboxTriage`
//!   (`j`/`k`/`g`/`G`/Enter/`s`/Escape) and uses the same [`InboxSort`] and
//!   [`InboxFilter`] semantics.
//!
//! No token ever appears in snapshots, errors or `Debug` output.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use hallmark_core::{
    Author, CapabilitySet, CheckRun, CheckStatus, Diff, ForgeCapabilities, ForgeCapability,
    ForgeKind, PullRequest, Remote, ReviewState, Reviewer, VcsCapabilities,
};

use crate::accounts::{AccountId, AccountInfo, AccountStore, Permission, RemoteIdentity};
use crate::credentials::{CredentialError, ForgeCredentials, SecretToken};
use crate::github::inbox::{
    InboxCandidate, InboxFilter, InboxItem, InboxReason, InboxSort, TriageKey, priority_score,
    triage_key_from_char,
};
use crate::http::{CacheMode, ForgeHttpClient, HttpResponse};
use crate::rest_common::{
    AuthScheme, authenticated_request, map_http_error, parse_check_status, parse_timestamp,
    percent_encode_segment, resolve_token,
};

/// Errors from a single unified inbox source. Never contain credentials.
#[derive(Debug, Error)]
pub enum UnifiedInboxError {
    /// No signed-in account matched a repository.
    #[error("no account available for remote {0}")]
    NoAccount(String),
    /// Credential storage failed.
    #[error("credential storage failed: {0}")]
    Credential(#[from] CredentialError),
    /// The forge API request failed.
    #[error("{forge:?} request failed: {message}")]
    Forge {
        /// Forge that failed.
        forge: ForgeKind,
        /// Sanitized error description.
        message: String,
    },
}

/// Which [`ForgeCapability`] a reason needs before Hallmark may display it.
pub const fn required_capability(reason: InboxReason) -> ForgeCapability {
    match reason {
        InboxReason::ReviewRequested | InboxReason::Assigned => ForgeCapability::Reviewers,
        InboxReason::AuthoredFailingCi => ForgeCapability::CiStatus,
        InboxReason::AuthoredChangesRequested => ForgeCapability::RequestChanges,
    }
}

/// Reference capability profile for a forge, used when classifying inbox reasons.
pub const fn capabilities_for_forge(forge: ForgeKind) -> CapabilitySet {
    CapabilitySet {
        vcs: VcsCapabilities::none(),
        forge: match forge {
            ForgeKind::GitHub => ForgeCapabilities::github(),
            ForgeKind::GitLab => ForgeCapabilities::gitlab(),
            ForgeKind::Forgejo => ForgeCapabilities::forgejo(),
            ForgeKind::Gitea => ForgeCapabilities::gitea(),
        },
    }
}

/// Plain-language reason why an inbox signal is unsupported on a forge.
pub fn unsupported_explanation(forge: ForgeKind, reason: InboxReason) -> String {
    let cap = required_capability(reason);
    format!(
        "{} does not support {} (required for '{}')",
        forge_name(forge),
        cap.name(),
        reason.label()
    )
}

/// Filter an ordered list of reasons to those a forge supports.
pub fn gate_reasons(
    reasons: &[InboxReason],
    capabilities: CapabilitySet,
) -> (Vec<InboxReason>, Vec<InboxReason>) {
    let mut supported = Vec::new();
    let mut unsupported = Vec::new();
    for &reason in reasons {
        if capabilities.forge.get(required_capability(reason)) {
            supported.push(reason);
        } else {
            unsupported.push(reason);
        }
    }
    (supported, unsupported)
}

/// One inbox reason skipped because the forge lacks the required capability.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsupportedReason {
    /// Account whose source produced the reason.
    pub account: AccountId,
    /// Forge kind.
    pub forge: ForgeKind,
    /// Reason that could not be classified.
    pub reason: InboxReason,
    /// Missing capability flag.
    pub required_capability: ForgeCapability,
    /// Human-readable explanation for the UI.
    pub explanation: String,
}

/// One forge failing during refresh. Other sources are still refreshed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedSourceFailure {
    /// Account whose source failed.
    pub account: AccountId,
    /// Forge kind.
    pub forge: ForgeKind,
    /// Sanitized failure message (no token or raw response body).
    pub message: String,
}

/// Forge and account badges displayed on a unified inbox row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedBadges {
    /// Lowercase forge name (`github`, `gitlab`, `forgejo`, `gitea`).
    pub forge: String,
    /// Login (or host when the login is unknown).
    pub account: String,
    /// Normalized forge host.
    pub host: String,
}

/// One row of the unified inbox: a normalized [`InboxItem`] plus attribution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedInboxItem {
    /// Normalized PR/MR and classification shared with `github::inbox`.
    pub item: InboxItem,
    /// Account that owns this row.
    pub account: AccountId,
    /// Forge of this account.
    pub forge: ForgeKind,
}

impl UnifiedInboxItem {
    /// Structured forge and account badges for UI rendering.
    pub fn badges(&self) -> UnifiedBadges {
        UnifiedBadges {
            forge: forge_name(self.forge).to_owned(),
            account: self
                .account
                .login()
                .map(str::to_owned)
                .unwrap_or_else(|| self.account.host().to_owned()),
            host: self.account.host().to_owned(),
        }
    }

    /// Short badge string, e.g. `gitlab/alice@gitlab.com`.
    pub fn badge_label(&self) -> String {
        let badges = self.badges();
        format!("{}/{}@{}", badges.forge, badges.account, badges.host)
    }
}

/// A complete refresh of the unified inbox.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedSnapshot {
    /// Ranked, filtered rows across every healthy source.
    pub items: Vec<UnifiedInboxItem>,
    /// Per-source failures; a failure never hides other forges' rows.
    pub failures: Vec<UnifiedSourceFailure>,
    /// Capability-gated reasons that were skipped, with explanations.
    pub skipped: Vec<UnsupportedReason>,
    /// True when every conditional request in this refresh was `304 Not Modified`.
    pub incremental: bool,
    /// Number of responses served from the ETag cache.
    pub not_modified: usize,
    /// Number of fresh network responses.
    pub fetched: usize,
    /// Unix seconds when this snapshot was produced.
    pub refreshed_at: i64,
}

impl UnifiedSnapshot {
    /// Find a row by account, repo slug and PR number.
    pub fn find(
        &self,
        account: &AccountId,
        repo_slug: &str,
        number: u64,
    ) -> Option<&UnifiedInboxItem> {
        self.items.iter().find(|row| {
            &row.account == account
                && row.item.repo_slug.eq_ignore_ascii_case(repo_slug)
                && row.item.pr.number == number
        })
    }

    /// Extract the shared [`InboxItem`] projection for `github::inbox::InboxTriage`.
    pub fn inbox_items(&self) -> Vec<InboxItem> {
        self.items.iter().map(|row| row.item.clone()).collect()
    }
}

/// Options for a unified inbox refresh.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedInboxOptions {
    /// Shared reason/state/author/repo/title/priority filter.
    pub filter: InboxFilter,
    /// Shared ordering.
    pub sort: InboxSort,
    /// Maximum rows to return; `None` returns all.
    pub limit: Option<usize>,
    /// Bypass the ETag cache for a full network refresh.
    pub force_refresh: bool,
}

/// Candidates produced by one account-scoped forge source.
#[derive(Clone, Debug)]
pub struct SourceFetch {
    /// Login of the signed-in account used for classification.
    pub login: String,
    /// Candidate PRs/MRs with their inbox signals.
    pub candidates: Vec<InboxCandidate>,
    /// Conditional requests served from the ETag cache.
    pub not_modified: usize,
    /// Fresh network responses.
    pub fetched: usize,
}

/// An account-scoped source of normalized inbox candidates.
///
/// Implement this trait to inject mock providers in contract tests; production
/// uses [`HttpInboxSource`], which talks to all four forge REST APIs over the
/// shared conditional HTTP client.
#[async_trait]
pub trait UnifiedInboxSource: Send + Sync + fmt::Debug {
    /// Account owning this source.
    fn account(&self) -> &AccountId;
    /// Forge kind of this source.
    fn forge(&self) -> ForgeKind;
    /// Capabilities used to gate reasons for this forge.
    fn capabilities(&self) -> CapabilitySet;
    /// Fetch candidates using conditional GETs unless `cache == CacheMode::Bypass`.
    async fn fetch(&self, cache: CacheMode) -> Result<SourceFetch, UnifiedInboxError>;
}

/// Abstract a mock [`UnifiedInboxSource`] from a closure (used by contract tests).
#[derive(Clone)]
pub struct FnInboxSource<F> {
    account: AccountId,
    forge: ForgeKind,
    capabilities: CapabilitySet,
    f: F,
}

impl<F> fmt::Debug for FnInboxSource<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FnInboxSource")
            .field("account", &self.account)
            .field("forge", &self.forge)
            .finish_non_exhaustive()
    }
}

impl<F> FnInboxSource<F>
where
    F: Fn(CacheMode) -> Result<SourceFetch, UnifiedInboxError> + Send + Sync,
{
    /// Wrap `f` as an account-scoped inbox source.
    pub fn new(account: AccountId, forge: ForgeKind, capabilities: CapabilitySet, f: F) -> Self {
        Self {
            account,
            forge,
            capabilities,
            f,
        }
    }
}

#[async_trait]
impl<F> UnifiedInboxSource for FnInboxSource<F>
where
    F: Fn(CacheMode) -> Result<SourceFetch, UnifiedInboxError> + Send + Sync,
{
    fn account(&self) -> &AccountId {
        &self.account
    }

    fn forge(&self) -> ForgeKind {
        self.forge
    }

    fn capabilities(&self) -> CapabilitySet {
        self.capabilities
    }

    async fn fetch(&self, cache: CacheMode) -> Result<SourceFetch, UnifiedInboxError> {
        (self.f)(cache)
    }
}

/// How an inbox source authenticates API requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InboxAuthScheme {
    /// `Authorization: Bearer <token>` (GitHub, GitLab OAuth).
    Bearer,
    /// `Authorization: token <token>` (Forgejo, Gitea, Codeberg).
    #[default]
    Token,
    /// `PRIVATE-TOKEN: <token>` (GitLab personal access tokens).
    PrivateToken,
}

impl InboxAuthScheme {
    fn into_rest(self) -> AuthScheme {
        match self {
            Self::Bearer => AuthScheme::Bearer,
            Self::Token => AuthScheme::Token,
            Self::PrivateToken => AuthScheme::PrivateToken,
        }
    }
}

/// Configuration for one HTTP-backed account source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboxAccountConfig {
    /// Signed-in account whose token is read from `ForgeCredentials`.
    pub account: AccountId,
    /// Forge API base URL (including `/api/v4` or `/api/v1` when applicable).
    pub api_base: String,
    /// Authentication header scheme.
    pub auth_scheme: InboxAuthScheme,
    /// Repositories to poll for this account.
    pub repos: Vec<Remote>,
}

impl InboxAccountConfig {
    /// Construct a source config with the default auth scheme for `account`'s forge.
    pub fn new(account: AccountId, api_base: impl Into<String>, repos: Vec<Remote>) -> Self {
        let auth_scheme = default_auth_scheme(account.forge());
        Self {
            account,
            api_base: api_base.into(),
            auth_scheme,
            repos,
        }
    }

    /// Override the authentication header scheme.
    pub fn with_auth_scheme(mut self, auth_scheme: InboxAuthScheme) -> Self {
        self.auth_scheme = auth_scheme;
        self
    }
}

/// HTTP-backed inbox source for one account on one forge.
///
/// Uses [`ForgeHttpClient`]'s conditional ETag cache (partitioned by `AccountId`)
/// for the `/user`, list, CI-status and review endpoints, so repeated refreshes
/// send `If-None-Match` and reuse cached bodies after `304 Not Modified`.
#[derive(Clone, Debug)]
pub struct HttpInboxSource {
    account: AccountId,
    forge: ForgeKind,
    api_base: String,
    auth_scheme: InboxAuthScheme,
    credentials: Arc<ForgeCredentials>,
    http: ForgeHttpClient,
    repos: Vec<Remote>,
    capabilities: CapabilitySet,
}

impl HttpInboxSource {
    /// Construct an HTTP source scoped to `account`.
    pub fn new(
        account: AccountId,
        api_base: impl Into<String>,
        credentials: Arc<ForgeCredentials>,
        http: ForgeHttpClient,
        repos: Vec<Remote>,
    ) -> Self {
        let forge = account.forge();
        Self {
            account,
            forge,
            api_base: api_base.into().trim_end_matches('/').to_owned(),
            auth_scheme: default_auth_scheme(forge),
            credentials,
            http,
            repos,
            capabilities: capabilities_for_forge(forge),
        }
    }

    /// Construct from an [`InboxAccountConfig`].
    pub fn from_config(
        config: InboxAccountConfig,
        credentials: Arc<ForgeCredentials>,
        http: ForgeHttpClient,
    ) -> Self {
        let mut source = Self::new(
            config.account,
            config.api_base,
            credentials,
            http,
            config.repos,
        );
        source.auth_scheme = config.auth_scheme;
        source
    }

    /// Override the auth header scheme (e.g. Bearer for GitLab OAuth).
    pub fn with_auth_scheme(mut self, scheme: InboxAuthScheme) -> Self {
        self.auth_scheme = scheme;
        self
    }

    /// Override the declared capability set.
    pub fn with_capabilities(mut self, capabilities: CapabilitySet) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Configured API base URL.
    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        token: &SecretToken,
        cache: CacheMode,
    ) -> Result<HttpResponse<T>, UnifiedInboxError> {
        use reqwest::Method;

        let url = format!("{}{}", self.api_base, path);
        let request = authenticated_request(
            Method::GET,
            url,
            token,
            self.auth_scheme.into_rest(),
            &self.account,
            cache,
        );
        self.http
            .send(request)
            .await
            .map_err(|error| UnifiedInboxError::Forge {
                forge: self.forge,
                message: format!("{}", map_http_error(forge_label(self.forge), error)),
            })
    }

    async fn current_login(
        &self,
        token: &SecretToken,
        cache: CacheMode,
    ) -> Result<String, UnifiedInboxError> {
        match self.get_json::<InboxUserWire>("/user", token, cache).await {
            Ok(response) => {
                if let Some(login) = response.body.login() {
                    return Ok(login);
                }
            }
            Err(error) => {
                if let Some(login) = self.account.login() {
                    return Ok(login.to_owned());
                }
                return Err(error);
            }
        }
        self.account
            .login()
            .map(str::to_owned)
            .ok_or_else(|| UnifiedInboxError::Forge {
                forge: self.forge,
                message: "no login returned by /user".to_owned(),
            })
    }
}

#[async_trait]
impl UnifiedInboxSource for HttpInboxSource {
    fn account(&self) -> &AccountId {
        &self.account
    }

    fn forge(&self) -> ForgeKind {
        self.forge
    }

    fn capabilities(&self) -> CapabilitySet {
        self.capabilities
    }

    async fn fetch(&self, cache: CacheMode) -> Result<SourceFetch, UnifiedInboxError> {
        let token = resolve_token(forge_label(self.forge), &self.credentials, &self.account)
            .await
            .map_err(|error| UnifiedInboxError::Forge {
                forge: self.forge,
                message: error.to_string(),
            })?;
        let login = self.current_login(&token, cache).await?;
        let mut not_modified = 0;
        let mut fetched = 0;
        let mut seen = BTreeSet::new();
        let mut candidates = Vec::new();
        let now = unix_now();

        for remote in &self.repos {
            let Some(identity) = RemoteIdentity::from_remote(remote) else {
                continue;
            };
            let slug = identity.repo();
            if !seen.insert(slug.clone()) {
                continue;
            }
            let list_path = list_path(self.forge, &identity);
            let list: HttpResponse<Vec<InboxPrWire>> =
                self.get_json(&list_path, &token, cache).await?;
            record_response(&list, &mut not_modified, &mut fetched);
            let list_cached = list.from_cache();

            for wire in list.body {
                let Some(candidate) = self
                    .build_candidate(
                        wire,
                        &identity,
                        &slug,
                        &login,
                        &token,
                        cache,
                        list_cached,
                        &mut not_modified,
                        &mut fetched,
                    )
                    .await
                else {
                    continue;
                };
                if !candidate.reasons_for(&login).is_empty()
                    && priority_score(&candidate, &candidate.reasons_for(&login), now) > 0
                {
                    candidates.push(candidate);
                }
            }
        }
        Ok(SourceFetch {
            login,
            candidates,
            not_modified,
            fetched,
        })
    }
}

impl HttpInboxSource {
    #[allow(clippy::too_many_arguments)]
    async fn build_candidate(
        &self,
        wire: InboxPrWire,
        identity: &RemoteIdentity,
        repo_slug: &str,
        login: &str,
        token: &SecretToken,
        cache: CacheMode,
        list_cached: bool,
        not_modified: &mut usize,
        fetched: &mut usize,
    ) -> Option<InboxCandidate> {
        let number = wire.number();
        let author_login = wire
            .user
            .as_ref()
            .or(wire.author.as_ref())
            .and_then(InboxUserWire::login)?;
        let authored = author_login.eq_ignore_ascii_case(login);
        let requested_reviewers = wire.requested_reviewers();
        let assignees = wire.assignees();
        let relevant = requested_reviewers
            .iter()
            .chain(assignees.iter())
            .any(|name| name.eq_ignore_ascii_case(login))
            || authored;
        if !relevant {
            return None;
        }

        let mut all_cached = list_cached;
        let mut failing_ci = wire.pipeline_failed();
        let mut changes_requested = wire.gitlab_changes_requested();

        let sha = wire.head_sha();
        if authored {
            // CI signal for the account's own PRs/MRs.
            if self.capabilities.forge.get(ForgeCapability::CiStatus)
                && !sha.is_empty()
                && let Some(path) = ci_path(self.forge, identity, &sha)
                && let Ok(response) = self.get_json::<InboxCiWire>(&path, token, cache).await
            {
                record_response(&response, not_modified, fetched);
                all_cached &= response.from_cache();
                failing_ci = wire.pipeline_failed() || response.body.is_failing();
            }
            // Changes-requested signal for the account's own PRs/MRs.
            if self.capabilities.forge.get(ForgeCapability::RequestChanges)
                && number > 0
                && let Ok(response) = self
                    .get_json::<Vec<InboxReviewWire>>(
                        &reviews_path(self.forge, identity, number),
                        token,
                        cache,
                    )
                    .await
            {
                record_response(&response, not_modified, fetched);
                all_cached &= response.from_cache();
                changes_requested |= response
                    .body
                    .iter()
                    .any(|review| review.is_changes_requested());
            }
        }

        let state = wire.normalized_state();
        let draft = wire.draft || wire.work_in_progress;
        let reviewers = wire
            .reviewer_wires()
            .into_iter()
            .map(|(user, state)| Reviewer {
                login: user.login().unwrap_or_default(),
                display_name: user.name.clone(),
                state,
            })
            .collect();
        let checks = if failing_ci {
            vec![CheckRun {
                id: sha.clone(),
                name: "head pipeline".to_owned(),
                status: CheckStatus::Failure,
                conclusion: Some("failed".to_owned()),
                url: None,
                started_at: None,
                completed_at: None,
            }]
        } else {
            Vec::new()
        };
        let pr = PullRequest {
            id: wire.id_string(),
            number,
            title: wire.title.clone(),
            body: wire.body.clone().unwrap_or_default(),
            state,
            author: Author {
                name: author_login.clone(),
                email: String::new(),
            },
            source_branch: wire.source_branch.clone(),
            target_branch: wire.target_branch.clone(),
            source_repo: None,
            base_commit: wire
                .diff_refs
                .as_ref()
                .map(|d| d.base_sha.clone())
                .unwrap_or_default()
                .into(),
            head_commit: sha.clone().into(),
            url: wire
                .web_url
                .clone()
                .or(wire.html_url.clone())
                .unwrap_or_default(),
            draft,
            mergeable: None,
            reviewers,
            comments: Vec::new(),
            checks,
            updated_at: wire.updated_at.as_deref().and_then(parse_timestamp),
            diff: Diff::default(),
        };
        Some(InboxCandidate {
            pr,
            repo_slug: repo_slug.to_owned(),
            requested_reviewers,
            assignees,
            author_login: Some(author_login),
            failing_ci,
            changes_requested,
            from_cache: all_cached,
        })
    }
}

/// Aggregate multiple account-scoped sources into one unified inbox.
#[derive(Clone, Debug, Default)]
pub struct UnifiedInbox {
    sources: Vec<Arc<dyn UnifiedInboxSource>>,
}

impl UnifiedInbox {
    /// Create an inbox over `sources`.
    pub fn new(sources: Vec<Arc<dyn UnifiedInboxSource>>) -> Self {
        Self { sources }
    }

    /// Build HTTP sources for every account mapped in `accounts` with read permission.
    ///
    /// Repositories are partitioned by the account selected for each remote, and
    /// default API bases are derived from each account's host.
    pub fn from_account_store(
        accounts: &AccountStore,
        http: ForgeHttpClient,
        repos: &[Remote],
    ) -> Self {
        let mut by_account: BTreeMap<AccountId, (String, Vec<Remote>)> = BTreeMap::new();
        for remote in repos {
            if let Some((info, grants, _)) = accounts.permission_details_for_remote(remote)
                && grants.allows(Permission::Read)
            {
                let entry = by_account
                    .entry(info.id.clone())
                    .or_insert_with(|| (default_api_base(&info), Vec::new()));
                if !entry.1.contains(remote) {
                    entry.1.push(remote.clone());
                }
            }
        }
        let sources = by_account
            .into_iter()
            .map(|(account, (api_base, repos))| {
                Arc::new(HttpInboxSource::new(
                    account,
                    api_base,
                    Arc::clone(accounts.credentials()),
                    http.clone(),
                    repos,
                )) as Arc<dyn UnifiedInboxSource>
            })
            .collect();
        Self::new(sources)
    }

    /// Build HTTP sources from explicit per-account configs (for custom hosts or
    /// multiple accounts on the same forge).
    pub fn from_configs(
        configs: Vec<InboxAccountConfig>,
        credentials: Arc<ForgeCredentials>,
        http: ForgeHttpClient,
    ) -> Self {
        let sources = configs
            .into_iter()
            .map(|config| {
                Arc::new(HttpInboxSource::from_config(
                    config,
                    Arc::clone(&credentials),
                    http.clone(),
                )) as Arc<dyn UnifiedInboxSource>
            })
            .collect();
        Self::new(sources)
    }

    /// Configured sources.
    pub fn sources(&self) -> &[Arc<dyn UnifiedInboxSource>] {
        &self.sources
    }

    /// Refresh every source, isolating failures and capability-gated reasons.
    pub async fn refresh(&self, options: UnifiedInboxOptions) -> UnifiedSnapshot {
        let cache = if options.force_refresh {
            CacheMode::Bypass
        } else {
            CacheMode::Conditional
        };
        let now = unix_now();
        let mut items = Vec::new();
        let mut failures = Vec::new();
        let mut skipped: Vec<UnsupportedReason> = Vec::new();
        let mut not_modified = 0;
        let mut fetched = 0;

        for source in &self.sources {
            match source.fetch(cache).await {
                Ok(result) => {
                    not_modified += result.not_modified;
                    fetched += result.fetched;
                    for candidate in result.candidates {
                        let raw = candidate.reasons_for(&result.login);
                        let (supported, unsupported) = gate_reasons(&raw, source.capabilities());
                        for reason in unsupported {
                            let entry = UnsupportedReason {
                                account: source.account().clone(),
                                forge: source.forge(),
                                reason,
                                required_capability: required_capability(reason),
                                explanation: unsupported_explanation(source.forge(), reason),
                            };
                            if !skipped.contains(&entry) {
                                skipped.push(entry);
                            }
                        }
                        let Some(primary) = supported.first().copied() else {
                            continue;
                        };
                        let priority = priority_score(&candidate, &supported, now);
                        let item = InboxItem {
                            from_cache: candidate.from_cache,
                            pr: candidate.pr,
                            repo_slug: candidate.repo_slug,
                            reasons: supported,
                            priority,
                            summary: primary.label().to_owned(),
                        };
                        if !options.filter.matches(&item) {
                            continue;
                        }
                        items.push(UnifiedInboxItem {
                            item,
                            account: source.account().clone(),
                            forge: source.forge(),
                        });
                    }
                }
                Err(error) => {
                    failures.push(UnifiedSourceFailure {
                        account: source.account().clone(),
                        forge: source.forge(),
                        message: sanitize_message(&error.to_string()),
                    });
                }
            }
        }

        sort_unified_items(&mut items, options.sort);
        if let Some(limit) = options.limit {
            items.truncate(limit);
        }
        UnifiedSnapshot {
            items,
            failures,
            skipped,
            incremental: fetched == 0 && not_modified > 0,
            not_modified,
            fetched,
            refreshed_at: now,
        }
    }
}

/// Sort unified rows using the exact primary/tie-break order of
/// `github::inbox::sort_items`, extended with `(forge, account)` so identical
/// PR numbers across accounts remain deterministic.
pub fn sort_unified_items(items: &mut [UnifiedInboxItem], sort: InboxSort) {
    let updated = |item: &UnifiedInboxItem| item.item.pr.updated_at.unwrap_or(i64::MIN);
    items.sort_by(|a, b| {
        let primary = match sort {
            InboxSort::Priority => b
                .item
                .priority
                .cmp(&a.item.priority)
                .then_with(|| updated(b).cmp(&updated(a))),
            InboxSort::Updated => updated(b)
                .cmp(&updated(a))
                .then_with(|| b.item.priority.cmp(&a.item.priority)),
            InboxSort::WaitingLongest => updated(a)
                .cmp(&updated(b))
                .then_with(|| b.item.priority.cmp(&a.item.priority)),
            InboxSort::Repo => std::cmp::Ordering::Equal,
        };
        primary
            .then_with(|| a.item.repo_slug.cmp(&b.item.repo_slug))
            .then_with(|| a.item.pr.number.cmp(&b.item.pr.number))
            .then_with(|| forge_name(a.forge).cmp(forge_name(b.forge)))
            .then_with(|| a.account.cmp(&b.account))
    });
}

/// Result of a unified triage key press.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnifiedTriageIntent {
    /// Open the selected unified row with its forge and account badges.
    Open(UnifiedInboxItem),
}

/// UI-independent keyboard triage over the unified inbox.
///
/// Mirrors `github::inbox::InboxTriage`: `j`/`k` move, `g`/`G` jump, Enter opens,
/// `s` cycles sort, Escape or `/` clears the filter. Selection is preserved across
/// snapshots by `(account, forge, repo_slug, pr.number)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedInboxTriage {
    pub items: Vec<UnifiedInboxItem>,
    pub selected: Option<usize>,
    pub sort: InboxSort,
    pub filter: InboxFilter,
}

impl UnifiedInboxTriage {
    /// Create an empty triage state with the given sort and filter.
    pub fn new(sort: InboxSort, filter: InboxFilter) -> Self {
        Self {
            items: Vec::new(),
            selected: None,
            sort,
            filter,
        }
    }

    /// Indices into [`Self::items`] passing the current filter, in display order.
    pub fn visible_indices(&self) -> Vec<usize> {
        self.items
            .iter()
            .enumerate()
            .filter(|(_, row)| self.filter.matches(&row.item))
            .map(|(index, _)| index)
            .collect()
    }

    /// Apply a fresh snapshot, re-sorting and preserving the selected row.
    pub fn apply_snapshot(&mut self, snapshot: UnifiedSnapshot) -> Vec<UnifiedInboxItem> {
        let current = self.selection_key();
        let mut items = snapshot.items;
        sort_unified_items(&mut items, self.sort);
        self.items = items;
        self.selected = self.visible_position_for(current.as_ref());
        self.visible_items()
    }

    /// Rows currently visible after filtering and sorting.
    pub fn visible_items(&self) -> Vec<UnifiedInboxItem> {
        self.visible_indices()
            .into_iter()
            .filter_map(|index| self.items.get(index).cloned())
            .collect()
    }

    /// Selected row index within the visible view.
    pub fn selected_index(&self) -> Option<usize> {
        let len = self.visible_indices().len();
        self.selected.filter(|index| *index < len)
    }

    /// Currently selected row.
    pub fn selected_item(&self) -> Option<&UnifiedInboxItem> {
        let position = self.selected_index()?;
        self.visible_indices()
            .get(position)
            .and_then(|index| self.items.get(*index))
    }

    /// Set the filter without discarding hidden rows.
    pub fn set_filter(&mut self, filter: InboxFilter) {
        let current = self.selection_key();
        self.filter = filter;
        self.selected = self.visible_position_for(current.as_ref());
    }

    /// Set the sort order while preserving the selected row.
    pub fn set_sort(&mut self, sort: InboxSort) {
        let current = self.selection_key();
        self.sort = sort;
        sort_unified_items(&mut self.items, sort);
        self.selected = self.visible_position_for(current.as_ref());
    }

    /// Handle one triage key, returning an intent when the person pressed Open.
    pub fn handle_key(&mut self, key: TriageKey) -> Option<UnifiedTriageIntent> {
        let len = self.visible_indices().len();
        match key {
            TriageKey::Down => {
                if len > 0 {
                    self.selected = Some(match self.selected_index() {
                        Some(index) => (index + 1).min(len - 1),
                        None => 0,
                    });
                }
                None
            }
            TriageKey::Up => {
                if len > 0 {
                    self.selected = Some(match self.selected_index() {
                        Some(index) => index.saturating_sub(1),
                        None => 0,
                    });
                }
                None
            }
            TriageKey::Home => {
                self.selected = (len > 0).then_some(0);
                None
            }
            TriageKey::End => {
                self.selected = (len > 0).then_some(len - 1);
                None
            }
            TriageKey::Open => self.selected_item().cloned().map(UnifiedTriageIntent::Open),
            TriageKey::CycleSort => {
                self.set_sort(self.sort.next());
                None
            }
            TriageKey::ClearFilter => {
                self.set_filter(InboxFilter::default());
                None
            }
        }
    }

    /// Handle one character using the same key map as `github::inbox::triage_key_from_char`.
    pub fn handle_char(&mut self, c: char) -> Option<UnifiedTriageIntent> {
        self.handle_key(triage_key_from_char(c)?)
    }

    fn selection_key(&self) -> Option<(AccountId, ForgeKind, String, u64)> {
        self.selected_item().map(|row| {
            (
                row.account.clone(),
                row.forge,
                row.item.repo_slug.clone(),
                row.item.pr.number,
            )
        })
    }

    fn visible_position_for(
        &self,
        key: Option<&(AccountId, ForgeKind, String, u64)>,
    ) -> Option<usize> {
        let visible = self.visible_indices();
        if let Some((account, forge, slug, number)) = key
            && let Some(position) = visible.iter().position(|index| {
                self.items.get(*index).is_some_and(|row| {
                    &row.account == account
                        && row.forge == *forge
                        && row.item.repo_slug == *slug
                        && row.item.pr.number == *number
                })
            })
        {
            return Some(position);
        }
        (!visible.is_empty()).then_some(0)
    }
}

// --- Wire formats (minimal, sanitized, no credentials) ---

#[derive(Clone, Debug, Default, Deserialize)]
struct InboxUserWire {
    #[serde(default)]
    login: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

impl InboxUserWire {
    fn login(&self) -> Option<String> {
        self.login
            .as_deref()
            .or(self.username.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
struct InboxReviewerWire {
    #[serde(flatten)]
    user: InboxUserWire,
    #[serde(default)]
    state: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct InboxHeadWire {
    #[serde(default)]
    sha: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct InboxDiffRefsWire {
    #[serde(default)]
    base_sha: String,
    #[serde(default)]
    head_sha: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct InboxPipelineWire {
    #[serde(default)]
    status: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct InboxPrWire {
    #[serde(default)]
    number: Option<u64>,
    #[serde(default)]
    iid: Option<u64>,
    #[serde(default)]
    id: Option<serde_json::Value>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    work_in_progress: bool,
    #[serde(default)]
    user: Option<InboxUserWire>,
    #[serde(default)]
    author: Option<InboxUserWire>,
    #[serde(default)]
    requested_reviewers: Vec<InboxUserWire>,
    #[serde(default)]
    reviewers: Vec<InboxReviewerWire>,
    #[serde(default)]
    assignees: Vec<InboxUserWire>,
    #[serde(default)]
    assignee: Option<InboxUserWire>,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    head: Option<InboxHeadWire>,
    #[serde(default)]
    sha: Option<String>,
    #[serde(default)]
    diff_refs: Option<InboxDiffRefsWire>,
    #[serde(default)]
    head_pipeline: Option<InboxPipelineWire>,
    #[serde(default)]
    source_branch: String,
    #[serde(default)]
    target_branch: String,
    #[serde(default)]
    web_url: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
}

impl InboxPrWire {
    fn number(&self) -> u64 {
        self.number.or(self.iid).unwrap_or(0)
    }

    fn id_string(&self) -> String {
        match &self.id {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => self.number().to_string(),
        }
    }

    fn head_sha(&self) -> String {
        self.head
            .as_ref()
            .map(|h| h.sha.clone())
            .or_else(|| self.sha.clone())
            .or_else(|| self.diff_refs.as_ref().map(|d| d.head_sha.clone()))
            .unwrap_or_default()
    }

    fn requested_reviewers(&self) -> Vec<String> {
        let mut logins: Vec<String> = self
            .requested_reviewers
            .iter()
            .filter_map(InboxUserWire::login)
            .collect();
        // GitLab's `reviewers` are requested reviewers while their state is empty.
        for reviewer in &self.reviewers {
            let is_requested = reviewer
                .state
                .as_deref()
                .is_none_or(|state| state.trim().is_empty());
            if is_requested && let Some(login) = reviewer.user.login() {
                logins.push(login);
            }
        }
        logins.sort();
        logins.dedup();
        logins
    }

    fn assignees(&self) -> Vec<String> {
        let mut logins: Vec<String> = self
            .assignees
            .iter()
            .filter_map(InboxUserWire::login)
            .collect();
        if let Some(login) = self.assignee.as_ref().and_then(InboxUserWire::login) {
            logins.push(login);
        }
        logins.sort();
        logins.dedup();
        logins
    }

    fn gitlab_changes_requested(&self) -> bool {
        self.reviewers.iter().any(|reviewer| {
            reviewer
                .state
                .as_deref()
                .is_some_and(|state| state.eq_ignore_ascii_case("changes_requested"))
        })
    }

    fn pipeline_failed(&self) -> bool {
        self.head_pipeline.as_ref().is_some_and(|pipeline| {
            matches!(
                pipeline.status.to_ascii_lowercase().as_str(),
                "failed" | "failure" | "error"
            )
        })
    }

    fn reviewer_wires(&self) -> Vec<(InboxUserWire, ReviewState)> {
        let mut out: Vec<(InboxUserWire, ReviewState)> = self
            .reviewers
            .iter()
            .map(|reviewer| {
                let state = match reviewer.state.as_deref().unwrap_or_default() {
                    "approved" => ReviewState::Approved,
                    "changes_requested" => ReviewState::ChangesRequested,
                    _ => ReviewState::None,
                };
                (reviewer.user.clone(), state)
            })
            .collect();
        for user in &self.requested_reviewers {
            out.push((user.clone(), ReviewState::None));
        }
        out
    }

    fn normalized_state(&self) -> ReviewState {
        if self.draft || self.work_in_progress {
            return ReviewState::Draft;
        }
        match self
            .state
            .as_deref()
            .unwrap_or("open")
            .to_ascii_lowercase()
            .as_str()
        {
            "merged" | "merged_closed" => ReviewState::Merged,
            "closed" | "closed_issue" => ReviewState::Closed,
            "locked" => ReviewState::Open,
            _ => ReviewState::Open,
        }
    }
}

/// CI status payload: GitHub combined status object or Forgejo/Gitea status array.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum InboxCiWire {
    Combined {
        #[serde(default)]
        state: String,
    },
    Statuses(Vec<InboxStatusEntry>),
}

#[derive(Clone, Debug, Deserialize)]
struct InboxStatusEntry {
    #[serde(default)]
    state: String,
}

impl InboxCiWire {
    fn is_failing(&self) -> bool {
        let failing = |state: &str| {
            matches!(
                parse_check_status(state),
                CheckStatus::Failure | CheckStatus::TimedOut
            )
        };
        match self {
            Self::Combined { state } => failing(state),
            Self::Statuses(entries) => entries.iter().any(|entry| failing(&entry.state)),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
struct InboxReviewWire {
    #[serde(default)]
    state: Option<String>,
}

impl InboxReviewWire {
    fn is_changes_requested(&self) -> bool {
        self.state
            .as_deref()
            .is_some_and(|state| state.eq_ignore_ascii_case("CHANGES_REQUESTED"))
    }
}

fn record_response<T>(response: &HttpResponse<T>, not_modified: &mut usize, fetched: &mut usize) {
    if response.from_cache() {
        *not_modified += 1;
    } else {
        *fetched += 1;
    }
}

/// Default authentication scheme for a forge.
pub fn default_auth_scheme(forge: ForgeKind) -> InboxAuthScheme {
    match forge {
        ForgeKind::GitHub => InboxAuthScheme::Bearer,
        ForgeKind::GitLab => InboxAuthScheme::PrivateToken,
        ForgeKind::Forgejo | ForgeKind::Gitea => InboxAuthScheme::Token,
    }
}

/// Default REST API base URL for an account's host.
pub fn default_api_base(account: &AccountInfo) -> String {
    default_api_base_for(account.forge, &account.host)
}

fn default_api_base_for(forge: ForgeKind, host: &str) -> String {
    match forge {
        ForgeKind::GitHub => {
            if host.eq_ignore_ascii_case("github.com") {
                "https://api.github.com".to_owned()
            } else {
                format!("https://api.{host}")
            }
        }
        ForgeKind::GitLab => format!("https://{host}/api/v4"),
        ForgeKind::Forgejo | ForgeKind::Gitea => format!("https://{host}/api/v1"),
    }
}

fn list_path(forge: ForgeKind, identity: &RemoteIdentity) -> String {
    match forge {
        ForgeKind::GitHub => format!(
            "/repos/{}/{}/pulls?state=open&per_page=50&sort=updated&direction=desc",
            identity.owner, identity.name
        ),
        ForgeKind::GitLab => format!(
            "/projects/{}/merge_requests?state=opened&per_page=50&order_by=updated_at&sort=desc",
            percent_encode_segment(&format!("{}/{}", identity.owner, identity.name))
        ),
        ForgeKind::Forgejo | ForgeKind::Gitea => format!(
            "/repos/{}/{}/pulls?state=open&limit=50&sort=updated",
            identity.owner, identity.name
        ),
    }
}

fn ci_path(forge: ForgeKind, identity: &RemoteIdentity, sha: &str) -> Option<String> {
    if sha.is_empty() {
        return None;
    }
    match forge {
        ForgeKind::GitHub => Some(format!(
            "/repos/{}/{}/commits/{sha}/status",
            identity.owner, identity.name
        )),
        ForgeKind::GitLab => Some(format!(
            "/projects/{}/repository/commits/{sha}/statuses",
            percent_encode_segment(&format!("{}/{}", identity.owner, identity.name))
        )),
        ForgeKind::Forgejo | ForgeKind::Gitea => Some(format!(
            "/repos/{}/{}/statuses/{sha}",
            identity.owner, identity.name
        )),
    }
}

fn reviews_path(forge: ForgeKind, identity: &RemoteIdentity, number: u64) -> String {
    match forge {
        ForgeKind::GitHub => format!(
            "/repos/{}/{}/pulls/{number}/reviews",
            identity.owner, identity.name
        ),
        ForgeKind::GitLab => format!(
            "/projects/{}/merge_requests/{number}/reviews",
            percent_encode_segment(&format!("{}/{}", identity.owner, identity.name))
        ),
        ForgeKind::Forgejo | ForgeKind::Gitea => format!(
            "/repos/{}/{}/pulls/{number}/reviews",
            identity.owner, identity.name
        ),
    }
}

const fn forge_name(forge: ForgeKind) -> &'static str {
    match forge {
        ForgeKind::GitHub => "github",
        ForgeKind::GitLab => "gitlab",
        ForgeKind::Forgejo => "forgejo",
        ForgeKind::Gitea => "gitea",
    }
}

const fn forge_label(forge: ForgeKind) -> &'static str {
    forge_name(forge)
}

fn sanitize_message(message: &str) -> String {
    message
        .chars()
        .take(240)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::inbox::{InboxSnapshot, InboxTriage};

    fn candidate(title: &str, repo_slug: &str, number: u64, updated_at: i64) -> InboxCandidate {
        InboxCandidate {
            pr: PullRequest {
                id: number.to_string(),
                number,
                title: title.to_owned(),
                body: String::new(),
                state: ReviewState::Open,
                author: Author {
                    name: "someone".to_owned(),
                    email: String::new(),
                },
                source_branch: "feature".to_owned(),
                target_branch: "main".to_owned(),
                source_repo: None,
                base_commit: "base".into(),
                head_commit: "head".into(),
                url: String::new(),
                draft: false,
                mergeable: None,
                reviewers: Vec::new(),
                comments: Vec::new(),
                checks: Vec::new(),
                updated_at: Some(updated_at),
                diff: Diff::default(),
            },
            repo_slug: repo_slug.to_owned(),
            requested_reviewers: vec!["alice".to_owned()],
            assignees: Vec::new(),
            author_login: Some("someone".to_owned()),
            failing_ci: false,
            changes_requested: false,
            from_cache: false,
        }
    }

    fn build_snapshot(sort: InboxSort) -> (UnifiedSnapshot, Vec<InboxItem>) {
        let candidates = vec![
            candidate("low", "acme/a", 1, 1000),
            candidate("high", "acme/b", 2, 2000),
            candidate("mid", "acme/c", 3, 1500),
        ];
        let items: Vec<InboxItem> = candidates
            .into_iter()
            .map(|c| {
                let reasons = c.reasons_for("alice");
                InboxItem {
                    from_cache: false,
                    priority: priority_score(&c, &reasons, 3000),
                    pr: c.pr,
                    repo_slug: c.repo_slug,
                    summary: reasons[0].label().to_owned(),
                    reasons,
                }
            })
            .collect();
        let mut gh_items = items.clone();
        crate::github::inbox::sort_items(&mut gh_items, sort);
        let mut unified: Vec<UnifiedInboxItem> = items
            .into_iter()
            .map(|item| UnifiedInboxItem {
                item,
                account: AccountId::new(ForgeKind::GitHub, "github.com", Some("alice")),
                forge: ForgeKind::GitHub,
            })
            .collect();
        sort_unified_items(&mut unified, sort);
        let snapshot = UnifiedSnapshot {
            items: unified,
            ..UnifiedSnapshot::default()
        };
        (snapshot, gh_items)
    }

    #[test]
    fn capability_gate_explains_unsupported_reasons() {
        let (supported, unsupported) = gate_reasons(
            &[
                InboxReason::ReviewRequested,
                InboxReason::AuthoredChangesRequested,
            ],
            capabilities_for_forge(ForgeKind::GitLab),
        );
        assert_eq!(supported, vec![InboxReason::ReviewRequested]);
        assert_eq!(unsupported, vec![InboxReason::AuthoredChangesRequested]);
        assert_eq!(
            required_capability(InboxReason::AuthoredChangesRequested),
            ForgeCapability::RequestChanges
        );
        assert!(
            unsupported_explanation(ForgeKind::GitLab, InboxReason::AuthoredChangesRequested)
                .contains("request_changes")
        );
        let (all, none) = gate_reasons(
            &[InboxReason::ReviewRequested, InboxReason::AuthoredFailingCi],
            capabilities_for_forge(ForgeKind::GitHub),
        );
        assert_eq!(all.len(), 2);
        assert!(none.is_empty());
    }

    #[test]
    fn unified_triage_matches_github_inbox_triage_order_and_keys() {
        for sort in [
            InboxSort::Priority,
            InboxSort::Updated,
            InboxSort::WaitingLongest,
            InboxSort::Repo,
        ] {
            let (snapshot, gh_items) = build_snapshot(sort);
            let mut gh_triage = InboxTriage::new(sort, InboxFilter::default());
            let gh_snapshot = InboxSnapshot {
                login: "alice".to_owned(),
                items: gh_items.clone(),
                incremental: false,
                not_modified: 0,
                fetched: 0,
                refreshed_at: 3000,
            };
            assert_eq!(gh_triage.apply_snapshot(gh_snapshot), gh_items);
            let mut unified_triage = UnifiedInboxTriage::new(sort, InboxFilter::default());
            let visible = unified_triage.apply_snapshot(snapshot);
            assert_eq!(
                visible
                    .iter()
                    .map(|row| row.item.pr.title.clone())
                    .collect::<Vec<_>>(),
                gh_items
                    .iter()
                    .map(|item| item.pr.title.clone())
                    .collect::<Vec<_>>()
            );
            assert_eq!(unified_triage.handle_char('j'), None);
            assert_eq!(unified_triage.selected_index(), Some(1));
            assert_eq!(unified_triage.handle_char('k'), None);
            assert_eq!(unified_triage.selected_index(), Some(0));
            assert_eq!(unified_triage.handle_char('G'), None);
            assert_eq!(unified_triage.selected_index(), Some(2));
            let opened = unified_triage.handle_char('\r');
            assert!(matches!(opened, Some(UnifiedTriageIntent::Open(_))));
            assert_eq!(unified_triage.handle_char('s'), None);
            assert_eq!(unified_triage.sort, sort.next());
            assert_eq!(unified_triage.handle_char('\x1b'), None);
            assert_eq!(unified_triage.filter, InboxFilter::default());
        }
    }

    #[test]
    fn badges_identify_forge_and_account() {
        let row = UnifiedInboxItem {
            item: build_snapshot(InboxSort::Priority).0.items[0].item.clone(),
            account: AccountId::new(ForgeKind::GitLab, "gitlab.com", Some("alice")),
            forge: ForgeKind::GitLab,
        };
        assert_eq!(row.badges().forge, "gitlab");
        assert_eq!(row.badges().account, "alice");
        assert_eq!(row.badge_label(), "gitlab/alice@gitlab.com");
    }
}

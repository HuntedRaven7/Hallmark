//! Forgejo provider, including Codeberg (issue #52).
//!
//! Forgejo exposes a Gitea-derived `/api/v1` REST API: pull requests, issue comments,
//! review comments, review decisions and commit statuses. Codeberg is a public Forgejo
//! instance and is provided as a preset ([`ForgejoConfig::codeberg`] or
//! [`CODEBERG_API`]); self-hosted instances use [`ForgejoConfig::for_host`] or
//! [`ForgejoConfig::with_api_base`].
//!
//! Shared API mapping lives in [`crate::gitea_family`]; the Forgejo-specific flavor
//! (provider name, `ForgeKind::Forgejo`, [`ForgeCapabilities::forgejo`], default
//! `Authorization: token` header required by Codeberg and the `Forgejo ...` version
//! string) is isolated here. See [`crate::gitea`] for the documented differences
//! from Gitea.

use std::sync::Arc;

use async_trait::async_trait;
use hallmark_core::{
    CapabilitySet, CheckRun, Comment, ForgeCapabilities, ForgeKind, ForgeProvider, NewComment,
    PullRequest, PullRequestFilter, Remote, Result, ReviewEvent,
};

use crate::accounts::AccountId;
use crate::credentials::ForgeCredentials;
use crate::gitea_family::{
    GiteaFamilyAuth, GiteaFamilyConfig, GiteaFamilyFlavor, GiteaFamilyProvider, GiteaFamilyRepo,
};
use crate::http::ForgeHttpClient;

/// Default API base for Codeberg (Forgejo).
pub const CODEBERG_API: &str = "https://codeberg.org/api/v1";

/// Configuration for Forgejo instances (alias of the shared Gitea-family config).
pub type ForgejoConfig = GiteaFamilyConfig;

/// A `owner/name` Forgejo repository parsed from a [`Remote`].
pub type ForgejoRepo = GiteaFamilyRepo;

/// Authentication header style for Forgejo.
pub type ForgejoAuth = GiteaFamilyAuth;

const FLAVOR: GiteaFamilyFlavor = GiteaFamilyFlavor {
    name: "forgejo",
    kind: ForgeKind::Forgejo,
    capabilities: ForgeCapabilities::forgejo(),
};

/// Forgejo provider implementing [`ForgeProvider`].
#[derive(Clone, Debug)]
pub struct ForgejoProvider(GiteaFamilyProvider);

impl ForgejoProvider {
    /// Construct a provider scoped to one signed-in account.
    pub fn new(
        config: ForgejoConfig,
        http: ForgeHttpClient,
        credentials: Arc<ForgeCredentials>,
        account: AccountId,
    ) -> Self {
        Self(GiteaFamilyProvider::new(
            FLAVOR,
            config,
            http,
            credentials,
            account,
        ))
    }

    /// Configuration for Codeberg (`https://codeberg.org/api/v1`, `Authorization: token`).
    pub fn codeberg(
        http: ForgeHttpClient,
        credentials: Arc<ForgeCredentials>,
        account: AccountId,
    ) -> Self {
        Self::new(ForgejoConfig::codeberg(), http, credentials, account)
    }

    /// Configuration for a self-hosted Forgejo instance on `host`.
    pub fn for_host(
        host: &str,
        http: ForgeHttpClient,
        credentials: Arc<ForgeCredentials>,
        account: AccountId,
    ) -> Self {
        Self::new(ForgejoConfig::for_host(host), http, credentials, account)
    }

    pub fn config(&self) -> &ForgejoConfig {
        &self.0.config
    }

    pub fn http(&self) -> &ForgeHttpClient {
        &self.0.http
    }

    pub fn account(&self) -> &AccountId {
        &self.0.account
    }

    /// Read `/api/v1/version` (Forgejo instances report a `Forgejo ...` version).
    pub async fn server_version(&self) -> Result<String> {
        self.0.server_version().await
    }
}

#[async_trait]
impl ForgeProvider for ForgejoProvider {
    fn name(&self) -> &'static str {
        self.0.name()
    }

    fn kind(&self) -> ForgeKind {
        self.0.kind()
    }

    fn capabilities(&self) -> CapabilitySet {
        self.0.capabilities()
    }

    async fn current_user(&self) -> Result<String> {
        self.0.current_user().await
    }

    async fn list_pull_requests(
        &self,
        repo: &Remote,
        filter: PullRequestFilter,
    ) -> Result<Vec<PullRequest>> {
        self.0.list_pull_requests(repo, filter).await
    }

    async fn pull_request(&self, repo: &Remote, number: u64) -> Result<PullRequest> {
        self.0.pull_request(repo, number).await
    }

    async fn comments(&self, repo: &Remote, number: u64) -> Result<Vec<Comment>> {
        self.0.comments(repo, number).await
    }

    async fn post_comment(
        &self,
        repo: &Remote,
        number: u64,
        comment: &NewComment,
    ) -> Result<Comment> {
        self.0.post_comment(repo, number, comment).await
    }

    async fn submit_review(
        &self,
        repo: &Remote,
        number: u64,
        event: ReviewEvent,
        body: Option<&str>,
    ) -> Result<()> {
        self.0.submit_review(repo, number, event, body).await
    }

    async fn check_runs(&self, repo: &Remote, number: u64) -> Result<Vec<CheckRun>> {
        self.0.check_runs(repo, number).await
    }

    async fn check_logs(&self, repo: &Remote, number: u64, check_id: &str) -> Result<String> {
        self.0.check_logs(repo, number, check_id).await
    }
}

#[cfg(test)]
mod tests;

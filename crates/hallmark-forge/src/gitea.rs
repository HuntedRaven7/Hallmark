//! Gitea provider (issue #53).
//!
//! Gitea exposes the same `/api/v1` REST surface as Forgejo for pull requests,
//! comments, reviews and commit statuses. The shared REST mapping lives in
//! [`crate::gitea_family`]; this module isolates the Gitea-specific flavor and
//! documents every intentional difference from [`crate::forgejo`]:
//!
//! | Aspect | Forgejo | Gitea |
//! |---|---|---|
//! | Public preset | `https://codeberg.org/api/v1` ([`crate::forgejo::CODEBERG_API`]) | `https://gitea.com/api/v1` ([`GITEA_COM_API`]) |
//! | `ForgeKind` / name | `Forgejo` / `"forgejo"` | `Gitea` / `"gitea"` |
//! | Capability profile | [`ForgeCapabilities::forgejo`] | [`ForgeCapabilities::gitea`] (currently identical conservative baseline) |
//! | Auth header | `Authorization: token <PAT>` (required by Codeberg) | `Authorization: token <PAT>` or `Bearer <OAuth>` |
//! | `/api/v1/version` | reports `Forgejo ...` | reports `Gitea ...` |
//! | REST endpoints | shared `/api/v1` PR, review and status endpoints | shared `/api/v1` PR, review and status endpoints |
//!
//! Self-hosted instances use [`GiteaConfig::for_host`] or
//! [`GiteaConfig::with_api_base`]. There are no Gitea-only API calls in this
//! milestone: any future Gitea-specific endpoint belongs in this module, not in
//! the shared Gitea-family core, so the two providers can evolve independently.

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

/// Default API base for Gitea Cloud (`gitea.com`).
pub const GITEA_COM_API: &str = "https://gitea.com/api/v1";

/// Configuration for Gitea instances (alias of the shared Gitea-family config).
pub type GiteaConfig = GiteaFamilyConfig;

/// A `owner/name` Gitea repository parsed from a [`Remote`].
pub type GiteaRepo = GiteaFamilyRepo;

/// Authentication header style for Gitea.
pub type GiteaAuth = GiteaFamilyAuth;

const FLAVOR: GiteaFamilyFlavor = GiteaFamilyFlavor {
    name: "gitea",
    kind: ForgeKind::Gitea,
    capabilities: ForgeCapabilities::gitea(),
};

/// Gitea provider implementing [`ForgeProvider`].
#[derive(Clone, Debug)]
pub struct GiteaProvider(GiteaFamilyProvider);

impl GiteaProvider {
    /// Construct a provider scoped to one signed-in account.
    pub fn new(
        config: GiteaConfig,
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

    /// Configuration for Gitea Cloud (`https://gitea.com/api/v1`).
    pub fn gitea_com(
        http: ForgeHttpClient,
        credentials: Arc<ForgeCredentials>,
        account: AccountId,
    ) -> Self {
        Self::new(GiteaConfig::gitea_com(), http, credentials, account)
    }

    /// Configuration for a self-hosted Gitea instance on `host`.
    pub fn for_host(
        host: &str,
        http: ForgeHttpClient,
        credentials: Arc<ForgeCredentials>,
        account: AccountId,
    ) -> Self {
        Self::new(GiteaConfig::for_host(host), http, credentials, account)
    }

    pub fn config(&self) -> &GiteaConfig {
        &self.0.config
    }

    pub fn http(&self) -> &ForgeHttpClient {
        &self.0.http
    }

    pub fn account(&self) -> &AccountId {
        &self.0.account
    }

    /// Read `/api/v1/version` (Gitea instances report a `Gitea ...` version).
    pub async fn server_version(&self) -> Result<String> {
        self.0.server_version().await
    }
}

#[async_trait]
impl ForgeProvider for GiteaProvider {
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

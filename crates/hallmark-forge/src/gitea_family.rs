//! Shared REST core for the Forgejo and Gitea providers (issues #52 and #53).
//!
//! Forgejo (including Codeberg) and Gitea share a `/api/v1` REST surface for pull
//! requests, issue comments, reviews, review comments and commit statuses. This module
//! implements that shared mapping once; [`crate::forgejo`] and [`crate::gitea`] supply
//! the provider-specific flavor (name, kind, capability profile, default host, auth
//! header and version probe). Differences between the two forges are deliberately
//! isolated in those two modules and in [`GiteaFamilyFlavor`].
//!
//! All reads use conditional `ETag` validation via [`ForgeHttpClient`]; mutations
//! bypass and invalidate the affected PR's cached URLs. Tokens are resolved from the
//! OS keyring via [`AccountId`] on each call and never stored on the provider.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;

use hallmark_core::{
    CapabilitySet, CheckRun, Comment, CoreError, Diff, ForgeCapability, ForgeProvider, NewComment,
    PullRequest, PullRequestFilter, Remote, Result, ReviewEvent, ReviewState, Reviewer,
    require_forge,
};

use crate::accounts::AccountId;
use crate::credentials::{ForgeCredentials, SecretToken};
use crate::http::{CacheMode, ForgeHttpClient, HttpResponse};
use crate::rest_common::{
    AuthScheme, GiteaFamilyUserWire, get_json, get_text, join_url, parse_check_status,
    parse_remote, parse_timestamp, parse_unified_diff, percent_encode_segment, resolve_token,
    review_comment_line, send_json, trim_base,
};

/// How Forgejo / Gitea authenticates API requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GiteaFamilyAuth {
    /// `Authorization: token <PAT>` (default; required by Codeberg).
    #[default]
    Token,
    /// `Authorization: Bearer <OAuth token>` for OAuth2 apps.
    Bearer,
}

impl From<GiteaFamilyAuth> for AuthScheme {
    fn from(auth: GiteaFamilyAuth) -> Self {
        match auth {
            GiteaFamilyAuth::Token => Self::Token,
            GiteaFamilyAuth::Bearer => Self::Bearer,
        }
    }
}

/// Endpoint and pagination configuration shared by Forgejo and Gitea.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GiteaFamilyConfig {
    /// API base URL including `/api/v1`, e.g. `https://codeberg.org/api/v1`.
    pub api_base: String,
    /// Authentication header style.
    pub auth_scheme: GiteaFamilyAuth,
    /// Page size for list endpoints.
    pub page_size: usize,
    /// Maximum number of reviews inspected when gathering review comments.
    pub max_reviews: usize,
}

impl GiteaFamilyConfig {
    /// Construct configuration for a host, appending `/api/v1`.
    pub fn for_host(host: &str) -> Self {
        let host = host.trim().trim_end_matches('/');
        let api_base = if host.is_empty() {
            "https://codeberg.org/api/v1".to_owned()
        } else if host.contains("/api/v1") {
            host.to_owned()
        } else if host.starts_with("http://") || host.starts_with("https://") {
            format!("{host}/api/v1")
        } else {
            format!("https://{host}/api/v1")
        };
        Self {
            api_base,
            ..Self::default()
        }
    }

    /// Override the API base (self-hosted subpath, HTTP test server or Codeberg).
    pub fn with_api_base(mut self, api_base: impl Into<String>) -> Self {
        self.api_base = api_base.into();
        self
    }

    /// Choose `token` or `Bearer` authentication.
    pub fn with_auth_scheme(mut self, scheme: GiteaFamilyAuth) -> Self {
        self.auth_scheme = scheme;
        self
    }

    /// Absolute URL for a path relative to `/api/v1`.
    ///
    /// Accepts a full API base (`.../api/v1`) or a host root (`https://forge.example.com`)
    /// and appends `/api/v1` when missing.
    pub fn api_url(&self, path: &str) -> String {
        let base = trim_base(&self.api_base);
        let api = if base.ends_with("/api/v1") {
            base
        } else {
            format!("{base}/api/v1")
        };
        join_url(&api, path)
    }

    /// Preset for Codeberg (`https://codeberg.org/api/v1`, `Authorization: token`).
    pub fn codeberg() -> Self {
        Self {
            api_base: "https://codeberg.org/api/v1".to_owned(),
            auth_scheme: GiteaFamilyAuth::Token,
            ..Self::default()
        }
    }

    /// Preset for Gitea Cloud (`https://gitea.com/api/v1`).
    pub fn gitea_com() -> Self {
        Self {
            api_base: "https://gitea.com/api/v1".to_owned(),
            auth_scheme: GiteaFamilyAuth::Token,
            ..Self::default()
        }
    }
}

impl Default for GiteaFamilyConfig {
    fn default() -> Self {
        Self {
            api_base: "https://codeberg.org/api/v1".to_owned(),
            auth_scheme: GiteaFamilyAuth::Token,
            page_size: 50,
            max_reviews: 20,
        }
    }
}

/// `owner/name` repository parsed from a [`Remote`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GiteaFamilyRepo {
    pub owner: String,
    pub name: String,
}

impl GiteaFamilyRepo {
    /// Parse HTTPS, HTTP, SSH, `git://` and scp-like remotes.
    pub fn from_remote(remote: &Remote) -> Result<Self> {
        let parsed = parse_remote(remote)?;
        Ok(Self {
            owner: parsed.segments[0].clone(),
            name: parsed.segments[1].clone(),
        })
    }

    /// Canonical `owner/name` slug.
    pub fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    /// Path relative to `/api/v1` for a repository endpoint.
    pub fn api_path(&self, suffix: &str) -> String {
        format!(
            "repos/{}/{}/{}",
            percent_encode_segment(&self.owner),
            percent_encode_segment(&self.name),
            suffix.trim_start_matches('/')
        )
    }
}

/// Flavor-specific settings that distinguish Forgejo from Gitea.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GiteaFamilyFlavor {
    pub name: &'static str,
    pub kind: hallmark_core::ForgeKind,
    pub capabilities: hallmark_core::ForgeCapabilities,
}

/// Shared Gitea-family provider used by [`crate::forgejo::ForgejoProvider`] and
/// [`crate::gitea::GiteaProvider`].
#[derive(Clone, Debug)]
pub(crate) struct GiteaFamilyProvider {
    pub(crate) flavor: GiteaFamilyFlavor,
    pub(crate) config: GiteaFamilyConfig,
    pub(crate) http: ForgeHttpClient,
    pub(crate) credentials: Arc<ForgeCredentials>,
    pub(crate) account: AccountId,
}

impl GiteaFamilyProvider {
    pub(crate) fn new(
        flavor: GiteaFamilyFlavor,
        config: GiteaFamilyConfig,
        http: ForgeHttpClient,
        credentials: Arc<ForgeCredentials>,
        account: AccountId,
    ) -> Self {
        Self {
            flavor,
            config,
            http,
            credentials,
            account,
        }
    }

    async fn token(&self) -> Result<SecretToken> {
        resolve_token(self.flavor.name, &self.credentials, &self.account).await
    }

    fn scheme(&self) -> AuthScheme {
        self.config.auth_scheme.into()
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        token: &SecretToken,
    ) -> Result<HttpResponse<T>> {
        get_json(
            self.flavor.name,
            &self.http,
            self.config.api_url(path),
            token,
            self.scheme(),
            &self.account,
            CacheMode::Conditional,
        )
        .await
    }

    async fn get_text(&self, path: &str, token: &SecretToken) -> Result<HttpResponse<String>> {
        get_text(
            self.flavor.name,
            &self.http,
            self.config.api_url(path),
            token,
            self.scheme(),
            &self.account,
            CacheMode::Conditional,
        )
        .await
    }

    async fn post_json<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        token: &SecretToken,
        body: &B,
    ) -> Result<HttpResponse<T>> {
        send_json(
            self.flavor.name,
            &self.http,
            reqwest::Method::POST,
            self.config.api_url(path),
            token,
            self.scheme(),
            &self.account,
            Some(body),
        )
        .await
    }

    fn invalidate_pr_cache(&self, repo: &GiteaFamilyRepo, number: u64) {
        for path in [
            repo.api_path("pulls"),
            repo.api_path(&format!("pulls/{number}")),
            repo.api_path(&format!("pulls/{number}.diff")),
            repo.api_path(&format!("issues/{number}/comments")),
            repo.api_path(&format!("pulls/{number}/reviews")),
        ] {
            self.http.invalidate_cache_url(&self.config.api_url(&path));
        }
    }

    /// Fetch review comments for each submitted review (bounded by `max_reviews`).
    async fn review_comments(
        &self,
        repo: &GiteaFamilyRepo,
        number: u64,
        reviews: &[ReviewWire],
        token: &SecretToken,
    ) -> Result<Vec<ReviewCommentWire>> {
        let mut out = Vec::new();
        for review in reviews.iter().take(self.config.max_reviews) {
            let path = repo.api_path(&format!("pulls/{number}/reviews/{}/comments", review.id));
            let comments: Vec<ReviewCommentWire> = self.get_json(&path, token).await?.body;
            out.extend(comments);
        }
        Ok(out)
    }

    async fn status_checks(
        &self,
        repo: &GiteaFamilyRepo,
        sha: &str,
        token: &SecretToken,
    ) -> Result<Vec<CheckRun>> {
        if sha.is_empty() {
            return Ok(Vec::new());
        }
        let path = repo.api_path(&format!("statuses/{}", percent_encode_segment(sha)));
        let statuses: Vec<StatusWire> = self.get_json(&path, token).await?.body;
        Ok(statuses.iter().map(status_to_check_run).collect())
    }

    /// Query the instance's `/api/v1/version` endpoint (for diagnostics and E2E tests).
    pub(crate) async fn server_version(&self) -> Result<String> {
        let token = self.token().await?;
        let response: VersionWire = self.get_json("version", &token).await?.body;
        Ok(response.version)
    }
}

#[async_trait]
impl ForgeProvider for GiteaFamilyProvider {
    fn name(&self) -> &'static str {
        self.flavor.name
    }

    fn kind(&self) -> hallmark_core::ForgeKind {
        self.flavor.kind
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::forge(self.flavor.capabilities)
    }

    async fn current_user(&self) -> Result<String> {
        if let Some(login) = self.account.login() {
            return Ok(login.to_owned());
        }
        let token = self.token().await?;
        let user: GiteaFamilyUserWire = self.get_json("user", &token).await?.body;
        Ok(user.login)
    }

    async fn list_pull_requests(
        &self,
        repo: &Remote,
        filter: PullRequestFilter,
    ) -> Result<Vec<PullRequest>> {
        require_forge(
            self.flavor.name,
            self.capabilities(),
            &[ForgeCapability::PullRequests],
        )?;
        let gh_repo = GiteaFamilyRepo::from_remote(repo)?;
        let token = self.token().await?;
        let state = match filter.state {
            Some(ReviewState::Merged | ReviewState::Closed) => "closed",
            _ => "open",
        };
        let path = format!(
            "{}?state={state}&limit={}&sort=updated",
            gh_repo.api_path("pulls"),
            self.config.page_size
        );
        let prs: Vec<PrWire> = self.get_json(&path, &token).await?.body;
        let mut out: Vec<PullRequest> = prs
            .iter()
            .filter(|pr| {
                if let Some(author) = &filter.author
                    && !pr.user.login.eq_ignore_ascii_case(author)
                {
                    return false;
                }
                if let Some(assigned) = &filter.assigned_to {
                    let matches = pr
                        .assignees
                        .iter()
                        .chain(pr.requested_reviewers.iter())
                        .chain(pr.assignee.iter())
                        .any(|u| u.login.eq_ignore_ascii_case(assigned));
                    if !matches {
                        return false;
                    }
                }
                if let Some(state) = filter.state
                    && map_pr_state(pr) != state
                {
                    return false;
                }
                true
            })
            .map(|pr| parse_pr(pr, Vec::new(), Vec::new(), Vec::new(), Diff::default(), &[]))
            .collect();
        if let Some(limit) = filter.limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    async fn pull_request(&self, repo: &Remote, number: u64) -> Result<PullRequest> {
        require_forge(
            self.flavor.name,
            self.capabilities(),
            &[ForgeCapability::PullRequests],
        )?;
        let gh_repo = GiteaFamilyRepo::from_remote(repo)?;
        let token = self.token().await?;

        let pr_path = gh_repo.api_path(&format!("pulls/{number}"));
        let diff_path = gh_repo.api_path(&format!("pulls/{number}.diff"));
        let issue_comments_path = gh_repo.api_path(&format!("issues/{number}/comments"));
        let reviews_path = gh_repo.api_path(&format!("pulls/{number}/reviews"));
        let (pr, diff_resp, issue_comments, reviews) = tokio::try_join!(
            self.get_json::<PrWire>(&pr_path, &token),
            self.get_text(&diff_path, &token),
            self.get_json::<Vec<IssueCommentWire>>(&issue_comments_path, &token),
            self.get_json::<Vec<ReviewWire>>(&reviews_path, &token),
        )?;
        let review_comments = self
            .review_comments(&gh_repo, number, &reviews.body, &token)
            .await?;
        let checks = self
            .status_checks(&gh_repo, &pr.body.head.sha, &token)
            .await?;
        let mut comments = normalize_comments(&issue_comments.body, &review_comments);
        comments.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let reviewers = normalize_reviewers(&reviews.body);
        let diff = parse_unified_diff(&diff_resp.body);
        Ok(parse_pr(
            &pr.body,
            reviewers,
            comments,
            checks,
            diff,
            &reviews.body,
        ))
    }

    async fn comments(&self, repo: &Remote, number: u64) -> Result<Vec<Comment>> {
        require_forge(
            self.flavor.name,
            self.capabilities(),
            &[ForgeCapability::InlineComments],
        )?;
        let gh_repo = GiteaFamilyRepo::from_remote(repo)?;
        let token = self.token().await?;
        let issue_comments_path = gh_repo.api_path(&format!("issues/{number}/comments"));
        let reviews_path = gh_repo.api_path(&format!("pulls/{number}/reviews"));
        let (issue_comments, reviews) = tokio::try_join!(
            self.get_json::<Vec<IssueCommentWire>>(&issue_comments_path, &token),
            self.get_json::<Vec<ReviewWire>>(&reviews_path, &token),
        )?;
        let review_comments = self
            .review_comments(&gh_repo, number, &reviews.body, &token)
            .await?;
        let mut out = normalize_comments(&issue_comments.body, &review_comments);
        out.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(out)
    }

    async fn post_comment(
        &self,
        repo: &Remote,
        number: u64,
        comment: &NewComment,
    ) -> Result<Comment> {
        require_forge(
            self.flavor.name,
            self.capabilities(),
            &[ForgeCapability::InlineComments],
        )?;
        if comment.suggestion.is_some() {
            require_forge(
                self.flavor.name,
                self.capabilities(),
                &[ForgeCapability::SuggestedChanges],
            )?;
        }
        if comment.thread_id.is_some() {
            require_forge(
                self.flavor.name,
                self.capabilities(),
                &[ForgeCapability::ReviewThreads],
            )?;
        }
        let gh_repo = GiteaFamilyRepo::from_remote(repo)?;
        let token = self.token().await?;

        let posted = if let (Some(path), Some(line)) = (comment.path.as_deref(), comment.line) {
            let (old_line_num, new_line_num) = match comment.side {
                Some(hallmark_core::DiffSide::Old) => (Some(line), None),
                _ => (None, Some(line)),
            };
            let review: ReviewWire = self
                .post_json::<_, ReviewWire>(
                    &gh_repo.api_path(&format!("pulls/{number}/reviews")),
                    &token,
                    &serde_json::json!({
                        "event": "COMMENT",
                        "body": comment.body,
                        "comments": [{
                            "path": path,
                            "body": comment.body,
                            "old_line_num": old_line_num,
                            "new_line_num": new_line_num,
                        }],
                    }),
                )
                .await?
                .body;
            let comments: Vec<ReviewCommentWire> = self
                .get_json(
                    &gh_repo.api_path(&format!("pulls/{number}/reviews/{}/comments", review.id)),
                    &token,
                )
                .await?
                .body;
            let created = comments
                .into_iter()
                .rev()
                .find(|c| c.body == comment.body && c.path == path)
                .unwrap_or_else(|| ReviewCommentWire {
                    id: review.id,
                    user: GiteaFamilyUserWire::default(),
                    body: comment.body.clone(),
                    created_at: String::new(),
                    path: path.to_owned(),
                    line_num: new_line_num,
                    old_line_num,
                    pull_request_review_id: Some(review.id),
                });
            review_comment_to_comment(&created)
        } else {
            let note: IssueCommentWire = self
                .post_json::<_, IssueCommentWire>(
                    &gh_repo.api_path(&format!("issues/{number}/comments")),
                    &token,
                    &serde_json::json!({ "body": comment.body }),
                )
                .await?
                .body;
            Comment {
                id: note.id.to_string(),
                author: note.user.author(),
                body: note.body,
                created_at: parse_timestamp(&note.created_at).unwrap_or(0),
                thread_id: None,
                path: None,
                line: None,
                side: None,
                suggestion: None,
                resolved: None,
            }
        };
        self.invalidate_pr_cache(&gh_repo, number);
        Ok(posted)
    }

    async fn submit_review(
        &self,
        repo: &Remote,
        number: u64,
        event: ReviewEvent,
        body: Option<&str>,
    ) -> Result<()> {
        let required = match event {
            ReviewEvent::Approve => ForgeCapability::Approvals,
            ReviewEvent::RequestChanges => ForgeCapability::RequestChanges,
            ReviewEvent::Comment => ForgeCapability::InlineComments,
        };
        require_forge(self.flavor.name, self.capabilities(), &[required])?;
        let gh_repo = GiteaFamilyRepo::from_remote(repo)?;
        let token = self.token().await?;
        let event_name = match event {
            ReviewEvent::Approve => "APPROVED",
            ReviewEvent::RequestChanges => "REQUEST_CHANGES",
            ReviewEvent::Comment => "COMMENT",
        };
        let _: ReviewWire = self
            .post_json::<_, ReviewWire>(
                &gh_repo.api_path(&format!("pulls/{number}/reviews")),
                &token,
                &serde_json::json!({
                    "event": event_name,
                    "body": body.unwrap_or_default(),
                }),
            )
            .await?
            .body;
        self.invalidate_pr_cache(&gh_repo, number);
        Ok(())
    }

    async fn check_runs(&self, repo: &Remote, number: u64) -> Result<Vec<CheckRun>> {
        require_forge(
            self.flavor.name,
            self.capabilities(),
            &[ForgeCapability::CiStatus],
        )?;
        let gh_repo = GiteaFamilyRepo::from_remote(repo)?;
        let token = self.token().await?;
        let pr: PrWire = self
            .get_json(&gh_repo.api_path(&format!("pulls/{number}")), &token)
            .await?
            .body;
        self.status_checks(&gh_repo, &pr.head.sha, &token).await
    }

    async fn check_logs(&self, _repo: &Remote, _number: u64, _check_id: &str) -> Result<String> {
        // Conservative baseline: Forgejo and Gitea commit statuses have no log API.
        require_forge(
            self.flavor.name,
            self.capabilities(),
            &[ForgeCapability::CiLogs],
        )?;
        Err(CoreError::Backend(format!(
            "{} does not expose CI log retrieval",
            self.flavor.name
        )))
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
struct BranchRefWire {
    #[serde(default)]
    label: String,
    #[serde(default, rename = "ref")]
    ref_name: String,
    #[serde(default)]
    sha: String,
    #[serde(default)]
    repo: Option<RepoRefWire>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct RepoRefWire {
    #[serde(default)]
    full_name: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct PrWire {
    #[serde(default)]
    number: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    user: GiteaFamilyUserWire,
    #[serde(default)]
    head: BranchRefWire,
    #[serde(default)]
    base: BranchRefWire,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    mergeable: Option<bool>,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    requested_reviewers: Vec<GiteaFamilyUserWire>,
    #[serde(default)]
    assignee: Option<GiteaFamilyUserWire>,
    #[serde(default)]
    assignees: Vec<GiteaFamilyUserWire>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct ReviewWire {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    user: GiteaFamilyUserWire,
    #[serde(default)]
    state: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct IssueCommentWire {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    user: GiteaFamilyUserWire,
    #[serde(default)]
    body: String,
    #[serde(default)]
    created_at: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct ReviewCommentWire {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    user: GiteaFamilyUserWire,
    #[serde(default)]
    body: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    line_num: Option<u64>,
    #[serde(default)]
    old_line_num: Option<u64>,
    #[serde(default)]
    pull_request_review_id: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct StatusWire {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    state: String,
    #[serde(default)]
    context: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    target_url: Option<String>,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct VersionWire {
    #[serde(default)]
    version: String,
}

fn map_pr_state(pr: &PrWire) -> ReviewState {
    if pr.merged || pr.state.eq_ignore_ascii_case("merged") {
        ReviewState::Merged
    } else if pr.state.eq_ignore_ascii_case("closed") {
        ReviewState::Closed
    } else if pr.draft {
        ReviewState::Draft
    } else {
        ReviewState::Open
    }
}

fn normalize_reviewers(reviews: &[ReviewWire]) -> Vec<Reviewer> {
    let mut out: Vec<Reviewer> = Vec::new();
    for review in reviews {
        if review.user.login.is_empty() {
            continue;
        }
        let state = match review.state.as_str() {
            "APPROVED" => ReviewState::Approved,
            "REQUEST_CHANGES" => ReviewState::ChangesRequested,
            _ => ReviewState::None,
        };
        if let Some(existing) = out
            .iter_mut()
            .find(|r| r.login.eq_ignore_ascii_case(&review.user.login))
        {
            if state != ReviewState::None {
                existing.state = state;
            }
        } else {
            out.push(Reviewer {
                login: review.user.login.clone(),
                display_name: (!review.user.full_name.is_empty())
                    .then(|| review.user.full_name.clone()),
                state,
            });
        }
    }
    out
}

fn normalize_comments(
    issue_comments: &[IssueCommentWire],
    review_comments: &[ReviewCommentWire],
) -> Vec<Comment> {
    let mut out = Vec::with_capacity(issue_comments.len() + review_comments.len());
    for note in issue_comments {
        out.push(Comment {
            id: note.id.to_string(),
            author: note.user.author(),
            body: note.body.clone(),
            created_at: parse_timestamp(&note.created_at).unwrap_or(0),
            thread_id: None,
            path: None,
            line: None,
            side: None,
            suggestion: None,
            resolved: None,
        });
    }
    for note in review_comments {
        out.push(review_comment_to_comment(note));
    }
    out
}

fn review_comment_to_comment(note: &ReviewCommentWire) -> Comment {
    let (line, side) = review_comment_line(note.line_num, note.old_line_num);
    Comment {
        id: note.id.to_string(),
        author: note.user.author(),
        body: note.body.clone(),
        created_at: parse_timestamp(&note.created_at).unwrap_or(0),
        thread_id: note.pull_request_review_id.map(|id| id.to_string()),
        path: (!note.path.is_empty()).then(|| note.path.clone()),
        line,
        side,
        suggestion: None,
        resolved: None,
    }
}

fn status_to_check_run(status: &StatusWire) -> CheckRun {
    CheckRun {
        id: status
            .id
            .map(|id| id.to_string())
            .unwrap_or_else(|| status.context.clone()),
        name: status.context.clone(),
        status: parse_check_status(&status.state),
        conclusion: status
            .description
            .clone()
            .or_else(|| Some(status.state.clone())),
        url: status.target_url.clone(),
        started_at: parse_timestamp(&status.created_at),
        completed_at: parse_timestamp(&status.updated_at),
    }
}

fn parse_pr(
    pr: &PrWire,
    reviewers: Vec<Reviewer>,
    comments: Vec<Comment>,
    checks: Vec<CheckRun>,
    diff: Diff,
    reviews: &[ReviewWire],
) -> PullRequest {
    let source_repo = pr
        .head
        .repo
        .as_ref()
        .map(|r| r.full_name.clone())
        .filter(|name| !name.is_empty())
        .or_else(|| {
            pr.head
                .label
                .split_once(':')
                .map(|(owner, _)| owner.to_owned())
        });
    PullRequest {
        id: pr.number.to_string(),
        number: pr.number,
        title: pr.title.clone(),
        body: pr.body.clone(),
        state: map_pr_state(pr),
        author: pr.user.author(),
        source_branch: if pr.head.ref_name.is_empty() {
            pr.head.label.clone()
        } else {
            pr.head.ref_name.clone()
        },
        target_branch: if pr.base.ref_name.is_empty() {
            pr.base.label.clone()
        } else {
            pr.base.ref_name.clone()
        },
        source_repo,
        base_commit: pr.base.sha.clone().into(),
        head_commit: pr.head.sha.clone().into(),
        url: pr.html_url.clone(),
        draft: pr.draft,
        mergeable: pr.mergeable,
        reviewers: if reviewers.is_empty() {
            normalize_reviewers(reviews)
        } else {
            reviewers
        },
        comments,
        checks,
        updated_at: parse_timestamp(&pr.updated_at),
        diff,
    }
}

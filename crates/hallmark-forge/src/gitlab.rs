//! GitLab provider: merge requests, discussions, pipelines and jobs (issue #51).
//!
//! Uses GitLab's REST v4 API directly, including nested group paths and self-hosted
//! instances (`GitLabConfig::for_host` / `GitLabConfig::with_base_url`). Authentication
//! uses `PRIVATE-TOKEN` for personal access tokens or `Authorization: Bearer` for
//! OAuth/JWT tokens; tokens are resolved from the OS keyring via [`AccountId`] and
//! never stored on this struct, in cache keys, in fixtures or in `Debug` output.
//!
//! All reads go through [`ForgeHttpClient`] with conditional `ETag` validation,
//! rate-limit tracking and retries; mutations bypass and invalidate the affected
//! merge request's cached URLs.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;

use hallmark_core::{
    CapabilitySet, CheckRun, Comment, CoreError, Diff, DiffSide, ForgeCapabilities,
    ForgeCapability, ForgeKind, ForgeProvider, NewComment, PullRequest, PullRequestFilter, Remote,
    Result, ReviewEvent, ReviewState, Reviewer, require_forge,
};

use crate::accounts::AccountId;
use crate::credentials::ForgeCredentials;
use crate::http::{CacheMode, ForgeHttpClient};
use crate::rest_common::{
    AuthScheme, get_json, get_text, join_url, parse_check_status, parse_remote, parse_timestamp,
    parse_unified_diff, percent_encode_segment, post_empty, resolve_token, send_json, trim_base,
};

/// How GitLab authenticates API requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GitLabAuthScheme {
    /// `PRIVATE-TOKEN` header for personal access tokens (default).
    #[default]
    PrivateToken,
    /// `Authorization: Bearer` header for OAuth access tokens or JWTs.
    Bearer,
}

impl From<GitLabAuthScheme> for AuthScheme {
    fn from(scheme: GitLabAuthScheme) -> Self {
        match scheme {
            GitLabAuthScheme::PrivateToken => Self::PrivateToken,
            GitLabAuthScheme::Bearer => Self::Bearer,
        }
    }
}

/// Endpoint and pagination configuration for a GitLab instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitLabConfig {
    /// Instance base URL without `/api/v4`, e.g. `https://gitlab.com` or
    /// `https://gitlab.acme.example.com/gitlab`.
    pub base_url: String,
    /// Authentication header style.
    pub auth_scheme: GitLabAuthScheme,
    /// Page size for list endpoints (GitLab caps this at 100).
    pub page_size: usize,
    /// Maximum number of pages fetched for a single list endpoint.
    pub max_pages: usize,
}

impl Default for GitLabConfig {
    fn default() -> Self {
        Self {
            base_url: "https://gitlab.com".to_owned(),
            auth_scheme: GitLabAuthScheme::PrivateToken,
            page_size: 50,
            max_pages: 5,
        }
    }
}

impl GitLabConfig {
    /// Configuration for `gitlab.com`.
    pub fn gitlab_com() -> Self {
        Self::default()
    }

    /// Configuration for a self-hosted GitLab instance on `host`.
    ///
    /// `gitlab.com` and empty hosts map to `https://gitlab.com`; other hosts use
    /// `https://{host}`, which may include a port or a subpath.
    pub fn for_host(host: &str) -> Self {
        let host = host.trim().trim_end_matches('/');
        let base_url = if host.is_empty() || host.eq_ignore_ascii_case("gitlab.com") {
            "https://gitlab.com".to_owned()
        } else if host.starts_with("http://") || host.starts_with("https://") {
            host.to_owned()
        } else {
            format!("https://{host}")
        };
        Self {
            base_url,
            ..Self::default()
        }
    }

    /// Override the base URL (for self-hosted instances, subpaths or mock servers).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Choose `PRIVATE-TOKEN` or `Bearer` authentication.
    pub fn with_auth_scheme(mut self, scheme: GitLabAuthScheme) -> Self {
        self.auth_scheme = scheme;
        self
    }

    /// Absolute URL for a path relative to `/api/v4`.
    pub fn api_url(&self, path: &str) -> String {
        let base = trim_base(&self.base_url);
        let api = if base.ends_with("/api/v4") {
            base
        } else {
            format!("{base}/api/v4")
        };
        join_url(&api, path)
    }
}

/// A GitLab project path parsed from a [`Remote`].
///
/// GitLab namespaces can be nested (`group/subgroup/project`) and are URL-encoded
/// as a single path segment when calling `/api/v4/projects/:id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitLabProject {
    /// Full `/`-separated namespace/project path, e.g. `group/subgroup/widget`.
    pub path: String,
}

impl GitLabProject {
    /// Parse HTTPS, HTTP, SSH, `git://` and scp-like GitLab remotes.
    pub fn from_remote(remote: &Remote) -> Result<Self> {
        let parsed = parse_remote(remote)?;
        Ok(Self {
            path: parsed.segments.join("/"),
        })
    }

    /// Percent-encoded project id used in `/api/v4/projects/:id/...` paths.
    pub fn encoded_id(&self) -> String {
        percent_encode_segment(&self.path)
    }

    /// Path relative to `/api/v4` for a project endpoint.
    pub fn api_path(&self, suffix: &str) -> String {
        format!(
            "projects/{}/{}",
            self.encoded_id(),
            suffix.trim_start_matches('/')
        )
    }
}

/// GitLab REST v4 provider implementing [`ForgeProvider`].
#[derive(Clone, Debug)]
pub struct GitLabProvider {
    config: GitLabConfig,
    http: ForgeHttpClient,
    credentials: Arc<ForgeCredentials>,
    account: AccountId,
}

impl GitLabProvider {
    /// Construct a provider scoped to one signed-in account.
    pub fn new(
        config: GitLabConfig,
        http: ForgeHttpClient,
        credentials: Arc<ForgeCredentials>,
        account: AccountId,
    ) -> Self {
        Self {
            config,
            http,
            credentials,
            account,
        }
    }

    pub fn config(&self) -> &GitLabConfig {
        &self.config
    }

    pub fn http(&self) -> &ForgeHttpClient {
        &self.http
    }

    pub fn account(&self) -> &AccountId {
        &self.account
    }

    async fn token(&self) -> Result<crate::credentials::SecretToken> {
        resolve_token("gitlab", &self.credentials, &self.account).await
    }

    fn scheme(&self) -> AuthScheme {
        self.config.auth_scheme.into()
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        token: &crate::credentials::SecretToken,
    ) -> Result<crate::http::HttpResponse<T>> {
        get_json(
            "gitlab",
            &self.http,
            self.config.api_url(path),
            token,
            self.scheme(),
            &self.account,
            CacheMode::Conditional,
        )
        .await
    }

    async fn send_json<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        token: &crate::credentials::SecretToken,
        body: Option<&B>,
    ) -> Result<crate::http::HttpResponse<T>> {
        send_json(
            "gitlab",
            &self.http,
            method,
            self.config.api_url(path),
            token,
            self.scheme(),
            &self.account,
            body,
        )
        .await
    }

    async fn post_empty<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        token: &crate::credentials::SecretToken,
    ) -> Result<crate::http::HttpResponse<T>> {
        post_empty(
            "gitlab",
            &self.http,
            self.config.api_url(path),
            token,
            self.scheme(),
            &self.account,
        )
        .await
    }

    fn invalidate_mr_cache(&self, project: &GitLabProject, number: u64) {
        for path in [
            project.api_path("merge_requests"),
            project.api_path(&format!("merge_requests/{number}")),
            project.api_path(&format!("merge_requests/{number}/discussions")),
            project.api_path(&format!("merge_requests/{number}/diffs")),
            project.api_path("pipelines"),
        ] {
            self.http.invalidate_cache_url(&self.config.api_url(&path));
        }
    }

    /// Fetch normalized CI check runs for an MR's head pipeline.
    async fn mr_checks(
        &self,
        project: &GitLabProject,
        mr: &MrWire,
        token: &crate::credentials::SecretToken,
    ) -> Result<Vec<CheckRun>> {
        let pipeline_id = mr
            .head_pipeline
            .as_ref()
            .or(mr.pipeline.as_ref())
            .map(|p| p.id);
        let pipeline_id = match pipeline_id {
            Some(id) => Some(id),
            None if !mr.sha.is_empty() => {
                let path = format!(
                    "{}?sha={}&per_page=1",
                    project.api_path("pipelines"),
                    percent_encode_segment(&mr.sha)
                );
                let pipelines: Vec<PipelineSummaryWire> = self.get_json(&path, token).await?.body;
                pipelines.first().map(|p| p.id)
            }
            None => None,
        };
        let Some(pipeline_id) = pipeline_id else {
            return Ok(Vec::new());
        };
        let path = project.api_path(&format!("pipelines/{pipeline_id}/jobs"));
        let jobs: Vec<JobWire> = self.get_json(&path, token).await?.body;
        Ok(jobs.iter().map(job_to_check_run).collect())
    }
}

#[async_trait]
impl ForgeProvider for GitLabProvider {
    fn name(&self) -> &'static str {
        "gitlab"
    }

    fn kind(&self) -> ForgeKind {
        ForgeKind::GitLab
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::forge(ForgeCapabilities::gitlab())
    }

    async fn current_user(&self) -> Result<String> {
        if let Some(login) = self.account.login() {
            return Ok(login.to_owned());
        }
        let token = self.token().await?;
        let user: UserWire = self.get_json("user", &token).await?.body;
        Ok(user.username)
    }

    async fn list_pull_requests(
        &self,
        repo: &Remote,
        filter: PullRequestFilter,
    ) -> Result<Vec<PullRequest>> {
        require_forge(
            "gitlab",
            self.capabilities(),
            &[ForgeCapability::MergeRequests],
        )?;
        let project = GitLabProject::from_remote(repo)?;
        let token = self.token().await?;
        let state = match filter.state {
            Some(ReviewState::Merged) => "merged",
            Some(ReviewState::Closed) => "closed",
            _ => "opened",
        };
        let path = format!(
            "{}?state={state}&per_page={}&order_by=updated_at&sort=desc",
            project.api_path("merge_requests"),
            self.config.page_size
        );
        let mrs: Vec<MrWire> = self.get_json(&path, &token).await?.body;
        let mut out: Vec<PullRequest> = mrs
            .iter()
            .filter(|mr| {
                if let Some(author) = &filter.author
                    && !mr.author.username.eq_ignore_ascii_case(author)
                {
                    return false;
                }
                if let Some(assigned) = &filter.assigned_to {
                    let matches = mr
                        .assignees
                        .iter()
                        .any(|u| u.username.eq_ignore_ascii_case(assigned))
                        || mr
                            .reviewers
                            .iter()
                            .any(|r| r.username.eq_ignore_ascii_case(assigned));
                    if !matches {
                        return false;
                    }
                }
                if let Some(state) = filter.state
                    && map_mr_state(mr) != state
                {
                    return false;
                }
                true
            })
            .map(|mr| parse_mr(mr, Vec::new(), Vec::new(), Vec::new(), Diff::default()))
            .collect();
        if let Some(limit) = filter.limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    async fn pull_request(&self, repo: &Remote, number: u64) -> Result<PullRequest> {
        require_forge(
            "gitlab",
            self.capabilities(),
            &[ForgeCapability::MergeRequests],
        )?;
        let project = GitLabProject::from_remote(repo)?;
        let token = self.token().await?;

        let (mr, diffs, discussions) = tokio::try_join!(
            self.get_json::<MrWire>(
                &project.api_path(&format!("merge_requests/{number}")),
                &token
            ),
            self.get_json::<Vec<MrDiffWire>>(
                &project.api_path(&format!("merge_requests/{number}/diffs")),
                &token
            ),
            self.get_json::<Vec<DiscussionWire>>(
                &project.api_path(&format!("merge_requests/{number}/discussions")),
                &token
            ),
        )?;
        let checks = self.mr_checks(&project, &mr.body, &token).await?;
        let comments = normalize_discussions(&discussions.body);
        let diff = parse_mr_diffs(&diffs.body);
        Ok(parse_mr(
            &mr.body,
            reviewers_from_mr(&mr.body),
            comments,
            checks,
            diff,
        ))
    }

    async fn comments(&self, repo: &Remote, number: u64) -> Result<Vec<Comment>> {
        require_forge(
            "gitlab",
            self.capabilities(),
            &[ForgeCapability::InlineComments],
        )?;
        let project = GitLabProject::from_remote(repo)?;
        let token = self.token().await?;
        let path = project.api_path(&format!("merge_requests/{number}/discussions"));
        let discussions: Vec<DiscussionWire> = self.get_json(&path, &token).await?.body;
        Ok(normalize_discussions(&discussions))
    }

    async fn post_comment(
        &self,
        repo: &Remote,
        number: u64,
        comment: &NewComment,
    ) -> Result<Comment> {
        require_forge(
            "gitlab",
            self.capabilities(),
            &[ForgeCapability::InlineComments],
        )?;
        let project = GitLabProject::from_remote(repo)?;
        let token = self.token().await?;
        let body = if comment.suggestion.is_some() {
            require_forge(
                "gitlab",
                self.capabilities(),
                &[ForgeCapability::SuggestedChanges],
            )?;
            format!(
                "{}\n```suggestion:-0+0\n{}\n```",
                comment.body.trim_end(),
                comment.suggestion.as_deref().unwrap_or_default()
            )
        } else {
            comment.body.clone()
        };

        let note: NoteWire = if let Some(thread_id) = comment.thread_id.as_deref() {
            let path = project.api_path(&format!(
                "merge_requests/{number}/discussions/{}/notes",
                percent_encode_segment(thread_id)
            ));
            self.send_json::<_, NoteWire>(
                reqwest::Method::POST,
                &path,
                &token,
                Some(&serde_json::json!({ "body": body })),
            )
            .await?
            .body
        } else if let Some(path) = comment.path.as_deref() {
            let mr: MrWire = self
                .get_json(
                    &project.api_path(&format!("merge_requests/{number}")),
                    &token,
                )
                .await?
                .body;
            let refs = mr.diff_refs;
            let (old_line, new_line) = match comment.side {
                Some(DiffSide::Old) => (comment.line, None),
                _ => (None, comment.line),
            };
            let position = serde_json::json!({
                "base_sha": refs.base_sha,
                "start_sha": refs.start_sha,
                "head_sha": refs.head_sha,
                "old_path": path,
                "new_path": path,
                "old_line": old_line,
                "new_line": new_line,
                "position_type": "text",
            });
            let endpoint = project.api_path(&format!("merge_requests/{number}/discussions"));
            let discussion: DiscussionWire = self
                .send_json::<_, DiscussionWire>(
                    reqwest::Method::POST,
                    &endpoint,
                    &token,
                    Some(&serde_json::json!({ "body": body, "position": position })),
                )
                .await?
                .body;
            self.invalidate_mr_cache(&project, number);
            return discussion
                .notes
                .into_iter()
                .next()
                .map(|note| normalize_note(&note, discussion.id.as_str(), &discussion.id))
                .ok_or_else(|| {
                    CoreError::Backend("GitLab discussion response contained no notes".to_owned())
                });
        } else {
            let path = project.api_path(&format!("merge_requests/{number}/notes"));
            self.send_json::<_, NoteWire>(
                reqwest::Method::POST,
                &path,
                &token,
                Some(&serde_json::json!({ "body": body })),
            )
            .await?
            .body
        };

        self.invalidate_mr_cache(&project, number);
        Ok(normalize_note(&note, "", ""))
    }

    async fn submit_review(
        &self,
        repo: &Remote,
        number: u64,
        event: ReviewEvent,
        body: Option<&str>,
    ) -> Result<()> {
        let project = GitLabProject::from_remote(repo)?;
        let token = self.token().await?;
        match event {
            ReviewEvent::Approve => {
                require_forge("gitlab", self.capabilities(), &[ForgeCapability::Approvals])?;
                let path = project.api_path(&format!("merge_requests/{number}/approve"));
                let _: serde_json::Value = self.post_empty(&path, &token).await?.body;
                if let Some(body) = body.filter(|b| !b.is_empty()) {
                    let note_path = project.api_path(&format!("merge_requests/{number}/notes"));
                    let _: NoteWire = self
                        .send_json::<_, NoteWire>(
                            reqwest::Method::POST,
                            &note_path,
                            &token,
                            Some(&serde_json::json!({ "body": body })),
                        )
                        .await?
                        .body;
                }
            }
            ReviewEvent::Comment => {
                require_forge(
                    "gitlab",
                    self.capabilities(),
                    &[ForgeCapability::InlineComments],
                )?;
                if let Some(body) = body.filter(|b| !b.is_empty()) {
                    let note_path = project.api_path(&format!("merge_requests/{number}/notes"));
                    let _: NoteWire = self
                        .send_json::<_, NoteWire>(
                            reqwest::Method::POST,
                            &note_path,
                            &token,
                            Some(&serde_json::json!({ "body": body })),
                        )
                        .await?
                        .body;
                }
            }
            ReviewEvent::RequestChanges => {
                // GitLab has no "request changes" review decision.
                require_forge(
                    "gitlab",
                    self.capabilities(),
                    &[ForgeCapability::RequestChanges],
                )?;
            }
        }
        self.invalidate_mr_cache(&project, number);
        Ok(())
    }

    async fn check_runs(&self, repo: &Remote, number: u64) -> Result<Vec<CheckRun>> {
        require_forge("gitlab", self.capabilities(), &[ForgeCapability::CiStatus])?;
        let project = GitLabProject::from_remote(repo)?;
        let token = self.token().await?;
        let mr: MrWire = self
            .get_json(
                &project.api_path(&format!("merge_requests/{number}")),
                &token,
            )
            .await?
            .body;
        self.mr_checks(&project, &mr, &token).await
    }

    async fn check_logs(&self, repo: &Remote, _number: u64, check_id: &str) -> Result<String> {
        require_forge("gitlab", self.capabilities(), &[ForgeCapability::CiLogs])?;
        let project = GitLabProject::from_remote(repo)?;
        let token = self.token().await?;
        let path = project.api_path(&format!("jobs/{}/trace", percent_encode_segment(check_id)));
        let response = get_text(
            "gitlab",
            &self.http,
            self.config.api_url(&path),
            &token,
            self.scheme(),
            &self.account,
            CacheMode::Conditional,
        )
        .await?;
        Ok(response.body)
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
struct UserWire {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    username: String,
    #[serde(default)]
    name: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct AuthorWire {
    #[serde(default)]
    username: String,
    #[serde(default)]
    name: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct DiffRefsWire {
    #[serde(default)]
    base_sha: String,
    #[serde(default)]
    start_sha: String,
    #[serde(default)]
    head_sha: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct ReviewerWire {
    #[serde(default)]
    username: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    state: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct PipelineSummaryWire {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    status: String,
    #[serde(default)]
    sha: String,
    #[serde(default)]
    web_url: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct MrWire {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    iid: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    work_in_progress: bool,
    #[serde(default)]
    author: AuthorWire,
    #[serde(default)]
    source_branch: String,
    #[serde(default)]
    target_branch: String,
    #[serde(default)]
    sha: String,
    #[serde(default)]
    diff_refs: DiffRefsWire,
    #[serde(default)]
    web_url: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    merge_status: String,
    #[serde(default)]
    reviewers: Vec<ReviewerWire>,
    #[serde(default)]
    assignees: Vec<AuthorWire>,
    #[serde(default)]
    pipeline: Option<PipelineSummaryWire>,
    #[serde(default)]
    head_pipeline: Option<PipelineSummaryWire>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct MrDiffWire {
    #[serde(default)]
    old_path: String,
    #[serde(default)]
    new_path: String,
    #[serde(default)]
    diff: String,
    #[serde(default)]
    new_file: bool,
    #[serde(default)]
    renamed_file: bool,
    #[serde(default)]
    deleted_file: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct PositionWire {
    #[serde(default)]
    old_path: String,
    #[serde(default)]
    new_path: String,
    #[serde(default)]
    old_line: Option<u64>,
    #[serde(default)]
    new_line: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct NoteWire {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    body: String,
    #[serde(default)]
    author: AuthorWire,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    position: Option<PositionWire>,
    #[serde(default)]
    resolvable: bool,
    #[serde(default)]
    resolved: Option<bool>,
    #[serde(default)]
    system: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct DiscussionWire {
    #[serde(default)]
    id: String,
    #[serde(default)]
    individual_note: bool,
    #[serde(default)]
    notes: Vec<NoteWire>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct JobWire {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    stage: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    failure_reason: Option<String>,
    #[serde(default)]
    web_url: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    started_at: Option<String>,
    #[serde(default)]
    finished_at: Option<String>,
}

fn map_mr_state(mr: &MrWire) -> ReviewState {
    match mr.state.as_str() {
        "merged" => ReviewState::Merged,
        "closed" => ReviewState::Closed,
        _ if mr.draft || mr.work_in_progress => ReviewState::Draft,
        _ => ReviewState::Open,
    }
}

fn reviewers_from_mr(mr: &MrWire) -> Vec<Reviewer> {
    mr.reviewers
        .iter()
        .map(|r| Reviewer {
            login: r.username.clone(),
            display_name: (!r.name.is_empty()).then(|| r.name.clone()),
            state: match r.state.as_str() {
                "approved" => ReviewState::Approved,
                "changes_requested" => ReviewState::ChangesRequested,
                _ => ReviewState::None,
            },
        })
        .collect()
}

fn parse_mr(
    mr: &MrWire,
    reviewers: Vec<Reviewer>,
    comments: Vec<Comment>,
    checks: Vec<CheckRun>,
    diff: Diff,
) -> PullRequest {
    let head_commit = if mr.sha.is_empty() {
        mr.diff_refs.head_sha.clone()
    } else {
        mr.sha.clone()
    };
    PullRequest {
        id: mr.id.to_string(),
        number: if mr.iid > 0 { mr.iid } else { mr.id },
        title: mr.title.clone(),
        body: mr.description.clone(),
        state: map_mr_state(mr),
        author: hallmark_core::Author {
            name: if mr.author.name.is_empty() {
                mr.author.username.clone()
            } else {
                mr.author.name.clone()
            },
            email: String::new(),
        },
        source_branch: mr.source_branch.clone(),
        target_branch: mr.target_branch.clone(),
        source_repo: None,
        base_commit: mr.diff_refs.base_sha.clone().into(),
        head_commit: head_commit.into(),
        url: mr.web_url.clone(),
        draft: mr.draft || mr.work_in_progress,
        mergeable: match mr.merge_status.as_str() {
            "can_be_merged" => Some(true),
            "cannot_be_merged" => Some(false),
            _ => None,
        },
        reviewers,
        comments,
        checks,
        updated_at: parse_timestamp(&mr.updated_at),
        diff,
    }
}

fn parse_mr_diffs(diffs: &[MrDiffWire]) -> Diff {
    let mut patch = String::new();
    for file in diffs {
        let old = if file.old_path.is_empty() {
            file.new_path.clone()
        } else {
            file.old_path.clone()
        };
        let new = if file.new_path.is_empty() {
            file.old_path.clone()
        } else {
            file.new_path.clone()
        };
        patch.push_str(&format!("diff --git a/{old} b/{new}\n"));
        if file.new_file {
            patch.push_str("new file mode 100644\n--- /dev/null\n");
        } else if file.deleted_file {
            patch.push_str("deleted file mode 100644\n+++ /dev/null\n");
        } else if file.renamed_file {
            patch.push_str(&format!(
                "similarity index 100%\nrename from {old}\nrename to {new}\n"
            ));
        }
        if !file.new_file {
            patch.push_str(&format!("--- a/{old}\n"));
        }
        if !file.deleted_file {
            patch.push_str(&format!("+++ b/{new}\n"));
        }
        patch.push_str(&file.diff);
        if !file.diff.ends_with('\n') {
            patch.push('\n');
        }
    }
    let mut diff = parse_unified_diff(&patch);
    if !diffs.is_empty() && diff.files.is_empty() {
        diff.truncated = true;
    }
    diff
}

fn extract_suggestion(body: &str) -> Option<String> {
    let start = body.find("```suggestion")?;
    let after = body[start..].find('\n')? + start + 1;
    let end = body[after..].find("```")? + after;
    let content = body[after..end].trim_end_matches('\n').to_owned();
    (!content.is_empty()).then_some(content)
}

fn normalize_discussions(discussions: &[DiscussionWire]) -> Vec<Comment> {
    let mut comments = Vec::new();
    for discussion in discussions {
        for note in &discussion.notes {
            if !note.system {
                comments.push(normalize_note(note, &discussion.id, &discussion.id));
            }
        }
    }
    comments.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    comments
}

fn normalize_note(note: &NoteWire, thread_id: &str, discussion_id: &str) -> Comment {
    let (path, line, side) = match &note.position {
        Some(pos) => {
            let path = if !pos.new_path.is_empty() {
                Some(pos.new_path.clone())
            } else if !pos.old_path.is_empty() {
                Some(pos.old_path.clone())
            } else {
                None
            };
            let side = if pos.new_line.is_some() {
                Some(DiffSide::New)
            } else if pos.old_line.is_some() {
                Some(DiffSide::Old)
            } else {
                None
            };
            (path, pos.new_line.or(pos.old_line), side)
        }
        None => (None, None, None),
    };
    Comment {
        id: note.id.to_string(),
        author: hallmark_core::Author {
            name: if note.author.name.is_empty() {
                note.author.username.clone()
            } else {
                note.author.name.clone()
            },
            email: String::new(),
        },
        body: note.body.clone(),
        created_at: parse_timestamp(&note.created_at).unwrap_or(0),
        thread_id: (!thread_id.is_empty()).then(|| thread_id.to_owned()),
        path,
        line,
        side,
        suggestion: extract_suggestion(&note.body),
        resolved: note.resolvable.then_some(note.resolved.unwrap_or(false)),
    }
}

fn job_to_check_run(job: &JobWire) -> CheckRun {
    CheckRun {
        id: job.id.to_string(),
        name: if job.stage.is_empty() {
            job.name.clone()
        } else {
            format!("{} / {}", job.stage, job.name)
        },
        status: parse_check_status(&job.status),
        conclusion: job
            .failure_reason
            .clone()
            .or_else(|| Some(job.status.clone())),
        url: (!job.web_url.is_empty()).then(|| job.web_url.clone()),
        started_at: parse_timestamp(job.started_at.as_deref().unwrap_or("")),
        completed_at: parse_timestamp(job.finished_at.as_deref().unwrap_or("")),
    }
}

/// Diagnostics helper: read a GitLab instance's version endpoint (no credentials logged).
pub async fn server_version(
    config: &GitLabConfig,
    http: &ForgeHttpClient,
    credentials: &Arc<ForgeCredentials>,
    account: &AccountId,
) -> Result<String> {
    let token = resolve_token("gitlab", credentials, account).await?;
    let response: serde_json::Value = get_json(
        "gitlab",
        http,
        config.api_url("version"),
        &token,
        config.auth_scheme.into(),
        account,
        CacheMode::Conditional,
    )
    .await?;
    Ok(response
        .body
        .get("version")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned())
}

#[cfg(test)]
mod tests;

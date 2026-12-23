//! `GitHubProvider`: [`ForgeProvider`] implementation backed by the shared HTTP stack.
//!
//! The provider holds an [`AccountId`] and an [`Arc<ForgeCredentials>`], resolving its token
//! through [`AsyncCredentialStore`] for each operation. Tokens are never stored on the
//! provider, in [`hallmark_core`] types, in cache keys, in fixtures or in error messages.
//!
//! Inbox and detail reads use ETag-validated conditional GETs so unchanged data is reused
//! via `304 Not Modified`. Mutations invalidate the affected PR's cached URLs.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
use serde::de::DeserializeOwned;

use hallmark_core::{
    CapabilitySet, CheckRun, Comment, CoreError, Diff, ForgeCapabilities, ForgeCapability,
    ForgeKind, ForgeProvider, NewComment, PullRequest, PullRequestFilter, Remote, Result,
    ReviewEvent, ReviewState, Reviewer,
};

use crate::accounts::{AccountId, RemoteIdentity};
use crate::credentials::{ForgeCredentials, SecretToken};
use crate::http::{CacheMode, ForgeHttpClient, HttpResponse};

use super::inbox::{InboxCandidate, InboxOptions, InboxSnapshot, build_inbox, priority_score};
use super::rest::{
    ChangedFileWire, CheckRunsWire, CombinedStatusWire, CommentWire, CommitWire, IssueEventWire,
    PrWire, ReviewWire, UserResponseWire, has_failing_checks, label_names, parse_changed_files,
    parse_check_runs, parse_comments, parse_commits, parse_pr, parse_reviewers,
};
use super::timeline::{PrDetail, diff_from_changed_files, normalize_timeline, timeline_anchors};
use super::{GITHUB_COM_API, authenticated_request, map_http_error, parse_repo, unix_now};
use hallmark_core::require_forge;

/// Configuration for GitHub REST/GraphQL endpoints and pagination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitHubConfig {
    /// REST API base URL (no trailing slash), e.g. `https://api.github.com`.
    pub api_base: String,
    /// GraphQL endpoint, configured for GitHub Enterprise or mock servers; used by
    /// later issues (#45 review threads) alongside REST.
    pub graphql_url: String,
    /// Page size for REST list endpoints (GitHub caps this at 100).
    pub page_size: usize,
    /// Maximum number of pages fetched for a single list endpoint.
    pub max_pages: usize,
}

impl Default for GitHubConfig {
    fn default() -> Self {
        Self {
            api_base: GITHUB_COM_API.to_owned(),
            graphql_url: format!("{GITHUB_COM_API}/graphql"),
            page_size: 100,
            max_pages: 5,
        }
    }
}

impl GitHubConfig {
    /// Build the canonical API configuration for a host (github.com or GitHub Enterprise).
    pub fn for_host(host: &str) -> Self {
        let host = host.trim().trim_end_matches('/');
        let api_base = if host.is_empty()
            || host.eq_ignore_ascii_case("github.com")
            || host.eq_ignore_ascii_case("api.github.com")
        {
            GITHUB_COM_API.to_owned()
        } else {
            format!("https://{host}/api/v3")
        };
        Self {
            graphql_url: format!("{api_base}/graphql"),
            api_base,
            ..Self::default()
        }
    }

    /// Override the REST API base (and GraphQL endpoint) for a proxy or mock server.
    pub fn with_api_base(mut self, api_base: impl Into<String>) -> Self {
        let base = api_base.into();
        self.graphql_url = format!("{}/graphql", base.trim_end_matches('/'));
        self.api_base = base;
        self
    }

    /// Absolute API URL for a path relative to the API base.
    pub fn api_url(&self, path: &str) -> String {
        format!(
            "{}/{}",
            self.api_base.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }
}

/// An `owner/name` GitHub repository parsed from a [`Remote`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct GitHubRepo {
    pub owner: String,
    pub name: String,
}

impl GitHubRepo {
    /// Parse HTTPS, SSH, `ssh://`, `git://` and scp-like Git remotes into `owner/name`.
    pub fn parse_remote(remote: &Remote) -> Result<Self> {
        let identity = RemoteIdentity::from_remote(remote)
            .ok_or_else(|| CoreError::Backend("could not parse GitHub remote URL".to_owned()))?;
        Ok(Self {
            owner: identity.owner,
            name: identity.name,
        })
    }

    /// Canonical `owner/name` slug.
    pub fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    /// Path relative to the API base for a repository endpoint.
    pub fn api_path(&self, suffix: &str) -> String {
        format!(
            "repos/{}/{}/{}",
            self.owner,
            self.name,
            suffix.trim_start_matches('/')
        )
    }
}

/// GitHub REST + GraphQL provider implementing [`ForgeProvider`].
#[derive(Clone, Debug)]
pub struct GitHubProvider {
    config: GitHubConfig,
    http: ForgeHttpClient,
    credentials: Arc<ForgeCredentials>,
    account: AccountId,
}

impl GitHubProvider {
    /// Construct a provider scoped to one signed-in account.
    pub fn new(
        config: GitHubConfig,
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

    pub fn config(&self) -> &GitHubConfig {
        &self.config
    }

    pub fn http(&self) -> &ForgeHttpClient {
        &self.http
    }

    pub fn account(&self) -> &AccountId {
        &self.account
    }

    /// Refresh the "waiting on you" inbox across one or more repositories.
    ///
    /// Every GET is conditional (unless `options.force_refresh`), scoped to this account
    /// and subject to the shared client's rate-limit backoff. Repositories are deduplicated
    /// by canonical `owner/name`.
    pub async fn inbox(&self, repos: &[Remote], options: InboxOptions) -> Result<InboxSnapshot> {
        let login = self.current_user().await?;
        let cache = if options.force_refresh {
            CacheMode::Bypass
        } else {
            CacheMode::Conditional
        };
        let token = self.token().await?;
        let now = unix_now();

        let mut seen = std::collections::BTreeSet::new();
        let mut candidates = Vec::new();
        let mut not_modified = 0;
        let mut fetched = 0;

        for remote in repos {
            let repo = parse_repo(remote)?;
            if !seen.insert(repo.slug().to_ascii_lowercase()) {
                continue;
            }
            let (batch, nm, net) = self
                .inbox_candidates_for_repo(&repo, &login, &token, cache, now)
                .await?;
            candidates.extend(batch);
            not_modified += nm;
            fetched += net;
        }

        let mut items = build_inbox(candidates, &login, &options.filter, options.sort, now);
        if let Some(limit) = options.limit {
            items.truncate(limit);
        }
        Ok(InboxSnapshot {
            login,
            items,
            incremental: fetched == 0 && not_modified > 0,
            not_modified,
            fetched,
            refreshed_at: now,
        })
    }

    /// Refresh the "waiting on you" inbox for a single repository.
    pub async fn inbox_for_repo(
        &self,
        repo: &Remote,
        options: InboxOptions,
    ) -> Result<InboxSnapshot> {
        self.inbox(std::slice::from_ref(repo), options).await
    }

    /// Fetch the normalized PR detail and ordered timeline for one PR.
    pub async fn pr_detail(&self, repo: &Remote, number: u64) -> Result<PrDetail> {
        require_forge(
            "github",
            self.capabilities(),
            &[ForgeCapability::PullRequests],
        )?;
        let gh_repo = parse_repo(repo)?;
        let token = self.token().await?;

        let pr_response: HttpResponse<PrWire> = self
            .get_json(
                &gh_repo.api_path(&format!("pulls/{number}")),
                &token,
                CacheMode::Conditional,
            )
            .await?;
        let pr_wire = pr_response.body;
        let head_sha = pr_wire
            .head
            .as_ref()
            .map(|h| h.sha.clone())
            .unwrap_or_default();

        let files_path = gh_repo.api_path(&format!("pulls/{number}/files"));
        let commits_path = gh_repo.api_path(&format!("pulls/{number}/commits"));
        let reviews_path = gh_repo.api_path(&format!("pulls/{number}/reviews"));
        let timeline_path = gh_repo.api_path(&format!("issues/{number}/timeline"));
        let issue_comments_path = gh_repo.api_path(&format!("issues/{number}/comments"));
        let inline_comments_path = gh_repo.api_path(&format!("pulls/{number}/comments"));
        let checks_path = gh_repo.api_path(&format!("commits/{head_sha}/check-runs"));
        let status_path = gh_repo.api_path(&format!("commits/{head_sha}/status"));

        let (
            files_resp,
            commits_resp,
            reviews_resp,
            events_resp,
            issue_comments_resp,
            inline_comments_resp,
            checks_resp,
            status_resp,
        ) = tokio::try_join!(
            self.get_json::<Vec<ChangedFileWire>>(&files_path, &token, CacheMode::Conditional),
            self.get_json::<Vec<CommitWire>>(&commits_path, &token, CacheMode::Conditional),
            self.get_json::<Vec<ReviewWire>>(&reviews_path, &token, CacheMode::Conditional),
            self.get_json::<Vec<IssueEventWire>>(&timeline_path, &token, CacheMode::Conditional),
            self.get_json::<Vec<CommentWire>>(&issue_comments_path, &token, CacheMode::Conditional),
            self.get_json::<Vec<CommentWire>>(
                &inline_comments_path,
                &token,
                CacheMode::Conditional
            ),
            self.get_json::<CheckRunsWire>(&checks_path, &token, CacheMode::Conditional),
            self.get_json::<CombinedStatusWire>(&status_path, &token, CacheMode::Conditional),
        )?;

        let labels = label_names(&pr_wire.labels);
        let changed_files = parse_changed_files(&files_resp.body);
        let diff = diff_from_changed_files(&changed_files);
        let commits = parse_commits(&commits_resp.body);
        let checks = parse_check_runs(&checks_resp.body, &status_resp.body);
        let mut comments = parse_comments(&issue_comments_resp.body);
        comments.extend(parse_comments(&inline_comments_resp.body));
        comments.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let reviewers = parse_reviewers(&pr_wire, &reviews_resp.body);
        let pr = parse_pr(&pr_wire, reviewers, comments, checks.clone(), diff);
        let timeline = normalize_timeline(
            &events_resp.body,
            &checks,
            &commits_resp.body,
            &reviews_resp.body,
            &pr.head_commit,
        );
        let anchors = timeline_anchors(&timeline, &pr.head_commit);
        Ok(PrDetail {
            pr,
            labels,
            changed_files,
            commits,
            timeline,
            anchors,
        })
    }

    /// Build the ordered inbox items for one repository from raw GitHub payloads.
    async fn inbox_candidates_for_repo(
        &self,
        repo: &GitHubRepo,
        login: &str,
        token: &SecretToken,
        cache: CacheMode,
        now: i64,
    ) -> Result<(Vec<InboxCandidate>, usize, usize)> {
        let list_path = format!(
            "{}?state=open&per_page={}&sort=updated&direction=desc",
            repo.api_path("pulls"),
            self.config.page_size
        );
        let list_resp: HttpResponse<Vec<PrWire>> = self.get_json(&list_path, token, cache).await?;
        let list_from_cache = list_resp.from_cache();
        let mut not_modified = usize::from(list_from_cache);
        let mut fetched = usize::from(!list_from_cache);
        let mut candidates = Vec::new();

        for pr_wire in list_resp.body {
            let author_login = pr_wire
                .user
                .as_ref()
                .map(|u| u.login.clone())
                .unwrap_or_default();
            let requested_reviewers: Vec<String> = pr_wire
                .requested_reviewers
                .iter()
                .map(|u| u.login.clone())
                .collect();
            let assignees: Vec<String> =
                pr_wire.assignees.iter().map(|u| u.login.clone()).collect();
            let relevant = requested_reviewers
                .iter()
                .chain(assignees.iter())
                .any(|l| l.eq_ignore_ascii_case(login))
                || author_login.eq_ignore_ascii_case(login);
            if !relevant {
                continue;
            }

            let head_sha = pr_wire
                .head
                .as_ref()
                .map(|h| h.sha.clone())
                .unwrap_or_default();
            let reviews_path = repo.api_path(&format!("pulls/{}/reviews", pr_wire.number));
            let checks_path = format!(
                "{}?per_page={}",
                repo.api_path(&format!("commits/{head_sha}/check-runs")),
                self.config.page_size
            );
            let status_path = repo.api_path(&format!("commits/{head_sha}/status"));

            let (reviews_resp, checks_resp, status_resp) = tokio::try_join!(
                self.get_json::<Vec<ReviewWire>>(&reviews_path, token, cache),
                self.get_json::<CheckRunsWire>(&checks_path, token, cache),
                self.get_json::<CombinedStatusWire>(&status_path, token, cache),
            )?;
            let all_cached = list_from_cache
                && reviews_resp.from_cache()
                && checks_resp.from_cache()
                && status_resp.from_cache();
            not_modified += usize::from(reviews_resp.from_cache())
                + usize::from(checks_resp.from_cache())
                + usize::from(status_resp.from_cache());
            fetched += usize::from(!reviews_resp.from_cache())
                + usize::from(!checks_resp.from_cache())
                + usize::from(!status_resp.from_cache());

            let checks = parse_check_runs(&checks_resp.body, &status_resp.body);
            let failing_ci = has_failing_checks(&checks);
            let reviewers = parse_reviewers(&pr_wire, &reviews_resp.body);
            let changes_requested = reviewers
                .iter()
                .any(|r| r.state == ReviewState::ChangesRequested);
            let from_cache = all_cached;
            let candidate = InboxCandidate {
                pr: parse_pr(&pr_wire, reviewers, Vec::new(), checks, Diff::default()),
                repo_slug: repo.slug(),
                requested_reviewers,
                assignees,
                author_login: Some(author_login),
                failing_ci,
                changes_requested,
                from_cache,
            };
            if priority_score(&candidate, &candidate.reasons_for(login), now) > 0 {
                candidates.push(candidate);
            }
        }
        Ok((candidates, not_modified, fetched))
    }

    /// Fetch check runs and legacy commit statuses for a commit SHA.
    async fn fetch_checks(
        &self,
        repo: &GitHubRepo,
        sha: &str,
        token: &SecretToken,
    ) -> Result<Vec<CheckRun>> {
        let checks_path = format!(
            "{}?per_page={}",
            repo.api_path(&format!("commits/{sha}/check-runs")),
            self.config.page_size
        );
        let status_path = repo.api_path(&format!("commits/{sha}/status"));
        let (runs, status) = tokio::try_join!(
            self.get_json::<CheckRunsWire>(&checks_path, token, CacheMode::Conditional),
            self.get_json::<CombinedStatusWire>(&status_path, token, CacheMode::Conditional),
        )?;
        Ok(parse_check_runs(&runs.body, &status.body))
    }

    pub(crate) async fn token(&self) -> Result<SecretToken> {
        let token = self
            .credentials
            .async_store()
            .get_token(self.account.as_str().to_owned())
            .await
            .map_err(|error| CoreError::Backend(format!("credential store error: {error}")))?
            .ok_or_else(|| {
                CoreError::Backend(format!("no token available for account {}", self.account))
            })?;
        Ok(token)
    }

    async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        token: &SecretToken,
        cache: CacheMode,
    ) -> Result<HttpResponse<T>> {
        let request = authenticated_request(
            reqwest::Method::GET,
            self.config.api_url(path),
            token,
            &self.account,
            cache,
        );
        self.http.send(request).await.map_err(map_http_error)
    }

    async fn post_json<T: DeserializeOwned, B: Serialize>(
        &self,
        path: &str,
        token: &SecretToken,
        body: &B,
    ) -> Result<HttpResponse<T>> {
        let request = authenticated_request(
            reqwest::Method::POST,
            self.config.api_url(path),
            token,
            &self.account,
            CacheMode::Bypass,
        )
        .json(body)
        .map_err(map_http_error)?;
        self.http.send(request).await.map_err(map_http_error)
    }

    /// Invalidates cached GET responses for a PR after a mutation.
    fn invalidate_pr_cache(&self, repo: &GitHubRepo, number: u64) {
        for path in [
            repo.api_path("pulls"),
            repo.api_path(&format!("pulls/{number}")),
            repo.api_path(&format!("issues/{number}")),
        ] {
            self.http.invalidate_cache_url(&self.config.api_url(&path));
        }
    }
}

#[async_trait]
impl ForgeProvider for GitHubProvider {
    fn name(&self) -> &'static str {
        "github"
    }

    fn kind(&self) -> ForgeKind {
        ForgeKind::GitHub
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::forge(ForgeCapabilities::github())
    }

    async fn current_user(&self) -> Result<String> {
        if let Some(login) = self.account.login() {
            return Ok(login.to_owned());
        }
        let token = self.token().await?;
        let response: HttpResponse<UserResponseWire> = self
            .get_json("user", &token, CacheMode::Conditional)
            .await?;
        Ok(response.body.login)
    }

    async fn list_pull_requests(
        &self,
        repo: &Remote,
        filter: PullRequestFilter,
    ) -> Result<Vec<PullRequest>> {
        require_forge(
            "github",
            self.capabilities(),
            &[ForgeCapability::PullRequests],
        )?;
        let gh_repo = parse_repo(repo)?;
        let token = self.token().await?;
        let state = match filter.state {
            Some(ReviewState::Merged | ReviewState::Closed) => "closed",
            _ => "open",
        };
        let path = format!(
            "{}?state={state}&per_page={}&sort=updated&direction=desc",
            gh_repo.api_path("pulls"),
            self.config.page_size
        );
        let response: HttpResponse<Vec<PrWire>> =
            self.get_json(&path, &token, CacheMode::Conditional).await?;
        let mut out: Vec<PullRequest> = response
            .body
            .iter()
            .filter(|pr| {
                if let Some(author) = &filter.author
                    && !pr
                        .user
                        .as_ref()
                        .is_some_and(|u| u.login.eq_ignore_ascii_case(author))
                {
                    return false;
                }
                if let Some(assigned_to) = &filter.assigned_to {
                    let matches = pr
                        .assignees
                        .iter()
                        .any(|u| u.login.eq_ignore_ascii_case(assigned_to))
                        || pr
                            .requested_reviewers
                            .iter()
                            .any(|u| u.login.eq_ignore_ascii_case(assigned_to));
                    if !matches {
                        return false;
                    }
                }
                if let Some(state) = filter.state {
                    let actual = super::rest::map_pr_state(&pr.state, pr.draft.unwrap_or(false));
                    if actual != state {
                        return false;
                    }
                }
                true
            })
            .map(|pr| {
                let reviewers = pr
                    .requested_reviewers
                    .iter()
                    .map(|u| Reviewer {
                        login: u.login.clone(),
                        display_name: u.name.clone(),
                        state: ReviewState::None,
                    })
                    .collect();
                parse_pr(pr, reviewers, Vec::new(), Vec::new(), Diff::default())
            })
            .collect();
        if let Some(limit) = filter.limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    async fn pull_request(&self, repo: &Remote, number: u64) -> Result<PullRequest> {
        Ok(self.pr_detail(repo, number).await?.pr)
    }

    async fn comments(&self, repo: &Remote, number: u64) -> Result<Vec<Comment>> {
        require_forge(
            "github",
            self.capabilities(),
            &[ForgeCapability::InlineComments],
        )?;
        let gh_repo = parse_repo(repo)?;
        let token = self.token().await?;
        let issue_path = gh_repo.api_path(&format!("issues/{number}/comments"));
        let inline_path = gh_repo.api_path(&format!("pulls/{number}/comments"));
        let (issue, inline) = tokio::try_join!(
            self.get_json::<Vec<CommentWire>>(&issue_path, &token, CacheMode::Conditional),
            self.get_json::<Vec<CommentWire>>(&inline_path, &token, CacheMode::Conditional),
        )?;
        let mut out = parse_comments(&issue.body);
        out.extend(parse_comments(&inline.body));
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
            "github",
            self.capabilities(),
            &[ForgeCapability::InlineComments],
        )?;
        if comment.suggestion.is_some() {
            require_forge(
                "github",
                self.capabilities(),
                &[ForgeCapability::SuggestedChanges],
            )?;
        }
        let gh_repo = parse_repo(repo)?;
        let token = self.token().await?;

        let mut body = comment.body.clone();
        if let Some(suggestion) = &comment.suggestion {
            body.push_str("\n\n```suggestion\n");
            body.push_str(suggestion);
            body.push_str("\n```");
        }

        let created: HttpResponse<CommentWire> = if let Some(path) = &comment.path {
            let mut payload = serde_json::Map::new();
            payload.insert("body".to_owned(), serde_json::Value::String(body));
            payload.insert("path".to_owned(), serde_json::Value::String(path.clone()));
            if let Some(line) = comment.line {
                payload.insert("line".to_owned(), serde_json::json!(line));
            }
            if let Some(side) = comment.side {
                let side = match side {
                    hallmark_core::DiffSide::Old => "LEFT",
                    hallmark_core::DiffSide::New => "RIGHT",
                };
                payload.insert(
                    "side".to_owned(),
                    serde_json::Value::String(side.to_owned()),
                );
            }
            if let Some(thread_id) = &comment.thread_id
                && let Some(id) = thread_id
                    .strip_prefix("comment:")
                    .and_then(|s| s.parse::<u64>().ok())
            {
                payload.insert("in_reply_to_id".to_owned(), serde_json::json!(id));
            }
            self.post_json(
                &gh_repo.api_path(&format!("pulls/{number}/comments")),
                &token,
                &serde_json::Value::Object(payload),
            )
            .await?
        } else {
            self.post_json(
                &gh_repo.api_path(&format!("issues/{number}/comments")),
                &token,
                &serde_json::json!({ "body": body }),
            )
            .await?
        };

        self.invalidate_pr_cache(&gh_repo, number);
        parse_comments(&[created.body])
            .pop()
            .ok_or_else(|| CoreError::Backend("GitHub returned an empty comment".to_owned()))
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
            ReviewEvent::Comment => ForgeCapability::PullRequests,
        };
        require_forge("github", self.capabilities(), &[required])?;
        let gh_repo = parse_repo(repo)?;
        let token = self.token().await?;
        let event = match event {
            ReviewEvent::Comment => "COMMENT",
            ReviewEvent::Approve => "APPROVE",
            ReviewEvent::RequestChanges => "REQUEST_CHANGES",
        };
        let mut payload = serde_json::Map::new();
        payload.insert(
            "event".to_owned(),
            serde_json::Value::String(event.to_owned()),
        );
        if let Some(body) = body {
            payload.insert(
                "body".to_owned(),
                serde_json::Value::String(body.to_owned()),
            );
        }
        let _: HttpResponse<serde_json::Value> = self
            .post_json(
                &gh_repo.api_path(&format!("pulls/{number}/reviews")),
                &token,
                &serde_json::Value::Object(payload),
            )
            .await?;
        self.invalidate_pr_cache(&gh_repo, number);
        Ok(())
    }

    async fn check_runs(&self, repo: &Remote, number: u64) -> Result<Vec<CheckRun>> {
        require_forge("github", self.capabilities(), &[ForgeCapability::CiStatus])?;
        let gh_repo = parse_repo(repo)?;
        let token = self.token().await?;
        let pr: HttpResponse<PrWire> = self
            .get_json(
                &gh_repo.api_path(&format!("pulls/{number}")),
                &token,
                CacheMode::Conditional,
            )
            .await?;
        let sha = pr
            .body
            .head
            .as_ref()
            .map(|h| h.sha.clone())
            .unwrap_or_default();
        self.fetch_checks(&gh_repo, &sha, &token).await
    }

    async fn check_logs(&self, repo: &Remote, number: u64, check_id: &str) -> Result<String> {
        require_forge("github", self.capabilities(), &[ForgeCapability::CiLogs])?;
        // #49 will add streaming, ANSI parsing and collapsible steps. For now, fetch the
        // plain-text job log when GitHub identifies the check by a numeric Actions job id.
        let gh_repo = parse_repo(repo)?;
        let token = self.token().await?;
        let _ = number;
        if check_id.is_empty() || !check_id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(CoreError::Backend(format!(
                "GitHub check logs are not yet available for check id {check_id}"
            )));
        }
        let request = authenticated_request(
            reqwest::Method::GET,
            self.config
                .api_url(&gh_repo.api_path(&format!("actions/jobs/{check_id}/logs"))),
            &token,
            &self.account,
            CacheMode::Bypass,
        );
        let response = self
            .http
            .send_bytes(request)
            .await
            .map_err(map_http_error)?;
        let text = String::from_utf8_lossy(&response.body).into_owned();
        // Never echo our own token if a log line somehow contains it.
        Ok(text.replace(token.expose(), "<redacted>"))
    }
}

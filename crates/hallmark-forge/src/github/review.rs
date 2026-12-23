//! GitHub inline review threads, pending reviews and review submission (#45, #47).
//!
//! Threads use GitHub's GraphQL API (`reviewThreads`, `addPullRequestReviewThread`,
//! `addPullRequestReviewThreadReply`, `resolveReviewThread` / `unresolveReviewThread`),
//! with a REST `/pulls/{n}/comments` fallback for creating and replying to inline
//! comments when GraphQL is unavailable. Resolving threads and batching comments into a
//! pending review require GraphQL, matching [`ForgeCapabilities::github`].
//!
//! [`LineAnchor`] is the bridge to the shared diff viewer: it carries the core
//! [`Diff`]-relative hunk/line indices alongside path, side and a 1-based inclusive
//! line range, and [`LineAnchor::resolve_in_diff`] validates it against a real diff.
//!
//! [`DraftReview`] / [`DraftStore`] keep in-progress reviews (summary, decision,
//! comments and the GraphQL pending-review ID) across restarts as token-free JSON.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use hallmark_core::{
    CapabilitySet, Comment, CoreError, Diff, DiffSide, ForgeCapabilities, ForgeCapability,
    NewComment, Remote, Result, ReviewEvent, require_forge,
};

use crate::accounts::AccountId;
use crate::credentials::{ForgeCredentials, SecretToken};
use crate::http::{CacheMode, ForgeHttpClient, HttpError, HttpResponse};

use super::provider::{GitHubConfig, GitHubRepo};
use super::rest::UserWire;
use super::suggestions::render_suggestion_comment;
use super::{authenticated_request, map_http_error, parse_repo, parse_timestamp, unix_now};

/// Stable address of a line or line range in a diff.
///
/// The `path`, `side`, `line` and `start_line` fields identify the review target and
/// map directly to GitHub's `path` / `side` / `line` / `startLine` parameters;
/// `hunk_index` and `line_index` locate the row in the shared [`Diff`] view.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LineAnchor {
    /// Repo-relative `/`-separated path.
    pub path: String,
    pub side: DiffSide,
    /// 1-based end (or single) line of the anchored range.
    pub line: u64,
    /// 1-based inclusive start line for multi-line ranges; `None` for single lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u64>,
    /// Index of the hunk in the file's `Diff` (0 when unresolved).
    #[serde(default)]
    pub hunk_index: usize,
    /// Index of the line within the hunk (0 when unresolved).
    #[serde(default)]
    pub line_index: usize,
}

impl Default for LineAnchor {
    fn default() -> Self {
        Self {
            path: String::new(),
            side: DiffSide::New,
            line: 0,
            start_line: None,
            hunk_index: 0,
            line_index: 0,
        }
    }
}

impl LineAnchor {
    /// Single-line anchor on the new (`RIGHT`) side.
    pub fn new(path: impl Into<String>, side: DiffSide, line: u64) -> Self {
        Self {
            path: path.into(),
            side,
            line,
            start_line: None,
            hunk_index: 0,
            line_index: 0,
        }
    }

    /// Inclusive multi-line range anchor; `start_line` must be `<= line` and `>= 1`.
    pub fn range(
        path: impl Into<String>,
        side: DiffSide,
        start_line: u64,
        line: u64,
    ) -> Result<Self> {
        if start_line == 0 || line < start_line {
            return Err(CoreError::Backend(format!(
                "invalid review line range {start_line}..={line}"
            )));
        }
        Ok(Self {
            start_line: (start_line != line).then_some(start_line),
            ..Self::new(path, side, line)
        })
    }

    /// Inclusive start of the anchored range.
    pub fn start_line(&self) -> u64 {
        self.start_line.unwrap_or(self.line)
    }

    /// Whether this anchor covers more than one line.
    pub fn is_range(&self) -> bool {
        self.start_line.is_some()
    }

    /// Compare only the review target (path, side and line range), ignoring diff indices.
    pub fn same_target(&self, other: &Self) -> bool {
        self.path == other.path
            && self.side == other.side
            && self.line == other.line
            && self.start_line == other.start_line
    }

    /// Stable string key for annotations, matching the shared diff viewer's anchor key
    /// for single-line anchors and extending it with the range start when present.
    pub fn key(&self) -> String {
        let side = side_name(self.side);
        let (old_line, new_line) = match self.side {
            DiffSide::Old => (self.line, 0),
            DiffSide::New => (0, self.line),
        };
        let base = format!("{}:{side}:{old_line}:{new_line}", self.path);
        match self.start_line {
            Some(start) => format!("{base}:{start}"),
            None => base,
        }
    }

    /// Build an anchor from a normalized [`Comment`], when it is inline.
    pub fn from_comment(comment: &Comment) -> Option<Self> {
        let path = comment.path.as_ref()?;
        let line = comment.line?;
        Some(Self::new(
            path.clone(),
            comment.side.unwrap_or(DiffSide::New),
            line,
        ))
    }

    /// Convert to the shared [`NewComment`] payload.
    pub fn to_new_comment(
        &self,
        body: impl Into<String>,
        suggestion: Option<String>,
    ) -> NewComment {
        NewComment {
            body: body.into(),
            path: Some(self.path.clone()),
            line: Some(self.line),
            side: Some(self.side),
            thread_id: None,
            suggestion,
        }
    }

    /// Populate `hunk_index` / `line_index` from a [`Diff`] and verify that the anchored
    /// line (or range endpoints) exist on the requested side.
    pub fn resolve_in_diff(&mut self, diff: &Diff) -> Result<()> {
        let file = diff
            .file(&self.path)
            .ok_or_else(|| CoreError::InvalidDiff(format!("no file diff for {}", self.path)))?;
        for (hunk_index, hunk) in file.hunks.iter().enumerate() {
            let line_number = |line: &hallmark_core::DiffLine| match self.side {
                DiffSide::Old => line.old_line,
                DiffSide::New => line.new_line,
            };
            let Some(line_index) = hunk
                .lines
                .iter()
                .position(|line| line_number(line) == Some(self.line))
            else {
                continue;
            };
            if let Some(start) = self.start_line {
                let start_in_hunk = hunk
                    .lines
                    .iter()
                    .position(|line| line_number(line) == Some(start))
                    .ok_or_else(|| {
                        CoreError::InvalidDiff(format!(
                            "range start {start} is not in the same hunk as {} in {}",
                            self.line, self.path
                        ))
                    })?;
                if start_in_hunk > line_index {
                    return Err(CoreError::InvalidDiff(format!(
                        "range start {start} is after {} in {}",
                        self.line, self.path
                    )));
                }
                self.line_index = start_in_hunk;
            } else {
                self.line_index = line_index;
            }
            self.hunk_index = hunk_index;
            return Ok(());
        }
        Err(CoreError::InvalidDiff(format!(
            "{} line {} (side {:?}) is not present in diff",
            self.path, self.line, self.side
        )))
    }
}

/// One comment staged for a review before submission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftComment {
    /// Local identifier, stable across restarts.
    pub id: String,
    pub anchor: LineAnchor,
    pub body: String,
    /// Bare replacement text for a ```` ```suggestion ```` block, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
    /// Existing thread to reply to (GraphQL node ID or `comment:<id>` for REST).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
}

impl DraftComment {
    /// Create a draft comment with a deterministic local ID derived from its anchor and body.
    pub fn new(anchor: LineAnchor, body: impl Into<String>, suggestion: Option<String>) -> Self {
        let body = body.into();
        let id = format!("draft:{}:{}", anchor.key(), stable_hash(&body));
        Self {
            id,
            anchor,
            body,
            suggestion,
            thread_id: None,
        }
    }

    /// Full comment body including a fenced suggestion block when `suggestion` is set.
    pub fn markdown_body(&self) -> String {
        render_suggestion_comment(&self.body, self.suggestion.as_deref())
    }

    /// Validate the anchor and content before staging or sending.
    pub fn validate(&self) -> Result<()> {
        validate_anchor(&self.anchor)?;
        if self.body.trim().is_empty() && self.suggestion.is_none() {
            return Err(CoreError::Backend(
                "draft comment must have a body or a suggestion".to_owned(),
            ));
        }
        if let Some(suggestion) = &self.suggestion
            && suggestion.len() > 65_536
        {
            return Err(CoreError::Backend(
                "suggestion exceeds GitHub's 65536 character limit".to_owned(),
            ));
        }
        Ok(())
    }
}

/// A review draft persisted locally across restarts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftReview {
    /// Canonical `owner/name` slug.
    pub repo: String,
    pub pr_number: u64,
    /// Head SHA the draft was created against; used to flag drafts after new pushes.
    #[serde(default)]
    pub head_commit: String,
    pub event: ReviewEvent,
    pub summary: Option<String>,
    #[serde(default)]
    pub comments: Vec<DraftComment>,
    /// GraphQL pending review node ID, once `begin_pending_review` has succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_review_id: Option<String>,
    pub updated_at: i64,
}

/// Key identifying a draft by repository and PR number.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DraftKey {
    pub repo: String,
    pub pr_number: u64,
}

impl DraftKey {
    pub fn new(repo: impl Into<String>, pr_number: u64) -> Self {
        Self {
            repo: repo.into(),
            pr_number,
        }
    }

    pub fn as_string(&self) -> String {
        format!("{}#{}", self.repo, self.pr_number)
    }
}

impl fmt::Display for DraftKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_string())
    }
}

impl DraftReview {
    /// Construct a new, empty draft for a PR.
    pub fn new(
        repo: impl Into<String>,
        pr_number: u64,
        event: ReviewEvent,
        summary: Option<String>,
        head_commit: Option<&str>,
    ) -> Self {
        Self {
            repo: repo.into(),
            pr_number,
            head_commit: head_commit.unwrap_or_default().to_owned(),
            event,
            summary,
            comments: Vec::new(),
            pending_review_id: None,
            updated_at: unix_now(),
        }
    }

    /// Validate fields that GitHub requires at submission time.
    pub fn validate(&self) -> Result<()> {
        if self.repo.split('/').count() != 2 || self.repo.split('/').any(str::is_empty) {
            return Err(CoreError::Backend(format!(
                "invalid draft repository slug: {}",
                self.repo
            )));
        }
        if self.pr_number == 0 {
            return Err(CoreError::Backend("invalid draft PR number".to_owned()));
        }
        if let Some(summary) = &self.summary
            && summary.len() > 65_536
        {
            return Err(CoreError::Backend(
                "review summary exceeds GitHub's 65536 character limit".to_owned(),
            ));
        }
        if self.event == ReviewEvent::RequestChanges
            && self
                .summary
                .as_deref()
                .is_none_or(|body| body.trim().is_empty())
        {
            return Err(CoreError::Backend(
                "GitHub requires a non-empty summary when requesting changes".to_owned(),
            ));
        }
        let mut ids = std::collections::BTreeSet::new();
        for comment in &self.comments {
            comment.validate()?;
            if !ids.insert(comment.id.as_str()) {
                return Err(CoreError::Backend(format!(
                    "duplicate draft comment id: {}",
                    comment.id
                )));
            }
        }
        Ok(())
    }

    pub fn key(&self) -> DraftKey {
        DraftKey::new(self.repo.clone(), self.pr_number)
    }

    /// Whether the PR head has advanced since this draft was created.
    pub fn is_stale_after_push(&self, head_commit: &str) -> bool {
        !self.head_commit.is_empty() && !head_commit.is_empty() && self.head_commit != head_commit
    }
}

fn validate_anchor(anchor: &LineAnchor) -> Result<()> {
    if anchor.path.trim().is_empty() || anchor.path.starts_with('/') {
        return Err(CoreError::Backend(
            "review anchor path must be repo-relative and non-empty".to_owned(),
        ));
    }
    if anchor.line == 0 {
        return Err(CoreError::Backend(
            "review anchor line must be 1-based".to_owned(),
        ));
    }
    if anchor
        .start_line
        .is_some_and(|start| start == 0 || start > anchor.line)
    {
        return Err(CoreError::Backend(format!(
            "invalid review anchor range {}..={}",
            anchor.start_line.unwrap_or(0),
            anchor.line
        )));
    }
    Ok(())
}

/// Deterministic 64-bit hash for local draft IDs (no randomness, no external crate).
fn stable_hash(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

/// Serializable, token-free local store for in-progress reviews.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DraftStore {
    path: Option<PathBuf>,
    drafts: BTreeMap<String, DraftReview>,
}

#[derive(Serialize, Deserialize)]
struct StoredDrafts {
    version: u32,
    drafts: Vec<DraftReview>,
}

impl DraftStore {
    /// A store that lives only in memory.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Open a JSON-backed store, loading and validating existing drafts.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let drafts = if path.exists() {
            let bytes = fs::read(&path)
                .map_err(|e| CoreError::Backend(format!("could not read review drafts: {e}")))?;
            let stored: StoredDrafts = serde_json::from_slice(&bytes)
                .map_err(|e| CoreError::Backend(format!("corrupt review draft store: {e}")))?;
            if stored.version != 1 {
                return Err(CoreError::Backend(format!(
                    "unsupported review draft store version {}",
                    stored.version
                )));
            }
            let mut map = BTreeMap::new();
            for draft in stored.drafts {
                draft.validate()?;
                let key = draft.key().as_string();
                if map.insert(key.clone(), draft).is_some() {
                    return Err(CoreError::Backend(format!(
                        "duplicate draft in store: {key}"
                    )));
                }
            }
            map
        } else {
            BTreeMap::new()
        };
        Ok(Self {
            path: Some(path),
            drafts,
        })
    }

    /// Path of the backing JSON file, when persistent.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Reload drafts from disk (e.g. after another process wrote them).
    pub fn reload(&mut self) -> Result<()> {
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        *self = Self::open(path)?;
        Ok(())
    }

    /// All drafts, keyed by [`DraftKey::as_string`].
    pub fn drafts(&self) -> &BTreeMap<String, DraftReview> {
        &self.drafts
    }

    pub fn get(&self, key: &DraftKey) -> Option<&DraftReview> {
        self.drafts.get(&key.as_string())
    }

    pub fn list(&self) -> Vec<&DraftReview> {
        self.drafts.values().collect()
    }

    /// Validate and store a draft, writing it to disk when persistent.
    pub fn upsert(&mut self, draft: DraftReview) -> Result<()> {
        draft.validate()?;
        self.drafts.insert(draft.key().as_string(), draft);
        self.save()
    }

    /// Remove a draft and persist the change.
    pub fn remove(&mut self, key: &DraftKey) -> Result<Option<DraftReview>> {
        let removed = self.drafts.remove(&key.as_string());
        if removed.is_some() {
            self.save()?;
        }
        Ok(removed)
    }

    /// Persist the current state atomically (temp file + rename). Never writes tokens.
    pub fn save(&self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let stored = StoredDrafts {
            version: 1,
            drafts: self.drafts.values().cloned().collect(),
        };
        let bytes = serde_json::to_vec_pretty(&stored)
            .map_err(|e| CoreError::Backend(format!("could not encode review drafts: {e}")))?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| {
                CoreError::Backend(format!("could not create review draft directory: {e}"))
            })?;
        }
        let mut tmp = path.as_os_str().to_os_string();
        tmp.push(".tmp");
        let tmp_path = PathBuf::from(tmp);
        let write_result = (|| -> std::io::Result<()> {
            let mut file = fs::File::create(&tmp_path)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(CoreError::Backend(format!(
                "could not write review drafts: {error}"
            )));
        }
        // On Windows, rename cannot replace an existing destination.
        if path.exists() {
            let _ = fs::remove_file(path);
        }
        if let Err(error) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(CoreError::Backend(format!(
                "could not finalize review drafts: {error}"
            )));
        }
        Ok(())
    }
}

/// A thread of inline review comments, normalized from GitHub GraphQL or REST.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewThread {
    /// GraphQL node ID (`PRRT_...`), or `comment:<id>` for REST-only threads.
    pub id: String,
    pub path: String,
    pub side: DiffSide,
    /// 1-based end (or single) line, `None` when the comment is orphaned.
    pub line: Option<u64>,
    pub start_line: Option<u64>,
    /// True when new pushes moved the lines the thread was anchored to.
    pub is_outdated: bool,
    pub is_resolved: bool,
    /// Chronological comments in this thread, including the opening comment.
    pub comments: Vec<Comment>,
}

impl ReviewThread {
    pub fn anchor(&self) -> Option<LineAnchor> {
        Some(LineAnchor {
            path: self.path.clone(),
            side: self.side,
            line: self.line?,
            start_line: self.start_line,
            hunk_index: 0,
            line_index: 0,
        })
    }

    pub fn suggestions(&self) -> Vec<&Comment> {
        self.comments
            .iter()
            .filter(|comment| comment.suggestion.is_some())
            .collect()
    }
}

/// Result of submitting a review via GraphQL or REST.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewTransport {
    GraphQL,
    Rest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmittedReview {
    pub id: String,
    pub event: ReviewEvent,
    pub summary: Option<String>,
    pub submitted_at: Option<i64>,
    pub via: ReviewTransport,
}

/// GitHub GraphQL-capable review API for a single signed-in account.
///
/// Uses the same [`ForgeHttpClient`] and [`ForgeCredentials`] as [`super::GitHubProvider`],
/// so rate limits, retries, backoff observers and cache scoping are shared. All mutations
/// invalidate the affected PR's cached GET responses. Tokens are resolved per request and
/// never placed in drafts, fixtures, errors or logs.
#[derive(Clone, Debug)]
pub struct GitHubReviewClient {
    config: GitHubConfig,
    http: ForgeHttpClient,
    credentials: Arc<ForgeCredentials>,
    account: AccountId,
}

impl GitHubReviewClient {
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

    /// Shared HTTP client, for rate-limit and cache diagnostics.
    pub fn http(&self) -> &ForgeHttpClient {
        &self.http
    }

    /// Fetch all review threads, using GraphQL and falling back to REST when the
    /// GraphQL endpoint is unavailable.
    pub async fn review_threads(&self, repo: &Remote, number: u64) -> Result<Vec<ReviewThread>> {
        require_forge(
            "github",
            self.capabilities(),
            &[ForgeCapability::ReviewThreads],
        )?;
        match self.review_threads_graphql(repo, number).await {
            Ok(threads) => Ok(threads),
            Err(GraphQlError::Unavailable(_)) => self.review_threads_rest(repo, number).await,
            Err(GraphQlError::Other(error)) => Err(error),
        }
    }

    /// Paginated GraphQL `reviewThreads` query.
    pub async fn review_threads_graphql(
        &self,
        repo: &Remote,
        number: u64,
    ) -> std::result::Result<Vec<ReviewThread>, GraphQlError> {
        let gh_repo = parse_repo(repo)?;
        let token = self.token().await?;
        let mut threads = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..self.config.max_pages.max(1) {
            let query = r#"
                query ReviewThreads($owner: String!, $name: String!, $number: Int!, $after: String) {
                  repository(owner: $owner, name: $name) {
                    pullRequest(number: $number) {
                      reviewThreads(first: 100, after: $after) {
                        pageInfo { hasNextPage endCursor }
                        nodes {
                          id isResolved isOutdated path
                          comments(first: 100) {
                            nodes {
                              id body createdAt isOutdated line originalLine
                              startLine originalStartLine side startSide
                              author { login name email }
                            }
                          }
                        }
                      }
                    }
                  }
                }"#;
            let variables = json!({
                "owner": gh_repo.owner,
                "name": gh_repo.name,
                "number": number,
                "after": after,
            });
            let response: ReviewThreadsData = self.graphql(query, variables, &token).await?;
            let connection = response
                .repository
                .and_then(|r| r.pull_request)
                .and_then(|pr| pr.review_threads)
                .ok_or_else(|| {
                    GraphQlError::Other(CoreError::NotFound {
                        kind: "GitHub pull request",
                        id: format!("{}#{number}", gh_repo.slug()),
                    })
                })?;
            threads.extend(connection.nodes.into_iter().map(parse_graphql_thread));
            let page = connection.page_info;
            if !page.has_next_page {
                break;
            }
            match page.end_cursor {
                Some(cursor) if Some(&cursor) != after.as_ref() => after = Some(cursor),
                _ => break,
            }
        }
        Ok(threads)
    }

    /// REST fallback: group `/pulls/{n}/comments` into threads rooted at non-reply comments.
    pub async fn review_threads_rest(
        &self,
        repo: &Remote,
        number: u64,
    ) -> Result<Vec<ReviewThread>> {
        require_forge(
            "github",
            self.capabilities(),
            &[ForgeCapability::InlineComments],
        )?;
        let gh_repo = parse_repo(repo)?;
        let token = self.token().await?;
        let path = gh_repo.api_path(&format!("pulls/{number}/comments"));
        let response: HttpResponse<Vec<RestReviewCommentWire>> =
            self.get_json(&path, &token, CacheMode::Conditional).await?;
        Ok(group_rest_threads(&response.body))
    }

    /// Re-fetch threads after a new push, invalidating cached reads so outdated state is current.
    pub async fn outdated_threads(&self, repo: &Remote, number: u64) -> Result<Vec<ReviewThread>> {
        let gh_repo = parse_repo(repo)?;
        self.invalidate_pr_cache(&gh_repo, number);
        Ok(self
            .review_threads(repo, number)
            .await?
            .into_iter()
            .filter(|thread| thread.is_outdated)
            .collect())
    }

    /// Create an inline review thread (or reply when `comment.thread_id` is set).
    ///
    /// Pass `pending_review_id` to attach the thread to a pending review for batched
    /// submission. Falls back to REST only for a standalone single-line/range comment.
    pub async fn create_thread(
        &self,
        repo: &Remote,
        number: u64,
        comment: &DraftComment,
        pending_review_id: Option<&str>,
    ) -> Result<ReviewThread> {
        comment.validate()?;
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
        let anchor = &comment.anchor;
        let body = comment.markdown_body();

        if let Some(thread_id) = &comment.thread_id {
            let created = match self
                .add_thread_reply_graphql(&token, thread_id, &body, pending_review_id)
                .await
            {
                Ok(comment) => comment,
                Err(GraphQlError::Unavailable(_)) if thread_id.starts_with("comment:") => {
                    let created = self
                        .post_rest_comment(&gh_repo, number, &token, comment)
                        .await?;
                    created.comments.into_iter().next().ok_or_else(|| {
                        CoreError::Backend("GitHub returned an empty reply comment".to_owned())
                    })?
                }
                Err(GraphQlError::Other(error)) | Err(GraphQlError::Unavailable(error)) => {
                    return Err(error);
                }
            };
            self.invalidate_pr_cache(&gh_repo, number);
            return Ok(ReviewThread {
                id: thread_id.clone(),
                path: anchor.path.clone(),
                side: anchor.side,
                line: Some(anchor.line),
                start_line: anchor.start_line,
                is_outdated: false,
                is_resolved: false,
                comments: vec![created],
            });
        }

        match self
            .add_thread_graphql(&token, anchor, &body, pending_review_id)
            .await
        {
            Ok(thread) => {
                self.invalidate_pr_cache(&gh_repo, number);
                Ok(thread)
            }
            Err(GraphQlError::Unavailable(_)) if pending_review_id.is_none() => {
                let thread = self
                    .post_rest_comment(&gh_repo, number, &token, comment)
                    .await?;
                self.invalidate_pr_cache(&gh_repo, number);
                Ok(thread)
            }
            Err(GraphQlError::Other(error)) | Err(GraphQlError::Unavailable(error)) => Err(error),
        }
    }

    /// Reply to an existing thread by GraphQL node ID or `comment:<id>` REST thread ID.
    pub async fn reply_to_thread(
        &self,
        repo: &Remote,
        number: u64,
        thread_id: &str,
        body: &str,
    ) -> Result<Comment> {
        if body.trim().is_empty() {
            return Err(CoreError::Backend(
                "reply body must not be empty".to_owned(),
            ));
        }
        require_forge(
            "github",
            self.capabilities(),
            &[ForgeCapability::InlineComments],
        )?;
        let gh_repo = parse_repo(repo)?;
        let token = self.token().await?;
        let created = match self
            .add_thread_reply_graphql(&token, thread_id, body, None)
            .await
        {
            Ok(comment) => comment,
            Err(GraphQlError::Unavailable(_)) if thread_id.starts_with("comment:") => {
                let root = thread_id
                    .strip_prefix("comment:")
                    .and_then(|s| s.parse::<u64>().ok())
                    .ok_or_else(|| CoreError::Backend("invalid REST thread id".to_owned()))?;
                let request = authenticated_request(
                    reqwest::Method::POST,
                    self.config
                        .api_url(&gh_repo.api_path(&format!("pulls/{number}/comments"))),
                    &token,
                    &self.account,
                    CacheMode::Bypass,
                )
                .json(&json!({ "body": body, "in_reply_to_id": root }))
                .map_err(map_http_error)?;
                let response: HttpResponse<RestReviewCommentWire> =
                    self.http.send(request).await.map_err(map_http_error)?;
                parse_rest_comment(&response.body, Some(thread_id.to_owned()))
            }
            Err(GraphQlError::Other(error)) | Err(GraphQlError::Unavailable(error)) => {
                return Err(error);
            }
        };
        self.invalidate_pr_cache(&gh_repo, number);
        Ok(created)
    }

    /// Resolve or unresolve a review thread (GraphQL only).
    pub async fn resolve_thread(
        &self,
        repo: &Remote,
        number: u64,
        thread_id: &str,
        resolved: bool,
    ) -> Result<ReviewThread> {
        require_forge(
            "github",
            self.capabilities(),
            &[ForgeCapability::ResolveThreads],
        )?;
        let gh_repo = parse_repo(repo)?;
        let token = self.token().await?;
        let mutation = if resolved {
            "mutation Resolve($threadId: ID!) { resolveReviewThread(input: { threadId: $threadId }) { thread { id isResolved isOutdated path comments(first: 100) { nodes { id body createdAt isOutdated line originalLine startLine originalStartLine side startSide author { login name email } } } } } }"
        } else {
            "mutation Unresolve($threadId: ID!) { unresolveReviewThread(input: { threadId: $threadId }) { thread { id isResolved isOutdated path comments(first: 100) { nodes { id body createdAt isOutdated line originalLine startLine originalStartLine side startSide author { login name email } } } } } }"
        };
        let response: ResolveThreadData = self
            .graphql(mutation, json!({ "threadId": thread_id }), &token)
            .await
            .map_err(|e| e.into_core())?;
        let thread = (if resolved {
            response.resolve_review_thread
        } else {
            response.unresolve_review_thread
        })
        .and_then(|payload| payload.thread)
        .ok_or_else(|| CoreError::NotFound {
            kind: "GitHub review thread",
            id: thread_id.to_owned(),
        })?;
        self.invalidate_pr_cache(&gh_repo, number);
        Ok(parse_graphql_thread(thread))
    }

    /// Start a GraphQL pending review, returning its node ID for batched comments.
    pub async fn begin_pending_review(&self, repo: &Remote, number: u64) -> Result<String> {
        require_forge(
            "github",
            self.capabilities(),
            &[ForgeCapability::InlineComments],
        )?;
        let gh_repo = parse_repo(repo)?;
        let token = self.token().await?;
        let pr_node = self.pr_node_id(&gh_repo, number, &token).await?;
        let mutation = r#"
            mutation BeginReview($input: AddPullRequestReviewInput!) {
              addPullRequestReview(input: $input) { pullRequestReview { id } }
            }"#;
        let response: BeginReviewData = self
            .graphql(
                mutation,
                json!({ "input": { "pullRequestId": pr_node } }),
                &token,
            )
            .await
            .map_err(|e| e.into_core())?;
        response
            .add_pull_request_review
            .and_then(|payload| payload.pull_request_review)
            .map(|review| review.id)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                CoreError::Backend("GitHub did not return a pending review id".to_owned())
            })
    }

    /// Submit a pending GraphQL review with an approve/comment/request-changes decision.
    pub async fn submit_pending_review(
        &self,
        repo: &Remote,
        number: u64,
        pending_review_id: &str,
        event: ReviewEvent,
        summary: Option<&str>,
    ) -> Result<SubmittedReview> {
        validate_submission(event, summary)?;
        require_forge("github", self.capabilities(), &[review_capability(event)])?;
        let gh_repo = parse_repo(repo)?;
        let token = self.token().await?;
        let mutation = r#"
            mutation SubmitReview($input: SubmitPullRequestReviewInput!) {
              submitPullRequestReview(input: $input) {
                pullRequestReview { id state body submittedAt }
              }
            }"#;
        let input = json!({
            "pullRequestReviewId": pending_review_id,
            "event": graphql_review_event(event),
            "body": summary,
        });
        let response: SubmitReviewData = self
            .graphql(mutation, json!({ "input": input }), &token)
            .await
            .map_err(|e| e.into_core())?;
        let review = response
            .submit_pull_request_review
            .and_then(|payload| payload.pull_request_review)
            .ok_or_else(|| CoreError::NotFound {
                kind: "GitHub pending review",
                id: pending_review_id.to_owned(),
            })?;
        self.invalidate_pr_cache(&gh_repo, number);
        Ok(SubmittedReview {
            id: review.id,
            event,
            summary: summary.map(str::to_owned),
            submitted_at: review.submitted_at.as_deref().and_then(parse_timestamp),
            via: ReviewTransport::GraphQL,
        })
    }

    /// Submit an approve / comment / request-changes review directly via REST.
    pub async fn submit_review(
        &self,
        repo: &Remote,
        number: u64,
        event: ReviewEvent,
        summary: Option<&str>,
    ) -> Result<SubmittedReview> {
        validate_submission(event, summary)?;
        require_forge("github", self.capabilities(), &[review_capability(event)])?;
        let gh_repo = parse_repo(repo)?;
        let token = self.token().await?;
        let mut payload = serde_json::Map::new();
        payload.insert(
            "event".to_owned(),
            json!(match event {
                ReviewEvent::Approve => "APPROVE",
                ReviewEvent::Comment => "COMMENT",
                ReviewEvent::RequestChanges => "REQUEST_CHANGES",
            }),
        );
        if let Some(body) = summary {
            payload.insert("body".to_owned(), json!(body));
        }
        let response: HttpResponse<SubmittedReviewWire> = self
            .post_json(
                &gh_repo.api_path(&format!("pulls/{number}/reviews")),
                &token,
                &Value::Object(payload),
            )
            .await?;
        self.invalidate_pr_cache(&gh_repo, number);
        Ok(SubmittedReview {
            id: response.body.id.to_string(),
            event,
            summary: summary.map(str::to_owned),
            submitted_at: response
                .body
                .submitted_at
                .as_deref()
                .and_then(parse_timestamp),
            via: ReviewTransport::Rest,
        })
    }

    /// Batch inline draft comments into one pending GraphQL review and submit it.
    ///
    /// An empty comment list uses the single REST review endpoint instead.
    pub async fn submit_batched_review(
        &self,
        repo: &Remote,
        number: u64,
        event: ReviewEvent,
        summary: Option<&str>,
        comments: &[DraftComment],
        existing_pending_review_id: Option<&str>,
    ) -> Result<SubmittedReview> {
        validate_submission(event, summary)?;
        for comment in comments {
            comment.validate()?;
        }
        if comments.is_empty() && existing_pending_review_id.is_none() {
            return self.submit_review(repo, number, event, summary).await;
        }
        let pending_id = match existing_pending_review_id {
            Some(id) => id.to_owned(),
            None => self.begin_pending_review(repo, number).await?,
        };
        for comment in comments {
            self.create_thread(repo, number, comment, Some(&pending_id))
                .await?;
        }
        self.submit_pending_review(repo, number, &pending_id, event, summary)
            .await
    }

    /// Submit a persisted [`DraftReview`] and remove it from `store` on success.
    ///
    /// On failure the draft (including its pending review ID) remains stored so the
    /// person can retry after a restart.
    pub async fn submit_draft(
        &self,
        store: &mut DraftStore,
        key: &DraftKey,
    ) -> Result<SubmittedReview> {
        let draft = store
            .get(key)
            .ok_or_else(|| CoreError::NotFound {
                kind: "GitHub review draft",
                id: key.to_string(),
            })?
            .clone();
        draft.validate()?;
        let remote = Remote {
            name: "origin".to_owned(),
            url: format!("https://github.com/{}.git", draft.repo),
            forge: Some(hallmark_core::ForgeKind::GitHub),
        };
        let submitted = self
            .submit_batched_review(
                &remote,
                draft.pr_number,
                draft.event,
                draft.summary.as_deref(),
                &draft.comments,
                draft.pending_review_id.as_deref(),
            )
            .await?;
        store.remove(key)?;
        Ok(submitted)
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::forge(ForgeCapabilities::github())
    }

    async fn token(&self) -> Result<SecretToken> {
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

    async fn graphql<T: DeserializeOwned>(
        &self,
        query: &str,
        variables: Value,
        token: &SecretToken,
    ) -> std::result::Result<T, GraphQlError> {
        if self.config.graphql_url.trim().is_empty() {
            return Err(GraphQlError::Unavailable(CoreError::Backend(
                "GitHub GraphQL endpoint is not configured".to_owned(),
            )));
        }
        let request = authenticated_request(
            reqwest::Method::POST,
            self.config.graphql_url.clone(),
            token,
            &self.account,
            CacheMode::Bypass,
        )
        .json(&json!({ "query": query, "variables": variables }))
        .map_err(|e| GraphQlError::Other(map_http_error(e)))?;
        let response: HttpResponse<GraphQlEnvelope<T>> =
            self.http.send(request).await.map_err(|error| match error {
                HttpError::Status { status, .. } if matches!(status, 404 | 405 | 501) => {
                    GraphQlError::Unavailable(map_http_error(HttpError::Status {
                        status,
                        body_excerpt: String::new(),
                    }))
                }
                other => GraphQlError::Other(map_http_error(other)),
            })?;
        if let Some(error) = response.body.errors.first() {
            let kind = error
                .r#type
                .as_deref()
                .unwrap_or("GRAPHQL_ERROR")
                .to_owned();
            let message = redact_secret(&error.message, token.expose());
            let core = CoreError::Backend(format!("GitHub GraphQL {kind}: {message}"));
            return Err(GraphQlError::Other(core));
        }
        response.body.data.ok_or_else(|| {
            GraphQlError::Other(CoreError::Backend(
                "GitHub GraphQL returned no data".to_owned(),
            ))
        })
    }

    async fn pr_node_id(
        &self,
        repo: &GitHubRepo,
        number: u64,
        token: &SecretToken,
    ) -> Result<String> {
        let query = r#"
            query PullRequestNode($owner: String!, $name: String!, $number: Int!) {
              repository(owner: $owner, name: $name) {
                pullRequest(number: $number) { id }
              }
            }"#;
        let response: PrNodeData = self
            .graphql(
                query,
                json!({
                    "owner": repo.owner,
                    "name": repo.name,
                    "number": number,
                }),
                token,
            )
            .await
            .map_err(|e| e.into_core())?;
        response
            .repository
            .and_then(|r| r.pull_request)
            .map(|pr| pr.id)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| CoreError::NotFound {
                kind: "GitHub pull request",
                id: format!("{}#{number}", repo.slug()),
            })
    }

    async fn add_thread_graphql(
        &self,
        token: &SecretToken,
        anchor: &LineAnchor,
        body: &str,
        pending_review_id: Option<&str>,
    ) -> std::result::Result<ReviewThread, GraphQlError> {
        let mutation = r#"
            mutation AddThread($input: AddPullRequestReviewThreadInput!) {
              addPullRequestReviewThread(input: $input) {
                thread {
                  id isResolved isOutdated path
                  comments(first: 100) {
                    nodes {
                      id body createdAt isOutdated line originalLine
                      startLine originalStartLine side startSide
                      author { login name email }
                    }
                  }
                }
              }
            }"#;
        let mut input = serde_json::Map::new();
        if let Some(review_id) = pending_review_id {
            input.insert("pullRequestReviewId".to_owned(), json!(review_id));
        }
        input.insert("path".to_owned(), json!(anchor.path));
        input.insert("line".to_owned(), json!(anchor.line));
        input.insert("side".to_owned(), json!(graphql_side(anchor.side)));
        if let Some(start) = anchor.start_line {
            input.insert("startLine".to_owned(), json!(start));
            input.insert("startSide".to_owned(), json!(graphql_side(anchor.side)));
        }
        input.insert("body".to_owned(), json!(body));
        let response: AddThreadData = self
            .graphql(mutation, json!({ "input": Value::Object(input) }), token)
            .await?;
        response
            .add_pull_request_review_thread
            .and_then(|payload| payload.thread)
            .map(parse_graphql_thread)
            .ok_or_else(|| {
                GraphQlError::Other(CoreError::Backend(
                    "GitHub did not return the created review thread".to_owned(),
                ))
            })
    }

    async fn add_thread_reply_graphql(
        &self,
        token: &SecretToken,
        thread_id: &str,
        body: &str,
        pending_review_id: Option<&str>,
    ) -> std::result::Result<Comment, GraphQlError> {
        let mutation = r#"
            mutation AddReply($input: AddPullRequestReviewThreadReplyInput!) {
              addPullRequestReviewThreadReply(input: $input) {
                comment {
                  id body createdAt isOutdated line originalLine
                  startLine originalStartLine side startSide
                  author { login name email }
                }
              }
            }"#;
        let mut input = serde_json::Map::new();
        input.insert("pullRequestReviewThreadId".to_owned(), json!(thread_id));
        if let Some(review_id) = pending_review_id {
            input.insert("pullRequestReviewId".to_owned(), json!(review_id));
        }
        input.insert("body".to_owned(), json!(body));
        let response: AddReplyData = self
            .graphql(mutation, json!({ "input": Value::Object(input) }), token)
            .await?;
        response
            .add_pull_request_review_thread_reply
            .and_then(|payload| payload.comment)
            .map(|node| parse_graphql_comment(&node, thread_id, None))
            .ok_or_else(|| {
                GraphQlError::Other(CoreError::Backend(
                    "GitHub did not return the created thread reply".to_owned(),
                ))
            })
    }

    async fn post_rest_comment(
        &self,
        repo: &GitHubRepo,
        number: u64,
        token: &SecretToken,
        comment: &DraftComment,
    ) -> Result<ReviewThread> {
        let anchor = &comment.anchor;
        let mut payload = serde_json::Map::new();
        payload.insert("body".to_owned(), json!(comment.markdown_body()));
        payload.insert("path".to_owned(), json!(anchor.path));
        payload.insert("line".to_owned(), json!(anchor.line));
        payload.insert("side".to_owned(), json!(graphql_side(anchor.side)));
        if let Some(start) = anchor.start_line {
            payload.insert("start_line".to_owned(), json!(start));
            payload.insert("start_side".to_owned(), json!(graphql_side(anchor.side)));
        }
        if let Some(thread_id) = &comment.thread_id
            && let Some(root) = thread_id
                .strip_prefix("comment:")
                .and_then(|s| s.parse::<u64>().ok())
        {
            payload.insert("in_reply_to_id".to_owned(), json!(root));
        }
        let response: HttpResponse<RestReviewCommentWire> = self
            .post_json(
                &repo.api_path(&format!("pulls/{number}/comments")),
                token,
                &Value::Object(payload),
            )
            .await?;
        let thread_id = format!("comment:{}", response.body.id.unwrap_or(0));
        Ok(ReviewThread {
            id: thread_id.clone(),
            path: anchor.path.clone(),
            side: anchor.side,
            line: Some(anchor.line),
            start_line: anchor.start_line,
            is_outdated: false,
            is_resolved: false,
            comments: vec![parse_rest_comment(&response.body, Some(thread_id))],
        })
    }

    /// Invalidate every cached GET that can represent this PR's review state.
    fn invalidate_pr_cache(&self, repo: &GitHubRepo, number: u64) {
        for path in [
            repo.api_path("pulls"),
            repo.api_path(&format!("pulls/{number}")),
            repo.api_path(&format!("pulls/{number}/files")),
            repo.api_path(&format!("pulls/{number}/comments")),
            repo.api_path(&format!("pulls/{number}/reviews")),
            repo.api_path(&format!("issues/{number}")),
            repo.api_path(&format!("issues/{number}/comments")),
            repo.api_path(&format!("issues/{number}/timeline")),
        ] {
            self.http.invalidate_cache_url(&self.config.api_url(&path));
        }
        self.http.invalidate_cache_url(&self.config.graphql_url);
    }
}

/// Errors from a GraphQL request, distinguishing an unavailable endpoint (where a REST
/// fallback exists) from a genuine API failure. Never contains credentials.
#[derive(Debug)]
pub enum GraphQlError {
    /// GraphQL endpoint is missing or returned 404/405/501.
    Unavailable(CoreError),
    /// An API, rate-limit or decoding error.
    Other(CoreError),
}

impl GraphQlError {
    pub fn into_core(self) -> CoreError {
        match self {
            Self::Unavailable(error) | Self::Other(error) => error,
        }
    }
}

impl From<CoreError> for GraphQlError {
    fn from(error: CoreError) -> Self {
        Self::Other(error)
    }
}

fn review_capability(event: ReviewEvent) -> ForgeCapability {
    match event {
        ReviewEvent::Approve => ForgeCapability::Approvals,
        ReviewEvent::RequestChanges => ForgeCapability::RequestChanges,
        ReviewEvent::Comment => ForgeCapability::PullRequests,
    }
}

fn validate_submission(event: ReviewEvent, summary: Option<&str>) -> Result<()> {
    if let Some(body) = summary
        && body.len() > 65_536
    {
        return Err(CoreError::Backend(
            "review summary exceeds GitHub's 65536 character limit".to_owned(),
        ));
    }
    if event == ReviewEvent::RequestChanges && summary.is_none_or(|body| body.trim().is_empty()) {
        return Err(CoreError::Backend(
            "GitHub requires a non-empty summary when requesting changes".to_owned(),
        ));
    }
    Ok(())
}

fn graphql_review_event(event: ReviewEvent) -> &'static str {
    match event {
        ReviewEvent::Approve => "APPROVE",
        ReviewEvent::Comment => "COMMENT",
        ReviewEvent::RequestChanges => "REQUEST_CHANGES",
    }
}

fn graphql_side(side: DiffSide) -> &'static str {
    match side {
        DiffSide::Old => "LEFT",
        DiffSide::New => "RIGHT",
    }
}

fn side_name(side: DiffSide) -> &'static str {
    match side {
        DiffSide::Old => "old",
        DiffSide::New => "new",
    }
}

fn parse_side(raw: Option<&str>) -> DiffSide {
    match raw.map(str::to_ascii_lowercase).as_deref() {
        Some("left" | "old") => DiffSide::Old,
        _ => DiffSide::New,
    }
}

fn redact_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_owned();
    }
    text.replace(secret, "<redacted>")
}

#[derive(Deserialize)]
struct GraphQlEnvelope<T> {
    data: Option<T>,
    #[serde(default)]
    errors: Vec<GraphQlErrorWire>,
}

#[derive(Deserialize, Default)]
struct GraphQlErrorWire {
    #[serde(default)]
    message: String,
    #[serde(default)]
    r#type: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PageInfoWire {
    #[serde(default)]
    has_next_page: bool,
    #[serde(default)]
    end_cursor: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReviewCommentNodeWire {
    #[serde(default)]
    id: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    is_outdated: Option<bool>,
    #[serde(default)]
    line: Option<u64>,
    #[serde(default)]
    original_line: Option<u64>,
    #[serde(default)]
    start_line: Option<u64>,
    #[serde(default)]
    original_start_line: Option<u64>,
    #[serde(default)]
    side: Option<String>,
    #[serde(default)]
    start_side: Option<String>,
    #[serde(default)]
    author: Option<UserWire>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReviewThreadNodeWire {
    #[serde(default)]
    id: String,
    #[serde(default)]
    is_resolved: bool,
    #[serde(default)]
    is_outdated: bool,
    #[serde(default)]
    path: String,
    #[serde(default)]
    comments: ReviewCommentsConnectionWire,
}

#[derive(Deserialize, Default)]
struct ReviewCommentsConnectionWire {
    #[serde(default)]
    nodes: Vec<ReviewCommentNodeWire>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReviewThreadsConnectionWire {
    #[serde(default)]
    page_info: PageInfoWire,
    #[serde(default)]
    nodes: Vec<ReviewThreadNodeWire>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReviewThreadsRepositoryWire {
    #[serde(default)]
    pull_request: Option<ReviewThreadsPrWire>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReviewThreadsPrWire {
    #[serde(default)]
    review_threads: Option<ReviewThreadsConnectionWire>,
}

#[derive(Deserialize, Default)]
struct ReviewThreadsData {
    #[serde(default)]
    repository: Option<ReviewThreadsRepositoryWire>,
}

#[derive(Deserialize, Default)]
struct PrNodeWire {
    #[serde(default)]
    id: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PrNodeRepositoryWire {
    #[serde(default)]
    pull_request: Option<PrNodeWire>,
}

#[derive(Deserialize, Default)]
struct PrNodeData {
    #[serde(default)]
    repository: Option<PrNodeRepositoryWire>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct AddThreadPayloadWire {
    #[serde(default)]
    thread: Option<ReviewThreadNodeWire>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct AddThreadData {
    #[serde(default)]
    add_pull_request_review_thread: Option<AddThreadPayloadWire>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct AddReplyPayloadWire {
    #[serde(default)]
    comment: Option<ReviewCommentNodeWire>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct AddReplyData {
    #[serde(default)]
    add_pull_request_review_thread_reply: Option<AddReplyPayloadWire>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ResolveThreadPayloadWire {
    #[serde(default)]
    thread: Option<ReviewThreadNodeWire>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ResolveThreadData {
    #[serde(default)]
    resolve_review_thread: Option<ResolveThreadPayloadWire>,
    #[serde(default)]
    unresolve_review_thread: Option<ResolveThreadPayloadWire>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReviewNodeWire {
    #[serde(default)]
    id: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct BeginReviewPayloadWire {
    #[serde(default)]
    pull_request_review: Option<ReviewNodeWire>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct BeginReviewData {
    #[serde(default)]
    add_pull_request_review: Option<BeginReviewPayloadWire>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SubmittedReviewNodeWire {
    #[serde(default)]
    id: String,
    #[serde(default)]
    submitted_at: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SubmitReviewPayloadWire {
    #[serde(default)]
    pull_request_review: Option<SubmittedReviewNodeWire>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SubmitReviewData {
    #[serde(default)]
    submit_pull_request_review: Option<SubmitReviewPayloadWire>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "snake_case")]
struct SubmittedReviewWire {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    submitted_at: Option<String>,
}

/// GitHub REST inline review comment, including `position` which signals outdated threads.
#[derive(Clone, Debug, Default, Deserialize)]
struct RestReviewCommentWire {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    user: Option<UserWire>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    line: Option<u64>,
    #[serde(default)]
    original_line: Option<u64>,
    #[serde(default)]
    start_line: Option<u64>,
    #[serde(default)]
    side: Option<String>,
    #[serde(default)]
    start_side: Option<String>,
    #[serde(default)]
    position: Option<i64>,
    #[serde(default)]
    original_position: Option<i64>,
    #[serde(default)]
    in_reply_to_id: Option<u64>,
}

fn parse_graphql_comment(
    node: &ReviewCommentNodeWire,
    thread_id: &str,
    path: Option<&str>,
) -> Comment {
    let body = node.body.clone();
    Comment {
        id: node.id.clone(),
        author: node
            .author
            .as_ref()
            .map(|user| hallmark_core::Author {
                name: user.login.clone(),
                email: user.email.clone().unwrap_or_default(),
            })
            .unwrap_or_default(),
        body: body.clone(),
        created_at: node
            .created_at
            .as_deref()
            .and_then(parse_timestamp)
            .unwrap_or(0),
        thread_id: Some(thread_id.to_owned()),
        path: path.map(str::to_owned),
        line: node.line.or(node.original_line),
        side: Some(parse_side(node.side.as_deref())),
        suggestion: super::suggestions::parse_suggestion_block(&body),
        resolved: None,
    }
}

fn parse_graphql_thread(node: ReviewThreadNodeWire) -> ReviewThread {
    let line = node
        .comments
        .nodes
        .iter()
        .find_map(|c| c.line.or(c.original_line));
    let start_line = node
        .comments
        .nodes
        .iter()
        .find_map(|c| c.start_line.or(c.original_start_line));
    let is_outdated = node.is_outdated
        || (!node.comments.nodes.is_empty()
            && node
                .comments
                .nodes
                .iter()
                .all(|c| c.is_outdated.unwrap_or(false)));
    let comments = node
        .comments
        .nodes
        .iter()
        .map(|comment| parse_graphql_comment(comment, &node.id, Some(&node.path)))
        .collect();
    ReviewThread {
        id: node.id,
        path: node.path,
        side: parse_side(
            node.comments
                .nodes
                .first()
                .and_then(|c| c.side.as_deref())
                .or_else(|| {
                    node.comments
                        .nodes
                        .first()
                        .and_then(|c| c.start_side.as_deref())
                }),
        ),
        line,
        start_line,
        is_outdated,
        is_resolved: node.is_resolved,
        comments,
    }
}

fn parse_rest_comment(raw: &RestReviewCommentWire, thread_id: Option<String>) -> Comment {
    let body = raw.body.clone().unwrap_or_default();
    Comment {
        id: raw.id.map(|id| id.to_string()).unwrap_or_default(),
        author: raw
            .user
            .as_ref()
            .map(super::rest::user_to_author)
            .unwrap_or_default(),
        body: body.clone(),
        created_at: raw
            .created_at
            .as_deref()
            .and_then(parse_timestamp)
            .unwrap_or(0),
        thread_id: thread_id.or_else(|| raw.in_reply_to_id.map(|id| format!("comment:{id}"))),
        path: raw.path.clone(),
        line: raw.line.or(raw.original_line),
        side: Some(parse_side(
            raw.side.as_deref().or(raw.start_side.as_deref()),
        )),
        suggestion: super::suggestions::parse_suggestion_block(&body),
        resolved: None,
    }
}

fn group_rest_threads(raw: &[RestReviewCommentWire]) -> Vec<ReviewThread> {
    let mut threads: Vec<ReviewThread> = Vec::new();
    let mut by_id: BTreeMap<u64, usize> = BTreeMap::new();
    for comment in raw {
        let Some(id) = comment.id else { continue };
        let thread_id = format!("comment:{id}");
        if let Some(parent) = comment.in_reply_to_id
            && let Some(&index) = by_id.get(&parent)
        {
            let thread_id = threads[index].id.clone();
            threads[index]
                .comments
                .push(parse_rest_comment(comment, Some(thread_id)));
            by_id.insert(id, index);
            continue;
        }
        let path = comment.path.clone().unwrap_or_default();
        let side = parse_side(comment.side.as_deref());
        let is_outdated = comment.position.is_none()
            && (comment.original_position.is_some() || comment.line.is_none());
        let index = threads.len();
        threads.push(ReviewThread {
            id: thread_id.clone(),
            path,
            side,
            line: comment.line.or(comment.original_line),
            start_line: comment.start_line,
            is_outdated,
            is_resolved: false,
            comments: vec![parse_rest_comment(comment, Some(thread_id))],
        });
        by_id.insert(id, index);
    }
    threads
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_core::{Diff, FileDiff, FileStatus, Hunk, LineKind};

    fn sample_diff() -> Diff {
        Diff {
            files: vec![FileDiff {
                path: "src/lib.rs".to_owned(),
                status: FileStatus::Modified,
                old_mode: None,
                new_mode: None,
                rename: None,
                binary: None,
                mode_change_only: false,
                hunks: vec![Hunk::from_parts(
                    1,
                    1,
                    Some("@@ -1,3 +1,4 @@".to_owned()),
                    &[
                        (LineKind::Context, "fn main() {"),
                        (LineKind::Added, "    let x = 1;"),
                        (LineKind::Context, "}"),
                    ],
                )],
            }],
            truncated: false,
        }
    }

    #[test]
    fn line_anchor_resolves_against_shared_diff() {
        let diff = sample_diff();
        let mut anchor = LineAnchor::new("src/lib.rs", DiffSide::New, 2);
        anchor.resolve_in_diff(&diff).unwrap();
        assert_eq!(anchor.hunk_index, 0);
        assert_eq!(anchor.line_index, 1);
        assert_eq!(anchor.key(), "src/lib.rs:new:0:2");

        let mut range = LineAnchor::range("src/lib.rs", DiffSide::New, 1, 2).unwrap();
        range.resolve_in_diff(&diff).unwrap();
        assert_eq!(range.line_index, 0);
        assert_eq!(range.key(), "src/lib.rs:new:0:2:1");
        assert!(range.is_range());
    }

    #[test]
    fn line_anchor_rejects_invalid_ranges_and_missing_lines() {
        assert!(LineAnchor::range("a.rs", DiffSide::New, 5, 2).is_err());
        let diff = sample_diff();
        let mut anchor = LineAnchor::new("src/lib.rs", DiffSide::Old, 3);
        assert!(anchor.resolve_in_diff(&diff).is_err());
        let mut missing = LineAnchor::new("src/lib.rs", DiffSide::New, 99);
        assert!(missing.resolve_in_diff(&diff).is_err());
    }

    #[test]
    fn draft_comment_and_review_validation() {
        let anchor = LineAnchor::new("src/lib.rs", DiffSide::New, 2);
        let comment = DraftComment::new(anchor, "nit", Some("let x = 2;".to_owned()));
        assert!(
            comment
                .markdown_body()
                .contains("```suggestion\nlet x = 2;\n```")
        );
        let mut draft = DraftReview::new("acme/widget", 7, ReviewEvent::Comment, None, Some("abc"));
        draft.comments.push(comment.clone());
        draft.validate().unwrap();
        assert!(!draft.is_stale_after_push("abc"));
        assert!(draft.is_stale_after_push("def"));
        assert!(!draft.is_stale_after_push(""));

        let mut invalid = draft.clone();
        invalid.event = ReviewEvent::RequestChanges;
        assert!(invalid.validate().is_err());
        invalid.summary = Some("please fix".to_owned());
        invalid.validate().unwrap();

        let mut dup = draft;
        dup.comments.push(comment);
        assert!(dup.validate().is_err());
    }

    #[test]
    fn draft_store_persists_across_restarts() {
        let dir = std::env::temp_dir().join(format!("hallmark-drafts-{}", std::process::id()));
        let path = dir.join("review-drafts.json");
        let _ = fs::remove_file(&path);
        let anchor = LineAnchor::range("src/lib.rs", DiffSide::New, 1, 2).unwrap();
        let draft = DraftReview {
            comments: vec![DraftComment::new(anchor, "range comment", None)],
            pending_review_id: Some("PRR_pending1".to_owned()),
            ..DraftReview::new(
                "acme/widget",
                7,
                ReviewEvent::Approve,
                Some("looks good".to_owned()),
                Some("head7"),
            )
        };
        {
            let mut store = DraftStore::open(&path).unwrap();
            store.upsert(draft.clone()).unwrap();
            assert_eq!(store.list().len(), 1);
        }
        let reopened = DraftStore::open(&path).unwrap();
        assert_eq!(reopened.get(&draft.key()), Some(&draft));
        let serialized = serde_json::to_string(reopened.list()[0]).unwrap();
        assert!(!serialized.contains("ghu_"));
        let mut reopened = reopened;
        assert!(reopened.remove(&draft.key()).unwrap().is_some());
        assert!(DraftStore::open(&path).unwrap().list().is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rest_thread_grouping_detects_outdated_and_replies() {
        let raw: Vec<RestReviewCommentWire> = serde_json::from_value(json!([
            {
                "id": 10,
                "body": "root",
                "path": "src/lib.rs",
                "line": 4,
                "side": "RIGHT",
                "position": 3,
                "created_at": "2026-12-22T08:00:00Z"
            },
            {
                "id": 11,
                "body": "reply",
                "in_reply_to_id": 10,
                "path": "src/lib.rs",
                "line": 4,
                "side": "RIGHT",
                "position": 3,
                "created_at": "2026-12-22T08:01:00Z"
            },
            {
                "id": 12,
                "body": "stale",
                "path": "src/lib.rs",
                "original_line": 8,
                "original_position": 7,
                "position": null,
                "side": "RIGHT",
                "created_at": "2026-12-22T08:02:00Z"
            }
        ]))
        .unwrap();
        let threads = group_rest_threads(&raw);
        assert_eq!(threads.len(), 2);
        assert_eq!(threads[0].id, "comment:10");
        assert_eq!(threads[0].comments.len(), 2);
        assert!(!threads[0].is_outdated);
        assert_eq!(threads[1].id, "comment:12");
        assert!(threads[1].is_outdated);
        assert_eq!(threads[1].line, Some(8));
    }
}

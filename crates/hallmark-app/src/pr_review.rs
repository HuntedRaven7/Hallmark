//! PR review session tab: isolated worktree checkout, review, CI and since-last-review (#130).
//!
//! A `PullRequest` session tab is backed by a dedicated Git worktree created through
//! [`PrCheckoutManager`], so the primary working tree is never switched, staged or dirtied.
//! This module composes the existing `hallmark-forge` GitHub clients (PR detail/timeline,
//! `ChecksClient`, `GitHubReviewClient`, since-last-review), `hallmark-git::pr_checkout` and
//! `hallmark-app`'s tab/session/diff infrastructure without reimplementing any of them.
//!
//! All state is token-free and serde-safe. Every mutation is gated by an explicit confirmation
//! dialog, the session's capability profile and the selected forge account. No I/O happens in
//! `view`: actions are dispatched off the UI frame loop (or synchronously in headless E2E mode).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use hallmark_core::{
    CapabilitySet, ForgeCapabilities, ForgeKind, ForgeProvider, NewComment, Remote, RepoId,
    ReviewEvent, ReviewState, VcsCapabilities,
};
use hallmark_forge::accounts::{AccountId, AccountStore};
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use hallmark_forge::github::checks::{ChecksClient, LogOptions};
use hallmark_forge::github::review::{GitHubReviewClient, ReviewThread};
use hallmark_forge::github::since_last_review::review_range_from_detail;
use hallmark_forge::github::{
    GitHubConfig, GitHubProvider, PrDetail, TimelineEvent, TimelineEventKind,
};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};
use hallmark_git::PrCheckoutManager;
use hallmark_git::pr_checkout::{PrCheckout, PrCheckoutSpec, PrHeadSource};
use rune::tok::{space, type_};
use rune::{
    Chord, ChordKey, ChordMod, Cx, El, GrowthSpec, ScrollSpec, Tx, col, el, row, text, text_input,
};

use crate::State;
use crate::command::Command;
use crate::session::{Session, SessionAction, SessionId, SessionKind, SessionLane, unix_now};
use crate::shell::ViewId;
use crate::theme::{self, PaintTokens};

/// Maximum number of timeline, file, check, thread and log rows rendered per section.
///
/// Keeps Rune's element tree bounded so headless captures never hit layout or keep-scan limits.
pub const MAX_VISIBLE_ROWS: usize = 24;

/// Capability profile required for a full PR review tab.
#[must_use]
pub fn pr_capabilities() -> CapabilitySet {
    CapabilitySet {
        vcs: VcsCapabilities::git(),
        forge: ForgeCapabilities::github(),
    }
}

/// One signed-in forge account offered in the PR review account selector.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrAccount {
    /// Canonical token-free account id (`github/github.com/alice`).
    pub id: String,
    /// Login shown in the UI.
    pub login: String,
}

/// Explicit approval token for a forge or worktree mutation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrMutationApproval {
    #[default]
    Refused,
    Confirmed,
}

impl PrMutationApproval {
    #[must_use]
    pub fn is_confirmed(self) -> bool {
        matches!(self, Self::Confirmed)
    }
}

/// Section visible inside the PR review pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrSection {
    #[default]
    Detail,
    Files,
    Ci,
    Threads,
    Since,
    Compare,
}

impl PrSection {
    pub const fn all() -> &'static [Self] {
        &[
            Self::Detail,
            Self::Files,
            Self::Ci,
            Self::Threads,
            Self::Since,
            Self::Compare,
        ]
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Detail => "Detail",
            Self::Files => "Files",
            Self::Ci => "CI",
            Self::Threads => "Threads",
            Self::Since => "Since review",
            Self::Compare => "Compare",
        }
    }

    pub const fn key_suffix(self) -> &'static str {
        match self {
            Self::Detail => "detail",
            Self::Files => "files",
            Self::Ci => "ci",
            Self::Threads => "threads",
            Self::Since => "since",
            Self::Compare => "compare",
        }
    }
}

/// Token-free snapshot of the isolated checkout attached to a PR review tab.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrCheckoutInfo {
    pub branch: String,
    pub worktree_path: String,
    pub fetched_ref: String,
    pub editable: bool,
    pub tracking: String,
    pub added_remote: Option<String>,
}

impl From<&PrCheckout> for PrCheckoutInfo {
    fn from(checkout: &PrCheckout) -> Self {
        let tracking = match &checkout.tracking {
            hallmark_git::pr_checkout::PrCheckoutTracking::LocalOnly => "local only".to_owned(),
            hallmark_git::pr_checkout::PrCheckoutTracking::Upstream { remote, branch } => {
                format!("{remote}/{branch}")
            }
        };
        Self {
            branch: checkout.branch.clone(),
            worktree_path: checkout.worktree.path.clone(),
            fetched_ref: checkout.fetched_ref.0.clone(),
            editable: checkout.editable,
            tracking,
            added_remote: checkout.added_remote.clone(),
        }
    }
}

/// One normalized timeline entry ready for rendering.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrTimelineRow {
    pub id: String,
    pub summary: String,
    pub is_anchor: bool,
}

/// One changed file in the PR.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrFileRow {
    pub path: String,
    pub status: String,
    pub additions: u64,
    pub deletions: u64,
    pub patch: Option<String>,
}

/// One CI check run plus optional loaded log text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrCheckRow {
    pub id: String,
    pub name: String,
    pub status: String,
    pub required: bool,
    pub duration_secs: Option<i64>,
    pub logs: Option<String>,
}

/// One inline review thread and its comments.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrThreadRow {
    pub id: String,
    pub path: String,
    pub line: Option<u64>,
    pub resolved: bool,
    pub outdated: bool,
    pub comments: Vec<PrCommentRow>,
}

/// One comment inside a review thread, with any `suggestion` block rendered separately.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrCommentRow {
    pub id: String,
    pub author: String,
    pub body: String,
    pub suggestion: Option<String>,
}

/// "What changed since my last review" summary for the selected account.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrSinceReview {
    pub reviewer: String,
    pub from: String,
    pub to: String,
    pub changed: bool,
    pub force_pushes: usize,
    pub event_count: usize,
    pub summaries: Vec<String>,
}

/// All normalized review data for one `PullRequest` session. Never contains tokens.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrReviewTab {
    pub number: u64,
    pub repo_slug: String,
    pub remote_url: String,
    pub title: String,
    pub body: String,
    pub author: String,
    pub state: ReviewState,
    pub source_branch: String,
    pub target_branch: String,
    pub head_sha: String,
    pub base_sha: String,
    /// Fork owner/repo slug, when the PR head comes from another repository.
    pub fork_repo: Option<String>,
    /// Optional explicit fork URL (used by local fixtures and enterprise setups).
    pub fork_url: Option<String>,
    /// Whether the selected account has maintainer edit permission on the PR head.
    pub editable: bool,
    pub account_id: String,
    /// Canonical account id that owns the loaded data; mutations must use this account.
    pub loaded_by: String,
    pub is_fork: bool,
    pub timeline: Vec<PrTimelineRow>,
    pub files: Vec<PrFileRow>,
    pub checks: Vec<PrCheckRow>,
    pub threads: Vec<PrThreadRow>,
    pub since: Option<PrSinceReview>,
    pub checkout: Option<PrCheckoutInfo>,
    pub my_review: Option<ReviewState>,
    pub loaded: bool,
}

impl PrReviewTab {
    /// Builds a [`PrCheckoutSpec`] for this PR, handling fork and maintainer-edit cases.
    ///
    /// The worktree is always a sibling of the main repository root; `PrCheckoutManager`
    /// independently verifies that it never overlaps or modifies the main working tree.
    #[must_use]
    pub fn checkout_spec(&self, main_root: &Path) -> PrCheckoutSpec {
        let repo_name = main_root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "hallmark".to_owned());
        let parent = main_root.parent().unwrap_or(main_root);
        let target = parent.join(format!("{repo_name}-pr-{}", self.number));
        let mut spec = PrCheckoutSpec::new(self.number, target).editable(self.editable);
        let base_slug = if self.repo_slug.is_empty() {
            None
        } else {
            Some(self.repo_slug.as_str())
        };
        let fork_slug = self.fork_repo.as_deref().filter(|slug| {
            !slug.is_empty() && base_slug.is_none_or(|base| !slug.eq_ignore_ascii_case(base))
        });
        if let Some(fork) = fork_slug {
            let fork_url = self
                .fork_url
                .clone()
                .or_else(|| derive_fork_url(&self.remote_url, fork))
                .unwrap_or_else(|| format!("https://github.com/{fork}.git"));
            spec = spec.head(PrHeadSource::fork(fork_url, self.source_branch.clone()));
        } else if !self.source_branch.is_empty() && (self.editable || self.fork_url.is_some()) {
            spec = spec.head(PrHeadSource::remote_branch(self.source_branch.clone()));
        } else {
            spec = spec.head(PrHeadSource::pull_ref(self.number));
        }
        spec
    }
}

/// Derives a fork clone URL by substituting the fork owner into the base remote URL.
fn derive_fork_url(remote_url: &str, fork_slug: &str) -> Option<String> {
    if remote_url.is_empty() || remote_url.starts_with('/') || remote_url.starts_with("file:") {
        return None;
    }
    let fork_owner = fork_slug.split('/').next()?;
    if let Some(rest) = remote_url.strip_prefix("https://") {
        let (host, path) = rest.split_once('/')?;
        let repo = path.trim_end_matches(".git").split('/').next_back()?;
        return Some(format!("https://{host}/{fork_owner}/{repo}.git"));
    }
    if let Some(rest) = remote_url.strip_prefix("git@") {
        let (host, path) = rest.split_once(':')?;
        let repo = path.trim_end_matches(".git").rsplit('/').next()?;
        return Some(format!("git@{host}:{fork_owner}/{repo}.git"));
    }
    None
}

/// Pending mutation awaiting explicit user approval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPrMutation {
    pub session_id: SessionId,
    pub account_id: String,
    pub action: PrMutationKind,
    pub description: String,
    pub command_id: String,
}

/// What the approval dialog is about to execute.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrMutationKind {
    Checkout,
    Cleanup,
    Comment {
        body: String,
        path: Option<String>,
        line: Option<u64>,
        suggestion: Option<String>,
    },
    Review {
        event: ReviewEvent,
        body: Option<String>,
    },
    ResolveThread {
        thread_id: String,
    },
    ApplySuggestion {
        thread_id: String,
        path: String,
        suggestion: String,
    },
}

/// Explicit worktree cleanup prompt shown when closing a PR review tab.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrClosePrompt {
    pub session_id: SessionId,
    pub title: String,
    pub worktree_path: String,
}

/// Serde-safe UI state for all PR review tabs. No tokens are ever stored here.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrReviewState {
    /// Normalized PR data per session id.
    pub tabs: BTreeMap<SessionId, PrReviewTab>,
    /// Available signed-in accounts for multi-account review.
    pub accounts: Vec<PrAccount>,
    /// Account currently selected for PR review actions.
    pub active_account: Option<String>,
    /// Active section in the PR review pane.
    pub section: PrSection,
    /// Index of the selected changed file.
    pub selected_file: usize,
    /// Id of the selected CI check whose logs are displayed.
    pub selected_check: Option<String>,
    /// Id of the selected review thread.
    pub selected_thread: Option<String>,
    /// Session id of the local lane selected for side-by-side comparison.
    pub compare_lane: Option<SessionId>,
    /// Mutation currently awaiting explicit approval.
    pub pending_mutation: Option<PendingPrMutation>,
    /// Close-tab worktree cleanup prompt.
    pub close_prompt: Option<PrClosePrompt>,
    /// Recent plain-language review activity, rendered in the side panel.
    pub activity: Vec<String>,
    /// Last error or explanatory status.
    pub last_error: Option<String>,
}

impl PrReviewState {
    /// Whether an approval or close-cleanup dialog is open.
    #[must_use]
    pub fn has_overlay(&self) -> bool {
        self.pending_mutation.is_some() || self.close_prompt.is_some()
    }

    /// Clears transient confirmation dialogs.
    pub fn cancel_overlays(&mut self) {
        self.pending_mutation = None;
        self.close_prompt = None;
    }
}

/// Appends a bounded plain-language activity entry to the active PR review tab.
pub fn push_activity(s: &mut State, message: impl Into<String>) {
    let activity = &mut s.pr_review.activity;
    activity.push(message.into());
    if activity.len() > 8 {
        activity.remove(0);
    }
}

/// Async actions dispatched by PR review handlers.
#[derive(Clone, Debug)]
pub enum PrReviewAction {
    /// Load normalized PR detail, timeline, files, CI, threads and since-last-review.
    Load {
        session_id: SessionId,
        repo_slug: String,
        remote_url: String,
        number: u64,
        account: String,
        api_base: Option<String>,
        env_token: Option<String>,
    },
    /// Load CI logs for one check run.
    LoadLogs {
        session_id: SessionId,
        repo_slug: String,
        remote_url: String,
        check_id: String,
        account: String,
        api_base: Option<String>,
        env_token: Option<String>,
    },
    /// Post an inline or top-level comment (including suggestion blocks).
    PostComment {
        session_id: SessionId,
        repo_slug: String,
        remote_url: String,
        number: u64,
        account: String,
        comment: NewComment,
        api_base: Option<String>,
        env_token: Option<String>,
        approval: PrMutationApproval,
    },
    /// Submit an approve / request-changes review decision.
    SubmitReview {
        session_id: SessionId,
        repo_slug: String,
        remote_url: String,
        number: u64,
        account: String,
        event: ReviewEvent,
        body: Option<String>,
        api_base: Option<String>,
        env_token: Option<String>,
        approval: PrMutationApproval,
    },
    /// Resolve or unresolve an inline review thread.
    ResolveThread {
        session_id: SessionId,
        repo_slug: String,
        remote_url: String,
        number: u64,
        account: String,
        thread_id: String,
        resolved: bool,
        api_base: Option<String>,
        env_token: Option<String>,
        approval: PrMutationApproval,
    },
    /// Create an isolated PR review worktree without touching the main working tree.
    Checkout {
        session_id: SessionId,
        repo_id: RepoId,
        main_root: PathBuf,
        spec: PrCheckoutSpec,
        approval: PrMutationApproval,
    },
    /// Remove a PR review worktree and its local branch after explicit confirmation.
    Cleanup {
        session_id: SessionId,
        repo_id: RepoId,
        main_root: PathBuf,
        worktree_path: String,
        approval: PrMutationApproval,
    },
}

/// Results delivered by off-thread PR review tasks.
#[derive(Clone, Debug)]
pub enum PrReviewEvent {
    Loaded {
        session_id: SessionId,
        tab: Box<PrReviewTab>,
    },
    Logs {
        session_id: SessionId,
        check_id: String,
        logs: String,
    },
    CommentPosted {
        session_id: SessionId,
        comment: hallmark_core::Comment,
    },
    ReviewSubmitted {
        session_id: SessionId,
        event: ReviewEvent,
    },
    ThreadResolved {
        session_id: SessionId,
        thread_id: String,
        resolved: bool,
    },
    CheckoutReady {
        session_id: SessionId,
        checkout: PrCheckoutInfo,
    },
    CleanedUp {
        session_id: SessionId,
    },
    Error {
        session_id: Option<SessionId>,
        message: String,
    },
}

/// One-shot GitHub client bundle scoped to a single signed-in account.
struct GithubClients {
    remote: Remote,
    provider: GitHubProvider,
    checks: ChecksClient,
    reviews: GitHubReviewClient,
}

fn fast_http(mock: bool) -> ForgeHttpClient {
    let retry = if mock {
        RetryPolicy {
            max_retries: 0,
            ..RetryPolicy::default()
        }
    } else {
        RetryPolicy::default()
    };
    ForgeHttpClient::new(HttpConfig {
        retry,
        timeout: std::time::Duration::from_secs(8),
        ..HttpConfig::default()
    })
    .expect("forge HTTP client")
}

fn github_clients(
    repo_slug: &str,
    remote_url: &str,
    account: &str,
    api_base: Option<&str>,
    env_token: Option<&str>,
) -> std::result::Result<GithubClients, String> {
    let account_id = AccountId::parse(account).map_err(|err| err.to_string())?;
    let (config, credentials) = if let Some(base) = api_base {
        let store = Arc::new(MemoryCredentialStore::new());
        let credentials = Arc::new(ForgeCredentials::new(
            store,
            Arc::new(NoopCredentialObserver),
        ));
        if let Some(token) = env_token {
            credentials
                .set_token(account, SecretToken::new(token))
                .map_err(|err| err.to_string())?;
        }
        (GitHubConfig::default().with_api_base(base), credentials)
    } else {
        (
            GitHubConfig::for_host(account_id.host()),
            Arc::new(ForgeCredentials::system()),
        )
    };
    let http = fast_http(api_base.is_some());
    let remote = Remote {
        name: "origin".to_owned(),
        url: if remote_url.is_empty() {
            format!("https://github.com/{repo_slug}.git")
        } else {
            remote_url.to_owned()
        },
        forge: Some(ForgeKind::GitHub),
    };
    Ok(GithubClients {
        provider: GitHubProvider::new(
            config.clone(),
            http.clone(),
            Arc::clone(&credentials),
            account_id.clone(),
        ),
        checks: ChecksClient::new(
            config.clone(),
            http.clone(),
            Arc::clone(&credentials),
            account_id.clone(),
        ),
        reviews: GitHubReviewClient::new(config, http, credentials, account_id),
        remote,
    })
}

/// Converts a normalized [`TimelineEvent`] into a single-line UI summary.
#[must_use]
pub fn timeline_summary(event: &TimelineEvent) -> String {
    let short = |sha: &hallmark_core::CommitId| -> String { sha.0.chars().take(7).collect() };
    match &event.kind {
        TimelineEventKind::Commit { sha, message } => {
            format!(
                "commit {} {}",
                short(sha),
                message.lines().next().unwrap_or("")
            )
        }
        TimelineEventKind::Review { state, body } => {
            format!("review {state:?} {}", body.lines().next().unwrap_or(""))
        }
        TimelineEventKind::Comment { comment } => {
            format!(
                "{}: {}",
                comment.author.name,
                comment.body.lines().next().unwrap_or("")
            )
        }
        TimelineEventKind::Check { check } => {
            format!("check {} {:?}", check.name, check.status)
        }
        TimelineEventKind::LabelChanged { added, removed } => {
            format!("labels +{} -{}", added.join(","), removed.join(","))
        }
        TimelineEventKind::AssigneeChanged { added, removed } => {
            format!("assignees +{} -{}", added.join(","), removed.join(","))
        }
        TimelineEventKind::ReviewRequested { reviewer } => format!("review requested: {reviewer}"),
        TimelineEventKind::ReviewRequestRemoved { reviewer } => {
            format!("review request removed: {reviewer}")
        }
        TimelineEventKind::ForcePush { from, to } => {
            format!("force-push {}..{}", short(from), short(to))
        }
        TimelineEventKind::Push { from, to } => format!("push {}..{}", short(from), short(to)),
        TimelineEventKind::Merged { .. } => "merged".to_owned(),
        TimelineEventKind::Closed => "closed".to_owned(),
        TimelineEventKind::Reopened => "reopened".to_owned(),
        TimelineEventKind::DraftChanged { draft } => {
            format!("draft {}", if *draft { "on" } else { "off" })
        }
    }
}

fn from_pr_detail(
    detail: &PrDetail,
    threads: Vec<ReviewThread>,
    repo_slug: &str,
    remote_url: String,
    account: &str,
    reviewer: &str,
) -> PrReviewTab {
    let pr = &detail.pr;
    let fork_repo = pr.source_repo.as_deref().map(str::to_owned);
    let is_fork = fork_repo
        .as_deref()
        .is_some_and(|fork| !repo_slug.is_empty() && !fork.eq_ignore_ascii_case(repo_slug));
    let since = review_range_from_detail(
        detail,
        repo_slug,
        pr.number,
        reviewer,
        &hallmark_forge::github::since_last_review::ReviewAnchorStore::in_memory(),
    );
    PrReviewTab {
        number: pr.number,
        repo_slug: repo_slug.to_owned(),
        remote_url,
        title: pr.title.clone(),
        body: pr.body.clone(),
        author: pr.author.name.clone(),
        state: pr.state,
        source_branch: pr.source_branch.clone(),
        target_branch: pr.target_branch.clone(),
        head_sha: pr.head_commit.0.clone(),
        base_sha: pr.base_commit.0.clone(),
        fork_repo: if is_fork { fork_repo } else { None },
        fork_url: None,
        editable: false,
        account_id: account.to_owned(),
        loaded_by: account.to_owned(),
        is_fork,
        timeline: detail
            .timeline
            .iter()
            .map(|event| PrTimelineRow {
                id: event.id.clone(),
                summary: timeline_summary(event),
                is_anchor: event.is_anchor,
            })
            .collect(),
        files: detail
            .changed_files
            .iter()
            .map(|file| PrFileRow {
                path: file.path.clone(),
                status: format!("{:?}", file.status),
                additions: file.additions,
                deletions: file.deletions,
                patch: file.patch.clone(),
            })
            .collect(),
        checks: {
            let mut runs = pr.checks.clone();
            // Actions check runs (numeric ids) support log fetching; status contexts follow.
            runs.sort_by_key(|check| !check.id.bytes().all(|b| b.is_ascii_digit()));
            runs.iter()
                .enumerate()
                .map(|(i, check)| PrCheckRow {
                    id: if check.id.is_empty() {
                        format!("check-{i}")
                    } else {
                        check.id.clone()
                    },
                    name: check.name.clone(),
                    status: format!("{:?}", check.status),
                    required: false,
                    duration_secs: match (check.started_at, check.completed_at) {
                        (Some(start), Some(end)) => Some((end - start).max(0)),
                        _ => None,
                    },
                    logs: None,
                })
                .collect()
        },
        threads: threads.iter().map(thread_row).collect(),
        since: Some(PrSinceReview {
            reviewer: since.reviewer.clone(),
            from: since.from.0.clone(),
            to: since.to.0.clone(),
            changed: since.changed,
            force_pushes: since.force_pushes,
            event_count: since.events.len(),
            summaries: since.events.iter().map(timeline_summary).collect(),
        }),
        checkout: None,
        my_review: None,
        loaded: true,
    }
}

fn thread_row(thread: &ReviewThread) -> PrThreadRow {
    PrThreadRow {
        id: thread.id.clone(),
        path: thread.path.clone(),
        line: thread.line,
        resolved: thread.is_resolved,
        outdated: thread.is_outdated,
        comments: thread
            .comments
            .iter()
            .map(|comment| PrCommentRow {
                id: comment.id.clone(),
                author: comment.author.name.clone(),
                body: comment.body.clone(),
                suggestion: comment.suggestion.clone().or_else(|| {
                    hallmark_forge::github::suggestions::parse_suggestion_block(&comment.body)
                }),
            })
            .collect(),
    }
}

/// Executes one PR review action. Called on a Rune task thread, or synchronously in headless E2E.
pub async fn perform(action: PrReviewAction) -> PrReviewEvent {
    match action {
        PrReviewAction::Load {
            session_id,
            repo_slug,
            remote_url,
            number,
            account,
            api_base,
            env_token,
        } => {
            let clients = match github_clients(
                &repo_slug,
                &remote_url,
                &account,
                api_base.as_deref(),
                env_token.as_deref(),
            ) {
                Ok(clients) => clients,
                Err(err) => {
                    return PrReviewEvent::Error {
                        session_id: Some(session_id),
                        message: err,
                    };
                }
            };
            let detail = match clients.provider.pr_detail(&clients.remote, number).await {
                Ok(detail) => detail,
                Err(err) => {
                    return PrReviewEvent::Error {
                        session_id: Some(session_id),
                        message: err.to_string(),
                    };
                }
            };
            let reviewer = AccountId::parse(&account)
                .ok()
                .and_then(|id| id.login().map(str::to_owned))
                .unwrap_or_else(|| account.clone());
            let mut tab = from_pr_detail(
                &detail,
                Vec::new(),
                &repo_slug,
                remote_url,
                &account,
                &reviewer,
            );
            // Review threads use GraphQL with REST fallback; PR detail always includes checks.
            match clients
                .reviews
                .review_threads(&clients.remote, number)
                .await
            {
                Ok(threads) => tab.threads = threads.iter().map(thread_row).collect(),
                Err(err) => {
                    // The REST comments embedded in `pr_detail` still provide inline context.
                    tab.checks.push(PrCheckRow {
                        id: "review-threads".to_owned(),
                        name: "Review threads".to_owned(),
                        status: format!("Unavailable: {err}"),
                        required: false,
                        duration_secs: None,
                        logs: None,
                    });
                }
            }
            PrReviewEvent::Loaded {
                session_id,
                tab: Box::new(tab),
            }
        }
        PrReviewAction::LoadLogs {
            session_id,
            repo_slug,
            remote_url,
            check_id,
            account,
            api_base,
            env_token,
        } => {
            let clients = match github_clients(
                &repo_slug,
                &remote_url,
                &account,
                api_base.as_deref(),
                env_token.as_deref(),
            ) {
                Ok(clients) => clients,
                Err(err) => {
                    return PrReviewEvent::Error {
                        session_id: Some(session_id),
                        message: err,
                    };
                }
            };
            match clients
                .checks
                .ci_logs(&clients.remote, &check_id, LogOptions::default())
                .await
            {
                Ok(view) => {
                    let logs = view
                        .lines
                        .iter()
                        .map(|line| line.plain_text())
                        .collect::<Vec<_>>()
                        .join("\n");
                    PrReviewEvent::Logs {
                        session_id,
                        check_id,
                        logs,
                    }
                }
                Err(err) => PrReviewEvent::Error {
                    session_id: Some(session_id),
                    message: format!("Check log {check_id}: {err}"),
                },
            }
        }
        PrReviewAction::PostComment {
            session_id,
            repo_slug,
            remote_url,
            number,
            account,
            comment,
            api_base,
            env_token,
            approval,
        } => {
            if !approval.is_confirmed() {
                return PrReviewEvent::Error {
                    session_id: Some(session_id),
                    message: "Comment blocked: explicit approval required".to_owned(),
                };
            }
            let clients = match github_clients(
                &repo_slug,
                &remote_url,
                &account,
                api_base.as_deref(),
                env_token.as_deref(),
            ) {
                Ok(clients) => clients,
                Err(err) => {
                    return PrReviewEvent::Error {
                        session_id: Some(session_id),
                        message: err,
                    };
                }
            };
            match clients
                .provider
                .post_comment(&clients.remote, number, &comment)
                .await
            {
                Ok(posted) => PrReviewEvent::CommentPosted {
                    session_id,
                    comment: posted,
                },
                Err(err) => PrReviewEvent::Error {
                    session_id: Some(session_id),
                    message: err.to_string(),
                },
            }
        }
        PrReviewAction::SubmitReview {
            session_id,
            repo_slug,
            remote_url,
            number,
            account,
            event,
            body,
            api_base,
            env_token,
            approval,
        } => {
            if !approval.is_confirmed() {
                return PrReviewEvent::Error {
                    session_id: Some(session_id),
                    message: "Review decision blocked: explicit approval required".to_owned(),
                };
            }
            let clients = match github_clients(
                &repo_slug,
                &remote_url,
                &account,
                api_base.as_deref(),
                env_token.as_deref(),
            ) {
                Ok(clients) => clients,
                Err(err) => {
                    return PrReviewEvent::Error {
                        session_id: Some(session_id),
                        message: err,
                    };
                }
            };
            match clients
                .provider
                .submit_review(&clients.remote, number, event, body.as_deref())
                .await
            {
                Ok(()) => PrReviewEvent::ReviewSubmitted { session_id, event },
                Err(err) => PrReviewEvent::Error {
                    session_id: Some(session_id),
                    message: err.to_string(),
                },
            }
        }
        PrReviewAction::ResolveThread {
            session_id,
            repo_slug,
            remote_url,
            number,
            account,
            thread_id,
            resolved,
            api_base,
            env_token,
            approval,
        } => {
            if !approval.is_confirmed() {
                return PrReviewEvent::Error {
                    session_id: Some(session_id),
                    message: "Resolve thread blocked: explicit approval required".to_owned(),
                };
            }
            let clients = match github_clients(
                &repo_slug,
                &remote_url,
                &account,
                api_base.as_deref(),
                env_token.as_deref(),
            ) {
                Ok(clients) => clients,
                Err(err) => {
                    return PrReviewEvent::Error {
                        session_id: Some(session_id),
                        message: err,
                    };
                }
            };
            match clients
                .reviews
                .resolve_thread(&clients.remote, number, &thread_id, resolved)
                .await
            {
                Ok(_) => PrReviewEvent::ThreadResolved {
                    session_id,
                    thread_id,
                    resolved,
                },
                Err(err) => PrReviewEvent::Error {
                    session_id: Some(session_id),
                    message: err.to_string(),
                },
            }
        }
        PrReviewAction::Checkout {
            session_id,
            repo_id,
            main_root,
            spec,
            approval,
        } => {
            if !approval.is_confirmed() {
                return PrReviewEvent::Error {
                    session_id: Some(session_id),
                    message: "PR checkout blocked: explicit approval required".to_owned(),
                };
            }
            let manager =
                PrCheckoutManager::new(Arc::new(hallmark_git::process::ProcessPool::default()));
            match manager.checkout(&main_root, &spec).await {
                Ok(checkout) => {
                    let _ = repo_id;
                    PrReviewEvent::CheckoutReady {
                        session_id,
                        checkout: PrCheckoutInfo::from(&checkout),
                    }
                }
                Err(err) => PrReviewEvent::Error {
                    session_id: Some(session_id),
                    message: err.to_string(),
                },
            }
        }
        PrReviewAction::Cleanup {
            session_id,
            repo_id,
            main_root,
            worktree_path,
            approval,
        } => {
            if !approval.is_confirmed() {
                return PrReviewEvent::Error {
                    session_id: Some(session_id),
                    message: "Worktree cleanup blocked: explicit approval required".to_owned(),
                };
            }
            let _ = repo_id;
            let manager =
                PrCheckoutManager::new(Arc::new(hallmark_git::process::ProcessPool::default()));
            match manager
                .cleanup_by_path(&main_root, Path::new(&worktree_path))
                .await
            {
                Ok(()) => PrReviewEvent::CleanedUp { session_id },
                Err(err) => PrReviewEvent::Error {
                    session_id: Some(session_id),
                    message: err.to_string(),
                },
            }
        }
    }
}

/// Example-only / test configuration supplied to the headless app by E2E harnesses.
///
/// Tokens are read transiently when an action is dispatched and never stored in [`State`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EnvPrConfig {
    pub api_base: Option<String>,
    pub env_token: Option<String>,
    pub number: Option<u64>,
    pub repo_slug: Option<String>,
    pub account: Option<String>,
    pub editable: bool,
    pub fork_url: Option<String>,
    pub fork_repo: Option<String>,
    pub source_branch: Option<String>,
    /// Optional path of an existing isolated worktree for headless close-confirmation tests.
    pub worktree: Option<String>,
}

/// Reads the optional PR review configuration from the process environment.
#[must_use]
pub fn env_config() -> EnvPrConfig {
    let env = |key: &str| std::env::var(key).ok().filter(|value| !value.is_empty());
    EnvPrConfig {
        api_base: env("HALLMARK_PR_API_BASE"),
        env_token: env("HALLMARK_PR_TOKEN"),
        number: env("HALLMARK_PR_NUMBER").and_then(|value| value.parse().ok()),
        repo_slug: env("HALLMARK_PR_REPO"),
        account: env("HALLMARK_PR_ACCOUNT"),
        editable: env("HALLMARK_PR_EDITABLE").is_some_and(|value| value == "1" || value == "true"),
        fork_url: env("HALLMARK_PR_FORK_URL"),
        fork_repo: env("HALLMARK_PR_FORK_REPO"),
        source_branch: env("HALLMARK_PR_SOURCE_BRANCH"),
        worktree: env("HALLMARK_PR_WORKTREE"),
    }
}

/// Loads token-free account metadata for the PR review account selector.
#[must_use]
pub fn load_accounts(headless: bool) -> Vec<PrAccount> {
    if headless {
        let mut out = Vec::new();
        if let Ok(raw) = std::env::var("HALLMARK_PR_ACCOUNTS") {
            for entry in raw.split(',').filter(|s| !s.trim().is_empty()) {
                let (id, login) = entry
                    .split_once(':')
                    .map_or((entry.trim(), None), |(id, login)| {
                        (id.trim(), Some(login.trim()))
                    });
                if let Ok(parsed) = AccountId::parse(id) {
                    out.push(PrAccount {
                        id: parsed.as_str().to_owned(),
                        login: login
                            .map(str::to_owned)
                            .or_else(|| parsed.login().map(str::to_owned))
                            .unwrap_or_else(|| "account".to_owned()),
                    });
                }
            }
        }
        if out.is_empty()
            && let Ok(id) = std::env::var("HALLMARK_PR_ACCOUNT")
            && let Ok(parsed) = AccountId::parse(&id)
        {
            out.push(PrAccount {
                id: parsed.as_str().to_owned(),
                login: parsed.login().unwrap_or("account").to_owned(),
            });
        }
        return out;
    }
    let credentials = Arc::new(ForgeCredentials::system());
    let store = AccountStore::new(credentials);
    store
        .list()
        .into_iter()
        .map(|info| PrAccount {
            id: info.id.as_str().to_owned(),
            login: info.login.unwrap_or_else(|| info.id.as_str().to_owned()),
        })
        .collect()
}

/// Selects one signed-in account and reloads PR data under that account.
pub fn select_account(s: &mut State, tx: &mut Tx, account_id: &str) {
    if !s.pr_review.accounts.iter().any(|a| a.id == account_id) {
        s.set_status(format!("Unknown PR review account: {account_id}"));
        return;
    }
    s.pr_review.active_account = Some(account_id.to_owned());
    let id = s.sessions.active_id().cloned();
    if let Some(id) = id
        && let Some(tab) = s.pr_review.tabs.get(&id).cloned()
    {
        let mut tab = tab;
        tab.account_id = account_id.to_owned();
        s.pr_review.tabs.insert(id.clone(), tab.clone());
        dispatch_load(s, &id, &tab, account_id);
    }
    s.set_status(format!("PR review account: {account_id}"));
    tx.focus("pr-review-toolbar", true);
}

fn dispatch_load(s: &mut State, session_id: &SessionId, tab: &PrReviewTab, account: &str) {
    let cfg = if s.headless {
        env_config()
    } else {
        EnvPrConfig::default()
    };
    s.dispatch_pr_review(PrReviewAction::Load {
        session_id: session_id.clone(),
        repo_slug: tab.repo_slug.clone(),
        remote_url: tab.remote_url.clone(),
        number: tab.number,
        account: account.to_owned(),
        api_base: cfg.api_base,
        env_token: cfg.env_token,
    });
}

/// Opens a PR review session tab from the "Review PR in session" entry point.
///
/// Creates the tab before checkout; the isolated worktree is only created after the user
/// approves the checkout in the review pane. In headless E2E the target PR can be supplied by
/// `HALLMARK_PR_*` environment variables; in the desktop app the caller can pre-populate
/// [`PrReviewState::pending_target`] equivalent via [`open_pr_session`].
pub fn open_in_session(s: &mut State, tx: &mut Tx) {
    let cfg = env_config();
    let Some(number) = cfg.number else {
        s.set_status("Review PR in session: select a PR from the Inbox or set HALLMARK_PR_NUMBER");
        return;
    };
    let repo_slug = cfg
        .repo_slug
        .clone()
        .unwrap_or_else(|| s.workspace_bar.repo_name.clone());
    let account = s
        .pr_review
        .active_account
        .clone()
        .or(cfg.account.clone())
        .unwrap_or_else(|| "github/github.com/alice".to_owned());
    let is_fork = cfg
        .fork_repo
        .as_deref()
        .is_some_and(|fork| !fork.eq_ignore_ascii_case(&repo_slug))
        || cfg.fork_url.is_some();
    let mut tab = PrReviewTab {
        number,
        repo_slug: repo_slug.clone(),
        remote_url: String::new(),
        title: format!("#{number} {repo_slug}"),
        author: String::new(),
        state: ReviewState::Open,
        source_branch: cfg.source_branch.clone().unwrap_or_default(),
        target_branch: s.workspace_bar.target_branch.clone().unwrap_or_default(),
        fork_repo: cfg.fork_repo.clone(),
        fork_url: cfg.fork_url.clone(),
        editable: cfg.editable,
        account_id: account.clone(),
        loaded_by: account.clone(),
        is_fork,
        ..PrReviewTab::default()
    };
    if let Some(worktree_path) = cfg.worktree {
        tab.checkout = Some(PrCheckoutInfo {
            branch: format!("pr/{number}"),
            worktree_path,
            fetched_ref: String::new(),
            editable: cfg.editable,
            tracking: if cfg.editable {
                format!("origin/{}", tab.source_branch)
            } else {
                "local only".to_owned()
            },
            added_remote: None,
        });
    }
    let mut session = Session::new(
        SessionKind::PullRequest,
        tab.title.clone(),
        s.repo_id.clone().unwrap_or_else(|| RepoId::new(&repo_slug)),
        unix_now(),
    );
    session.id = SessionId::new(format!("pr-{number}"));
    session.pr_number = Some(number);
    session.forge = Some(ForgeKind::GitHub);
    session.target_branch = Some(tab.target_branch.clone());
    let mut lane = SessionLane::new(format!("pr/{number}"), tab.title.clone());
    if !tab.head_sha.is_empty() {
        lane.change_id = Some(hallmark_core::ChangeId::new(tab.head_sha.clone()));
    }
    if let Some(checkout) = &tab.checkout {
        lane.worktree_path = Some(checkout.worktree_path.clone());
        lane.worktree_id = Some(hallmark_core::WorktreeId(checkout.worktree_path.clone()));
        session.pr_checkout_approved = true;
        session.badges.isolated = true;
    }
    session.lanes.push(lane);
    open_pr_session(s, tx, session, tab, account);
}

/// Opens an explicitly constructed PR review session with its normalized tab data.
pub fn open_pr_session(
    s: &mut State,
    tx: &mut Tx,
    session: Session,
    tab: PrReviewTab,
    account: String,
) {
    if let Err(err) = crate::tabs::open_session(s, tx, session) {
        s.set_status(err.to_string());
        return;
    }
    let id = s.sessions.active_id().cloned().expect("opened session");
    s.view = ViewId::PullRequest;
    s.tabs.state_mut(&id).view = "pr_review".to_owned();
    s.pr_review.tabs.insert(id.clone(), tab.clone());
    s.pr_review.active_account = Some(account.clone());
    dispatch_load(s, &id, &tab, &account);
    tx.focus("pr-review-toolbar", true);
}

/// Handles one event emitted by an off-thread PR review task.
pub fn handle_event(s: &mut State, event: PrReviewEvent) {
    match event {
        PrReviewEvent::Loaded { session_id, tab } => {
            let mut tab = *tab;
            if let Some(existing) = s.pr_review.tabs.get(&session_id) {
                // Preserve explicitly configured checkout metadata before the load completes.
                tab.editable |= existing.editable;
                tab.fork_url = tab.fork_url.clone().or_else(|| existing.fork_url.clone());
                tab.fork_repo = tab.fork_repo.clone().or_else(|| existing.fork_repo.clone());
                tab.checkout = existing.checkout.clone();
                tab.my_review = existing.my_review;
                tab.is_fork |= existing.is_fork;
            }
            if let Some(session) = s.sessions.find_mut(&session_id) {
                session.title = format!("#{} {}", tab.number, tab.title);
                session.badges.comments = tab.threads.iter().map(|t| t.comments.len()).sum();
                session.badges.ci_failed = tab
                    .checks
                    .iter()
                    .any(|c| c.status.contains("Failure") || c.status.contains("TimedOut"));
                session.badges.ci_running = tab
                    .checks
                    .iter()
                    .any(|c| c.status.contains("Pending") || c.status.contains("Running"));
                session.badges.approvals =
                    usize::from(tab.my_review == Some(ReviewState::Approved));
            }
            let summary = format!(
                "PR #{}: {} timeline event(s), {} file(s), {} check(s), {} thread(s)",
                tab.number,
                tab.timeline.len(),
                tab.files.len(),
                tab.checks.len(),
                tab.threads.len()
            );
            push_activity(s, format!("PR #{} loaded", tab.number));
            s.pr_review.tabs.insert(session_id, tab);
            s.set_status(summary);
            crate::tabs::sync_badges(s);
        }
        PrReviewEvent::Logs {
            session_id,
            check_id,
            logs,
        } => {
            if let Some(tab) = s.pr_review.tabs.get_mut(&session_id)
                && let Some(check) = tab.checks.iter_mut().find(|c| c.id == check_id)
            {
                check.logs = Some(logs);
            }
            push_activity(s, format!("CI log {check_id} loaded"));
            s.pr_review.selected_check = Some(check_id.clone());
            s.set_status(format!("Loaded CI log for {check_id}"));
        }
        PrReviewEvent::CommentPosted {
            session_id,
            comment,
        } => {
            let row = PrCommentRow {
                id: comment.id.clone(),
                author: comment.author.name.clone(),
                body: comment.body.clone(),
                suggestion: comment.suggestion.clone().or_else(|| {
                    hallmark_forge::github::suggestions::parse_suggestion_block(&comment.body)
                }),
            };
            if let Some(tab) = s.pr_review.tabs.get_mut(&session_id) {
                let thread_id = comment.thread_id.clone().or_else(|| comment.path.clone());
                if let Some(thread_id) = thread_id {
                    if let Some(thread) = tab.threads.iter_mut().find(|t| t.id == thread_id) {
                        thread.comments.push(row);
                    } else {
                        tab.threads.push(PrThreadRow {
                            id: thread_id.clone(),
                            path: comment.path.clone().unwrap_or_default(),
                            line: comment.line,
                            resolved: false,
                            outdated: false,
                            comments: vec![row],
                        });
                    }
                    s.pr_review.selected_thread = Some(thread_id);
                }
            }
            push_activity(s, "Comment posted");
            s.set_status("Review comment posted");
        }
        PrReviewEvent::ReviewSubmitted { session_id, event } => {
            let state = match event {
                ReviewEvent::Approve => ReviewState::Approved,
                ReviewEvent::RequestChanges => ReviewState::ChangesRequested,
                ReviewEvent::Comment => ReviewState::Open,
            };
            if let Some(tab) = s.pr_review.tabs.get_mut(&session_id) {
                tab.my_review = Some(state);
            }
            if let Some(session) = s.sessions.find_mut(&session_id) {
                session.badges.approvals = usize::from(state == ReviewState::Approved);
            }
            push_activity(s, format!("Review: {state:?}"));
            s.set_status(format!("Review submitted: {state:?}"));
            crate::tabs::sync_badges(s);
        }
        PrReviewEvent::ThreadResolved {
            session_id,
            thread_id,
            resolved,
        } => {
            if let Some(tab) = s.pr_review.tabs.get_mut(&session_id)
                && let Some(thread) = tab.threads.iter_mut().find(|t| t.id == thread_id)
            {
                thread.resolved = resolved;
            }
            s.set_status(
                if resolved {
                    "Thread resolved"
                } else {
                    "Thread unresolved"
                }
                .to_owned(),
            );
        }
        PrReviewEvent::CheckoutReady {
            session_id,
            checkout,
        } => {
            let path = checkout.worktree_path.clone();
            if let Some(tab) = s.pr_review.tabs.get_mut(&session_id) {
                tab.checkout = Some(checkout);
            }
            if let Some(session) = s.sessions.find_mut(&session_id) {
                if let Some(lane) = session.lanes.first_mut() {
                    lane.worktree_path = Some(path.clone());
                    lane.worktree_id = Some(hallmark_core::WorktreeId(path.clone()));
                    lane.dirty = false;
                }
                session.approve_pr_checkout();
            }
            push_activity(s, "Worktree ready");
            s.set_status(format!("Isolated PR worktree ready: {path}"));
        }
        PrReviewEvent::CleanedUp { session_id } => {
            if let Some(tab) = s.pr_review.tabs.get_mut(&session_id) {
                tab.checkout = None;
            }
            if let Some(session) = s.sessions.find_mut(&session_id) {
                session.pr_checkout_approved = false;
                session.badges.isolated = false;
                if let Some(lane) = session.lanes.first_mut() {
                    lane.worktree_path = None;
                    lane.worktree_id = None;
                }
            }
            push_activity(s, "Worktree cleaned");
            s.set_status("PR review worktree cleaned up");
        }
        PrReviewEvent::Error {
            session_id,
            message,
        } => {
            s.pr_review.last_error = Some(message.clone());
            let _ = session_id;
            push_activity(s, format!("Error: {message}"));
            s.set_status(message);
        }
    }
}

/// Checks the active PR review session and account before requesting a mutation.
fn mutation_context(s: &mut State, action: SessionAction) -> Option<(SessionId, PrReviewTab)> {
    let id = s.sessions.active_id()?.clone();
    let session = s.sessions.find(&id)?;
    if session.kind != SessionKind::PullRequest {
        return None;
    }
    if let Err(err) = s.sessions.require_action(&id, pr_capabilities(), action) {
        s.set_status(err.to_string());
        return None;
    }
    let tab = s.pr_review.tabs.get(&id).cloned()?;
    let account = s.pr_review.active_account.as_deref().unwrap_or("");
    if account.is_empty() || tab.loaded_by != account {
        s.set_status(format!(
            "Account mismatch: PR #{} is loaded under {} — select that account to review",
            tab.number, tab.loaded_by
        ));
        return None;
    }
    Some((id, tab))
}

/// Stages a mutation for explicit approval. Nothing is sent or written until [`confirm_mutation`].
pub fn request_mutation(
    s: &mut State,
    tx: &mut Tx,
    action: SessionAction,
    kind: PrMutationKind,
    description: impl Into<String>,
    command_id: impl Into<String>,
) {
    let Some((session_id, tab)) = mutation_context(s, action) else {
        return;
    };
    s.pr_review.pending_mutation = Some(PendingPrMutation {
        session_id,
        account_id: tab.loaded_by.clone(),
        action: kind,
        description: description.into(),
        command_id: command_id.into(),
    });
    s.set_status("Approval required — confirm or cancel the PR review action");
    tx.focus("pr-review-approve-mutation", true);
}

/// Cancels any open approval or worktree-cleanup dialog.
pub fn cancel_overlays(s: &mut State, tx: &mut Tx) {
    s.pr_review.cancel_overlays();
    s.set_status("PR review action cancelled");
    tx.focus("pr-review-toolbar", false);
}

/// Builds the action for a confirmed mutation and dispatches it with `Confirmed` approval.
pub fn confirm_mutation(s: &mut State, tx: &mut Tx) {
    let Some(pending) = s.pr_review.pending_mutation.take() else {
        return;
    };
    if s.sessions.active_id() != Some(&pending.session_id) {
        s.set_status("PR review session changed — approval cancelled");
        return;
    }
    let Some(tab) = s.pr_review.tabs.get(&pending.session_id).cloned() else {
        s.set_status("PR review data unavailable");
        return;
    };
    if tab.loaded_by != pending.account_id
        || s.pr_review.active_account.as_deref() != Some(pending.account_id.as_str())
    {
        s.set_status("Account changed — approval cancelled");
        return;
    }
    let cfg = if s.headless {
        env_config()
    } else {
        EnvPrConfig::default()
    };
    let api_base = cfg.api_base;
    let env_token = cfg.env_token;
    let session_id = pending.session_id;
    let account = pending.account_id;
    let repo_slug = tab.repo_slug.clone();
    let remote_url = tab.remote_url.clone();
    let number = tab.number;
    let approval = PrMutationApproval::Confirmed;

    match pending.action {
        PrMutationKind::Checkout => {
            let root = s.changes.repo_root.clone().unwrap_or_default();
            if root.as_os_str().is_empty() {
                s.set_status("No local repository open — cannot create PR worktree");
                return;
            }
            let spec = tab.checkout_spec(&root);
            s.dispatch_pr_review(PrReviewAction::Checkout {
                session_id,
                repo_id: s.repo_id.clone().unwrap_or_else(|| RepoId::new(&repo_slug)),
                main_root: root,
                spec,
                approval,
            });
        }
        PrMutationKind::Cleanup => {
            let Some(path) = tab
                .checkout
                .as_ref()
                .map(|c| c.worktree_path.clone())
                .or_else(|| {
                    s.sessions
                        .find(&session_id)
                        .and_then(|session| session.active_lane())
                        .and_then(|lane| lane.worktree_path.clone())
                })
            else {
                s.set_status("No isolated worktree to clean up");
                return;
            };
            let root = s.changes.repo_root.clone().unwrap_or_default();
            s.dispatch_pr_review(PrReviewAction::Cleanup {
                session_id,
                repo_id: s.repo_id.clone().unwrap_or_else(|| RepoId::new(&repo_slug)),
                main_root: root,
                worktree_path: path,
                approval,
            });
        }
        PrMutationKind::Comment {
            body,
            path,
            line,
            suggestion,
        } => {
            s.dispatch_pr_review(PrReviewAction::PostComment {
                session_id,
                repo_slug,
                remote_url,
                number,
                account,
                comment: NewComment {
                    body,
                    path,
                    line,
                    side: Some(hallmark_core::DiffSide::New),
                    thread_id: None,
                    suggestion,
                },
                api_base,
                env_token,
                approval,
            });
        }
        PrMutationKind::Review { event, body } => {
            s.dispatch_pr_review(PrReviewAction::SubmitReview {
                session_id,
                repo_slug,
                remote_url,
                number,
                account,
                event,
                body,
                api_base,
                env_token,
                approval,
            });
        }
        PrMutationKind::ResolveThread { thread_id } => {
            let resolved = tab
                .threads
                .iter()
                .find(|t| t.id == thread_id)
                .is_none_or(|t| !t.resolved);
            s.dispatch_pr_review(PrReviewAction::ResolveThread {
                session_id,
                repo_slug,
                remote_url,
                number,
                account,
                thread_id,
                resolved,
                api_base,
                env_token,
                approval,
            });
        }
        PrMutationKind::ApplySuggestion {
            thread_id,
            path,
            suggestion,
        } => {
            let line = tab
                .threads
                .iter()
                .find(|t| t.id == thread_id)
                .and_then(|t| t.line)
                .unwrap_or(1);
            let worktree = tab.checkout.as_ref().map(|c| c.worktree_path.as_str());
            match worktree
                .and_then(|root| apply_suggestion_in_worktree(root, &path, line, &suggestion).err())
            {
                Some(err) => s.set_status(format!("Suggestion failed: {err}")),
                None => s.set_status(format!("Suggestion applied in isolated worktree: {path}")),
            }
        }
    }
    tx.focus("pr-review-toolbar", false);
}

/// Applies a fenced suggestion to one line in the isolated PR worktree only.
fn apply_suggestion_in_worktree(
    worktree: &str,
    path: &str,
    line: u64,
    suggestion: &str,
) -> std::result::Result<(), String> {
    let relative = Path::new(path);
    if path.is_empty()
        || relative.is_absolute()
        || relative
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("unsafe suggestion path".to_owned());
    }
    let root = Path::new(worktree);
    let target = root.join(relative);
    if !target.starts_with(root) {
        return Err("unsafe suggestion path".to_owned());
    }
    let content = std::fs::read_to_string(&target).map_err(|err| err.to_string())?;
    let mut lines: Vec<String> = content.lines().map(str::to_owned).collect();
    let index = (line.saturating_sub(1) as usize).min(lines.len());
    let replacement: Vec<String> = suggestion.lines().map(str::to_owned).collect();
    lines.splice(index..(index + 1).min(lines.len()), replacement);
    let mut next = lines.join("\n");
    if content.ends_with('\n') {
        next.push('\n');
    }
    std::fs::write(&target, next).map_err(|err| err.to_string())
}

/// Requests explicit confirmation before closing a PR tab with a linked worktree.
pub fn request_close(s: &mut State, tx: &mut Tx, id: &SessionId) {
    let Some(session) = s.sessions.find(id).cloned() else {
        return;
    };
    let Some(tab) = s.pr_review.tabs.get(id).cloned() else {
        crate::tabs::close_by_id(s, tx, id);
        return;
    };
    let Some(worktree_path) = tab
        .checkout
        .as_ref()
        .map(|c| c.worktree_path.clone())
        .or_else(|| {
            session
                .active_lane()
                .and_then(|lane| lane.worktree_path.clone())
        })
    else {
        crate::tabs::close_by_id(s, tx, id);
        return;
    };
    s.pr_review.close_prompt = Some(PrClosePrompt {
        session_id: id.clone(),
        title: session.title.clone(),
        worktree_path,
    });
    s.set_status(format!(
        "Confirm worktree cleanup for {} before closing",
        session.title
    ));
    tx.focus("pr-review-close-cleanup", true);
}

/// Resolves the close confirmation: either clean up the worktree or preserve it on disk.
pub fn resolve_close(s: &mut State, tx: &mut Tx, cleanup: bool) {
    let Some(prompt) = s.pr_review.close_prompt.take() else {
        return;
    };
    let id = prompt.session_id;
    let root = s.changes.repo_root.clone().unwrap_or_default();
    let path = prompt.worktree_path.clone();
    if let Some(tab) = s.pr_review.tabs.get_mut(&id) {
        tab.checkout = None;
    }
    if let Some(session) = s.sessions.find_mut(&id)
        && let Some(lane) = session.lanes.first_mut()
    {
        lane.worktree_path = None;
        lane.worktree_id = None;
    }
    if cleanup && !root.as_os_str().is_empty() {
        s.dispatch_pr_review(PrReviewAction::Cleanup {
            session_id: id.clone(),
            repo_id: s
                .repo_id
                .clone()
                .unwrap_or_else(|| RepoId::new("workspace")),
            main_root: root,
            worktree_path: path,
            approval: PrMutationApproval::Confirmed,
        });
    }
    crate::tabs::close_by_id(s, tx, &id);
    if cleanup {
        s.set_status("Closed PR tab — isolated worktree removed");
    } else {
        s.set_status("Closed PR tab — isolated worktree preserved");
    }
}

/// Commands registered in `default_commands()` for the PR review tab.
#[must_use]
pub fn commands() -> Vec<Command> {
    vec![
        Command {
            id: "pr_review.open",
            title: "Review PR in session",
            category: "Review",
            chord: Chord::new(ChordKey::Char('6')).with(ChordMod::Alt),
            run: open_in_session,
        },
        Command {
            id: "pr_review.next_section",
            title: "Next PR review section",
            category: "Review",
            chord: Chord::new(ChordKey::Char('7')).with(ChordMod::Alt),
            run: next_section,
        },
        Command {
            id: "pr_review.approve",
            title: "Approve pull request",
            category: "Review",
            chord: Chord::new(ChordKey::Char('8')).with(ChordMod::Alt),
            run: approve,
        },
        Command {
            id: "pr_review.request_changes",
            title: "Request changes on pull request",
            category: "Review",
            chord: Chord::new(ChordKey::Char('9')).with(ChordMod::Alt),
            run: request_changes,
        },
        Command {
            id: "pr_review.confirm",
            title: "Confirm PR review mutation",
            category: "Review",
            chord: Chord::new(ChordKey::Char('6'))
                .with(ChordMod::Primary)
                .with(ChordMod::Alt)
                .with(ChordMod::Shift),
            run: confirm_mutation,
        },
    ]
}

pub fn next_section(s: &mut State, tx: &mut Tx) {
    let sections = PrSection::all();
    let index = sections
        .iter()
        .position(|section| *section == s.pr_review.section)
        .unwrap_or(0);
    s.pr_review.section = sections[(index + 1) % sections.len()];
    s.set_status(format!("PR review: {}", s.pr_review.section.label()));
    tx.focus("pr-review-toolbar", true);
}

pub fn approve(s: &mut State, tx: &mut Tx) {
    let summary = s.pr_summary_edit.text.as_str().to_owned();
    submit_review_decision(
        s,
        tx,
        ReviewEvent::Approve,
        (!summary.is_empty()).then_some(summary),
    );
}

pub fn request_changes(s: &mut State, tx: &mut Tx) {
    let summary = s.pr_summary_edit.text.as_str().to_owned();
    submit_review_decision(
        s,
        tx,
        ReviewEvent::RequestChanges,
        (!summary.is_empty()).then_some(summary),
    );
}

fn submit_review_decision(s: &mut State, tx: &mut Tx, event: ReviewEvent, body: Option<String>) {
    let action = match event {
        ReviewEvent::Approve => SessionAction::Approve,
        ReviewEvent::RequestChanges => SessionAction::RequestChanges,
        ReviewEvent::Comment => SessionAction::Comment,
    };
    let Some((_, tab)) = mutation_context(s, action) else {
        return;
    };
    let label = match event {
        ReviewEvent::Approve => "Approve PR",
        ReviewEvent::RequestChanges => "Request changes on PR",
        ReviewEvent::Comment => "Comment on PR",
    };
    request_mutation(
        s,
        tx,
        action,
        PrMutationKind::Review { event, body },
        format!("{label} #{} as {}", tab.number, tab.loaded_by),
        "pr_review.confirm",
    );
}

/// Height of one virtualized row in the PR review pane.
pub const REVIEW_ROW_HEIGHT: f32 = 26.0;

fn pill_button(
    key: String,
    label: String,
    active: bool,
    p: &PaintTokens,
    run: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let button = row()
        .key(key)
        .role("button")
        .label(label.clone())
        .checked(active)
        .h(24.0)
        .px(space::S2)
        .items_center()
        .radius(p.radius_sm)
        .fill(if active {
            p.accent_selection_bg
        } else {
            p.control
        })
        .border(
            1.0,
            if active {
                p.accent_selection_border
            } else {
                p.card_border
            },
        )
        .child(text(label.as_str()).font(type_::MONO_CAPTION).color(p.text))
        .on_press(run);
    crate::a11y::interactive(button, "button", label, p)
}

fn action_button(
    key: String,
    label: String,
    p: &PaintTokens,
    run: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let button = row()
        .key(key)
        .role("button")
        .label(label.clone())
        .h(26.0)
        .px(space::S2)
        .items_center()
        .radius(p.radius_sm)
        .fill(p.control)
        .border(1.0, p.card_border)
        .child(text(label.as_str()).font(type_::MONO_CAPTION).color(p.text))
        .on_press(run);
    crate::a11y::interactive(button, "button", label, p)
}

/// Renders the PR review session pane.
pub fn view(s: &State, _cx: &mut Cx<State>) -> El {
    let p = s.theme.paint();
    let id = s.sessions.active_id().cloned();
    let tab = id.as_ref().and_then(|id| s.pr_review.tabs.get(id));
    let Some(tab) = tab else {
        return col()
            .key("pr-review-view")
            .role("region")
            .label("PR review")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .padding(space::S3)
            .fill(p.bg)
            .child(
                text("Review PR in session — no pull request loaded")
                    .key("pr-review-empty")
                    .font(type_::SECTION)
                    .color(p.text_secondary),
            )
            .child(
                text("Use the + tab menu or alt+6 to open a PR review session")
                    .key("pr-review-empty-hint")
                    .font(type_::BODY)
                    .color(p.text_secondary),
            );
    };

    let mut toolbar = row()
        .key("pr-review-toolbar")
        .role("toolbar")
        .label("PR review toolbar")
        .w_full()
        .h(34.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.separator)
        .child(
            text(format!("#{} {}", tab.number, tab.title))
                .key("pr-review-title")
                .font(type_::LABEL)
                .color(p.header_text)
                .truncate_fade(),
        );
    for (i, account) in s.pr_review.accounts.iter().take(3).enumerate() {
        let account_id = account.id.clone();
        let active = s.pr_review.active_account.as_deref() == Some(account.id.as_str());
        let button = row()
            .key(format!("pr-review-account-{i}"))
            .role("button")
            .label(format!("Review as {}", account.login))
            .checked(active)
            .h(22.0)
            .px(space::S2)
            .items_center()
            .radius(p.radius_sm)
            .fill(if active {
                p.accent_selection_bg
            } else {
                p.control
            })
            .border(1.0, p.card_border)
            .child(
                text(account.login.as_str())
                    .font(type_::MONO_CAPTION)
                    .color(p.text),
            )
            .on_press(move |st: &mut State, tx: &mut Tx| {
                select_account(st, tx, &account_id);
            });
        toolbar = toolbar.child(crate::a11y::interactive(
            button,
            "button",
            format!("Review as {}", account.login),
            &p,
        ));
    }
    for section in PrSection::all() {
        let key = format!("pr-review-section-{}", section.key_suffix());
        let target = *section;
        toolbar = toolbar.child(pill_button(
            key,
            section.label().to_owned(),
            s.pr_review.section == target,
            &p,
            move |st: &mut State, tx: &mut Tx| {
                st.pr_review.section = target;
                push_activity(st, format!("Section: {}", target.label()));
                st.set_status(format!("PR review: {}", target.label()));
                tx.focus("pr-review-toolbar", true);
            },
        ));
    }
    toolbar = toolbar.child(el().grow(1.0).min_w(0.0));

    let main = col()
        .key("pr-review-main")
        .role("region")
        .label("PR review details")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .child(section_header(s, tab, &p))
        .child(section_detail(s, tab, &p))
        .child(
            col()
                .key("pr-review-rows-viewport")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(
                    col()
                        .key("pr-review-rows")
                        .w_full()
                        .growth(GrowthSpec::default())
                        .virtual_rows(
                            section_row_count(s),
                            REVIEW_ROW_HEIGHT,
                            |_s: &State, i| std::borrow::Cow::Owned(format!("pr-review-row-{i}")),
                            render_section_row,
                        ),
                ),
        );

    let body = row()
        .key("pr-review-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(side_panel(s, tab, &p))
        .child(main);

    col()
        .key("pr-review-view")
        .role("region")
        .label("PR review session")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .fill(p.bg)
        .child(toolbar)
        .child(body)
}

fn section_header(s: &State, tab: &PrReviewTab, p: &PaintTokens) -> El {
    let heading = match s.pr_review.section {
        PrSection::Detail => format!(
            "#{} {} · by {} · {} → {} · {}",
            tab.number,
            tab.title,
            if tab.author.is_empty() {
                "unknown"
            } else {
                &tab.author
            },
            if tab.source_branch.is_empty() {
                "fork"
            } else {
                &tab.source_branch
            },
            if tab.target_branch.is_empty() {
                "main"
            } else {
                &tab.target_branch
            },
            if tab.is_fork {
                "fork PR"
            } else {
                "same-repo PR"
            }
        ),
        PrSection::Files => format!("Changed files ({})", tab.files.len()),
        PrSection::Ci => format!("CI checks ({})", tab.checks.len()),
        PrSection::Threads => format!("Inline review threads ({})", tab.threads.len()),
        PrSection::Since => "What changed since my last review".to_owned(),
        PrSection::Compare => "Side-by-side comparison with a local lane".to_owned(),
    };
    row()
        .key("pr-review-section-header")
        .w_full()
        .h(26.0)
        .px(space::S2)
        .items_center()
        .fill(p.card)
        .border(1.0, p.separator)
        .child(
            text(heading.as_str())
                .key("pr-review-section-title")
                .font(type_::LABEL)
                .color(p.text)
                .truncate_fade(),
        )
}

fn section_row_count(s: &State) -> usize {
    let Some(id) = s.sessions.active_id() else {
        return 0;
    };
    let Some(tab) = s.pr_review.tabs.get(id) else {
        return 0;
    };
    let count = match s.pr_review.section {
        PrSection::Detail => tab.timeline.len(),
        PrSection::Files => tab.files.len(),
        PrSection::Ci => tab.checks.len(),
        PrSection::Threads => tab.threads.len(),
        PrSection::Since => tab.since.as_ref().map_or(0, |since| since.summaries.len()),
        PrSection::Compare => 0,
    };
    count.min(MAX_VISIBLE_ROWS)
}

fn render_section_row(s: &State, i: usize) -> El {
    let p = s.theme.paint();
    let Some(id) = s.sessions.active_id() else {
        return row().h(REVIEW_ROW_HEIGHT);
    };
    let Some(tab) = s.pr_review.tabs.get(id) else {
        return row().h(REVIEW_ROW_HEIGHT);
    };
    match s.pr_review.section {
        PrSection::Detail => tab.timeline.get(i).map_or_else(
            || row().h(REVIEW_ROW_HEIGHT),
            |event| {
                row()
                    .key(format!("pr-review-timeline-{i}"))
                    .h(REVIEW_ROW_HEIGHT)
                    .w_full()
                    .px(space::S2)
                    .gap(space::S2)
                    .items_center()
                    .child(
                        text(if event.is_anchor { "*" } else { " " })
                            .font(type_::MONO_CAPTION)
                            .color(p.accent),
                    )
                    .child(
                        text(event.summary.as_str())
                            .key(format!("pr-review-timeline-{i}"))
                            .font(type_::MONO_CAPTION)
                            .color(p.text)
                            .truncate_fade(),
                    )
            },
        ),
        PrSection::Files => tab.files.get(i).map_or_else(
            || row().h(REVIEW_ROW_HEIGHT),
            |file| {
                let path = file.path.clone();
                let active = s.pr_review.selected_file == i;
                let el = row()
                    .key(format!("pr-review-file-{i}"))
                    .role("button")
                    .label(format!("Inspect {}", file.path))
                    .h(REVIEW_ROW_HEIGHT)
                    .w_full()
                    .px(space::S2)
                    .gap(space::S2)
                    .items_center()
                    .fill(if active {
                        p.accent_selection_bg
                    } else {
                        p.card
                    })
                    .border(1.0, p.separator)
                    .child(
                        text(file.status.as_str())
                            .font(type_::MONO_CAPTION)
                            .color(p.text_secondary),
                    )
                    .child(
                        text(file.path.as_str())
                            .key(format!("pr-review-file-{i}"))
                            .font(type_::MONO_CAPTION)
                            .color(p.text)
                            .truncate_fade(),
                    )
                    .child(
                        text(format!("+{} -{}", file.additions, file.deletions))
                            .font(type_::MONO_CAPTION)
                            .color(p.success),
                    )
                    .on_press(move |st: &mut State, _: &mut Tx| {
                        st.pr_review.selected_file = i;
                        st.set_status(format!("Selected PR file: {path}"));
                    });
                theme::focus_ring(el, &p)
            },
        ),
        PrSection::Ci => tab.checks.get(i).map_or_else(
            || row().h(REVIEW_ROW_HEIGHT),
            |check| {
                let check_id = check.id.clone();
                let check_name = check.name.clone();
                let label = format!("Load CI logs for {}", check.name);
                let el = row()
                    .key(format!("pr-review-check-{i}"))
                    .role("button")
                    .label(label.clone())
                    .h(REVIEW_ROW_HEIGHT)
                    .w_full()
                    .px(space::S2)
                    .gap(space::S2)
                    .items_center()
                    .fill(p.card)
                    .border(1.0, p.separator)
                    .child(
                        text(if check.required { "REQ" } else { "   " })
                            .font(type_::MONO_CAPTION)
                            .color(p.accent),
                    )
                    .child(
                        text(check.name.as_str())
                            .key(format!("pr-review-check-{i}"))
                            .font(type_::MONO_CAPTION)
                            .color(p.text)
                            .truncate_fade(),
                    )
                    .child(text(check.status.as_str()).font(type_::MONO_CAPTION).color(
                        if check.status.contains("Failure") {
                            p.danger
                        } else if check.status.contains("Success") {
                            p.success
                        } else {
                            p.warning
                        },
                    ))
                    .on_press(move |st: &mut State, _tx: &mut Tx| {
                        load_check_logs(st, &check_id);
                        st.set_status(format!("Requested CI logs: {check_name}"));
                    });
                theme::focus_ring(el, &p)
            },
        ),
        PrSection::Threads => tab.threads.get(i).map_or_else(
            || row().h(REVIEW_ROW_HEIGHT),
            |thread| {
                let label = format!(
                    "{}:{} {} ({} comment(s))",
                    thread.path,
                    thread.line.unwrap_or(0),
                    if thread.resolved { "resolved" } else { "open" },
                    thread.comments.len()
                );
                let thread_id = thread.id.clone();
                let el = row()
                    .key(format!("pr-review-thread-{i}"))
                    .role("button")
                    .label(label.clone())
                    .h(REVIEW_ROW_HEIGHT)
                    .w_full()
                    .px(space::S2)
                    .gap(space::S2)
                    .items_center()
                    .fill(p.card)
                    .border(1.0, p.separator)
                    .child(
                        text(if thread.resolved { "ok" } else { "!!" })
                            .font(type_::MONO_CAPTION)
                            .color(if thread.resolved {
                                p.success
                            } else {
                                p.warning
                            }),
                    )
                    .child(
                        text(label.as_str())
                            .key(format!("pr-review-thread-{i}"))
                            .font(type_::MONO_CAPTION)
                            .color(p.text)
                            .truncate_fade(),
                    )
                    .on_press(move |st: &mut State, _: &mut Tx| {
                        st.pr_review.selected_thread = Some(thread_id.clone());
                    });
                theme::focus_ring(el, &p)
            },
        ),
        PrSection::Since => tab
            .since
            .as_ref()
            .and_then(|since| since.summaries.get(i))
            .map_or_else(
                || row().h(REVIEW_ROW_HEIGHT),
                |summary| {
                    row()
                        .key(format!("pr-review-since-event-{i}"))
                        .h(REVIEW_ROW_HEIGHT)
                        .w_full()
                        .px(space::S2)
                        .items_center()
                        .child(
                            text(summary.as_str())
                                .key(format!("pr-review-since-event-{i}"))
                                .font(type_::MONO_CAPTION)
                                .color(p.text)
                                .truncate_fade(),
                        )
                },
            ),
        PrSection::Compare => row().h(REVIEW_ROW_HEIGHT),
    }
}

fn load_check_logs(s: &mut State, check_id: &str) {
    let Some(id) = s.sessions.active_id().cloned() else {
        return;
    };
    let Some(tab) = s.pr_review.tabs.get(&id).cloned() else {
        return;
    };
    let check_id: String = if check_id.bytes().all(|b| b.is_ascii_digit()) {
        check_id.to_owned()
    } else {
        tab.checks
            .iter()
            .find(|check| !check.id.is_empty() && check.id.bytes().all(|b| b.is_ascii_digit()))
            .map_or_else(|| check_id.to_owned(), |check| check.id.clone())
    };
    let cfg = if s.headless {
        env_config()
    } else {
        EnvPrConfig::default()
    };
    s.pr_review.selected_check = Some(check_id.clone());
    s.dispatch_pr_review(PrReviewAction::LoadLogs {
        session_id: id,
        repo_slug: tab.repo_slug,
        remote_url: tab.remote_url,
        check_id,
        account: s
            .pr_review
            .active_account
            .clone()
            .unwrap_or_else(|| tab.loaded_by.clone()),
        api_base: cfg.api_base,
        env_token: cfg.env_token,
    });
}

/// Secondary bounded detail pane below the main list: PR body, patches, CI logs, threads,
/// since-last-review summary or side-by-side comparison.
fn section_detail(s: &State, tab: &PrReviewTab, p: &PaintTokens) -> El {
    match s.pr_review.section {
        PrSection::Detail => {
            let since = tab.since.as_ref();
            col()
                .key("pr-review-detail-footer")
                .w_full()
                .h(112.0)
                .padding(space::S2)
                .gap(space::S2)
                .fill(p.card)
                .border(1.0, p.separator)
                .child(
                    text(if tab.body.is_empty() {
                        "No PR description".to_owned()
                    } else {
                        tab.body.chars().take(140).collect::<String>()
                    })
                    .key("pr-review-body-text")
                    .font(type_::MONO_CAPTION)
                    .color(p.text_secondary)
                    .wrap(),
                )
                .child(
                    text(format!(
                        "What changed since my last review: {} event(s) ({}..{})",
                        since.map_or(0, |r| r.event_count),
                        since.map_or("", |r| &r.from),
                        since.map_or("", |r| &r.to)
                    ))
                    .key("pr-review-since-summary")
                    .font(type_::LABEL)
                    .color(p.accent)
                    .truncate_fade(),
                )
        }
        PrSection::Files => {
            let file = tab.files.get(s.pr_review.selected_file);
            let mut body = col()
                .key("pr-review-file-detail")
                .w_full()
                .h(132.0)
                .padding(space::S2)
                .gap(space::S2)
                .fill(p.card)
                .border(1.0, p.separator)
                .child(
                    text(file.map_or_else(|| "No file selected".to_owned(), |f| f.path.clone()))
                        .key("pr-review-selected-file")
                        .font(type_::LABEL)
                        .color(p.text_secondary),
                );
            if let Some(patch) = file.and_then(|f| f.patch.as_deref()) {
                let viewport = col()
                    .key("pr-review-patch-viewport")
                    .w_full()
                    .grow(1.0)
                    .min_h(0.0)
                    .scroll(ScrollSpec::default());
                let mut lines = col()
                    .key("pr-review-patch-lines")
                    .w_full()
                    .growth(GrowthSpec::default());
                for (i, line) in patch.lines().take(MAX_VISIBLE_ROWS).enumerate() {
                    lines = lines.child(
                        text(line)
                            .key(format!("pr-review-patch-line-{i}"))
                            .font(type_::MONO_CAPTION)
                            .color(if line.starts_with('+') {
                                p.success
                            } else if line.starts_with('-') {
                                p.danger
                            } else {
                                p.text_secondary
                            })
                            .truncate_fade(),
                    );
                }
                body = body.child(viewport.child(lines));
            }
            body
        }
        PrSection::Ci => {
            let check = s
                .pr_review
                .selected_check
                .as_deref()
                .and_then(|id| tab.checks.iter().find(|c| c.id == id));
            let mut body = col()
                .key("pr-review-log-panel")
                .w_full()
                .h(132.0)
                .padding(space::S2)
                .gap(space::S2)
                .fill(p.card)
                .border(1.0, p.separator)
                .child(
                    text(check.map_or_else(
                        || "Select a check to view logs".to_owned(),
                        |c| format!("{} — {}", c.name, c.status),
                    ))
                    .key("pr-review-selected-check")
                    .font(type_::LABEL)
                    .color(p.text_secondary),
                );
            if let Some(logs) = check.and_then(|c| c.logs.as_deref()) {
                let mut lines = col()
                    .key("pr-review-log-lines")
                    .w_full()
                    .growth(GrowthSpec::default());
                for (i, line) in logs.lines().take(MAX_VISIBLE_ROWS).enumerate() {
                    lines = lines.child(
                        text(line)
                            .key(format!("pr-review-log-line-{i}"))
                            .font(type_::MONO_CAPTION)
                            .color(p.text)
                            .truncate_fade(),
                    );
                }
                body = body.child(
                    col()
                        .key("pr-review-log-viewport")
                        .w_full()
                        .grow(1.0)
                        .min_h(0.0)
                        .scroll(ScrollSpec::default())
                        .child(lines),
                );
            }
            body
        }
        PrSection::Threads => {
            let selected = s
                .pr_review
                .selected_thread
                .as_deref()
                .and_then(|id| tab.threads.iter().find(|t| t.id == id))
                .or_else(|| tab.threads.first());
            let mut body = col()
                .key("pr-review-thread-detail")
                .w_full()
                .h(196.0)
                .padding(space::S2)
                .gap(space::S2)
                .fill(p.card)
                .border(1.0, p.separator)
                .child(
                    row()
                        .key("pr-review-composer-row")
                        .w_full()
                        .h(28.0)
                        .gap(space::S2)
                        .items_center()
                        .child(
                            text_input(&s.pr_comment_edit, type_::MONO_CAPTION.lh(24.0))
                                .key("pr-review-comment-input")
                                .label("Inline review comment")
                                .placeholder("Comment on this PR…", p.text_secondary)
                                .indent_with_tab(false)
                                .h(24.0)
                                .w(300.0)
                                .px(space::S2)
                                .radius(p.radius_sm)
                                .fill(p.input_bg)
                                .border(1.0, p.card_border)
                                .color(p.text)
                                .on_edit(|st: &mut State| &mut st.pr_comment_edit),
                        )
                        .child(action_button(
                            "pr-review-post-comment".to_owned(),
                            "Post comment".to_owned(),
                            p,
                            post_comment,
                        )),
                )
                .child(
                    row()
                        .key("pr-review-suggestion-row")
                        .w_full()
                        .h(28.0)
                        .gap(space::S2)
                        .items_center()
                        .child(
                            text_input(&s.pr_suggestion_edit, type_::MONO_CAPTION.lh(24.0))
                                .key("pr-review-suggestion-input")
                                .label("Suggested replacement")
                                .placeholder("Suggested replacement text…", p.text_secondary)
                                .indent_with_tab(false)
                                .h(24.0)
                                .w(300.0)
                                .px(space::S2)
                                .radius(p.radius_sm)
                                .fill(p.input_bg)
                                .border(1.0, p.card_border)
                                .color(p.text)
                                .on_edit(|st: &mut State| &mut st.pr_suggestion_edit),
                        ),
                );
            if let Some(thread) = selected {
                let mut comments = col()
                    .key("pr-review-thread-comments")
                    .w_full()
                    .gap(space::S1);
                for (i, comment) in thread.comments.iter().take(3).enumerate() {
                    comments = comments.child(
                        text(format!(
                            "{}: {}",
                            if comment.author.is_empty() {
                                "reviewer"
                            } else {
                                &comment.author
                            },
                            comment.body
                        ))
                        .key(format!("pr-review-comment-{i}"))
                        .font(type_::MONO_CAPTION)
                        .color(p.text)
                        .truncate_fade(),
                    );
                }
                body = body.child(comments);
                let thread_id = thread.id.clone();
                let path = thread.path.clone();
                let suggestion = thread
                    .comments
                    .iter()
                    .rev()
                    .find_map(|comment| comment.suggestion.clone());
                let mut actions = row()
                    .key("pr-review-thread-actions")
                    .w_full()
                    .gap(space::S2)
                    .child(
                        text(format!("{}:{}", thread.path, thread.line.unwrap_or(0)))
                            .font(type_::MONO_CAPTION)
                            .color(p.text_secondary),
                    )
                    .child(action_button(
                        "pr-review-resolve".to_owned(),
                        if thread.resolved {
                            "Unresolve"
                        } else {
                            "Resolve"
                        }
                        .to_owned(),
                        p,
                        move |st: &mut State, tx: &mut Tx| {
                            let id = thread_id.clone();
                            request_mutation(
                                st,
                                tx,
                                SessionAction::ResolveThreads,
                                PrMutationKind::ResolveThread { thread_id: id },
                                format!("Resolve review thread {}", thread_id),
                                "pr_review.confirm",
                            );
                        },
                    ));
                if let Some(suggestion_text) = suggestion {
                    let sid = thread.id.clone();
                    let spath = path.clone();
                    actions = actions.child(action_button(
                        "pr-review-apply-suggestion".to_owned(),
                        "Apply suggestion".to_owned(),
                        p,
                        move |st: &mut State, tx: &mut Tx| {
                            request_mutation(
                                st,
                                tx,
                                SessionAction::CheckoutPr,
                                PrMutationKind::ApplySuggestion {
                                    thread_id: sid.clone(),
                                    path: spath.clone(),
                                    suggestion: suggestion_text.clone(),
                                },
                                format!("Apply suggestion in isolated worktree: {spath}"),
                                "pr_review.confirm",
                            );
                        },
                    ));
                }
                body = body.child(actions);
            }
            body
        }
        PrSection::Since => {
            let since = tab.since.as_ref();
            col()
                .key("pr-review-since-panel")
                .w_full()
                .h(112.0)
                .padding(space::S2)
                .gap(space::S2)
                .fill(p.card)
                .border(1.0, p.separator)
                .child(
                    text(format!(
                        "What changed since my last review: {} ({}..{}) · {} force-push(es) · {} event(s)",
                        since.is_some_and(|s| s.changed),
                        since.map_or("", |s| &s.from),
                        since.map_or("", |s| &s.to),
                        since.map_or(0, |s| s.force_pushes),
                        since.map_or(0, |s| s.event_count)
                    ))
                    .key("pr-review-since-detail")
                    .font(type_::LABEL)
                    .color(p.accent)
                    .wrap(),
                )
                .child(
                    text(format!(
                        "Anchor reviewer: {}",
                        since.map_or("", |s| &s.reviewer)
                    ))
                    .key("pr-review-since-reviewer")
                    .font(type_::MONO_CAPTION)
                    .color(p.text_secondary),
                )
        }
        PrSection::Compare => compare_panel(s, tab, p),
    }
}

fn post_comment(s: &mut State, tx: &mut Tx) {
    let body = s.pr_comment_edit.text.as_str().trim().to_owned();
    if body.is_empty() {
        s.set_status("Enter a comment before posting");
        return;
    }
    let suggestion = s.pr_suggestion_edit.text.as_str().trim().to_owned();
    let (path, line) = s
        .sessions
        .active_id()
        .and_then(|id| s.pr_review.tabs.get(id))
        .and_then(|tab| {
            tab.threads
                .iter()
                .find(|t| s.pr_review.selected_thread.as_deref() == Some(t.id.as_str()))
                .or_else(|| tab.threads.first())
                .map(|t| (t.path.clone(), t.line))
        })
        .unwrap_or_else(|| {
            let file = s
                .sessions
                .active_id()
                .and_then(|id| s.pr_review.tabs.get(id))
                .and_then(|tab| tab.files.get(s.pr_review.selected_file));
            file.map(|f| (f.path.clone(), Some(1))).unwrap_or_default()
        });
    let path = (!path.is_empty()).then_some(path);
    let suggestion = (!suggestion.is_empty()).then_some(suggestion);
    request_mutation(
        s,
        tx,
        SessionAction::Comment,
        PrMutationKind::Comment {
            body: body.clone(),
            path,
            line,
            suggestion,
        },
        format!(
            "Post PR comment: {}",
            body.chars().take(40).collect::<String>()
        ),
        "pr_review.confirm",
    );
}

fn compare_panel(s: &State, tab: &PrReviewTab, p: &PaintTokens) -> El {
    let mut selector = row()
        .key("pr-review-compare-selector")
        .w_full()
        .gap(space::S2)
        .items_center()
        .child(
            text("Local lane:")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );
    let active = s.sessions.active_id();
    for (i, session) in s
        .sessions
        .sessions()
        .iter()
        .filter(|session| Some(&session.id) != active && session.kind != SessionKind::PullRequest)
        .take(6)
        .enumerate()
    {
        let lane_id = session.id.clone();
        let title = session.title.clone();
        selector = selector.child(pill_button(
            format!("pr-review-compare-lane-{i}"),
            title.clone(),
            s.pr_review.compare_lane.as_ref() == Some(&lane_id),
            p,
            move |st: &mut State, tx: &mut Tx| {
                st.pr_review.compare_lane = Some(lane_id.clone());
                push_activity(st, format!("Compare with local lane: {title}"));
                st.diff_view.options.mode = crate::diff_view::DiffMode::SideBySide;
                st.set_status(format!("Compare PR with local lane: {title}"));
                tx.focus("pr-review-toolbar", true);
            },
        ));
    }
    let lane_name = s
        .pr_review
        .compare_lane
        .as_ref()
        .and_then(|id| s.sessions.find(id))
        .map_or_else(
            || "None selected".to_owned(),
            |session| session.title.clone(),
        );
    let pr_column = col()
        .key("pr-review-compare-pr")
        .w(280.0)
        .min_w(0.0)
        .gap(2.0)
        .child(
            text(format!("PR #{} · {} file(s)", tab.number, tab.files.len()))
                .font(type_::MONO_CAPTION)
                .color(p.accent),
        );
    let mut pr_rows = pr_column;
    for (i, file) in tab.files.iter().take(8).enumerate() {
        pr_rows = pr_rows.child(
            text(format!(
                "{} +{} -{}",
                file.path, file.additions, file.deletions
            ))
            .key(format!("pr-review-compare-pr-file-{i}"))
            .font(type_::MONO_CAPTION)
            .color(p.text)
            .truncate_fade(),
        );
    }
    let lane_column = col()
        .key("pr-review-compare-lane")
        .w(280.0)
        .min_w(0.0)
        .gap(2.0)
        .child(
            text(format!("Local lane · {lane_name}"))
                .font(type_::MONO_CAPTION)
                .color(p.accent)
                .truncate_fade(),
        );
    let mut lane_rows = lane_column;
    for (i, entry) in s.changes.entries.iter().take(8).enumerate() {
        lane_rows = lane_rows.child(
            text(format!(
                "{} +{} -{}",
                entry.path, entry.additions, entry.deletions
            ))
            .key(format!("pr-review-compare-lane-file-{i}"))
            .font(type_::MONO_CAPTION)
            .color(p.text)
            .truncate_fade(),
        );
    }
    col()
        .key("pr-review-compare-panel")
        .w_full()
        .h(172.0)
        .padding(space::S2)
        .gap(space::S2)
        .fill(p.card)
        .border(1.0, p.separator)
        .child(selector)
        .child(
            row()
                .key("pr-review-compare-columns")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .gap(space::S2)
                .child(pr_rows)
                .child(lane_rows),
        )
}

fn side_panel(s: &State, tab: &PrReviewTab, p: &PaintTokens) -> El {
    let mode = if tab.is_fork {
        if tab.editable {
            "Fork PR · maintainer edit"
        } else {
            "Fork PR · read-only"
        }
    } else if tab.editable {
        "Same-repo PR · maintainer edit"
    } else {
        "Same-repo PR · read-only"
    };
    let checkout = tab.checkout.as_ref();
    let worktree_label = checkout.map_or_else(
        || "Not checked out".to_owned(),
        |info| format!("{} ({})", info.branch, info.tracking),
    );
    let checkout_button = if checkout.is_some() {
        action_button(
            "pr-review-cleanup".to_owned(),
            "Clean up worktree".to_owned(),
            p,
            |st: &mut State, tx: &mut Tx| {
                request_mutation(
                    st,
                    tx,
                    SessionAction::CheckoutPr,
                    PrMutationKind::Cleanup,
                    "Remove isolated PR worktree and local branch".to_owned(),
                    "pr_review.confirm",
                );
            },
        )
    } else {
        action_button(
            "pr-review-checkout-approve".to_owned(),
            "Approve isolated checkout".to_owned(),
            p,
            |st: &mut State, tx: &mut Tx| {
                request_mutation(
                    st,
                    tx,
                    SessionAction::CheckoutPr,
                    PrMutationKind::Checkout,
                    "Create isolated PR worktree (main tree untouched)".to_owned(),
                    "pr_review.confirm",
                );
            },
        )
    };
    col()
        .key("pr-review-side")
        .role("complementary")
        .label("PR checkout and review actions")
        .w(240.0)
        .h_full()
        .padding(space::S2)
        .gap(space::S2)
        .fill(p.sidebar_bg)
        .border(1.0, p.separator)
        .child(
            col()
                .key("pr-review-checkout-card")
                .w_full()
                .gap(space::S1)
                .padding(space::S2)
                .radius(p.radius_sm)
                .fill(p.card)
                .border(1.0, p.card_border)
                .child(
                    text("Isolated worktree")
                        .key("pr-review-checkout-title")
                        .font(type_::SECTION)
                        .color(p.header_text),
                )
                .child(
                    text(mode)
                        .key("pr-review-checkout-mode")
                        .font(type_::MONO_CAPTION)
                        .color(p.accent)
                        .truncate_fade(),
                )
                .child(
                    text(worktree_label.as_str())
                        .key("pr-review-worktree-path")
                        .font(type_::MONO_CAPTION)
                        .color(p.text_secondary)
                        .truncate_fade(),
                )
                .child(
                    text(format!("Account: {}", tab.loaded_by))
                        .key("pr-review-account-label")
                        .font(type_::MONO_CAPTION)
                        .color(p.text_secondary)
                        .truncate_fade(),
                )
                .child(checkout_button),
        )
        .child(
            col()
                .key("pr-review-decision-card")
                .w_full()
                .gap(space::S1)
                .padding(space::S2)
                .radius(p.radius_sm)
                .fill(p.card)
                .border(1.0, p.card_border)
                .child(
                    text("Review decision")
                        .key("pr-review-decision-title")
                        .font(type_::SECTION)
                        .color(p.header_text),
                )
                .child(
                    text_input(&s.pr_summary_edit, type_::MONO_CAPTION.lh(22.0))
                        .key("pr-review-summary-input")
                        .label("Review summary")
                        .placeholder("Review summary…", p.text_secondary)
                        .indent_with_tab(false)
                        .h(52.0)
                        .w_full()
                        .px(space::S2)
                        .radius(p.radius_sm)
                        .fill(p.input_bg)
                        .border(1.0, p.card_border)
                        .color(p.text)
                        .on_edit(|st: &mut State| &mut st.pr_summary_edit),
                )
                .child(action_button(
                    "pr-review-approve".to_owned(),
                    "Approve".to_owned(),
                    p,
                    approve,
                ))
                .child(action_button(
                    "pr-review-request-changes".to_owned(),
                    "Request changes".to_owned(),
                    p,
                    request_changes,
                ))
                .child(
                    text(format!(
                        "My review: {}",
                        tab.my_review
                            .map_or_else(|| "none".to_owned(), |r| format!("{r:?}"))
                    ))
                    .key("pr-review-my-decision")
                    .font(type_::MONO_CAPTION)
                    .color(p.text_secondary),
                ),
        )
        .child(
            col()
                .key("pr-review-since-side")
                .w_full()
                .gap(space::S1)
                .padding(space::S2)
                .radius(p.radius_sm)
                .fill(p.card)
                .border(1.0, p.card_border)
                .child(
                    text("What changed since my last review")
                        .key("pr-review-since-side-title")
                        .font(type_::MONO_CAPTION)
                        .color(p.accent),
                )
                .child(
                    text(format!(
                        "{} event(s) · {}..{}",
                        tab.since.as_ref().map_or(0, |r| r.event_count),
                        tab.since.as_ref().map_or("", |r| &r.from),
                        tab.since.as_ref().map_or("", |r| &r.to)
                    ))
                    .key("pr-review-since-side-count")
                    .font(type_::MONO_CAPTION)
                    .color(p.text_secondary)
                    .truncate_fade(),
                ),
        )
        .child({
            let mut activity_col = col()
                .key("pr-review-activity")
                .w_full()
                .gap(space::S1)
                .child(
                    text("Activity")
                        .font(type_::MONO_CAPTION)
                        .color(p.text_secondary),
                );
            for (i, entry) in s.pr_review.activity.iter().rev().take(6).enumerate() {
                activity_col = activity_col.child(
                    text(entry.as_str())
                        .key(format!("pr-review-activity-{i}"))
                        .font(type_::MONO_CAPTION)
                        .color(p.text)
                        .truncate_fade(),
                );
            }
            activity_col
        })
        .child(action_button(
            "pr-review-close-tab".to_owned(),
            "Close review tab".to_owned(),
            p,
            |st: &mut State, tx: &mut Tx| {
                if let Some(id) = st.sessions.active_id().cloned() {
                    request_close(st, tx, &id);
                }
            },
        ))
}

/// Confirmation dialogs for PR mutations and worktree cleanup on tab close.
pub fn overlay(s: &State, p: &PaintTokens) -> Option<El> {
    if let Some(prompt) = &s.pr_review.close_prompt {
        return Some(cleanup_dialog(prompt, p));
    }
    let pending = s.pr_review.pending_mutation.as_ref()?;
    let dialog = col()
        .key("pr-review-approval-dialog")
        .role("dialog")
        .label("Approve PR review action")
        .modal(true, |st: &mut State| st.pr_review.cancel_overlays())
        .w(380.0)
        .padding(space::S3)
        .gap(space::S2)
        .radius(p.radius_md)
        .fill(p.overlay_bg)
        .border(1.0, p.card_border)
        .child(
            text("Approve PR review action")
                .key("pr-review-approval-title")
                .font(type_::SECTION)
                .color(p.header_text),
        )
        .child(
            text(pending.description.as_str())
                .key("pr-review-approval-description")
                .font(type_::BODY)
                .color(p.text)
                .wrap(),
        )
        .child(
            text(format!("Account: {}", pending.account_id))
                .key("pr-review-approval-account")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        )
        .child(
            row()
                .key("pr-review-approval-actions")
                .w_full()
                .gap(space::S2)
                .child(action_button(
                    "pr-review-approve-mutation".to_owned(),
                    "Approve & run".to_owned(),
                    p,
                    confirm_mutation,
                ))
                .child(action_button(
                    "pr-review-cancel-mutation".to_owned(),
                    "Cancel".to_owned(),
                    p,
                    cancel_overlays,
                )),
        )
        .child(
            text("mod+alt+shift+6 to approve · Esc to cancel")
                .key("pr-review-approval-hint")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );
    Some(
        el().key("pr-review-approval-scrim")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(p.scrim)
            .center()
            .child(dialog),
    )
}

fn cleanup_dialog(prompt: &PrClosePrompt, p: &PaintTokens) -> El {
    let dialog = col()
        .key("pr-review-cleanup-dialog")
        .role("dialog")
        .label("Confirm PR worktree cleanup")
        .modal(true, |st: &mut State| st.pr_review.cancel_overlays())
        .w(400.0)
        .padding(space::S3)
        .gap(space::S2)
        .radius(p.radius_md)
        .fill(p.overlay_bg)
        .border(1.0, p.card_border)
        .child(
            text("Clean up isolated PR worktree?")
                .key("pr-review-cleanup-title")
                .font(type_::SECTION)
                .color(p.header_text),
        )
        .child(
            text(prompt.title.as_str())
                .key("pr-review-cleanup-session")
                .font(type_::BODY)
                .color(p.text),
        )
        .child(
            text(prompt.worktree_path.as_str())
                .key("pr-review-cleanup-path")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary)
                .truncate_fade(),
        )
        .child(
            row()
                .key("pr-review-cleanup-actions")
                .w_full()
                .gap(space::S2)
                .child(action_button(
                    "pr-review-close-cleanup".to_owned(),
                    "Remove worktree".to_owned(),
                    p,
                    |st: &mut State, tx: &mut Tx| resolve_close(st, tx, true),
                ))
                .child(action_button(
                    "pr-review-close-keep".to_owned(),
                    "Keep worktree".to_owned(),
                    p,
                    |st: &mut State, tx: &mut Tx| resolve_close(st, tx, false),
                ))
                .child(action_button(
                    "pr-review-close-cancel".to_owned(),
                    "Cancel".to_owned(),
                    p,
                    cancel_overlays,
                )),
        );
    el().key("pr-review-cleanup-scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(p.scrim)
        .center()
        .child(dialog)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headless_runtime;
    use rune::Tx;

    fn sample_tab() -> PrReviewTab {
        PrReviewTab {
            number: 7,
            repo_slug: "acme/widget".to_owned(),
            title: "Fix conditional request caching".to_owned(),
            body: "Reuse cached bodies on 304 responses.".to_owned(),
            author: "bob".to_owned(),
            source_branch: "fix/cache".to_owned(),
            target_branch: "main".to_owned(),
            account_id: "github/github.com/alice".to_owned(),
            loaded_by: "github/github.com/alice".to_owned(),
            timeline: vec![
                PrTimelineRow {
                    id: "review:1".to_owned(),
                    summary: "review Approved by alice".to_owned(),
                    is_anchor: true,
                },
                PrTimelineRow {
                    id: "commit:2".to_owned(),
                    summary: "commit head7 Fix ETag".to_owned(),
                    is_anchor: true,
                },
            ],
            files: vec![PrFileRow {
                path: "src/cache.rs".to_owned(),
                status: "Modified".to_owned(),
                additions: 4,
                deletions: 1,
                patch: Some("@@ -1,2 +1,3 @@\n base\n+if-none-match\n".to_owned()),
            }],
            checks: vec![PrCheckRow {
                id: "42".to_owned(),
                name: "unit (Linux)".to_owned(),
                status: "Failure".to_owned(),
                required: true,
                duration_secs: Some(150),
                logs: Some("##[error] cache assertion failed".to_owned()),
            }],
            threads: vec![PrThreadRow {
                id: "comment:99".to_owned(),
                path: "src/cache.rs".to_owned(),
                line: Some(2),
                resolved: false,
                outdated: false,
                comments: vec![PrCommentRow {
                    id: "99".to_owned(),
                    author: "alice".to_owned(),
                    body: "Please guard the header".to_owned(),
                    suggestion: Some("if let Some(etag) = header { return etag; }".to_owned()),
                }],
            }],
            since: Some(PrSinceReview {
                reviewer: "alice".to_owned(),
                from: "c2".to_owned(),
                to: "head7".to_owned(),
                changed: true,
                force_pushes: 0,
                event_count: 2,
                summaries: vec!["commit head7 Fix ETag".to_owned(), "check unit".to_owned()],
            }),
            checkout: Some(PrCheckoutInfo {
                branch: "pr/7".to_owned(),
                worktree_path: "/tmp/widget-pr-7".to_owned(),
                fetched_ref: "refs/remotes/origin/pr/7".to_owned(),
                editable: false,
                tracking: "local only".to_owned(),
                added_remote: None,
            }),
            loaded: true,
            ..PrReviewTab::default()
        }
    }

    fn state_with_pr(tab: PrReviewTab) -> State {
        let mut s = State::new(0);
        let mut session = Session::new(
            SessionKind::PullRequest,
            "#7 Fix conditional request caching".to_owned(),
            RepoId::new("acme/widget"),
            0,
        );
        session.id = SessionId::new("pr-7");
        session.pr_number = Some(7);
        session.forge = Some(ForgeKind::GitHub);
        session.lanes.push(SessionLane::new("pr/7", "PR 7"));
        let _ = s.sessions.add(session);
        s.pr_review.tabs.insert(SessionId::new("pr-7"), tab);
        s.pr_review.accounts.push(PrAccount {
            id: "github/github.com/alice".to_owned(),
            login: "alice".to_owned(),
        });
        s.pr_review.active_account = Some("github/github.com/alice".to_owned());
        s.view = ViewId::PullRequest;
        s
    }

    #[test]
    fn checkout_spec_handles_fork_and_maintainer_edit_outside_main_tree() {
        let main_root = Path::new("/tmp/widget-main");
        let mut tab = sample_tab();
        tab.fork_repo = Some("contributor/widget".to_owned());
        tab.fork_url = Some("/tmp/fork.git".to_owned());
        tab.editable = false;
        let spec = tab.checkout_spec(main_root);
        assert_eq!(spec.head, PrHeadSource::fork("/tmp/fork.git", "fix/cache"));
        assert!(!spec.editable);
        assert_eq!(spec.branch, "pr/7");
        assert!(!spec.worktree_path.starts_with(main_root));

        tab.editable = true;
        let spec = tab.checkout_spec(main_root);
        assert!(spec.editable);
        assert_eq!(spec.head, PrHeadSource::fork("/tmp/fork.git", "fix/cache"));

        let mut same_repo = sample_tab();
        same_repo.checkout = None;
        same_repo.editable = true;
        assert_eq!(
            same_repo.checkout_spec(main_root).head,
            PrHeadSource::remote_branch("fix/cache")
        );
        same_repo.editable = false;
        same_repo.source_branch.clear();
        assert_eq!(
            same_repo.checkout_spec(main_root).head,
            PrHeadSource::pull_ref(7)
        );
    }

    #[test]
    fn mutations_require_matching_account_and_approval() {
        let mut tab = sample_tab();
        tab.loaded_by = "github/github.com/bob".to_owned();
        let mut s = state_with_pr(tab);
        let mut tx = Tx::default();
        request_mutation(
            &mut s,
            &mut tx,
            SessionAction::CheckoutPr,
            PrMutationKind::Checkout,
            "Create isolated worktree".to_owned(),
            "pr_review.confirm",
        );
        assert!(s.pr_review.pending_mutation.is_none());
        assert!(s.status.contains("Account mismatch"), "{}", s.status);

        if let Some(tab) = s.pr_review.tabs.get_mut(&SessionId::new("pr-7")) {
            tab.loaded_by = "github/github.com/alice".to_owned();
        }
        request_mutation(
            &mut s,
            &mut tx,
            SessionAction::CheckoutPr,
            PrMutationKind::Checkout,
            "Create isolated worktree".to_owned(),
            "pr_review.confirm",
        );
        assert!(s.pr_review.pending_mutation.is_some());
        assert!(s.pr_review.has_overlay());
        cancel_overlays(&mut s, &mut tx);
        assert!(!s.pr_review.has_overlay());
    }

    #[test]
    fn close_prompt_requires_explicit_cleanup_confirmation() {
        let mut s = state_with_pr(sample_tab());
        let mut tx = Tx::default();
        let id = SessionId::new("pr-7");
        request_close(&mut s, &mut tx, &id);
        assert!(
            s.sessions.find(&id).is_some(),
            "tab closed without confirmation"
        );
        assert_eq!(
            s.pr_review
                .close_prompt
                .as_ref()
                .map(|p| p.worktree_path.as_str()),
            Some("/tmp/widget-pr-7")
        );
        cancel_overlays(&mut s, &mut tx);
        assert!(s.sessions.find(&id).is_some());
        assert!(s.pr_review.close_prompt.is_none());
    }

    #[test]
    fn review_state_serializes_without_tokens() {
        let state = state_with_pr(sample_tab()).pr_review;
        let json = serde_json::to_string(&state).expect("serialize PR review state");
        assert!(!json.contains("ghu_"), "token leaked into state");
        let decoded: PrReviewState = serde_json::from_str(&json).expect("deserialize state");
        assert_eq!(decoded.tabs.len(), 1);
        assert_eq!(decoded.accounts.len(), 1);
    }

    fn visual_state(section: PrSection) -> State {
        let mut s = state_with_pr(sample_tab());
        let mut lane = Session::new(
            SessionKind::BranchLane,
            "local-lane".to_owned(),
            RepoId::new("acme/widget"),
            0,
        );
        lane.id = SessionId::new("local-lane");
        let _ = s.sessions.add(lane);
        let _ = s.sessions.switch(&SessionId::new("pr-7"));
        s.pr_review.section = section;
        s.pr_review.selected_check = Some("42".to_owned());
        s.pr_review.selected_thread = Some("comment:99".to_owned());
        s.changes.entries.push(crate::changes::ChangeEntry {
            path: "src/cache.rs".to_owned(),
            section: crate::changes::ChangeSection::Unstaged,
            status: hallmark_core::FileStatus::Modified,
            staged: Default::default(),
            unstaged: Default::default(),
            binary: false,
            conflicted: false,
            rename_from: None,
            additions: 4,
            deletions: 1,
            hunks: 1,
            lines: 5,
            bytes: 64,
            too_large: false,
        });
        s
    }

    fn assert_no_warnings(tree: &str, section: PrSection) {
        let full: serde_json::Value = serde_json::from_str(tree).expect("parse tree JSON");
        assert!(
            full["warnings"].as_array().is_none_or(|w| w.is_empty()),
            "layout warnings in {section:?}: {tree}"
        );
    }

    #[test]
    fn headless_frame_renders_all_pr_review_sections_without_warnings() {
        let rt = headless_runtime(visual_state(PrSection::Detail));
        let tree = rt.accessibility_json().to_string();
        for key in [
            "pr-review-view",
            "pr-review-toolbar",
            "pr-review-title",
            "pr-review-account-0",
            "pr-review-cleanup",
            "pr-review-since-summary",
            "pr-review-body-text",
            "pr-review-row-0",
        ] {
            assert!(tree.contains(key), "missing {key} in {tree}");
        }
        assert!(
            tree.contains("Approved by alice"),
            "timeline missing: {tree}"
        );
        assert_no_warnings(&tree, PrSection::Detail);

        for (section, expected) in [
            (PrSection::Files, "Inspect src/cache.rs"),
            (PrSection::Ci, "unit (Linux)"),
            (PrSection::Threads, "Please guard the header"),
            (PrSection::Since, "commit head7 Fix ETag"),
            (PrSection::Compare, "pr-review-compare-lane-0"),
        ] {
            let rt = headless_runtime(visual_state(section));
            let tree = rt.accessibility_json().to_string();
            assert!(
                tree.contains(expected),
                "missing {expected} in {section:?}: {tree}"
            );
            if section != PrSection::Compare {
                assert!(tree.contains("pr-review-row-0"), "virtual rows missing");
            }
            assert_no_warnings(&tree, section);
            match section {
                PrSection::Ci => assert!(tree.contains("pr-review-log-line-0")),
                PrSection::Files => assert!(tree.contains("pr-review-patch-line-0")),
                PrSection::Threads => {
                    assert!(tree.contains("pr-review-comment-input"));
                    assert!(tree.contains("pr-review-suggestion-input"));
                    assert!(tree.contains("pr-review-apply-suggestion"));
                }
                _ => {}
            }
        }
    }
}

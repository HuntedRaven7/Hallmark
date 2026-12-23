//! GitHub REST wire payloads and mapping onto `hallmark-core` / PR detail types.
//!
//! All structs are intentionally permissive: GitHub omits optional fields on some endpoints
//! and returns extra fields not modeled here. Every mapping is pure and unit-testable from
//! recorded JSON fixtures; no credentials or tokens appear in any wire payload.

use serde::{Deserialize, Serialize};

use hallmark_core::{
    Author, CheckRun, CheckStatus, Comment, CommitId, Diff, DiffSide, PullRequest, ReviewState,
    Reviewer,
};

use super::timeline::{ChangedFile, PrCommit, PrDetail, timeline_anchors};

/// GitHub `User` object. `login` is used as the canonical normalized identity.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserWire {
    pub login: String,
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub html_url: Option<String>,
}

/// Convert a GitHub user to the shared [`Author`], using `login` as `name`.
pub fn user_to_author(user: &UserWire) -> Author {
    Author {
        name: user.login.clone(),
        email: user.email.clone().unwrap_or_default(),
    }
}

/// GitHub `Label` object (or a bare string in some endpoints).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LabelWire {
    Object { name: String },
    Name(String),
}

impl LabelWire {
    pub fn name(&self) -> &str {
        match self {
            Self::Object { name } => name,
            Self::Name(name) => name,
        }
    }
}

/// GitHub `pulls` list / single-PR payload.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrWire {
    #[serde(default)]
    pub id: Option<u64>,
    pub number: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub draft: Option<bool>,
    #[serde(default)]
    pub mergeable: Option<bool>,
    #[serde(default)]
    pub html_url: Option<String>,
    #[serde(default)]
    pub user: Option<UserWire>,
    #[serde(default)]
    pub head: Option<RefWire>,
    #[serde(default)]
    pub base: Option<RefWire>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub merge_commit_sha: Option<String>,
    #[serde(default)]
    pub labels: Vec<LabelWire>,
    #[serde(default)]
    pub assignees: Vec<UserWire>,
    #[serde(default)]
    pub requested_reviewers: Vec<UserWire>,
}

/// GitHub `head` / `base` ref payload.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefWire {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default, rename = "ref")]
    pub name: String,
    #[serde(default)]
    pub sha: String,
    #[serde(default)]
    pub user: Option<UserWire>,
    #[serde(default)]
    pub repo: Option<RepoWire>,
}

impl RefWire {
    /// Canonical `owner/name` for fork-origin PRs.
    pub fn repo_slug(&self) -> Option<String> {
        self.repo.as_ref().and_then(|repo| repo.full_name.clone())
    }
}

/// GitHub minimal repository object on a PR ref.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoWire {
    #[serde(default)]
    pub full_name: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub owner: Option<UserWire>,
    #[serde(default)]
    pub html_url: Option<String>,
}

/// GitHub `pull request review` payload.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewWire {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub user: Option<UserWire>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub submitted_at: Option<String>,
    #[serde(default)]
    pub commit_id: Option<String>,
    #[serde(default)]
    pub html_url: Option<String>,
}

/// GitHub issue comment or inline review comment payload.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentWire {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub user: Option<UserWire>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub line: Option<u64>,
    #[serde(default)]
    pub original_line: Option<u64>,
    #[serde(default)]
    pub side: Option<String>,
    #[serde(default)]
    pub diff_hunk: Option<String>,
    #[serde(default)]
    pub in_reply_to_id: Option<u64>,
    #[serde(default)]
    pub pull_request_review_id: Option<u64>,
    #[serde(default)]
    pub html_url: Option<String>,
}

/// GitHub `/pulls/{n}/files` entry.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFileWire {
    pub filename: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub additions: Option<u64>,
    #[serde(default)]
    pub deletions: Option<u64>,
    #[serde(default)]
    pub changes: Option<u64>,
    #[serde(default)]
    pub patch: Option<String>,
    #[serde(default)]
    pub previous_filename: Option<String>,
}

/// File status values returned by GitHub's changed-files endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimelineEventKind {
    Added,
    Removed,
    Modified,
    Renamed,
    Copied,
    Changed,
    Unchanged,
}

/// GitHub `/pulls/{n}/commits` entry.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitWire {
    pub sha: String,
    #[serde(default)]
    pub html_url: Option<String>,
    #[serde(default)]
    pub commit: Option<CommitInnerWire>,
    #[serde(default)]
    pub author: Option<UserWire>,
    #[serde(default)]
    pub committer: Option<UserWire>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitInnerWire {
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub author: Option<GitIdentityWire>,
    #[serde(default)]
    pub committer: Option<GitIdentityWire>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitIdentityWire {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub date: Option<String>,
}

/// GitHub `/issues/{n}/timeline` event.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueEventWire {
    pub id: u64,
    #[serde(default)]
    pub event: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub actor: Option<UserWire>,
    #[serde(default)]
    pub commit_id: Option<String>,
    #[serde(default)]
    pub commit_url: Option<String>,
    #[serde(default)]
    pub html_url: Option<String>,
    #[serde(default)]
    pub commit: Option<IssueEventCommitWire>,
    #[serde(default)]
    pub commit_message: Option<String>,
    #[serde(default)]
    pub label: Option<LabelWire>,
    #[serde(default)]
    pub assignee: Option<UserWire>,
    #[serde(default)]
    pub requested_reviewer: Option<UserWire>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueEventCommitWire {
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub sha: Option<String>,
}

/// GitHub `/commits/{sha}/check-runs` envelope.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRunsWire {
    #[serde(default)]
    pub total_count: Option<u64>,
    #[serde(default)]
    pub check_runs: Vec<CheckRunWire>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRunWire {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub conclusion: Option<String>,
    #[serde(default)]
    pub html_url: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub completed_at: Option<String>,
    #[serde(default)]
    pub output: Option<CheckOutputWire>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckOutputWire {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
}

/// GitHub `/commits/{sha}/status` envelope (legacy commit statuses).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CombinedStatusWire {
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub statuses: Vec<StatusWire>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusWire {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub context: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub target_url: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

/// GitHub `/user` payload used when an account ID has no login.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserResponseWire {
    pub login: String,
}

/// Map GitHub PR state + draft flag onto the normalized [`ReviewState`].
pub fn map_pr_state(state: &str, draft: bool) -> ReviewState {
    if draft {
        return ReviewState::Draft;
    }
    match state {
        "open" => ReviewState::Open,
        "closed" => ReviewState::Closed,
        "merged" => ReviewState::Merged,
        _ => ReviewState::None,
    }
}

/// Map GitHub review states onto normalized [`ReviewState`].
pub fn map_review_state(state: &str) -> ReviewState {
    match state {
        "APPROVED" => ReviewState::Approved,
        "CHANGES_REQUESTED" => ReviewState::ChangesRequested,
        "DISMISSED" | "COMMENTED" | "PENDING" => ReviewState::None,
        _ => ReviewState::None,
    }
}

/// Map GitHub check-run / legacy status values onto normalized [`CheckStatus`].
pub fn map_check_status(status: Option<&str>, conclusion: Option<&str>) -> CheckStatus {
    match status.unwrap_or("").to_ascii_lowercase().as_str() {
        "in_progress" => return CheckStatus::Running,
        "queued" | "waiting" | "pending" | "requested" => return CheckStatus::Pending,
        _ => {}
    }
    match conclusion.unwrap_or("").to_ascii_lowercase().as_str() {
        "success" | "neutral" => CheckStatus::Success,
        "failure" | "action_required" | "startup_failure" | "error" => CheckStatus::Failure,
        "timed_out" => CheckStatus::TimedOut,
        "cancelled" => CheckStatus::Cancelled,
        "skipped" | "stale" => CheckStatus::Skipped,
        _ => CheckStatus::Pending,
    }
}

/// Normalize GitHub check runs and legacy commit statuses into one deduplicated list.
pub fn parse_check_runs(runs: &CheckRunsWire, combined: &CombinedStatusWire) -> Vec<CheckRun> {
    let mut out: Vec<CheckRun> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for run in &runs.check_runs {
        let status = map_check_status(run.status.as_deref(), run.conclusion.as_deref());
        seen.insert(run.name.clone());
        out.push(CheckRun {
            id: run.id.to_string(),
            name: run.name.clone(),
            status,
            conclusion: run.conclusion.clone(),
            url: run.html_url.clone(),
            started_at: run.started_at.as_deref().and_then(super::parse_timestamp),
            completed_at: run.completed_at.as_deref().and_then(super::parse_timestamp),
        });
    }
    for status in &combined.statuses {
        let name = status
            .context
            .clone()
            .unwrap_or_else(|| format!("status:{}", status.id.unwrap_or(0)));
        if seen.contains(&name) {
            continue;
        }
        let normalized = map_check_status(Some("completed"), status.state.as_deref());
        let ts = status
            .updated_at
            .as_deref()
            .or(status.created_at.as_deref())
            .and_then(super::parse_timestamp);
        out.push(CheckRun {
            id: status
                .id
                .map(|id| format!("status:{id}"))
                .unwrap_or_else(|| format!("status:{name}")),
            name,
            status: normalized,
            conclusion: status.state.clone(),
            url: status.target_url.clone(),
            started_at: status
                .created_at
                .as_deref()
                .and_then(super::parse_timestamp),
            completed_at: ts,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    out
}

/// Whether a check list contains a failing or timed-out check.
pub fn has_failing_checks(checks: &[CheckRun]) -> bool {
    checks
        .iter()
        .any(|c| matches!(c.status, CheckStatus::Failure | CheckStatus::TimedOut))
}

/// Normalize GitHub issue and inline review comments into `hallmark_core::Comment`.
pub fn parse_comments(comments: &[CommentWire]) -> Vec<Comment> {
    let mut out: Vec<Comment> = comments
        .iter()
        .map(|c| {
            let body = c.body.clone().unwrap_or_default();
            let thread_id = c
                .pull_request_review_id
                .map(|id| format!("review:{id}"))
                .or_else(|| c.in_reply_to_id.map(|id| format!("comment:{id}")))
                .or_else(|| {
                    c.id.map(|id| format!("comment:{id}"))
                        .filter(|_| c.path.is_some())
                });
            let side =
                c.side
                    .as_deref()
                    .and_then(|side| match side.to_ascii_lowercase().as_str() {
                        "left" | "old" => Some(DiffSide::Old),
                        "right" | "new" => Some(DiffSide::New),
                        _ => None,
                    });
            Comment {
                id: c.id.map(|id| id.to_string()).unwrap_or_default(),
                author: c.user.as_ref().map(user_to_author).unwrap_or_default(),
                body: body.clone(),
                created_at: c
                    .created_at
                    .as_deref()
                    .and_then(super::parse_timestamp)
                    .unwrap_or(0),
                thread_id,
                path: c.path.clone(),
                line: c.line.or(c.original_line),
                side,
                suggestion: extract_suggestion(&body),
                resolved: None,
            }
        })
        .collect();
    out.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

/// Extract the body of a ```` ```suggestion ... ``` ```` fenced block, when present.
pub fn extract_suggestion(body: &str) -> Option<String> {
    let lines: Vec<&str> = body.lines().collect();
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("```suggestion") {
            if rest.trim() == "diff" {
                return None; // multi-file suggestion diffs are handled by issue #46
            }
            let mut block = Vec::new();
            for next in lines.iter().skip(index + 1) {
                if next.trim().starts_with("```") {
                    return Some(block.join("\n"));
                }
                block.push(*next);
            }
        }
    }
    None
}

/// Derive reviewers from `requested_reviewers` and the latest review decision per user.
pub fn parse_reviewers(pr: &PrWire, reviews: &[ReviewWire]) -> Vec<Reviewer> {
    let mut by_login: std::collections::BTreeMap<String, Reviewer> =
        std::collections::BTreeMap::new();
    for user in &pr.requested_reviewers {
        if user.login.is_empty() {
            continue;
        }
        by_login.insert(
            user.login.clone(),
            Reviewer {
                login: user.login.clone(),
                display_name: user.name.clone(),
                state: ReviewState::None,
            },
        );
    }
    for review in reviews {
        let Some(user) = &review.user else { continue };
        if user.login.is_empty() {
            continue;
        }
        let state = review
            .state
            .as_deref()
            .map(map_review_state)
            .unwrap_or(ReviewState::None);
        by_login.insert(
            user.login.clone(),
            Reviewer {
                login: user.login.clone(),
                display_name: user.name.clone().or_else(|| {
                    by_login
                        .get(&user.login)
                        .and_then(|r| r.display_name.clone())
                }),
                state,
            },
        );
    }
    by_login.into_values().collect()
}

/// Convert a GitHub `PrWire` into the shared normalized [`PullRequest`].
pub fn parse_pr(
    pr: &PrWire,
    reviewers: Vec<Reviewer>,
    comments: Vec<Comment>,
    checks: Vec<CheckRun>,
    diff: Diff,
) -> PullRequest {
    let draft = pr.draft.unwrap_or(false) || pr.state == "draft";
    let head = pr.head.as_ref();
    let base = pr.base.as_ref();
    let head_repo = head.and_then(RefWire::repo_slug);
    let base_repo = base.and_then(RefWire::repo_slug);
    let source_repo = head_repo.filter(|slug| {
        base_repo
            .as_deref()
            .map(|base| !slug.eq_ignore_ascii_case(base))
            .unwrap_or(false)
    });
    PullRequest {
        id: pr
            .id
            .map(|id| id.to_string())
            .unwrap_or_else(|| pr.number.to_string()),
        number: pr.number,
        title: pr.title.clone(),
        body: pr.body.clone().unwrap_or_default(),
        state: map_pr_state(&pr.state, draft),
        author: pr.user.as_ref().map(user_to_author).unwrap_or_default(),
        source_branch: head.map(|h| h.name.clone()).unwrap_or_default(),
        target_branch: base.map(|b| b.name.clone()).unwrap_or_default(),
        source_repo,
        base_commit: CommitId(base.map(|b| b.sha.clone()).unwrap_or_default()),
        head_commit: CommitId(head.map(|h| h.sha.clone()).unwrap_or_default()),
        url: pr.html_url.clone().unwrap_or_default(),
        draft,
        mergeable: pr.mergeable,
        reviewers,
        comments,
        checks,
        updated_at: pr.updated_at.as_deref().and_then(super::parse_timestamp),
        diff,
    }
}

/// Convert GitHub `/pulls/{n}/files` entries into [`ChangedFile`] values.
pub fn parse_changed_files(files: &[ChangedFileWire]) -> Vec<ChangedFile> {
    files
        .iter()
        .map(|f| {
            let status = f
                .status
                .as_deref()
                .map(parse_file_status)
                .unwrap_or(hallmark_core::FileStatus::Modified);
            ChangedFile {
                path: f.filename.clone(),
                status,
                additions: f.additions.unwrap_or(0),
                deletions: f.deletions.unwrap_or(0),
                changes: f
                    .changes
                    .unwrap_or_else(|| f.additions.unwrap_or(0) + f.deletions.unwrap_or(0)),
                patch: f.patch.clone(),
                previous_path: f.previous_filename.clone(),
            }
        })
        .collect()
}

fn parse_file_status(raw: &str) -> hallmark_core::FileStatus {
    serde_json::from_value::<TimelineEventKind>(serde_json::Value::String(raw.to_owned()))
        .map(Into::into)
        .unwrap_or(hallmark_core::FileStatus::Modified)
}

/// Convert GitHub `/pulls/{n}/commits` entries into [`PrCommit`] values (oldest first).
pub fn parse_commits(commits: &[CommitWire]) -> Vec<PrCommit> {
    commits
        .iter()
        .map(|c| {
            let inner = c.commit.as_ref();
            let git_author = inner.and_then(|i| i.author.as_ref());
            let author = c
                .author
                .as_ref()
                .map(user_to_author)
                .or_else(|| {
                    git_author.map(|g| Author {
                        name: g.name.clone().unwrap_or_default(),
                        email: g.email.clone().unwrap_or_default(),
                    })
                })
                .unwrap_or_default();
            let committed_at = inner
                .and_then(|i| i.committer.as_ref())
                .and_then(|g| g.date.as_deref())
                .or_else(|| git_author.and_then(|g| g.date.as_deref()))
                .and_then(super::parse_timestamp)
                .unwrap_or(0);
            PrCommit {
                sha: CommitId(c.sha.clone()),
                message: inner.and_then(|i| i.message.clone()).unwrap_or_default(),
                author,
                committed_at,
                url: c.html_url.clone(),
            }
        })
        .collect()
}

/// Build a complete [`PrDetail`] from the normalized pieces of a GitHub PR.
pub fn build_pr_detail(
    pr: PullRequest,
    labels: Vec<String>,
    changed_files: Vec<ChangedFile>,
    commits: Vec<PrCommit>,
    timeline: Vec<super::timeline::TimelineEvent>,
) -> PrDetail {
    let anchors = timeline_anchors(&timeline, &pr.head_commit);
    PrDetail {
        pr,
        labels,
        changed_files,
        commits,
        timeline,
        anchors,
    }
}

/// Labels on a `PrWire` as plain strings.
pub fn label_names(labels: &[LabelWire]) -> Vec<String> {
    labels.iter().map(|l| l.name().to_owned()).collect()
}

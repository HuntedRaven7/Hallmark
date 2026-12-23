//! Normalized PR detail and ordered timeline with "what changed since last review" anchors (#43).
//!
//! [`PrDetail`] wraps the shared [`hallmark_core::PullRequest`] with labels, changed files,
//! commits, an ordered [`TimelineEvent`] stream and [`TimelineAnchor`]s. All types derive
//! `Serialize`/`Deserialize` so recorded fixtures and UI state use one vocabulary across forges.

use serde::{Deserialize, Serialize};

use hallmark_core::{
    Author, CheckRun, Comment, CommitId, Diff, FileStatus, PullRequest, ReviewState,
};

use super::rest::{CommitWire, IssueEventWire, ReviewWire, TimelineEventKind as WireKind};

/// One file in a PR's changed-files list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    /// Repo-relative `/`-separated path (destination path for renames).
    pub path: String,
    pub status: FileStatus,
    pub additions: u64,
    pub deletions: u64,
    pub changes: u64,
    /// Unified diff patch for this file, when GitHub returns one.
    pub patch: Option<String>,
    /// Original path for renamed files.
    pub previous_path: Option<String>,
}

/// One commit on the PR head branch, oldest first in [`PrDetail::commits`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrCommit {
    pub sha: CommitId,
    pub message: String,
    pub author: Author,
    /// Unix seconds.
    pub committed_at: i64,
    pub url: Option<String>,
}

/// Normalized kind of a timeline event, ordered by preserving the forge's sequence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TimelineEventKind {
    Commit {
        sha: CommitId,
        message: String,
    },
    Review {
        state: ReviewState,
        body: String,
    },
    Comment {
        comment: Comment,
    },
    Check {
        check: CheckRun,
    },
    LabelChanged {
        added: Vec<String>,
        removed: Vec<String>,
    },
    AssigneeChanged {
        added: Vec<String>,
        removed: Vec<String>,
    },
    ReviewRequested {
        reviewer: String,
    },
    ReviewRequestRemoved {
        reviewer: String,
    },
    /// A push that rewrote head history (force-push or rebase).
    ForcePush {
        from: CommitId,
        to: CommitId,
    },
    /// An ordinary head push.
    Push {
        from: CommitId,
        to: CommitId,
    },
    Merged {
        merge_commit: Option<CommitId>,
    },
    Closed,
    Reopened,
    DraftChanged {
        draft: bool,
    },
}

/// A single event in a PR's ordered timeline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineEvent {
    /// Stable opaque event id (e.g. `"issue_event:123"`, `"review:9"`).
    pub id: String,
    pub kind: TimelineEventKind,
    /// Unix seconds (0 when the forge did not provide a timestamp).
    pub timestamp: i64,
    pub author: Option<Author>,
    /// Head commit SHA at this event, when known; used for review anchors.
    pub head: Option<CommitId>,
    /// True for events that change what needs to be reviewed (reviews, pushes, force-pushes).
    pub is_anchor: bool,
    pub summary: Option<String>,
    pub url: Option<String>,
}

/// Why a timeline event is a "what changed since last review" anchor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimelineAnchorKind {
    /// A reviewer's latest review decision.
    LastReview,
    /// A new head push or force-push after a review.
    HeadAdvanced,
    /// Current head of the PR.
    CurrentHead,
}

/// A point in the timeline to which the diff can be anchored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineAnchor {
    pub kind: TimelineAnchorKind,
    pub event_id: String,
    pub head: CommitId,
    pub timestamp: i64,
    pub author: Option<Author>,
}

/// Normalized PR detail in one place: description, refs, checks, files, commits and timeline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrDetail {
    /// Shared normalized PR model (title, body, author, base/head refs, state, draft,
    /// mergeable, reviewers, comments, checks, diff).
    pub pr: PullRequest,
    /// Repository labels, in GitHub order.
    pub labels: Vec<String>,
    pub changed_files: Vec<ChangedFile>,
    /// Commits on the PR head, oldest first.
    pub commits: Vec<PrCommit>,
    /// Ordered timeline events, oldest first.
    pub timeline: Vec<TimelineEvent>,
    /// Anchors derived from [`Self::timeline`] for "since last review" views.
    pub anchors: Vec<TimelineAnchor>,
}

/// The range to review for one person, derived from timeline anchors.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewAnchor {
    /// Login of the reviewer whose last review defines the start of the range.
    pub reviewer: String,
    /// Head SHA at that review (or [`PullRequest::base_commit`] if they never reviewed).
    pub from: CommitId,
    /// Current head SHA.
    pub to: CommitId,
    /// Event id of the reviewer's last review, if any.
    pub review_event_id: Option<String>,
    /// Whether anything changed since that review.
    pub changed: bool,
    /// Number of force-pushes between the review and the current head.
    pub force_pushes: usize,
    /// Timeline events strictly after the review (or all events when no review exists).
    pub events: Vec<TimelineEvent>,
}

impl PrDetail {
    /// Compute the "what changed since my last review" range for `reviewer`.
    ///
    /// The start is the head commit recorded at the reviewer's most recent `Review`
    /// event, or the PR's base commit if they have not reviewed yet. Force-pushes and
    /// head commits after that point are surfaced in [`ReviewAnchor::events`] so issue #50
    /// can render a range diff that survives rebases.
    pub fn since_last_review(&self, reviewer: &str) -> ReviewAnchor {
        let mut current_head = self.pr.base_commit.clone();
        let mut last_review_index: Option<usize> = None;
        let mut last_review_head: Option<CommitId> = None;
        let mut last_review_event_id: Option<String> = None;

        for (index, event) in self.timeline.iter().enumerate() {
            let is_review_by = |author: &Option<Author>| -> bool {
                author
                    .as_ref()
                    .is_some_and(|a| a.name.eq_ignore_ascii_case(reviewer))
            };
            if matches!(event.kind, TimelineEventKind::Review { .. }) && is_review_by(&event.author)
            {
                last_review_index = Some(index);
                last_review_head = Some(event.head.clone().unwrap_or_else(|| current_head.clone()));
                last_review_event_id = Some(event.id.clone());
            }
            if let Some(head) = &event.head
                && matches!(
                    event.kind,
                    TimelineEventKind::Review { .. }
                        | TimelineEventKind::Commit { .. }
                        | TimelineEventKind::Push { .. }
                        | TimelineEventKind::ForcePush { .. }
                )
            {
                current_head = head.clone();
            } else if let TimelineEventKind::Commit { sha, .. } = &event.kind {
                current_head = sha.clone();
            }
        }

        let from = last_review_head.unwrap_or_else(|| self.pr.base_commit.clone());
        let to = self.pr.head_commit.clone();
        let changed = from != to;
        let events = match last_review_index {
            Some(index) => self.timeline[index + 1..].to_vec(),
            None => self.timeline.clone(),
        };
        let force_pushes = events
            .iter()
            .filter(|event| matches!(event.kind, TimelineEventKind::ForcePush { .. }))
            .count();
        ReviewAnchor {
            reviewer: reviewer.to_owned(),
            from,
            to,
            review_event_id: last_review_event_id,
            changed,
            force_pushes,
            events,
        }
    }

    /// Timeline events after `event_id`, empty if the event is unknown or last.
    pub fn timeline_since(&self, event_id: &str) -> &[TimelineEvent] {
        match self.timeline.iter().position(|event| event.id == event_id) {
            Some(index) => &self.timeline[index + 1..],
            None => &[],
        }
    }
}

/// Convert GitHub changed files into the shared normalized [`Diff`].
pub fn diff_from_changed_files(files: &[ChangedFile]) -> Diff {
    use hallmark_core::{BinaryDiff, FileDiff, Rename};

    let mut out = Vec::with_capacity(files.len());
    for file in files {
        let hunks = file
            .patch
            .as_deref()
            .map(parse_unified_hunks)
            .unwrap_or_default();
        let binary =
            if file.patch.is_none() && file.changes == 0 && file.status == FileStatus::Modified {
                Some(BinaryDiff {
                    old_size: None,
                    new_size: None,
                    content_differs: false,
                })
            } else {
                None
            };
        let rename = file.previous_path.as_ref().map(|from| Rename {
            from: from.clone(),
            to: file.path.clone(),
            similarity: None,
        });
        let mode_change_only = file.patch.is_none() && file.changes == 0 && binary.is_none();
        let mut normalized = FileDiff {
            path: file.path.clone(),
            status: file.status,
            old_mode: None,
            new_mode: None,
            rename,
            binary,
            hunks,
            mode_change_only,
        };
        // Keep the shared Diff invariants valid even for malformed forge patches.
        if normalized.binary.is_some() || normalized.mode_change_only {
            normalized.hunks.clear();
        }
        if !matches!(normalized.status, FileStatus::Renamed | FileStatus::Copied) {
            normalized.rename = None;
        }
        if normalized.validate().is_err() {
            normalized.hunks.clear();
            normalized.rename = None;
            normalized.mode_change_only = file.patch.is_none() && file.changes == 0;
            if normalized.validate().is_err() {
                continue;
            }
        }
        out.push(normalized);
    }
    Diff {
        files: out,
        truncated: false,
    }
}

/// Parse unified diff hunks (`@@ -a,b +c,d @@`) into normalized [`Hunk`] values.
///
/// Unparseable hunks are skipped defensively; every returned hunk satisfies
/// [`Hunk::validate`].
pub fn parse_unified_hunks(patch: &str) -> Vec<hallmark_core::Hunk> {
    use hallmark_core::{Hunk, LineKind};

    struct HunkBuilder {
        old_start: u64,
        new_start: u64,
        header: String,
        lines: Vec<(LineKind, String)>,
    }

    let mut hunks = Vec::new();
    let mut current: Option<HunkBuilder> = None;

    let flush = |current: &mut Option<HunkBuilder>, hunks: &mut Vec<Hunk>| {
        let Some(builder) = current.take() else {
            return;
        };
        if builder.lines.is_empty() {
            return;
        }
        let refs: Vec<(LineKind, &str)> = builder
            .lines
            .iter()
            .map(|(kind, text)| (*kind, text.as_str()))
            .collect();
        let hunk = Hunk::from_parts(
            builder.old_start,
            builder.new_start,
            Some(builder.header),
            &refs,
        );
        if hunk.validate().is_ok() {
            hunks.push(hunk);
        }
    };

    for line in patch.split('\n') {
        if let Some(header) = line.strip_prefix("@@ ") {
            flush(&mut current, &mut hunks);
            if let Some((ranges, context)) = header.split_once("@@") {
                let mut parts = ranges.split_whitespace();
                let old = parts.next().and_then(parse_hunk_range);
                let new = parts.next().and_then(parse_hunk_range);
                if let (Some((old_start, _)), Some((new_start, _))) = (old, new) {
                    current = Some(HunkBuilder {
                        old_start,
                        new_start,
                        header: format!("@@ {} @@{}", ranges.trim(), context.trim_end()),
                        lines: Vec::new(),
                    });
                }
            }
            continue;
        }
        let Some(state) = current.as_mut().map(|builder| &mut builder.lines) else {
            continue;
        };
        let Some(prefix) = line.chars().next() else {
            continue;
        };
        match prefix {
            '+' => state.push((LineKind::Added, line[1..].to_owned())),
            '-' => state.push((LineKind::Removed, line[1..].to_owned())),
            ' ' => state.push((LineKind::Context, line[1..].to_owned())),
            '\\' => {} // "\ No newline at end of file"
            _ => {}
        }
    }
    flush(&mut current, &mut hunks);
    hunks
}

fn parse_hunk_range(raw: &str) -> Option<(u64, u64)> {
    let raw = raw.strip_prefix('-').or_else(|| raw.strip_prefix('+'))?;
    let (start, count) = match raw.split_once(',') {
        Some((s, c)) => (s.parse::<u64>().ok()?, c.parse::<u64>().ok()?),
        None => (raw.parse::<u64>().ok()?, 1),
    };
    Some((start, count))
}

/// Normalize raw GitHub issue-timeline events, reviews and check runs into one ordered stream.
pub fn normalize_timeline(
    events: &[IssueEventWire],
    checks: &[CheckRun],
    commits: &[CommitWire],
    reviews: &[ReviewWire],
    current_head: &CommitId,
) -> Vec<TimelineEvent> {
    let mut out: Vec<TimelineEvent> = Vec::new();
    let mut head: CommitId = CommitId::default();
    let mut seen_commits = std::collections::BTreeSet::<CommitId>::new();
    let reviews_by_login: std::collections::BTreeMap<&str, &ReviewWire> = reviews
        .iter()
        .filter_map(|r| r.user.as_ref().map(|u| (u.login.as_str(), r)))
        .collect();

    for event in events.iter() {
        let timestamp = event
            .created_at
            .as_deref()
            .and_then(super::parse_timestamp)
            .unwrap_or(0);
        let author = event.actor.as_ref().map(super::rest::user_to_author);
        let id = format!("issue_event:{}", event.id);
        let event_head = event
            .commit_id
            .clone()
            .filter(|s| !s.is_empty())
            .map(CommitId);
        let raw_kind = event.event.as_deref().unwrap_or("");
        let (kind, is_anchor) = match raw_kind {
            "committed" => {
                if let Some(sha) = &event_head {
                    seen_commits.insert(sha.clone());
                }
                let message = event
                    .commit_message
                    .clone()
                    .or_else(|| event.commit.as_ref().and_then(|c| c.message.clone()))
                    .unwrap_or_default();
                let sha = event_head.clone().unwrap_or_default();
                (TimelineEventKind::Commit { sha, message }, true)
            }
            "reviewed" => (
                TimelineEventKind::Review {
                    state: event
                        .state
                        .as_deref()
                        .map(super::rest::map_review_state)
                        .unwrap_or(ReviewState::None),
                    body: String::new(),
                },
                true,
            ),
            "commented" => {
                let body = event.body.clone().unwrap_or_default();
                (
                    TimelineEventKind::Comment {
                        comment: Comment {
                            id: id.clone(),
                            author: author.clone().unwrap_or_default(),
                            body,
                            created_at: timestamp,
                            thread_id: None,
                            path: None,
                            line: None,
                            side: None,
                            suggestion: None,
                            resolved: None,
                        },
                    },
                    false,
                )
            }
            "labeled" => (
                TimelineEventKind::LabelChanged {
                    added: event.label.iter().map(|l| l.name().to_owned()).collect(),
                    removed: Vec::new(),
                },
                false,
            ),
            "unlabeled" => (
                TimelineEventKind::LabelChanged {
                    added: Vec::new(),
                    removed: event.label.iter().map(|l| l.name().to_owned()).collect(),
                },
                false,
            ),
            "assigned" => (
                TimelineEventKind::AssigneeChanged {
                    added: event.assignee.iter().map(|u| u.login.clone()).collect(),
                    removed: Vec::new(),
                },
                false,
            ),
            "unassigned" => (
                TimelineEventKind::AssigneeChanged {
                    added: Vec::new(),
                    removed: event.assignee.iter().map(|u| u.login.clone()).collect(),
                },
                false,
            ),
            "review_requested" => (
                TimelineEventKind::ReviewRequested {
                    reviewer: event
                        .requested_reviewer
                        .as_ref()
                        .map(|u| u.login.clone())
                        .unwrap_or_default(),
                },
                false,
            ),
            "review_request_removed" => (
                TimelineEventKind::ReviewRequestRemoved {
                    reviewer: event
                        .requested_reviewer
                        .as_ref()
                        .map(|u| u.login.clone())
                        .unwrap_or_default(),
                },
                false,
            ),
            "head_ref_force_pushed" => {
                let to = event_head.clone().unwrap_or_else(|| current_head.clone());
                let from = if head.0.is_empty() {
                    CommitId::default()
                } else {
                    head.clone()
                };
                head = to.clone();
                (TimelineEventKind::ForcePush { from, to }, true)
            }
            "head_ref_deleted" | "head_ref_restored" => {
                let to = event_head.clone().unwrap_or_default();
                if !to.0.is_empty() {
                    head = to.clone();
                }
                (
                    TimelineEventKind::Push {
                        from: CommitId::default(),
                        to,
                    },
                    true,
                )
            }
            "merged" => (
                TimelineEventKind::Merged {
                    merge_commit: event_head.clone(),
                },
                true,
            ),
            "closed" => (TimelineEventKind::Closed, false),
            "reopened" => (TimelineEventKind::Reopened, false),
            "convert_to_draft" => (TimelineEventKind::DraftChanged { draft: true }, false),
            "ready_for_review" => (TimelineEventKind::DraftChanged { draft: false }, false),
            _ => continue,
        };
        let mut kind = kind;
        if let TimelineEventKind::Review { state, body } = &mut kind
            && let Some(review) = author
                .as_ref()
                .and_then(|a| reviews_by_login.get(a.name.as_str()))
        {
            *state = review
                .state
                .as_deref()
                .map(super::rest::map_review_state)
                .unwrap_or(*state);
            *body = review.body.clone().unwrap_or_default();
        }
        if let Some(sha) = &event_head
            && ((matches!(kind, TimelineEventKind::Review { .. }) && head.0.is_empty())
                || matches!(
                    kind,
                    TimelineEventKind::Commit { .. }
                        | TimelineEventKind::Push { .. }
                        | TimelineEventKind::ForcePush { .. }
                ))
        {
            head = sha.clone();
        }
        out.push(TimelineEvent {
            id,
            kind,
            timestamp,
            author,
            head: event_head,
            is_anchor,
            summary: None,
            url: event.html_url.clone(),
        });
    }

    // GitHub's timeline API can omit commits in some payloads; fill from /pulls/{n}/commits.
    for commit in commits {
        let sha = CommitId(commit.sha.clone());
        if seen_commits.insert(sha.clone()) {
            let timestamp = commit
                .commit
                .as_ref()
                .and_then(|c| c.committer.as_ref())
                .and_then(|c| c.date.as_deref())
                .and_then(super::parse_timestamp)
                .unwrap_or(0);
            let message = commit
                .commit
                .as_ref()
                .and_then(|c| c.message.clone())
                .unwrap_or_default();
            let author = commit.author.as_ref().map(super::rest::user_to_author);
            out.push(TimelineEvent {
                id: format!("commit:{}", commit.sha),
                kind: TimelineEventKind::Commit {
                    sha: sha.clone(),
                    message: message.clone(),
                },
                timestamp,
                author,
                head: Some(sha),
                is_anchor: true,
                summary: message.lines().next().map(str::to_owned),
                url: commit.html_url.clone(),
            });
        }
    }

    // Surface CI checks as timeline events anchored to the current head.
    for check in checks {
        let timestamp = check.completed_at.or(check.started_at).unwrap_or(0);
        out.push(TimelineEvent {
            id: format!("check:{}", check.id),
            kind: TimelineEventKind::Check {
                check: check.clone(),
            },
            timestamp,
            author: None,
            head: Some(current_head.clone()),
            is_anchor: false,
            summary: Some(check.name.clone()),
            url: check.url.clone(),
        });
    }

    // Stable chronological order; equal timestamps keep the forge's original sequence.
    out.sort_by_key(|event| event.timestamp);
    out
}

/// Extract explicit "since last review" anchors from an ordered timeline.
pub fn timeline_anchors(events: &[TimelineEvent], current_head: &CommitId) -> Vec<TimelineAnchor> {
    let mut anchors = Vec::new();
    let mut last_review: Option<&TimelineEvent> = None;
    for event in events {
        if matches!(event.kind, TimelineEventKind::Review { .. }) {
            last_review = Some(event);
            if let Some(head) = &event.head {
                anchors.push(TimelineAnchor {
                    kind: TimelineAnchorKind::LastReview,
                    event_id: event.id.clone(),
                    head: head.clone(),
                    timestamp: event.timestamp,
                    author: event.author.clone(),
                });
            }
        } else if last_review.is_some()
            && matches!(
                event.kind,
                TimelineEventKind::Push { .. } | TimelineEventKind::ForcePush { .. }
            )
            && let Some(head) = &event.head
        {
            anchors.push(TimelineAnchor {
                kind: TimelineAnchorKind::HeadAdvanced,
                event_id: event.id.clone(),
                head: head.clone(),
                timestamp: event.timestamp,
                author: event.author.clone(),
            });
        }
    }
    anchors.push(TimelineAnchor {
        kind: TimelineAnchorKind::CurrentHead,
        event_id: "head".to_owned(),
        head: current_head.clone(),
        timestamp: events.last().map(|e| e.timestamp).unwrap_or(0),
        author: None,
    });
    anchors
}

impl From<WireKind> for FileStatus {
    fn from(kind: WireKind) -> Self {
        match kind {
            WireKind::Added => Self::Added,
            WireKind::Removed => Self::Deleted,
            WireKind::Modified => Self::Modified,
            WireKind::Renamed => Self::Renamed,
            WireKind::Copied => Self::Copied,
            WireKind::Changed => Self::Modified,
            WireKind::Unchanged => Self::Modified,
        }
    }
}

//! "What changed since my last review" (#50).
//!
//! [`PrDetail::since_last_review`] derives a review anchor from the GitHub timeline, but
//! force-pushes and rebases rewrite history and timeline endpoints can omit older commits.
//! [`ReviewAnchorStore`] remembers the last head SHA you reviewed locally per
//! `owner/repo#number@reviewer`, so the range diff stays pinned to the exact tree you
//! reviewed even after the PR head is rewritten. [`build_review_range`] combines that
//! anchor with the current head, timeline events, your comments in context and a range diff
//! computed by the local Git backend (`git diff <from> <to>`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use hallmark_core::{Author, Comment, CommitId, Diff, DiffSide, Remote, Result};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::provider::GitHubProvider;
use super::timeline::{PrDetail, TimelineEvent, TimelineEventKind};
use super::{parse_repo, unix_now};

/// Errors from loading or persisting local review anchors.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("could not read review anchor store {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("could not write review anchor store {path}: {source}")]
    Write {
        path: String,
        source: std::io::Error,
    },
    #[error("invalid review anchor store JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid repository slug for review anchor: {0}")]
    InvalidSlug(String),
}

impl From<StoreError> for hallmark_core::CoreError {
    fn from(err: StoreError) -> Self {
        Self::Backend(err.to_string())
    }
}

/// One locally remembered "last reviewed head" for a PR and reviewer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastReviewEntry {
    pub repo_slug: String,
    pub number: u64,
    pub reviewer: String,
    /// Head SHA at the moment of the reviewer's last review.
    pub head: CommitId,
    /// Unix seconds when this entry was recorded.
    pub recorded_at: i64,
    /// Timeline event id of the review, when known.
    pub review_event_id: Option<String>,
    /// Previous heads superseded by force-pushes or rebases.
    #[serde(default)]
    pub superseded_heads: Vec<CommitId>,
}

/// Where the start of a "since last review" range came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnchorSource {
    /// The reviewer's latest review event in the forge timeline.
    Timeline,
    /// Persisted locally; survives force-pushes, rebases and timeline truncation.
    LocalStore,
    /// PR base commit (the reviewer has never reviewed this PR).
    Base,
}

/// Position of a reviewer's comment relative to the current range diff.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommentContextStatus {
    /// The commented file and line are still present in the range diff.
    Unchanged,
    /// The commented file is in the range diff, but the exact line moved or changed.
    Moved,
    /// The commented file is not touched by this range diff.
    Stale,
    /// Top-level discussion comment (no file/line anchor).
    #[default]
    Discussion,
}

/// A reviewer's comment shown alongside the range diff.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentContext {
    pub comment: Comment,
    pub status: CommentContextStatus,
    /// Whether the commented path is among the files in the range diff.
    pub in_range_diff: bool,
    /// Whether the commented line still exists on its recorded side of the diff.
    pub line_still_present: bool,
}

/// Minimal commit graph node needed to detect force-pushes and count commits in range.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitGraphNode {
    pub sha: CommitId,
    pub parents: Vec<CommitId>,
}

/// The "what changed since my last review" result for one PR and reviewer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRange {
    pub repo_slug: String,
    pub number: u64,
    pub reviewer: String,
    /// Last-reviewed head (or PR base) used as the start of the range diff.
    pub from: CommitId,
    /// Current PR head.
    pub to: CommitId,
    pub source: AnchorSource,
    pub review_event_id: Option<String>,
    pub changed: bool,
    /// Number of force-pushes observed between the anchor and current head.
    pub force_pushes: usize,
    /// True when the anchor commit is no longer reachable from `to` (rebase/force-push).
    pub rebased: bool,
    /// `Some(false)` when a commit graph was supplied and `from` is no longer an ancestor of `to`.
    pub anchor_reachable: Option<bool>,
    /// Commits reachable from `to` but not from `from`, when both are in the supplied graph.
    pub commits_since: Option<usize>,
    /// Events strictly after the review anchor.
    pub events: Vec<TimelineEvent>,
    /// Reviewer's comments with their position relative to `diff`.
    pub comments_in_context: Vec<CommentContext>,
    /// Range diff (`git diff <from> <to>`), when supplied by the caller.
    pub diff: Diff,
}

impl ReviewRange {
    /// Attach the local Git range diff and optional commit graph, recomputing reachability
    /// and comment context for the newly attached diff.
    #[must_use]
    pub fn with_diff(mut self, diff: Diff, graph: &[CommitGraphNode]) -> Self {
        let comments: Vec<Comment> = self
            .comments_in_context
            .iter()
            .map(|ctx| ctx.comment.clone())
            .collect();
        self.comments_in_context = annotate_comments_from_pr(&comments, &self.reviewer, &diff);
        self.diff = diff;
        self.update_graph(graph);
        self
    }

    fn update_graph(&mut self, graph: &[CommitGraphNode]) {
        if graph.is_empty() {
            self.anchor_reachable = None;
            self.rebased = false;
            self.commits_since = None;
            return;
        }
        let from_to = reachable_set(graph, &self.to);
        let from_ancestors = reachable_set(graph, &self.from);
        let reachable = from_to.contains(&self.from);
        self.commits_since = reachable.then_some(from_to.difference(&from_ancestors).count());
        self.anchor_reachable = Some(reachable);
        self.rebased = !reachable;
    }
}

fn reachable_set(graph: &[CommitGraphNode], start: &CommitId) -> BTreeSet<CommitId> {
    let by_sha: BTreeMap<&str, &[CommitId]> = graph
        .iter()
        .map(|node| (node.sha.0.as_str(), node.parents.as_slice()))
        .collect();
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::from([start.clone()]);
    while let Some(sha) = queue.pop_front() {
        if !seen.insert(sha.clone()) {
            continue;
        }
        if let Some(parents) = by_sha.get(sha.0.as_str()) {
            for parent in *parents {
                if !seen.contains(parent) {
                    queue.push_back(parent.clone());
                }
            }
        }
    }
    seen
}

/// Stable key for one `(repo, PR number, reviewer)` anchor.
#[must_use]
pub fn anchor_key(repo_slug: &str, number: u64, reviewer: &str) -> String {
    format!(
        "{}#{}@{}",
        repo_slug.trim().trim_matches('/').to_ascii_lowercase(),
        number,
        reviewer.trim().to_ascii_lowercase()
    )
}

/// Local per-PR storage of last-reviewed heads.
///
/// When constructed with [`Self::at`] every mutation is persisted as JSON (atomically via
/// a temporary file); [`Self::in_memory`] never touches the filesystem.
#[derive(Clone, Debug, Default)]
pub struct ReviewAnchorStore {
    path: Option<PathBuf>,
    entries: BTreeMap<String, LastReviewEntry>,
}

impl ReviewAnchorStore {
    /// Load existing anchors from `path`, or start empty if the file does not exist yet.
    pub fn at(path: impl Into<PathBuf>) -> std::result::Result<Self, StoreError> {
        let path = path.into();
        let entries = if path.exists() {
            let text = fs::read_to_string(&path).map_err(|source| StoreError::Read {
                path: path.display().to_string(),
                source,
            })?;
            let list: Vec<LastReviewEntry> = serde_json::from_str(&text)?;
            list.into_iter()
                .map(|entry| {
                    (
                        anchor_key(&entry.repo_slug, entry.number, &entry.reviewer),
                        entry,
                    )
                })
                .collect()
        } else {
            BTreeMap::new()
        };
        Ok(Self {
            path: Some(path),
            entries,
        })
    }

    /// In-memory store for tests and transient sessions.
    #[must_use]
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// File backing this store, when persistent.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Look up the last-reviewed head for `reviewer` on PR `number` in `repo_slug`.
    #[must_use]
    pub fn get(&self, repo_slug: &str, number: u64, reviewer: &str) -> Option<&LastReviewEntry> {
        self.entries.get(&anchor_key(repo_slug, number, reviewer))
    }

    /// All stored entries, ordered by key.
    #[must_use]
    pub fn entries(&self) -> Vec<&LastReviewEntry> {
        self.entries.values().collect()
    }

    /// Record `head` as the last head reviewed by `reviewer`, preserving any previous head
    /// in `superseded_heads`, and persist when backed by a file.
    pub fn record(
        &mut self,
        repo_slug: &str,
        number: u64,
        reviewer: &str,
        head: CommitId,
        review_event_id: Option<String>,
        now: i64,
    ) -> std::result::Result<LastReviewEntry, StoreError> {
        let key = anchor_key(repo_slug, number, reviewer);
        let entry = match self.entries.get_mut(&key) {
            Some(existing) => {
                if !existing.head.0.is_empty()
                    && existing.head != head
                    && !existing.superseded_heads.contains(&existing.head)
                {
                    existing.superseded_heads.push(existing.head.clone());
                }
                existing.head = head;
                existing.recorded_at = now;
                existing.review_event_id = review_event_id;
                existing.clone()
            }
            None => {
                let entry = LastReviewEntry {
                    repo_slug: repo_slug.to_owned(),
                    number,
                    reviewer: reviewer.to_owned(),
                    head,
                    recorded_at: now,
                    review_event_id,
                    superseded_heads: Vec::new(),
                };
                self.entries.insert(key, entry.clone());
                entry
            }
        };
        self.persist()?;
        Ok(entry)
    }

    /// Remember a head that was replaced by a force-push or rebase.
    pub fn note_force_push(
        &mut self,
        repo_slug: &str,
        number: u64,
        reviewer: &str,
        old_head: CommitId,
    ) -> std::result::Result<(), StoreError> {
        let key = anchor_key(repo_slug, number, reviewer);
        if let Some(entry) = self.entries.get_mut(&key)
            && !old_head.0.is_empty()
            && entry.head != old_head
            && !entry.superseded_heads.contains(&old_head)
        {
            entry.superseded_heads.push(old_head);
            self.persist()?;
        }
        Ok(())
    }

    /// Remove one anchor (e.g. after the PR is closed), returning whether it existed.
    pub fn remove(
        &mut self,
        repo_slug: &str,
        number: u64,
        reviewer: &str,
    ) -> std::result::Result<bool, StoreError> {
        let removed = self
            .entries
            .remove(&anchor_key(repo_slug, number, reviewer))
            .is_some();
        if removed {
            self.persist()?;
        }
        Ok(removed)
    }

    fn persist(&self) -> std::result::Result<(), StoreError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| StoreError::Write {
                path: path.display().to_string(),
                source,
            })?;
        }
        let list: Vec<&LastReviewEntry> = self.entries.values().collect();
        let json = serde_json::to_string_pretty(&list)?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, json).map_err(|source| StoreError::Write {
            path: tmp.display().to_string(),
            source,
        })?;
        if path.exists() {
            fs::remove_file(path).map_err(|source| StoreError::Write {
                path: path.display().to_string(),
                source,
            })?;
        }
        fs::rename(&tmp, path).map_err(|source| StoreError::Write {
            path: path.display().to_string(),
            source,
        })?;
        Ok(())
    }
}

/// Classify every comment authored by `reviewer` against `diff`.
///
/// An empty `diff` means no range diff has been supplied yet: inline comments are kept
/// in context with [`CommentContextStatus::Unchanged`] rather than guessed to be stale.
#[must_use]
pub fn annotate_comments(comments: &[Comment], reviewer: &str, diff: &Diff) -> Vec<CommentContext> {
    comments
        .iter()
        .filter(|c| c.author.name.eq_ignore_ascii_case(reviewer))
        .map(|comment| {
            let (status, in_range_diff, line_still_present) = match &comment.path {
                None => (CommentContextStatus::Discussion, false, false),
                Some(_) if diff.files.is_empty() => (CommentContextStatus::Unchanged, false, false),
                Some(path) => {
                    let file = diff.files.iter().find(|f| {
                        f.path == *path || f.rename.as_ref().is_some_and(|r| r.from == *path)
                    });
                    match file {
                        None => (CommentContextStatus::Stale, false, false),
                        Some(file) => {
                            let target = comment.line.unwrap_or(1);
                            let side = comment.side.unwrap_or(DiffSide::New);
                            let present =
                                file.hunks
                                    .iter()
                                    .flat_map(|h| &h.lines)
                                    .any(|line| match side {
                                        DiffSide::New => line.new_line == Some(target),
                                        DiffSide::Old => line.old_line == Some(target),
                                    });
                            let status = if present {
                                CommentContextStatus::Unchanged
                            } else {
                                CommentContextStatus::Moved
                            };
                            (status, true, present)
                        }
                    }
                }
            };
            CommentContext {
                comment: comment.clone(),
                status,
                in_range_diff,
                line_still_present,
            }
        })
        .collect()
}

fn annotate_comments_from_pr(
    comments: &[Comment],
    reviewer: &str,
    diff: &Diff,
) -> Vec<CommentContext> {
    annotate_comments(comments, reviewer, diff)
}

/// Build the "since my last review" range for `reviewer` from `detail` and the local store.
///
/// `range_diff` should be computed by the local Git backend for `from..to`; it is never
/// guessed from ancestry, so a force-push or rebase cannot silently drop changes. Pass a
/// `graph` containing the old and new commit chains to detect that the anchor was rewritten.
#[must_use]
pub fn build_review_range(
    detail: &PrDetail,
    repo_slug: &str,
    number: u64,
    reviewer: &str,
    store: &ReviewAnchorStore,
    range_diff: Diff,
    graph: &[CommitGraphNode],
    now: i64,
) -> ReviewRange {
    let timeline_anchor = detail.since_last_review(reviewer);
    let entry = store.get(repo_slug, number, reviewer);
    let last_review_ts = timeline_anchor
        .review_event_id
        .as_deref()
        .and_then(|id| detail.timeline.iter().find(|e| e.id == id))
        .map(|e| e.timestamp);

    let (from, source, review_event_id) = match entry {
        Some(local) if !local.head.0.is_empty() => {
            let timeline_matches = timeline_anchor.review_event_id.is_none()
                || local.review_event_id == timeline_anchor.review_event_id
                || last_review_ts.is_none_or(|ts| local.recorded_at >= ts);
            if timeline_matches {
                (
                    local.head.clone(),
                    AnchorSource::LocalStore,
                    local
                        .review_event_id
                        .clone()
                        .or_else(|| timeline_anchor.review_event_id.clone()),
                )
            } else {
                let source = if timeline_anchor.review_event_id.is_some() {
                    AnchorSource::Timeline
                } else {
                    AnchorSource::Base
                };
                (
                    timeline_anchor.from.clone(),
                    source,
                    timeline_anchor.review_event_id.clone(),
                )
            }
        }
        _ => {
            let source = if timeline_anchor.review_event_id.is_some() {
                AnchorSource::Timeline
            } else {
                AnchorSource::Base
            };
            (
                timeline_anchor.from.clone(),
                source,
                timeline_anchor.review_event_id.clone(),
            )
        }
    };

    let to = detail.pr.head_commit.clone();
    let force_pushes = timeline_anchor
        .force_pushes
        .max(entry.map_or(0, |e| e.superseded_heads.len()));
    let mut range = ReviewRange {
        repo_slug: repo_slug.to_owned(),
        number,
        reviewer: reviewer.to_owned(),
        from,
        to,
        source,
        review_event_id,
        changed: timeline_anchor.changed || entry.is_some_and(|e| e.head != detail.pr.head_commit),
        force_pushes,
        rebased: false,
        anchor_reachable: None,
        commits_since: None,
        events: timeline_anchor.events.clone(),
        comments_in_context: annotate_comments(&detail.pr.comments, reviewer, &range_diff),
        diff: Diff::default(),
    };
    let _ = now;
    range = range.with_diff(range_diff, graph);
    range
}

/// Convenience overload of [`build_review_range`] defaulting the range diff to empty.
#[must_use]
pub fn review_range_from_detail(
    detail: &PrDetail,
    repo_slug: &str,
    number: u64,
    reviewer: &str,
    store: &ReviewAnchorStore,
) -> ReviewRange {
    build_review_range(
        detail,
        repo_slug,
        number,
        reviewer,
        store,
        Diff::default(),
        &[],
        unix_now(),
    )
}

impl GitHubProvider {
    /// Build the "since my last review" range for PR `number`, using both timeline anchors
    /// and locally stored heads.
    pub async fn since_my_last_review(
        &self,
        repo: &Remote,
        number: u64,
        reviewer: &str,
        store: &ReviewAnchorStore,
    ) -> Result<ReviewRange> {
        let slug = parse_repo(repo)?.slug();
        let detail = self.pr_detail(repo, number).await?;
        Ok(review_range_from_detail(
            &detail, &slug, number, reviewer, store,
        ))
    }

    /// Build the range with a range diff and commit graph supplied by the local Git backend.
    pub async fn since_my_last_review_with_diff(
        &self,
        repo: &Remote,
        number: u64,
        reviewer: &str,
        store: &ReviewAnchorStore,
        range_diff: Diff,
        graph: &[CommitGraphNode],
    ) -> Result<ReviewRange> {
        let slug = parse_repo(repo)?.slug();
        let detail = self.pr_detail(repo, number).await?;
        Ok(build_review_range(
            &detail,
            &slug,
            number,
            reviewer,
            store,
            range_diff,
            graph,
            unix_now(),
        ))
    }

    /// Persist the head SHA of `reviewer`'s last review on PR `number`.
    ///
    /// Uses the head attached to the reviewer's latest `Review` timeline event when
    /// available, otherwise the PR's current head.
    pub async fn record_last_review(
        &self,
        repo: &Remote,
        number: u64,
        reviewer: &str,
        store: &mut ReviewAnchorStore,
    ) -> Result<LastReviewEntry> {
        let slug = parse_repo(repo)?.slug();
        let detail = self.pr_detail(repo, number).await?;
        let last_review = detail.timeline.iter().rev().find(|event| {
            matches!(event.kind, TimelineEventKind::Review { .. })
                && event
                    .author
                    .as_ref()
                    .is_some_and(|a| a.name.eq_ignore_ascii_case(reviewer))
        });
        let head = last_review
            .and_then(|e| e.head.clone())
            .unwrap_or_else(|| detail.pr.head_commit.clone());
        let review_event_id = last_review.map(|e| e.id.clone());
        Ok(store.record(&slug, number, reviewer, head, review_event_id, unix_now())?)
    }

    /// Remember that a PR head was rewritten, preserving the previously reviewed SHA.
    pub async fn note_force_push(
        &self,
        repo: &Remote,
        number: u64,
        reviewer: &str,
        store: &mut ReviewAnchorStore,
        previous_head: CommitId,
    ) -> Result<()> {
        let slug = parse_repo(repo)?.slug();
        let _ = self.pr_detail(repo, number).await?;
        Ok(store.note_force_push(&slug, number, reviewer, previous_head)?)
    }
}

/// Build a synthetic `Author` for fixtures and tests.
#[must_use]
pub fn reviewer_author(login: &str) -> Author {
    Author {
        name: login.to_owned(),
        email: String::new(),
    }
}

#[cfg(test)]
mod tests;

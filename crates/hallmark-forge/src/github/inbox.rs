//! PR inbox: "waiting on you" classification, conditional refresh and keyboard triage (#42).
//!
//! `GitHubProvider::inbox` / `inbox_for_repo` collect candidate pull requests using ETag-validated
//! conditional GETs (see [`crate::http`]), so an unchanged inbox costs only `304 Not Modified`
//! responses and reuses cached bodies. The pure functions here classify and rank candidates and
//! drive keyboard triage without any network or UI dependency.

use serde::{Deserialize, Serialize};

use hallmark_core::{PullRequest, ReviewState};

/// Why a pull request is waiting on the signed-in account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxReason {
    /// The account was explicitly requested as a reviewer.
    ReviewRequested,
    /// The PR's head has at least one failing CI check or status.
    AuthoredFailingCi,
    /// The account authored the PR and a reviewer requested changes.
    AuthoredChangesRequested,
    /// The PR is assigned to the account.
    Assigned,
}

impl InboxReason {
    /// Short human-readable label for inbox rows.
    pub fn label(self) -> &'static str {
        match self {
            Self::ReviewRequested => "review requested",
            Self::AuthoredFailingCi => "your PR has failing CI",
            Self::AuthoredChangesRequested => "changes requested on your PR",
            Self::Assigned => "assigned to you",
        }
    }

    /// Base priority weight for this reason.
    pub fn weight(self) -> u32 {
        match self {
            Self::ReviewRequested => 60,
            Self::AuthoredChangesRequested => 55,
            Self::AuthoredFailingCi => 45,
            Self::Assigned => 40,
        }
    }
}

/// A pull request plus the signals GitHub exposes for inbox classification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxCandidate {
    /// Normalized pull request (state, author, refs, timestamps, etc.).
    pub pr: PullRequest,
    /// Canonical `owner/name` of the repository containing the PR.
    pub repo_slug: String,
    /// Logins in `requested_reviewers` on the GitHub PR payload.
    pub requested_reviewers: Vec<String>,
    /// Logins in `assignees` on the GitHub PR payload.
    pub assignees: Vec<String>,
    /// Login of the PR author, when known; falls back to [`PullRequest::author`]'s name.
    pub author_login: Option<String>,
    /// Whether any check run or commit status on the head commit failed or timed out.
    pub failing_ci: bool,
    /// Whether any reviewer's latest decision is `ChangesRequested`.
    pub changes_requested: bool,
    /// Whether the payloads used to build this candidate came from the ETag cache.
    pub from_cache: bool,
}

impl InboxCandidate {
    /// The login or display name of the PR author.
    pub fn author(&self) -> &str {
        self.author_login.as_deref().unwrap_or(&self.pr.author.name)
    }

    /// Reasons this candidate is waiting on `login`, in canonical priority order.
    ///
    /// Merged and closed PRs are never included. Draft PRs are included only when a
    /// review was explicitly requested (or they are assigned to the account), matching
    /// GitHub's workflow for work-in-progress reviews.
    pub fn reasons_for(&self, login: &str) -> Vec<InboxReason> {
        if matches!(self.pr.state, ReviewState::Merged | ReviewState::Closed) {
            return Vec::new();
        }
        let is_draft = self.pr.draft || self.pr.state == ReviewState::Draft;
        let login = login.trim();
        if login.is_empty() {
            return Vec::new();
        }
        let eq = |candidate: &str| candidate.eq_ignore_ascii_case(login);
        let review_requested = self.requested_reviewers.iter().any(|l| eq(l));
        let authored = self.author().eq_ignore_ascii_case(login);
        let assigned = self.assignees.iter().any(|l| eq(l));

        if is_draft && !review_requested && !assigned {
            return Vec::new();
        }

        let mut reasons = Vec::new();
        if review_requested {
            reasons.push(InboxReason::ReviewRequested);
        }
        if authored && self.failing_ci {
            reasons.push(InboxReason::AuthoredFailingCi);
        }
        if authored && self.changes_requested {
            reasons.push(InboxReason::AuthoredChangesRequested);
        }
        if assigned {
            reasons.push(InboxReason::Assigned);
        }
        reasons.sort();
        reasons.dedup();
        reasons
    }
}

/// One row of the PR inbox, ordered by [`InboxSort`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxItem {
    pub pr: PullRequest,
    pub repo_slug: String,
    /// All reasons this PR is waiting on the account.
    pub reasons: Vec<InboxReason>,
    /// Higher means more urgent (0..=100, clamped).
    pub priority: u32,
    /// Short plain-language description of the highest-priority reason.
    pub summary: String,
    /// Whether the last refresh served this item's payload from the conditional cache.
    pub from_cache: bool,
}

impl InboxItem {
    /// The primary reason (highest weight), if any.
    pub fn primary_reason(&self) -> Option<InboxReason> {
        self.reasons.first().copied()
    }
}

/// One refresh of the inbox.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxSnapshot {
    /// Login of the signed-in account used for classification.
    pub login: String,
    /// Ranked, filtered inbox rows.
    pub items: Vec<InboxItem>,
    /// True when every conditional request in this refresh returned `304 Not Modified`.
    pub incremental: bool,
    /// Number of responses served from the ETag cache on this refresh.
    pub not_modified: usize,
    /// Number of fresh network responses on this refresh.
    pub fetched: usize,
    /// Unix seconds when the snapshot was produced.
    pub refreshed_at: i64,
}

impl InboxSnapshot {
    /// Look up an item by PR number and repository slug.
    pub fn find(&self, repo_slug: &str, number: u64) -> Option<&InboxItem> {
        self.items
            .iter()
            .find(|item| item.repo_slug.eq_ignore_ascii_case(repo_slug) && item.pr.number == number)
    }
}

/// Which inbox reasons to include. Empty means all reasons.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxFilter {
    /// Include an item if any of these reasons apply; empty matches all reasons.
    pub reasons: Vec<InboxReason>,
    /// Restrict to a PR state (defaults to open when `None` in inbox queries).
    pub state: Option<ReviewState>,
    /// Case-insensitive exact author login.
    pub author: Option<String>,
    /// Case-insensitive `owner/name` repository slug.
    pub repo: Option<String>,
    /// Case-insensitive substring of the PR title.
    pub title_contains: Option<String>,
    /// Minimum priority score (0..=100).
    pub min_priority: Option<u32>,
}

impl InboxFilter {
    /// Whether `item` passes every filter predicate.
    pub fn matches(&self, item: &InboxItem) -> bool {
        if let Some(state) = self.state
            && item.pr.state != state
        {
            return false;
        }
        if !self.reasons.is_empty()
            && !self
                .reasons
                .iter()
                .any(|reason| item.reasons.contains(reason))
        {
            return false;
        }
        if let Some(author) = &self.author
            && !item.pr.author.name.eq_ignore_ascii_case(author)
        {
            return false;
        }
        if let Some(repo) = &self.repo
            && !item.repo_slug.eq_ignore_ascii_case(repo)
        {
            return false;
        }
        if let Some(needle) = &self.title_contains
            && !item
                .pr
                .title
                .to_lowercase()
                .contains(&needle.to_lowercase())
        {
            return false;
        }
        if let Some(min) = self.min_priority
            && item.priority < min
        {
            return false;
        }
        true
    }
}

/// Ordering used by the inbox and keyboard triage list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxSort {
    /// Priority descending, then most recently updated, then repo/number (default).
    #[default]
    Priority,
    /// Most recently updated first.
    Updated,
    /// Longest waiting first (oldest `updated_at`).
    WaitingLongest,
    /// Repository slug and PR number ascending.
    Repo,
}

impl InboxSort {
    /// Cycle to the next sort mode (bound to the `s` key).
    pub fn next(self) -> Self {
        match self {
            Self::Priority => Self::Updated,
            Self::Updated => Self::WaitingLongest,
            Self::WaitingLongest => Self::Repo,
            Self::Repo => Self::Priority,
        }
    }
}

/// Options for a provider inbox refresh.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxOptions {
    pub filter: InboxFilter,
    pub sort: InboxSort,
    /// Maximum number of rows to return; `None` returns all.
    pub limit: Option<usize>,
    /// Bypass the ETag cache to force a full network refresh.
    pub force_refresh: bool,
}

/// Compute the priority score (0..=100) for a candidate and its reasons.
///
/// Weights are deterministic and documented so tests and the UI can explain the order:
/// highest reason weight, `+10` for each additional reason, `+15` for failing CI,
/// `+10` for requested changes, a freshness bonus (`+10` within a day, `+5` within a
/// week), and `-10` for draft PRs.
pub fn priority_score(candidate: &InboxCandidate, reasons: &[InboxReason], now: i64) -> u32 {
    if reasons.is_empty() {
        return 0;
    }
    let base = reasons
        .iter()
        .map(|reason| reason.weight())
        .max()
        .unwrap_or(0)
        + 10 * (reasons.len().saturating_sub(1)) as u32;
    let mut score = base as i64;
    if candidate.failing_ci {
        score += 15;
    }
    if candidate.changes_requested {
        score += 10;
    }
    if let Some(updated) = candidate.pr.updated_at {
        let age = now.saturating_sub(updated).max(0);
        if age <= 86_400 {
            score += 10;
        } else if age <= 7 * 86_400 {
            score += 5;
        }
    }
    if candidate.pr.draft || candidate.pr.state == ReviewState::Draft {
        score -= 10;
    }
    score.clamp(0, 100) as u32
}

/// Build one ordered, filtered inbox row from a classified candidate.
pub fn build_inbox_item(candidate: InboxCandidate, login: &str, now: i64) -> Option<InboxItem> {
    let reasons = candidate.reasons_for(login);
    let primary = reasons.first().copied()?;
    let priority = priority_score(&candidate, &reasons, now);
    let summary = primary.label().to_owned();
    Some(InboxItem {
        from_cache: candidate.from_cache,
        pr: candidate.pr,
        repo_slug: candidate.repo_slug,
        reasons,
        priority,
        summary,
    })
}

/// Classify, filter and sort candidates into inbox rows.
pub fn build_inbox(
    candidates: Vec<InboxCandidate>,
    login: &str,
    filter: &InboxFilter,
    sort: InboxSort,
    now: i64,
) -> Vec<InboxItem> {
    let mut items: Vec<InboxItem> = candidates
        .into_iter()
        .filter_map(|c| build_inbox_item(c, login, now))
        .filter(|item| filter.matches(item))
        .collect();
    sort_items(&mut items, sort);
    items
}

/// Sort inbox rows in place using the specified ordering, with deterministic tie-breaks.
pub fn sort_items(items: &mut [InboxItem], sort: InboxSort) {
    let updated = |item: &InboxItem| item.pr.updated_at.unwrap_or(i64::MIN);
    items.sort_by(|a, b| match sort {
        InboxSort::Priority => b
            .priority
            .cmp(&a.priority)
            .then_with(|| updated(b).cmp(&updated(a)))
            .then_with(|| a.repo_slug.cmp(&b.repo_slug))
            .then_with(|| a.pr.number.cmp(&b.pr.number)),
        InboxSort::Updated => updated(b)
            .cmp(&updated(a))
            .then_with(|| b.priority.cmp(&a.priority))
            .then_with(|| a.repo_slug.cmp(&b.repo_slug))
            .then_with(|| a.pr.number.cmp(&b.pr.number)),
        InboxSort::WaitingLongest => updated(a)
            .cmp(&updated(b))
            .then_with(|| b.priority.cmp(&a.priority))
            .then_with(|| a.repo_slug.cmp(&b.repo_slug))
            .then_with(|| a.pr.number.cmp(&b.pr.number)),
        InboxSort::Repo => a
            .repo_slug
            .cmp(&b.repo_slug)
            .then_with(|| a.pr.number.cmp(&b.pr.number)),
    });
}

/// Keyboard actions understood by [`InboxTriage::handle_key`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriageKey {
    /// `j` or Down arrow: move to the next row.
    Down,
    /// `k` or Up arrow: move to the previous row.
    Up,
    /// `g` or Home: select the first row.
    Home,
    /// `G` or End: select the last row.
    End,
    /// Enter: open the selected PR.
    Open,
    /// `s`: cycle the sort order.
    CycleSort,
    /// `Escape` or `/` toggle: clear the active filter.
    ClearFilter,
}

/// Map a plain character (as delivered by a terminal or headless Rune input script) to
/// a triage key. `Enter` is represented by `\r` or `\n`; `Escape` by `\x1b`.
pub fn triage_key_from_char(c: char) -> Option<TriageKey> {
    match c {
        'j' | 'J' => Some(TriageKey::Down),
        'k' | 'K' => Some(TriageKey::Up),
        'g' => Some(TriageKey::Home),
        'G' => Some(TriageKey::End),
        '\r' | '\n' => Some(TriageKey::Open),
        's' | 'S' => Some(TriageKey::CycleSort),
        '/' | '\x1b' => Some(TriageKey::ClearFilter),
        _ => None,
    }
}

/// Result of a triage key press.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TriageIntent {
    /// Open the selected PR for detail/timeline review.
    Open(InboxItem),
}

/// UI-independent keyboard triage state over an ordered inbox.
///
/// `items` holds the full ordered snapshot; `visible_indices` derives the filtered view
/// non-destructively so clearing a filter restores every row. `selected` is an index into
/// the visible view, and keyboard navigation never touches any UI framework types.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxTriage {
    pub items: Vec<InboxItem>,
    /// Selected row position within [`Self::visible_items`].
    pub selected: Option<usize>,
    pub sort: InboxSort,
    pub filter: InboxFilter,
}

impl InboxTriage {
    /// Create an empty triage state with the given sort and filter.
    pub fn new(sort: InboxSort, filter: InboxFilter) -> Self {
        Self {
            items: Vec::new(),
            selected: None,
            sort,
            filter,
        }
    }

    /// Indices into [`Self::items`] that pass the current filter, in display order.
    pub fn visible_indices(&self) -> Vec<usize> {
        self.items
            .iter()
            .enumerate()
            .filter(|(_, item)| self.filter.matches(item))
            .map(|(index, _)| index)
            .collect()
    }

    /// Replace the full ordered list with a fresh snapshot, re-applying the current
    /// filter and sort and preserving the selection by `(repo_slug, pr.number)`.
    pub fn apply_snapshot(&mut self, snapshot: InboxSnapshot) -> Vec<InboxItem> {
        let current = self
            .selected_item()
            .map(|item| (item.repo_slug.clone(), item.pr.number));
        let mut items = snapshot.items;
        sort_items(&mut items, self.sort);
        self.items = items;
        self.selected = self.visible_position_for(current.as_ref());
        self.visible_items()
    }

    /// Rows currently visible after filtering and sorting.
    pub fn visible_items(&self) -> Vec<InboxItem> {
        self.visible_indices()
            .into_iter()
            .filter_map(|index| self.items.get(index).cloned())
            .collect()
    }

    /// Position of the currently selected row within the visible view.
    pub fn selected_index(&self) -> Option<usize> {
        let len = self.visible_indices().len();
        self.selected.filter(|index| *index < len)
    }

    /// Currently selected row.
    pub fn selected_item(&self) -> Option<&InboxItem> {
        let position = self.selected_index()?;
        self.visible_indices()
            .get(position)
            .and_then(|index| self.items.get(*index))
    }

    /// Set the filter without discarding hidden rows, reselecting a matching row.
    pub fn set_filter(&mut self, filter: InboxFilter) {
        let current = self
            .selected_item()
            .map(|item| (item.repo_slug.clone(), item.pr.number));
        self.filter = filter;
        self.selected = self.visible_position_for(current.as_ref());
    }

    /// Set the sort order while preserving the selected PR.
    pub fn set_sort(&mut self, sort: InboxSort) {
        let current = self
            .selected_item()
            .map(|item| (item.repo_slug.clone(), item.pr.number));
        self.sort = sort;
        sort_items(&mut self.items, sort);
        self.selected = self.visible_position_for(current.as_ref());
    }

    fn visible_position_for(&self, key: Option<&(String, u64)>) -> Option<usize> {
        let visible = self.visible_indices();
        if let Some((slug, number)) = key
            && let Some(position) = visible.iter().position(|index| {
                self.items
                    .get(*index)
                    .is_some_and(|item| item.repo_slug == *slug && item.pr.number == *number)
            })
        {
            return Some(position);
        }
        (!visible.is_empty()).then_some(0)
    }

    /// Handle one keyboard action, updating selection/sort/filter and returning an
    /// [`TriageIntent`] when the person asked to open a PR.
    pub fn handle_key(&mut self, key: TriageKey) -> Option<TriageIntent> {
        let len = self.visible_indices().len();
        match key {
            TriageKey::Down => {
                if len > 0 {
                    self.selected = Some(match self.selected_index() {
                        Some(index) => (index + 1).min(len - 1),
                        None => 0,
                    });
                }
                None
            }
            TriageKey::Up => {
                if len > 0 {
                    self.selected = Some(match self.selected_index() {
                        Some(index) => index.saturating_sub(1),
                        None => 0,
                    });
                }
                None
            }
            TriageKey::Home => {
                self.selected = (len > 0).then_some(0);
                None
            }
            TriageKey::End => {
                self.selected = (len > 0).then_some(len - 1);
                None
            }
            TriageKey::Open => self.selected_item().cloned().map(TriageIntent::Open),
            TriageKey::CycleSort => {
                self.set_sort(self.sort.next());
                None
            }
            TriageKey::ClearFilter => {
                self.set_filter(InboxFilter::default());
                None
            }
        }
    }
}

/// Convenience alias for triage navigation actions that do not carry parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriageAction {
    Next,
    Previous,
    First,
    Last,
    Open,
    CycleSort,
    ClearFilter,
}

impl From<TriageAction> for TriageKey {
    fn from(action: TriageAction) -> Self {
        match action {
            TriageAction::Next => Self::Down,
            TriageAction::Previous => Self::Up,
            TriageAction::First => Self::Home,
            TriageAction::Last => Self::End,
            TriageAction::Open => Self::Open,
            TriageAction::CycleSort => Self::CycleSort,
            TriageAction::ClearFilter => Self::ClearFilter,
        }
    }
}

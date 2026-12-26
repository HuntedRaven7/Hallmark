//! Badge cue helpers, jump targets and serde-safe projections for session tabs (#127).
//!
//! The frame loop never performs I/O: normalized forge/agent domain values
//! ([`ChecksReport`], [`InboxItem`], [`ReviewRange`] / [`ReviewAnchorStore`],
//! [`AgentReviewState`]) are projected once into plain JSON-safe data on [`crate::tabs::TabState`],
//! and [`crate::tabs::badge_summary`] turns those projections into compact, clickable badges.
//!
//! Every badge carries a bracketed shape + icon cue from [`crate::contrast`] plus a full
//! accessible label, so CI state, review decision, agent findings and "new commits since my last
//! review" stay distinguishable in Yaru High Contrast without relying on color alone. Colors come
//! exclusively from [`ThemeTokens`]; badge jumps are gated on [`CapabilitySet`] with explicit skip
//! reasons when a forge lacks CI logs or review threads.

use hallmark_core::{CapabilitySet, CommitId, Diff, ForgeCapability, ReviewState};
use hallmark_forge::github::checks::{CheckRequirement, ChecksReport};
use hallmark_forge::github::inbox::{InboxItem, InboxReason};
use hallmark_forge::github::since_last_review::{ReviewAnchorStore, ReviewRange, anchor_key};
use serde::{Deserialize, Serialize};

use crate::agent_review::AgentReviewState;
use crate::contrast::{ApprovalState, CiState, IndicatorCue, approval_cue, ci_cue};
use crate::theme::PaintTokens;

/// Skip reason shown when a forge does not expose CI check logs.
pub const SKIP_NO_CI_LOGS: &str = "check log unavailable (forge lacks ci_logs)";
/// Skip reason shown when a forge does not expose grouped review threads.
pub const SKIP_NO_REVIEW_THREADS: &str = "review thread unavailable (forge lacks review_threads)";

/// Tone of a compact status badge on a session tab, resolved through active theme tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadgeTone {
    Neutral,
    Accent,
    Success,
    Warn,
    Danger,
}

impl BadgeTone {
    /// Resolves this tone using the active paint-time theme tokens.
    #[must_use]
    pub fn color(self, p: &PaintTokens) -> rune::Color {
        match self {
            Self::Neutral => p.text_secondary,
            Self::Accent => p.accent,
            Self::Success => p.success,
            Self::Warn => p.warning,
            Self::Danger => p.danger,
        }
    }
}

/// Where pressing a session badge navigates in the focus pane.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BadgeJump {
    /// Select a file/hunk/line in the shared diff viewer.
    FileHunk {
        path: String,
        hunk_index: usize,
        line: Option<u64>,
    },
    /// Jump to a CI check's log (gated on `ForgeCapability::CiLogs`).
    CheckLog {
        check_id: String,
        name: String,
        url: Option<String>,
    },
    /// Jump to a review thread (gated on `ForgeCapability::ReviewThreads`).
    ReviewThread {
        thread_id: String,
        path: Option<String>,
        line: Option<u64>,
    },
    /// Open an agent finding in the review panel and select its diff anchor.
    AgentFinding {
        finding_id: String,
        path: String,
        hunk_index: usize,
        line: Option<u64>,
    },
    /// Jump to the range diff / commits since the reviewer's last review.
    SinceLastReview {
        from: String,
        to: String,
        commits: usize,
        path: Option<String>,
    },
    /// Open a pending single-use agent approval in the Agent task tab.
    AgentApproval {
        approval_id: String,
        tool: String,
        repo: String,
        digest: String,
    },
    /// Open per-repo agent permissions in the Agent task tab.
    AgentPermissions { repo: String },
}

/// One status badge rendered inside a session tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabBadge {
    pub key: &'static str,
    /// Compact ASCII-safe text including a non-color shape cue.
    pub text: String,
    pub tone: BadgeTone,
    /// Human-readable description included in the tab's accessibility label.
    pub label: String,
    /// Destination in the focus pane when pressed.
    pub jump: Option<BadgeJump>,
    /// Clear reason when capability gating prevented the preferred jump target.
    pub skip_reason: Option<&'static str>,
}

/// Non-color cue for an open agent findings count.
#[must_use]
pub const fn findings_cue(open: usize) -> IndicatorCue {
    if open >= 3 {
        IndicatorCue {
            icon: "!!",
            shape: "[!!]",
            label: "MULTIPLE AGENT FINDINGS",
        }
    } else {
        IndicatorCue {
            icon: "F",
            shape: "[F]",
            label: "AGENT FINDINGS",
        }
    }
}

/// Non-color cue for "new commits since my last review".
#[must_use]
pub const fn since_last_review_cue(commits: usize, rebased: bool) -> IndicatorCue {
    if rebased {
        IndicatorCue {
            icon: "!R",
            shape: "[!R]",
            label: "REVIEW ANCHOR REBASED",
        }
    } else if commits > 0 {
        IndicatorCue {
            icon: "R",
            shape: "[R]",
            label: "NEW COMMITS SINCE LAST REVIEW",
        }
    } else {
        IndicatorCue {
            icon: "iR",
            shape: "[iR]",
            label: "REVIEW ANCHOR",
        }
    }
}

/// Formats a check duration in seconds as a compact ASCII label.
#[must_use]
pub fn format_duration(secs: i64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{}h{}m", secs / 3_600, (secs % 3_600) / 60)
    }
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

/// Serde-safe CI summary projected from a normalized [`ChecksReport`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CiBadgeData {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub running: usize,
    pub pending: usize,
    /// Required (blocking) checks, from branch protection.
    pub required: usize,
    /// Optional (non-blocking) checks.
    pub optional: usize,
    pub required_passed: bool,
    /// Longest observed check duration in seconds.
    pub duration_secs: Option<i64>,
    /// First failing blocking check, used for the check-log jump.
    pub failing_check_id: Option<String>,
    pub failing_check_name: Option<String>,
    pub check_url: Option<String>,
    /// First file/line annotation from a failing check.
    pub annotation_path: Option<String>,
    pub annotation_line: Option<u64>,
    /// Whether the active forge exposes `ci_logs`.
    pub check_log_available: bool,
}

/// Projects a [`ChecksReport`] into serde-safe badge data using `caps` for capability gating.
#[must_use]
pub fn ci_badge_from_report(report: &ChecksReport, caps: CapabilitySet) -> CiBadgeData {
    let required_checks: Vec<_> = report
        .checks
        .iter()
        .filter(|c| c.requirement == CheckRequirement::Required)
        .collect();
    let blocking_failure = report
        .checks
        .iter()
        .find(|c| c.failing && c.requirement == CheckRequirement::Required)
        .or_else(|| report.checks.iter().find(|c| c.failing));
    let duration_secs = required_checks
        .iter()
        .filter_map(|c| c.duration_secs)
        .max()
        .or_else(|| report.checks.iter().filter_map(|c| c.duration_secs).max());
    let annotation = report
        .failing_annotations_by_path()
        .into_iter()
        .next()
        .and_then(|(path, list)| list.first().map(|a| (path, a.start_line)));
    CiBadgeData {
        total: report.total,
        passed: report.passed,
        failed: report.failed,
        running: report.running,
        pending: report.pending,
        required: report.required,
        optional: report.optional,
        required_passed: report.required_passed,
        duration_secs,
        failing_check_id: blocking_failure.map(|c| c.check.id.clone()),
        failing_check_name: blocking_failure.map(|c| c.check.name.clone()),
        check_url: blocking_failure.and_then(|c| c.check.url.clone()),
        annotation_path: annotation.as_ref().map(|(path, _)| path.clone()),
        annotation_line: annotation.as_ref().map(|(_, line)| *line),
        check_log_available: caps.supports_forge(ForgeCapability::CiLogs),
    }
}

/// Builds the non-color CI badge from projected [`CiBadgeData`].
#[must_use]
pub fn ci_badge(data: &CiBadgeData) -> Option<TabBadge> {
    let (cue, tone) = if data.failed > 0 || !data.required_passed {
        (ci_cue(CiState::Failure), BadgeTone::Danger)
    } else if data.running > 0 {
        (ci_cue(CiState::Running), BadgeTone::Warn)
    } else if data.pending > 0 {
        (ci_cue(CiState::Pending), BadgeTone::Warn)
    } else if data.total > 0 {
        (ci_cue(CiState::Success), BadgeTone::Success)
    } else {
        return None;
    };
    let duration = data.duration_secs.map(format_duration);
    let text = match &duration {
        Some(d) => format!("{}{d}", cue.shape),
        None => format!("{}CI", cue.shape),
    };
    let mut label = format!(
        "{}; {} required blocking, {} optional; {}/{} passed, {} failed, {} running, {} pending",
        cue.label,
        data.required,
        data.optional,
        data.passed,
        data.total,
        data.failed,
        data.running,
        data.pending
    );
    if let Some(d) = &duration {
        label.push_str(&format!("; duration {d}"));
    }

    let mut jump = None;
    let mut skip_reason = None;
    if let (Some(check_id), Some(name)) = (&data.failing_check_id, &data.failing_check_name) {
        if data.check_log_available {
            jump = Some(BadgeJump::CheckLog {
                check_id: check_id.clone(),
                name: name.clone(),
                url: data.check_url.clone(),
            });
        } else {
            skip_reason = Some(SKIP_NO_CI_LOGS);
            label.push_str(&format!("; {SKIP_NO_CI_LOGS}"));
        }
    }
    // Without a check-log capability (or a failing check), fall back to the annotated file/hunk.
    if jump.is_none()
        && let Some(path) = &data.annotation_path
    {
        jump = Some(BadgeJump::FileHunk {
            path: path.clone(),
            hunk_index: 0,
            line: data.annotation_line,
        });
    }
    Some(TabBadge {
        key: "ci_report",
        text,
        tone,
        label,
        jump,
        skip_reason,
    })
}

/// Serde-safe PR review summary projected from a normalized [`InboxItem`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewBadgeData {
    pub state: ReviewState,
    pub reasons: Vec<InboxReason>,
    pub priority: u32,
    pub summary: String,
    pub approvals: usize,
    pub changes_requested: usize,
    /// Reviewers whose latest decision is not approval.
    pub approvals_needed: usize,
    pub review_requested: bool,
    pub thread_id: Option<String>,
    pub path: Option<String>,
    pub line: Option<u64>,
    /// Whether the active forge exposes `review_threads`.
    pub review_threads_available: bool,
}

/// Projects an [`InboxItem`] into serde-safe review badge data using `caps` for gating.
#[must_use]
pub fn review_badge_from_inbox(item: &InboxItem, caps: CapabilitySet) -> ReviewBadgeData {
    let review_requested = item.reasons.contains(&InboxReason::ReviewRequested);
    let approvals = item
        .pr
        .reviewers
        .iter()
        .filter(|r| r.state == ReviewState::Approved)
        .count();
    let changes_requested = item
        .pr
        .reviewers
        .iter()
        .filter(|r| r.state == ReviewState::ChangesRequested)
        .count()
        + usize::from(
            item.reasons
                .contains(&InboxReason::AuthoredChangesRequested),
        );
    let approvals_needed = if review_requested {
        1.max(
            item.pr
                .reviewers
                .iter()
                .filter(|r| r.state != ReviewState::Approved)
                .count(),
        )
    } else {
        item.pr
            .reviewers
            .iter()
            .filter(|r| r.state != ReviewState::Approved)
            .count()
    };
    let comment = item
        .pr
        .comments
        .iter()
        .find(|c| c.resolved != Some(true) && c.path.is_some());
    ReviewBadgeData {
        state: item.pr.state,
        reasons: item.reasons.clone(),
        priority: item.priority,
        summary: item.summary.clone(),
        approvals,
        changes_requested,
        approvals_needed,
        review_requested,
        thread_id: comment.and_then(|c| c.thread_id.clone()),
        path: comment.and_then(|c| c.path.clone()),
        line: comment.and_then(|c| c.line),
        review_threads_available: caps.supports_forge(ForgeCapability::ReviewThreads),
    }
}

fn review_jump(data: &ReviewBadgeData) -> (Option<BadgeJump>, Option<&'static str>) {
    if !data.review_threads_available {
        let fallback = data.path.as_ref().map(|path| BadgeJump::FileHunk {
            path: path.clone(),
            hunk_index: 0,
            line: data.line,
        });
        return (fallback, Some(SKIP_NO_REVIEW_THREADS));
    }
    if let Some(thread_id) = &data.thread_id {
        (
            Some(BadgeJump::ReviewThread {
                thread_id: thread_id.clone(),
                path: data.path.clone(),
                line: data.line,
            }),
            None,
        )
    } else if let Some(path) = &data.path {
        (
            Some(BadgeJump::FileHunk {
                path: path.clone(),
                hunk_index: 0,
                line: data.line,
            }),
            None,
        )
    } else {
        (None, None)
    }
}

/// Builds the PR review state and approvals-needed badges from [`ReviewBadgeData`].
#[must_use]
pub fn review_badges(data: &ReviewBadgeData) -> Vec<TabBadge> {
    let mut out = Vec::new();
    let (cue, tone, decision, tag) =
        if data.changes_requested > 0 || data.state == ReviewState::ChangesRequested {
            (
                approval_cue(ApprovalState::ChangesRequested),
                BadgeTone::Danger,
                "changes requested",
                "CHG",
            )
        } else if data.review_requested || data.reasons.contains(&InboxReason::ReviewRequested) {
            (
                approval_cue(ApprovalState::Pending),
                BadgeTone::Accent,
                "review requested",
                "REV",
            )
        } else if data.state == ReviewState::Approved || data.approvals > 0 {
            (
                approval_cue(ApprovalState::Approved),
                BadgeTone::Success,
                "approved",
                "APP",
            )
        } else if data.state == ReviewState::Draft {
            (
                approval_cue(ApprovalState::Draft),
                BadgeTone::Neutral,
                "draft",
                "DRF",
            )
        } else {
            return out;
        };
    let (jump, skip_reason) = review_jump(data);
    let mut label = format!("PR review: {decision}; priority {}", data.priority);
    if !data.summary.is_empty() {
        label.push_str(&format!("; {}", data.summary));
    }
    if let Some(reason) = skip_reason {
        label.push_str(&format!("; {reason}"));
    }
    out.push(TabBadge {
        key: "review_state",
        text: format!("{}{tag}", cue.shape),
        tone,
        label,
        jump: jump.clone(),
        skip_reason,
    });
    if data.approvals_needed > 0 {
        out.push(TabBadge {
            key: "approvals_needed",
            text: format!(
                "{}A{}",
                approval_cue(ApprovalState::Pending).shape,
                data.approvals_needed
            ),
            tone: BadgeTone::Warn,
            label: format!(
                "{} approval(s) needed{}{}",
                data.approvals_needed,
                if skip_reason.is_some() { "; " } else { "" },
                skip_reason.unwrap_or_default()
            ),
            jump,
            skip_reason,
        });
    }
    out
}

/// Serde-safe "new commits since my last review" summary from [`ReviewAnchorStore`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SinceLastReviewData {
    pub anchor_key: String,
    pub from: String,
    pub to: String,
    pub commits: usize,
    pub rebased: bool,
    pub force_pushes: usize,
    pub anchor_in_store: bool,
    pub source: String,
    pub first_path: Option<String>,
    pub first_line: Option<u64>,
}

fn first_diff_location(diff: Option<&Diff>) -> (Option<String>, Option<u64>) {
    let Some(file) = diff.and_then(|d| d.files.first()) else {
        return (None, None);
    };
    let line = file
        .hunks
        .first()
        .and_then(|h| h.lines.first())
        .and_then(|l| l.new_line.or(l.old_line));
    (Some(file.path.clone()), line)
}

/// Derives badge data from a locally remembered review anchor and the PR head.
///
/// `ReviewAnchorStore::get` supplies the last reviewed head even after force-pushes or rebases;
/// `commits_since` and `range_diff` come from `build_review_range` / `PrDetail::since_last_review`.
#[must_use]
pub fn since_last_review_from_store(
    store: &ReviewAnchorStore,
    repo_slug: &str,
    number: u64,
    reviewer: &str,
    head: &CommitId,
    commits_since: usize,
    range_diff: Option<&Diff>,
) -> SinceLastReviewData {
    let entry = store.get(repo_slug, number, reviewer);
    let (first_path, first_line) = first_diff_location(range_diff);
    SinceLastReviewData {
        anchor_key: anchor_key(repo_slug, number, reviewer),
        from: entry.map_or_else(String::new, |e| e.head.as_str().to_owned()),
        to: head.as_str().to_owned(),
        commits: commits_since,
        rebased: false,
        force_pushes: entry.map_or(0, |e| e.superseded_heads.len()),
        anchor_in_store: entry.is_some(),
        source: if entry.is_some() {
            "local_store".to_owned()
        } else {
            "base".to_owned()
        },
        first_path,
        first_line,
    }
}

/// Derives badge data from a [`ReviewRange`] while consulting the local [`ReviewAnchorStore`].
#[must_use]
pub fn since_last_review_from_range(
    range: &ReviewRange,
    store: &ReviewAnchorStore,
) -> SinceLastReviewData {
    let mut data = since_last_review_from_store(
        store,
        &range.repo_slug,
        range.number,
        &range.reviewer,
        &range.to,
        range.commits_since.unwrap_or(usize::from(range.changed)),
        Some(&range.diff),
    );
    data.rebased = range.rebased || range.anchor_reachable == Some(false);
    data.force_pushes = data.force_pushes.max(range.force_pushes);
    data.source = match range.source {
        hallmark_forge::github::since_last_review::AnchorSource::Timeline => "timeline".to_owned(),
        hallmark_forge::github::since_last_review::AnchorSource::LocalStore => {
            "local_store".to_owned()
        }
        hallmark_forge::github::since_last_review::AnchorSource::Base => "base".to_owned(),
    };
    data
}

/// Builds the non-color "new commits since my last review" badge.
#[must_use]
pub fn since_last_review_badge(data: &SinceLastReviewData) -> Option<TabBadge> {
    if data.commits == 0 && !data.rebased {
        return None;
    }
    let cue = since_last_review_cue(data.commits, data.rebased);
    let text = if data.rebased {
        format!("{}R", cue.shape)
    } else {
        format!("{}+{}", cue.shape, data.commits)
    };
    let mut label = format!(
        "{}: {} new commit(s) since my last review ({}..{})",
        cue.label,
        data.commits,
        short_sha(&data.from),
        short_sha(&data.to)
    );
    if data.rebased {
        label.push_str("; review anchor rebased");
    }
    if data.force_pushes > 0 {
        label.push_str(&format!("; {} force push(es)", data.force_pushes));
    }
    if !data.anchor_in_store {
        label.push_str("; anchor from forge timeline");
    }
    Some(TabBadge {
        key: "since_last_review",
        text,
        tone: if data.rebased {
            BadgeTone::Danger
        } else {
            BadgeTone::Accent
        },
        label,
        jump: Some(BadgeJump::SinceLastReview {
            from: data.from.clone(),
            to: data.to.clone(),
            commits: data.commits,
            path: data.first_path.clone(),
        }),
        skip_reason: None,
    })
}

/// Serde-safe agent findings summary projected from [`AgentReviewState`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentFindingsData {
    pub open: usize,
    pub first_finding_id: Option<String>,
    pub first_path: Option<String>,
    pub first_hunk: usize,
    pub first_line: Option<u64>,
}

/// Projects open findings from [`AgentReviewState`] into serde-safe badge data.
#[must_use]
pub fn findings_badge_from_agent(agent: &AgentReviewState) -> AgentFindingsData {
    let open = agent.open_findings();
    let first = open.first().map(|finding| {
        (
            finding.id.clone(),
            finding.location.path.clone(),
            finding.location.hunk_index,
            finding.location.new_line.or(finding.location.old_line),
        )
    });
    AgentFindingsData {
        open: open.len(),
        first_finding_id: first.as_ref().map(|(id, ..)| id.clone()),
        first_path: first.as_ref().map(|(_, path, ..)| path.clone()),
        first_hunk: first.as_ref().map_or(0, |(_, _, hunk, _)| *hunk),
        first_line: first.and_then(|(_, _, _, line)| line),
    }
}

/// Builds the non-color agent findings badge.
#[must_use]
pub fn findings_badge(data: &AgentFindingsData) -> Option<TabBadge> {
    if data.open == 0 {
        return None;
    }
    let cue = findings_cue(data.open);
    let jump = data
        .first_finding_id
        .as_ref()
        .map(|id| BadgeJump::AgentFinding {
            finding_id: id.clone(),
            path: data.first_path.clone().unwrap_or_default(),
            hunk_index: data.first_hunk,
            line: data.first_line,
        });
    Some(TabBadge {
        key: "agent_findings",
        text: format!("{}{}", cue.shape, data.open),
        tone: if data.open >= 3 {
            BadgeTone::Danger
        } else {
            BadgeTone::Warn
        },
        label: format!("{}: {} open agent finding(s)", cue.label, data.open),
        jump,
        skip_reason: None,
    })
}

/// Non-color cue for per-repo agent permission policy.
#[must_use]
pub const fn agent_permission_cue(read_only: bool) -> IndicatorCue {
    if read_only {
        IndicatorCue {
            icon: "RO",
            shape: "[RO]",
            label: "AGENT PERMISSIONS READ-ONLY",
        }
    } else {
        IndicatorCue {
            icon: "P",
            shape: "[P]",
            label: "AGENT PERMISSION GRANTS",
        }
    }
}

/// Non-color cue for a pending single-use human approval.
#[must_use]
pub const fn agent_approval_cue() -> IndicatorCue {
    IndicatorCue {
        icon: "A",
        shape: "[A]",
        label: "SINGLE-USE APPROVAL REQUIRED",
    }
}

/// Serde-safe per-repo permission projection for agent task tab/lane badges (#131).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentPermissionData {
    pub repo: String,
    pub grants: usize,
    /// Granted permission names (e.g. `comment`, `suggest_change`).
    pub grant_names: Vec<String>,
    pub read_only: bool,
    pub require_approval: bool,
    /// Explicitly granted protected actions (never pushed or merged automatically).
    pub protected_actions: Vec<String>,
}

/// Builds an actionable per-repo permission badge.
#[must_use]
pub fn agent_permission_badge(data: &AgentPermissionData) -> Option<TabBadge> {
    let cue = agent_permission_cue(data.read_only);
    let mut label = format!(
        "{}: {} per-repo permission grant(s), {}",
        cue.label,
        data.grants,
        if data.require_approval {
            "human approval required for each mutation"
        } else {
            "approval required"
        }
    );
    if !data.protected_actions.is_empty() {
        label.push_str(&format!(
            "; protected actions: {}",
            data.protected_actions.join(", ")
        ));
    }
    label.push_str("; no auto push or merge");
    Some(TabBadge {
        key: "agent_permissions",
        text: if data.read_only {
            cue.shape.to_owned()
        } else {
            format!("{} {}", cue.shape, data.grants)
        },
        tone: if data.read_only {
            BadgeTone::Warn
        } else {
            BadgeTone::Accent
        },
        label,
        jump: Some(BadgeJump::AgentPermissions {
            repo: data.repo.clone(),
        }),
        skip_reason: None,
    })
}

/// Serde-safe single-use approval projection for agent task tab/lane badges (#131).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentApprovalData {
    pub pending: usize,
    pub first_approval_id: Option<String>,
    pub first_tool: Option<String>,
    pub first_repo: Option<String>,
    pub first_digest: Option<String>,
}

/// Builds an actionable single-use approval badge, or `None` when none are pending.
#[must_use]
pub fn agent_approval_badge(data: &AgentApprovalData) -> Option<TabBadge> {
    if data.pending == 0 {
        return None;
    }
    let cue = agent_approval_cue();
    let jump = data
        .first_approval_id
        .as_ref()
        .map(|approval_id| BadgeJump::AgentApproval {
            approval_id: approval_id.clone(),
            tool: data.first_tool.clone().unwrap_or_default(),
            repo: data.first_repo.clone().unwrap_or_default(),
            digest: data.first_digest.clone().unwrap_or_default(),
        });
    Some(TabBadge {
        key: "agent_approvals",
        text: format!("{}{}", cue.shape, data.pending),
        tone: if data.pending > 1 {
            BadgeTone::Danger
        } else {
            BadgeTone::Warn
        },
        label: format!(
            "{}: {} pending single-use approval(s) bound to exact request bytes; no auto push or merge",
            cue.label, data.pending
        ),
        jump,
        skip_reason: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badge_cues_use_distinct_shapes_and_labels() {
        let cues = vec![
            ci_cue(CiState::Failure),
            ci_cue(CiState::Running),
            ci_cue(CiState::Success),
            approval_cue(ApprovalState::ChangesRequested),
            approval_cue(ApprovalState::Pending),
            approval_cue(ApprovalState::Approved),
            findings_cue(1),
            findings_cue(3),
            since_last_review_cue(3, false),
            since_last_review_cue(3, true),
        ];
        for (i, cue) in cues.iter().enumerate() {
            assert!(
                cue.shape.starts_with('[') && cue.shape.ends_with(']'),
                "{} must have a bracketed shape",
                cue.label
            );
            for other in &cues[i + 1..] {
                assert_ne!(
                    (cue.shape, cue.label),
                    (other.shape, other.label),
                    "duplicate cue for {} and {}",
                    cue.label,
                    other.label
                );
            }
        }
        assert_eq!(format_duration(45), "45s");
        assert_eq!(format_duration(150), "2m30s");
        assert_eq!(format_duration(3_720), "1h2m");
        assert_eq!(agent_permission_cue(true).shape, "[RO]");
        assert_eq!(agent_permission_cue(false).shape, "[P]");
        assert_eq!(agent_approval_cue().shape, "[A]");
    }

    #[test]
    fn agent_permission_and_approval_badges_are_actionable() {
        let read_only = agent_permission_badge(&AgentPermissionData {
            repo: "acme/widget".to_owned(),
            read_only: true,
            require_approval: true,
            ..AgentPermissionData::default()
        })
        .expect("read-only badge");
        assert_eq!(read_only.key, "agent_permissions");
        assert_eq!(read_only.text, "[RO]");
        assert!(read_only.label.contains("no auto push or merge"));
        assert_eq!(
            read_only.jump,
            Some(BadgeJump::AgentPermissions {
                repo: "acme/widget".to_owned()
            })
        );

        let approval = agent_approval_badge(&AgentApprovalData {
            pending: 2,
            first_approval_id: Some("approval-7".to_owned()),
            first_tool: Some("hallmark.comment".to_owned()),
            first_repo: Some("acme/widget".to_owned()),
            first_digest: Some("deadbeef".to_owned()),
        })
        .expect("approval badge");
        assert_eq!(approval.key, "agent_approvals");
        assert_eq!(approval.text, "[A]2");
        assert_eq!(
            approval.jump,
            Some(BadgeJump::AgentApproval {
                approval_id: "approval-7".to_owned(),
                tool: "hallmark.comment".to_owned(),
                repo: "acme/widget".to_owned(),
                digest: "deadbeef".to_owned(),
            })
        );
        assert!(agent_approval_badge(&AgentApprovalData::default()).is_none());
    }
}

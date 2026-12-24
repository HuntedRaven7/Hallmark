//! Contract tests for session status badges (#127) over recorded normalized fixtures.
//!
//! The fixture mirrors the recorded GitHub check runs (`7001` failing required, `7002` passing
//! required, `7003` optional running), PR inbox classification, `ReviewAnchorStore` entry and
//! agent findings from the M3/M6 contracts. It verifies that the badge projections preserve
//! blocking vs optional CI state, durations, review decisions, "since last review" anchors,
//! agent findings, non-color cues and capability skip reasons without any network or I/O in views.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;

use hallmark_app::agent_review::AgentReviewState;
use hallmark_app::badge_cues::{
    BadgeJump, SKIP_NO_CI_LOGS, SKIP_NO_REVIEW_THREADS, ci_badge, ci_badge_from_report,
    findings_badge, findings_badge_from_agent, review_badge_from_inbox, review_badges,
    since_last_review_badge, since_last_review_from_range, since_last_review_from_store,
};
use hallmark_app::session::{Session, SessionId, SessionKind};
use hallmark_app::tabs::{TabState, badge_summary, jump_to_badge};
use hallmark_core::{CapabilitySet, CommitId, ForgeCapabilities, RepoId, ReviewState};
use hallmark_forge::github::checks::ChecksReport;
use hallmark_forge::github::inbox::{InboxItem, InboxReason};
use hallmark_forge::github::since_last_review::{LastReviewEntry, ReviewAnchorStore, ReviewRange};
use hallmark_review::annotations::AgentReviewMetadata;
use rune::Tx;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct ContractFixture {
    checks_report: ChecksReport,
    inbox_item: InboxItem,
    last_review_entry: LastReviewEntry,
    review_range: ReviewRange,
    agent_metadata: AgentReviewMetadata,
}

fn fixture() -> ContractFixture {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/session_badges/contract.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

#[test]
fn ci_badge_distinguishes_blocking_optional_and_duration_with_capability_gating() {
    let f = fixture();
    assert_eq!(f.checks_report.required, 2);
    assert_eq!(f.checks_report.optional, 1);
    assert!(!f.checks_report.required_passed);
    assert_eq!(f.checks_report.failing_checks().len(), 1);

    let github = CapabilitySet::forge(ForgeCapabilities::github());
    let badge = ci_badge(&ci_badge_from_report(&f.checks_report, github)).expect("CI badge");
    assert_eq!(badge.text, "[X]2m30s");
    assert!(badge.label.contains("2 required blocking"));
    assert!(badge.label.contains("1 optional"));
    assert!(badge.label.contains("duration 2m30s"));
    assert_eq!(badge.skip_reason, None);
    assert_eq!(
        badge.jump,
        Some(BadgeJump::CheckLog {
            check_id: "7001".to_owned(),
            name: "unit (Linux)".to_owned(),
            url: Some("https://github.com/acme/widget/actions/runs/7001".to_owned()),
        })
    );

    let gitea = CapabilitySet::forge(ForgeCapabilities::gitea());
    let gated = ci_badge(&ci_badge_from_report(&f.checks_report, gitea)).expect("CI badge");
    assert_eq!(gated.skip_reason, Some(SKIP_NO_CI_LOGS));
    assert!(gated.label.contains(SKIP_NO_CI_LOGS));
    assert_eq!(
        gated.jump,
        Some(BadgeJump::FileHunk {
            path: "src/tabs.rs".to_owned(),
            hunk_index: 0,
            line: Some(42),
        })
    );
}

#[test]
fn review_and_approvals_badges_follow_inbox_reasons_and_review_thread_capability() {
    let f = fixture();
    assert_eq!(f.inbox_item.priority, 60);
    assert!(f.inbox_item.reasons.contains(&InboxReason::ReviewRequested));
    let github = CapabilitySet::forge(ForgeCapabilities::github());
    let badges = review_badges(&review_badge_from_inbox(&f.inbox_item, github));
    let state = badges
        .iter()
        .find(|b| b.key == "review_state")
        .expect("review state badge");
    // Changes requested takes precedence over review requested, with a distinct shape.
    assert_eq!(state.text, "[!]CHG");
    assert!(state.label.contains("changes requested"));
    assert_eq!(
        state.jump,
        Some(BadgeJump::ReviewThread {
            thread_id: "thread-42".to_owned(),
            path: Some("src/tabs.rs".to_owned()),
            line: Some(42),
        })
    );
    assert_eq!(state.skip_reason, None);
    let approvals = badges
        .iter()
        .find(|b| b.key == "approvals_needed")
        .expect("approvals needed badge");
    assert_eq!(approvals.text, "[?]A1");

    let gitea = CapabilitySet::forge(ForgeCapabilities::gitea());
    let gated = review_badges(&review_badge_from_inbox(&f.inbox_item, gitea));
    let gated_state = gated
        .iter()
        .find(|b| b.key == "review_state")
        .expect("review state badge");
    assert_eq!(gated_state.skip_reason, Some(SKIP_NO_REVIEW_THREADS));
    assert!(gated_state.label.contains(SKIP_NO_REVIEW_THREADS));
    assert_eq!(
        gated_state.jump,
        Some(BadgeJump::FileHunk {
            path: "src/tabs.rs".to_owned(),
            hunk_index: 0,
            line: Some(42),
        })
    );
}

#[test]
fn since_last_review_and_agent_findings_use_recorded_anchors_and_open_findings() {
    let f = fixture();
    let mut store = ReviewAnchorStore::in_memory();
    store
        .record(
            &f.last_review_entry.repo_slug,
            f.last_review_entry.number,
            &f.last_review_entry.reviewer,
            f.last_review_entry.head.clone(),
            f.last_review_entry.review_event_id.clone(),
            f.last_review_entry.recorded_at,
        )
        .expect("record anchor");
    store
        .note_force_push("acme/widget", 7, "alice", CommitId::new("9990000"))
        .expect("note force push");
    assert_eq!(
        store.get("acme/widget", 7, "alice"),
        Some(&f.last_review_entry)
    );

    let from_store = since_last_review_from_store(
        &store,
        "acme/widget",
        7,
        "alice",
        &CommitId::new("bbb2222"),
        3,
        Some(&f.review_range.diff),
    );
    assert_eq!(from_store.from, "aaa1111");
    assert_eq!(from_store.to, "bbb2222");
    assert_eq!(from_store.commits, 3);
    assert!(from_store.anchor_in_store);
    assert_eq!(from_store.first_path.as_deref(), Some("src/tabs.rs"));
    let badge = since_last_review_badge(&from_store).expect("since last review badge");
    assert_eq!(badge.text, "[R]+3");
    assert!(badge.label.contains("since my last review"));
    assert_eq!(
        badge.jump,
        Some(BadgeJump::SinceLastReview {
            from: "aaa1111".to_owned(),
            to: "bbb2222".to_owned(),
            commits: 3,
            path: Some("src/tabs.rs".to_owned()),
        })
    );

    let from_range = since_last_review_from_range(&f.review_range, &store);
    assert_eq!(from_range.commits, 3);
    assert_eq!(from_range.force_pushes, 1);
    assert_eq!(from_range.source, "local_store");
    assert_eq!(since_last_review_badge(&from_range).unwrap().text, "[R]+3");

    let agent = AgentReviewState {
        metadata: f.agent_metadata.clone(),
        ..AgentReviewState::default()
    };
    let findings = findings_badge_from_agent(&agent);
    assert_eq!(findings.open, 2);
    assert_eq!(findings.first_finding_id.as_deref(), Some("finding-1"));
    assert_eq!(findings.first_line, Some(42));
    let badge = findings_badge(&findings).expect("findings badge");
    assert_eq!(badge.text, "[F]2");
    assert_eq!(
        badge.jump,
        Some(BadgeJump::AgentFinding {
            finding_id: "finding-1".to_owned(),
            path: "src/tabs.rs".to_owned(),
            hunk_index: 0,
            line: Some(42),
        })
    );
}

#[test]
fn session_tab_badge_summary_and_clicks_from_recorded_fixtures() {
    let f = fixture();
    let github = CapabilitySet::forge(ForgeCapabilities::github());
    let mut session = Session::new(
        SessionKind::PullRequest,
        "#7 Session badges",
        RepoId::new("/repos/acme/widget"),
        1_700_000_000,
    );
    session.id = SessionId::new("pr-7");
    session.pr_number = Some(7);
    session.badges.approvals = 1;
    let mut store = ReviewAnchorStore::in_memory();
    store
        .record(
            "acme/widget",
            7,
            "alice",
            CommitId::new("aaa1111"),
            None,
            1_700_000_000,
        )
        .expect("record");
    let agent = AgentReviewState {
        metadata: f.agent_metadata.clone(),
        ..AgentReviewState::default()
    };
    let state = TabState {
        capabilities: github,
        ci: Some(ci_badge_from_report(&f.checks_report, github)),
        review: Some(review_badge_from_inbox(&f.inbox_item, github)),
        since_last_review: Some(since_last_review_from_range(&f.review_range, &store)),
        agent_findings: Some(findings_badge_from_agent(&agent)),
        ..TabState::default()
    };

    let summary = badge_summary(&session, &state);
    let keys: Vec<&str> = summary.badges.iter().map(|b| b.key).collect();
    for expected in [
        "ci_report",
        "review_state",
        "approvals_needed",
        "since_last_review",
        "agent_findings",
    ] {
        assert!(keys.contains(&expected), "missing {expected} in {keys:?}");
    }
    for badge in &summary.badges {
        assert!(
            !badge.text.is_empty() && !badge.label.is_empty(),
            "{} needs text and an accessible label",
            badge.key
        );
        if matches!(
            badge.key,
            "ci_report"
                | "review_state"
                | "approvals_needed"
                | "since_last_review"
                | "agent_findings"
        ) {
            assert!(
                badge.text.starts_with('[') && badge.text.contains(']'),
                "{} needs a non-color shape cue",
                badge.key
            );
        }
    }
    assert_eq!(summary.badges.iter().filter(|b| b.key == "ci").count(), 0);
    assert!(summary.accessible_summary().contains("2m30s"));
    assert!(
        summary
            .accessible_summary()
            .contains("since my last review")
    );

    let mut app = hallmark_app::State::new(20);
    let mut tx = Tx::default();
    app.sessions.add(session.clone()).expect("add session");
    app.tabs.states.insert(session.id.clone(), state);
    let ci = summary
        .badges
        .iter()
        .find(|b| b.key == "ci_report")
        .expect("ci badge");
    jump_to_badge(&mut app, &mut tx, &session.id, ci);
    assert_eq!(app.sessions.active_id(), Some(&session.id));
    assert!(app.status.contains("Check log: unit (Linux) [7001]"));

    let since = summary
        .badges
        .iter()
        .find(|b| b.key == "since_last_review")
        .expect("since badge");
    jump_to_badge(&mut app, &mut tx, &session.id, since);
    assert!(app.status.contains("3 new commit(s) since my last review"));

    let findings = summary
        .badges
        .iter()
        .find(|b| b.key == "agent_findings")
        .expect("findings badge");
    jump_to_badge(&mut app, &mut tx, &session.id, findings);
    assert!(app.agent_review.panel_open);
    assert_eq!(
        app.agent_review.selected_finding.as_deref(),
        Some("finding-1")
    );

    // A PR without a changes-requested decision surfaces the review-requested cue.
    let mut requested = f.inbox_item.clone();
    requested.reasons = vec![InboxReason::ReviewRequested];
    requested.pr.state = ReviewState::Open;
    requested.pr.reviewers.clear();
    let requested_badges = review_badges(&review_badge_from_inbox(&requested, github));
    assert_eq!(requested_badges[0].text, "[?]REV");
    assert_eq!(requested_badges[1].text, "[?]A1");
}

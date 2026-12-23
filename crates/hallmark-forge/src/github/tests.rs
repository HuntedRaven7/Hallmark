//! Unit tests for GitHub inbox classification, triage, detail and timeline mapping.

use serde_json::json;

use hallmark_core::{
    Author, CheckRun, CheckStatus, CommitId, CoreError, Diff, DiffSide, FileStatus, PullRequest,
    Remote, ReviewState,
};

use super::inbox::{
    InboxCandidate, InboxFilter, InboxItem, InboxReason, InboxSort, InboxTriage, TriageAction,
    TriageIntent, TriageKey, build_inbox, priority_score, triage_key_from_char,
};
use super::provider::{GitHubConfig, GitHubRepo};
use super::rest::{
    ChangedFileWire, CheckRunsWire, CombinedStatusWire, CommentWire, CommitWire, IssueEventWire,
    PrWire, ReviewWire, label_names, parse_changed_files, parse_check_runs, parse_comments,
    parse_pr, parse_reviewers,
};
use super::timeline::{
    TimelineAnchorKind, TimelineEventKind, diff_from_changed_files, normalize_timeline,
    parse_unified_hunks, timeline_anchors,
};
use super::{parse_timestamp, unix_now};

const NOW: i64 = 1_800_000_000;

fn pr(number: u64, author: &str, updated_at: i64) -> PullRequest {
    PullRequest {
        id: number.to_string(),
        number,
        title: format!("PR {number}"),
        body: String::new(),
        state: ReviewState::Open,
        author: Author {
            name: author.to_owned(),
            email: String::new(),
        },
        source_branch: "feature".to_owned(),
        target_branch: "main".to_owned(),
        source_repo: None,
        base_commit: CommitId("base".to_owned()),
        head_commit: CommitId("head".to_owned()),
        url: String::new(),
        draft: false,
        mergeable: Some(true),
        reviewers: Vec::new(),
        comments: Vec::new(),
        checks: Vec::new(),
        updated_at: Some(updated_at),
        diff: Diff::default(),
    }
}

fn candidate(number: u64, author: &str, requested: &[&str], assigned: &[&str]) -> InboxCandidate {
    InboxCandidate {
        pr: pr(number, author, NOW - 3600),
        repo_slug: "acme/widget".to_owned(),
        requested_reviewers: requested.iter().map(|s| (*s).to_owned()).collect(),
        assignees: assigned.iter().map(|s| (*s).to_owned()).collect(),
        author_login: Some(author.to_owned()),
        failing_ci: false,
        changes_requested: false,
        from_cache: false,
    }
}

fn item(number: u64, priority: u32, reasons: Vec<InboxReason>) -> InboxItem {
    InboxItem {
        pr: pr(number, "bob", NOW),
        repo_slug: "acme/widget".to_owned(),
        reasons,
        priority,
        summary: String::new(),
        from_cache: false,
    }
}

#[test]
fn parse_timestamp_handles_z_offset_fractional_and_invalid_values() {
    assert_eq!(parse_timestamp("2026-12-22T10:30:00Z"), Some(1797935400));
    assert_eq!(
        parse_timestamp("2026-12-22T11:30:00+01:00"),
        parse_timestamp("2026-12-22T10:30:00Z")
    );
    assert_eq!(
        parse_timestamp("2026-12-22T10:30:00.123456Z"),
        parse_timestamp("2026-12-22T10:30:00Z")
    );
    assert_eq!(parse_timestamp("2026-02-30T00:00:00Z"), None);
    assert_eq!(parse_timestamp("not-a-date"), None);
}

#[test]
fn github_config_and_repo_parsing_cover_hosts_and_remote_schemes() {
    assert_eq!(
        GitHubConfig::for_host("github.com").api_base,
        "https://api.github.com"
    );
    assert_eq!(
        GitHubConfig::for_host("github.acme.com:8443").api_base,
        "https://github.acme.com:8443/api/v3"
    );
    let config = GitHubConfig::default().with_api_base("http://127.0.0.1:8080/");
    assert_eq!(
        config.api_url("repos/acme/widget/pulls"),
        "http://127.0.0.1:8080/repos/acme/widget/pulls"
    );

    for url in [
        "https://github.com/acme/widget.git",
        "git@github.com:acme/widget.git",
        "ssh://git@github.com/acme/widget.git",
        "git://github.com/acme/widget",
    ] {
        let remote = Remote {
            name: "origin".into(),
            url: url.into(),
            forge: None,
        };
        let repo = GitHubRepo::parse_remote(&remote).unwrap();
        assert_eq!(repo.slug(), "acme/widget");
        assert_eq!(repo.api_path("pulls/7"), "repos/acme/widget/pulls/7");
    }
    let local = Remote {
        name: "origin".into(),
        url: "/tmp/local/repo".into(),
        forge: None,
    };
    assert!(GitHubRepo::parse_remote(&local).is_err());
}

#[test]
fn inbox_reasons_classify_all_waiting_on_you_categories() {
    let mut requested = candidate(1, "bob", &["alice"], &[]);
    assert_eq!(
        requested.reasons_for("ALICE"),
        vec![InboxReason::ReviewRequested]
    );

    let mut assigned = candidate(2, "bob", &[], &["alice"]);
    assigned.failing_ci = true;
    assert_eq!(assigned.reasons_for("alice"), vec![InboxReason::Assigned]);

    let mut authored = candidate(3, "alice", &[], &[]);
    authored.failing_ci = true;
    assert_eq!(
        authored.reasons_for("alice"),
        vec![InboxReason::AuthoredFailingCi]
    );

    let mut both = candidate(4, "alice", &["carol"], &[]);
    both.failing_ci = true;
    both.changes_requested = true;
    assert_eq!(
        both.reasons_for("alice"),
        vec![
            InboxReason::AuthoredFailingCi,
            InboxReason::AuthoredChangesRequested
        ]
    );

    authored.pr.state = ReviewState::Merged;
    assert!(authored.reasons_for("alice").is_empty());
    requested.pr.draft = true;
    assert_eq!(
        requested.reasons_for("alice"),
        vec![InboxReason::ReviewRequested]
    );

    let mut other_draft = candidate(5, "bob", &[], &[]);
    other_draft.pr.draft = true;
    other_draft.failing_ci = true;
    assert!(other_draft.reasons_for("alice").is_empty());
}

#[test]
fn priority_score_is_deterministic_and_rewards_urgency_and_freshness() {
    let mut c = candidate(1, "bob", &["alice"], &[]);
    let reasons = c.reasons_for("alice");
    let fresh = priority_score(&c, &reasons, NOW);
    assert_eq!(fresh, 70); // 60 + 10 freshness
    c.pr.updated_at = Some(NOW - 10 * 86_400);
    assert_eq!(priority_score(&c, &reasons, NOW), 60);

    c.failing_ci = true;
    assert_eq!(priority_score(&c, &reasons, NOW), 75); // +15 failing CI
    c.pr.draft = true;
    assert_eq!(priority_score(&c, &reasons, NOW), 65); // -10 draft
    assert!(priority_score(&c, &[], NOW) == 0);
    assert!(priority_score(&c, &reasons, i64::MIN) <= 100);
}

#[test]
fn build_inbox_filters_and_sorts_deterministically() {
    let mut a = candidate(7, "bob", &["alice"], &[]);
    a.pr.updated_at = Some(NOW - 100);
    let mut b = candidate(3, "alice", &[], &[]);
    b.failing_ci = true;
    b.changes_requested = true;
    let mut c = candidate(9, "carol", &[], &["alice"]);
    c.pr.updated_at = Some(NOW - 10);
    let mut d = candidate(11, "bob", &["dave"], &[]);
    d.pr.title = "Fix cache bug".to_owned();

    let all = build_inbox(
        vec![a.clone(), b.clone(), c.clone(), d.clone()],
        "alice",
        &InboxFilter::default(),
        InboxSort::Priority,
        NOW,
    );
    assert_eq!(
        all.iter().map(|i| i.pr.number).collect::<Vec<_>>(),
        vec![3, 7, 9]
    );

    let assigned = build_inbox(
        vec![a, b, c, d.clone()],
        "alice",
        &InboxFilter {
            reasons: vec![InboxReason::Assigned],
            ..InboxFilter::default()
        },
        InboxSort::Priority,
        NOW,
    );
    assert_eq!(assigned.len(), 1);
    assert_eq!(assigned[0].pr.number, 9);

    let by_title = build_inbox(
        vec![d],
        "alice",
        &InboxFilter {
            title_contains: Some("cache".to_owned()),
            min_priority: Some(40),
            ..InboxFilter::default()
        },
        InboxSort::Priority,
        NOW,
    );
    assert!(by_title.is_empty()); // d is not waiting on alice
}

#[test]
fn keyboard_triage_navigates_sorts_filters_and_opens_selection() {
    let rows = vec![
        item(1, 90, vec![InboxReason::ReviewRequested]),
        item(2, 70, vec![InboxReason::Assigned]),
        item(3, 50, vec![InboxReason::AuthoredFailingCi]),
    ];
    let mut triage = InboxTriage::new(InboxSort::Priority, InboxFilter::default());
    triage.items = rows;
    triage.selected = Some(0);

    assert_eq!(triage.handle_key(TriageKey::Down), None);
    assert_eq!(triage.selected_index(), Some(1));
    assert_eq!(triage.handle_key(TriageKey::Up), None);
    assert_eq!(triage.selected_index(), Some(0));
    assert_eq!(triage.handle_key(TriageKey::End), None);
    assert_eq!(triage.selected_index(), Some(2));
    assert_eq!(triage.handle_key(TriageKey::Home), None);
    assert_eq!(triage.selected_index(), Some(0));

    assert_eq!(
        triage.handle_key(TriageKey::Open),
        Some(TriageIntent::Open(item(
            1,
            90,
            vec![InboxReason::ReviewRequested]
        )))
    );

    assert_eq!(triage.handle_key(TriageKey::CycleSort), None);
    assert_eq!(triage.sort, InboxSort::Updated);
    assert_eq!(triage.selected_index(), Some(0));

    triage.set_filter(InboxFilter {
        reasons: vec![InboxReason::Assigned],
        ..InboxFilter::default()
    });
    assert_eq!(triage.visible_items().len(), 1);
    assert_eq!(triage.selected_item().unwrap().pr.number, 2);
    assert_eq!(triage.handle_key(TriageKey::ClearFilter), None);
    assert_eq!(triage.visible_items().len(), 3);

    assert_eq!(triage_key_from_char('j'), Some(TriageKey::Down));
    assert_eq!(triage_key_from_char('k'), Some(TriageKey::Up));
    assert_eq!(triage_key_from_char('g'), Some(TriageKey::Home));
    assert_eq!(triage_key_from_char('G'), Some(TriageKey::End));
    assert_eq!(triage_key_from_char('\r'), Some(TriageKey::Open));
    assert_eq!(triage_key_from_char('s'), Some(TriageKey::CycleSort));
    assert_eq!(triage_key_from_char('/'), Some(TriageKey::ClearFilter));
    assert_eq!(triage_key_from_char('?'), None);
    assert_eq!(TriageKey::from(TriageAction::Next), TriageKey::Down);
}

#[test]
fn unified_hunk_parsing_preserves_line_sides_and_ignores_no_newline_markers() {
    let patch = "@@ -1,3 +1,4 @@ fn main() {\n context\n-removed\n+added\n+added2\n }\n\\ No newline at end of file\n";
    let hunks = parse_unified_hunks(patch);
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].old_range.count, 3);
    assert_eq!(hunks[0].new_range.count, 4);
    assert_eq!(hunks[0].lines.len(), 6);
    assert!(hunks[0].validate().is_ok());
    assert_eq!(
        hunks[0].header.as_deref(),
        Some("@@ -1,3 +1,4 @@ fn main() {")
    );
}

#[test]
fn changed_files_map_to_valid_normalized_diff() {
    let files = parse_changed_files(&[
        ChangedFileWire {
            filename: "src/lib.rs".into(),
            status: Some("modified".into()),
            additions: Some(2),
            deletions: Some(1),
            changes: Some(3),
            patch: Some("@@ -1,2 +1,3 @@\n a\n-b\n+c\n+d\n".into()),
            previous_filename: None,
        },
        ChangedFileWire {
            filename: "assets/logo.png".into(),
            status: Some("modified".into()),
            additions: None,
            deletions: None,
            changes: Some(0),
            patch: None,
            previous_filename: None,
        },
        ChangedFileWire {
            filename: "src/new.rs".into(),
            status: Some("renamed".into()),
            additions: Some(0),
            deletions: Some(0),
            changes: Some(0),
            patch: None,
            previous_filename: Some("src/old.rs".into()),
        },
    ]);
    assert_eq!(files[0].status, FileStatus::Modified);
    let diff = diff_from_changed_files(&files);
    assert!(diff.validate().is_ok());
    assert_eq!(diff.stats().additions, 2);
    assert_eq!(diff.stats().deletions, 1);
    assert_eq!(
        diff.file("src/new.rs")
            .unwrap()
            .rename
            .as_ref()
            .unwrap()
            .from,
        "src/old.rs"
    );
}

#[test]
fn check_run_mapping_combines_checks_and_legacy_statuses() {
    let runs: CheckRunsWire = serde_json::from_value(json!({
        "total_count": 2,
        "check_runs": [
            {"id": 10, "name": "unit", "status": "completed", "conclusion": "success",
             "started_at": "2026-12-22T10:00:00Z", "completed_at": "2026-12-22T10:01:00Z"},
            {"id": 11, "name": "lint", "status": "completed", "conclusion": "failure"}
        ]
    }))
    .unwrap();
    let status: CombinedStatusWire = serde_json::from_value(json!({
        "state": "pending",
        "statuses": [
            {"id": 5, "context": "ci/build", "state": "pending"},
            {"id": 6, "context": "unit", "state": "failure"}
        ]
    }))
    .unwrap();
    let checks = parse_check_runs(&runs, &status);
    assert_eq!(checks.len(), 3);
    assert_eq!(
        checks.iter().find(|c| c.name == "unit").unwrap().status,
        CheckStatus::Success
    );
    assert_eq!(
        checks.iter().find(|c| c.name == "lint").unwrap().status,
        CheckStatus::Failure
    );
    assert_eq!(
        checks.iter().find(|c| c.name == "ci/build").unwrap().status,
        CheckStatus::Pending
    );
    assert!(super::rest::has_failing_checks(&checks));
}

#[test]
fn comment_and_reviewer_mappings_normalize_threads_suggestions_and_decisions() {
    let comments = parse_comments(&[
        CommentWire {
            body: Some("Please fix\n\n```suggestion\nlet x = 1;\n```".into()),
            created_at: Some("2026-12-22T10:00:00Z".into()),
            user: Some(super::rest::UserWire {
                login: "alice".into(),
                ..Default::default()
            }),
            ..Default::default()
        },
        CommentWire {
            id: Some(42),
            body: Some("Inlined".into()),
            created_at: Some("2026-12-22T10:01:00Z".into()),
            path: Some("src/lib.rs".into()),
            line: Some(12),
            side: Some("RIGHT".into()),
            pull_request_review_id: Some(7),
            user: Some(super::rest::UserWire {
                login: "bob".into(),
                ..Default::default()
            }),
            ..Default::default()
        },
    ]);
    assert_eq!(comments.len(), 2);
    assert_eq!(comments[0].suggestion.as_deref(), Some("let x = 1;"));
    assert_eq!(comments[1].thread_id.as_deref(), Some("review:7"));
    assert_eq!(comments[1].line, Some(12));
    assert_eq!(comments[1].side, Some(DiffSide::New));

    let pr: PrWire = serde_json::from_value(json!({
        "number": 7,
        "requested_reviewers": [{"login": "alice"}],
        "assignees": [{"login": "bob"}]
    }))
    .unwrap();
    let reviews = vec![ReviewWire {
        user: Some(super::rest::UserWire {
            login: "alice".into(),
            ..Default::default()
        }),
        state: Some("CHANGES_REQUESTED".into()),
        ..Default::default()
    }];
    let reviewers = parse_reviewers(&pr, &reviews);
    assert_eq!(reviewers.len(), 1);
    assert_eq!(reviewers[0].state, ReviewState::ChangesRequested);
    assert_eq!(label_names(&pr.labels), Vec::<String>::new());
}

#[test]
fn timeline_normalization_orders_events_and_computes_review_anchors() {
    let events: Vec<IssueEventWire> = serde_json::from_value(json!([
        {"id": 1, "event": "committed", "commit_id": "c1", "created_at": "2026-12-20T10:00:00Z"},
        {"id": 2, "event": "reviewed", "actor": {"login": "alice"}, "commit_id": "c1",
         "state": "APPROVED", "created_at": "2026-12-20T11:00:00Z"},
        {"id": 3, "event": "labeled", "label": {"name": "needs-work"},
         "created_at": "2026-12-20T12:00:00Z"},
        {"id": 4, "event": "assigned", "assignee": {"login": "bob"},
         "created_at": "2026-12-20T12:01:00Z"},
        {"id": 5, "event": "head_ref_force_pushed", "commit_id": "c2",
         "actor": {"login": "bob"}, "created_at": "2026-12-21T09:00:00Z"},
        {"id": 6, "event": "reviewed", "actor": {"login": "carol"}, "commit_id": "c2",
         "state": "CHANGES_REQUESTED", "created_at": "2026-12-21T10:00:00Z"}
    ]))
    .unwrap();
    let commits: Vec<CommitWire> = serde_json::from_value(json!([
        {"sha": "c1", "commit": {"message": "first", "committer": {"date": "2026-12-20T10:00:00Z"}}},
        {"sha": "c2", "commit": {"message": "second", "committer": {"date": "2026-12-21T09:00:00Z"}}}
    ]))
    .unwrap();
    let reviews = vec![ReviewWire {
        user: Some(super::rest::UserWire {
            login: "alice".into(),
            ..Default::default()
        }),
        state: Some("APPROVED".into()),
        body: Some("LGTM".into()),
        ..Default::default()
    }];
    let checks = vec![CheckRun {
        id: "99".into(),
        name: "unit".into(),
        status: CheckStatus::Failure,
        conclusion: Some("failure".into()),
        url: None,
        started_at: None,
        completed_at: Some(1_797_000_000),
    }];
    let timeline = normalize_timeline(&events, &checks, &commits, &reviews, &CommitId("c2".into()));
    assert!(
        timeline
            .windows(2)
            .all(|w| w[0].timestamp <= w[1].timestamp)
    );
    assert_eq!(
        timeline
            .iter()
            .filter(|e| matches!(e.kind, TimelineEventKind::Commit { .. }))
            .count(),
        2
    );
    assert!(timeline.iter().any(|e| matches!(&e.kind, TimelineEventKind::ForcePush { from, to } if from.0 == "c1" && to.0 == "c2")));
    assert!(timeline.iter().any(|e| matches!(&e.kind, TimelineEventKind::LabelChanged { added, .. } if added == &vec!["needs-work"])));
    assert!(timeline.iter().any(|e| matches!(&e.kind, TimelineEventKind::AssigneeChanged { added, .. } if added == &vec!["bob"])));
    assert!(
        timeline
            .iter()
            .any(|e| matches!(&e.kind, TimelineEventKind::Review { body, .. } if body == "LGTM"))
    );

    let anchors = timeline_anchors(&timeline, &CommitId("c2".into()));
    assert!(
        anchors
            .iter()
            .any(|a| a.kind == TimelineAnchorKind::LastReview && a.head.0 == "c1")
    );
    assert!(
        anchors
            .iter()
            .any(|a| a.kind == TimelineAnchorKind::HeadAdvanced && a.head.0 == "c2")
    );
    assert_eq!(
        anchors.last().unwrap().kind,
        TimelineAnchorKind::CurrentHead
    );

    let mut core_pr = pr(7, "bob", NOW);
    core_pr.head_commit = CommitId("c2".into());
    let detail = super::rest::build_pr_detail(
        core_pr,
        vec!["needs-work".into()],
        Vec::new(),
        Vec::new(),
        timeline,
    );
    let alice = detail.since_last_review("alice");
    assert_eq!(alice.from.0, "c1");
    assert_eq!(alice.to.0, "c2");
    assert!(alice.changed);
    assert_eq!(alice.force_pushes, 1);
    assert!(alice.review_event_id.is_some());
    assert_eq!(
        detail
            .timeline_since(alice.review_event_id.as_deref().unwrap())
            .len(),
        alice.events.len()
    );

    let nobody = detail.since_last_review("nobody");
    assert_eq!(nobody.from.0, "base");
    assert_eq!(nobody.review_event_id, None);
}

#[test]
fn pr_wire_mapping_handles_forks_drafts_and_mergeable() {
    let wire: PrWire = serde_json::from_value(json!({
        "id": 1001,
        "number": 12,
        "title": "Add feature",
        "body": "Description",
        "state": "open",
        "draft": true,
        "mergeable": false,
        "html_url": "https://github.com/acme/widget/pull/12",
        "user": {"login": "alice"},
        "head": {"ref": "feature", "sha": "headsha", "repo": {"full_name": "alice/widget"}},
        "base": {"ref": "main", "sha": "basesha", "repo": {"full_name": "acme/widget"}},
        "updated_at": "2026-12-22T00:00:00Z",
        "labels": [{"name": "enhancement"}, "needs-review"]
    }))
    .unwrap();
    let core = parse_pr(&wire, Vec::new(), Vec::new(), Vec::new(), Diff::default());
    assert_eq!(core.state, ReviewState::Draft);
    assert!(core.draft);
    assert_eq!(core.mergeable, Some(false));
    assert_eq!(core.source_repo.as_deref(), Some("alice/widget"));
    assert_eq!(core.head_commit.0, "headsha");
    assert_eq!(core.base_commit.0, "basesha");
    assert_eq!(core.author.name, "alice");
    assert_eq!(
        label_names(&wire.labels),
        vec!["enhancement", "needs-review"]
    );
}

#[test]
fn http_error_mapping_never_leaks_tokens() {
    let error = super::map_http_error(super::super::http::HttpError::Status {
        status: 404,
        body_excerpt: "Bearer ghu_secret_should_not_appear".to_owned(),
    });
    assert_eq!(
        error,
        CoreError::NotFound {
            kind: "GitHub resource",
            id: "requested path".into()
        }
    );
    let err = super::map_http_error(super::super::http::HttpError::Transport("boom".into()));
    assert!(!err.to_string().contains("ghu_secret"));
    let _ = unix_now();
}

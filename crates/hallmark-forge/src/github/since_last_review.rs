//! Unit tests for "what changed since my last review" (#50).

use hallmark_core::{Author, Comment, CommitId, Diff, DiffSide, PullRequest, ReviewState};

use super::*;
use crate::github::timeline::{PrDetail, TimelineAnchorKind, TimelineEventKind, timeline_anchors};

fn comment(id: &str, author: &str, path: Option<&str>, line: Option<u64>) -> Comment {
    Comment {
        id: id.to_owned(),
        author: Author {
            name: author.to_owned(),
            email: String::new(),
        },
        body: format!("note {id}"),
        created_at: 100,
        thread_id: None,
        path: path.map(str::to_owned),
        line,
        side: Some(DiffSide::New),
        suggestion: None,
        resolved: None,
    }
}

fn timeline_event(
    id: &str,
    kind: TimelineEventKind,
    timestamp: i64,
    author: Option<&str>,
    head: Option<&str>,
) -> TimelineEvent {
    TimelineEvent {
        id: id.to_owned(),
        kind,
        timestamp,
        author: author.map(reviewer_author),
        head: head.map(|s| CommitId(s.to_owned())),
        is_anchor: true,
        summary: None,
        url: None,
    }
}

fn detail(head: &str, comments: Vec<Comment>, timeline: Vec<TimelineEvent>) -> PrDetail {
    let pr = PullRequest {
        id: "7".to_owned(),
        number: 7,
        title: "PR 7".to_owned(),
        body: String::new(),
        state: ReviewState::Open,
        author: reviewer_author("bob"),
        source_branch: "topic".to_owned(),
        target_branch: "main".to_owned(),
        source_repo: None,
        base_commit: CommitId("base".to_owned()),
        head_commit: CommitId(head.to_owned()),
        url: String::new(),
        draft: false,
        mergeable: Some(true),
        reviewers: Vec::new(),
        comments,
        checks: Vec::new(),
        updated_at: None,
        diff: Diff::default(),
    };
    let anchors = timeline_anchors(&timeline, &pr.head_commit);
    assert!(
        anchors
            .iter()
            .any(|a| a.kind == TimelineAnchorKind::CurrentHead)
    );
    PrDetail {
        pr,
        labels: Vec::new(),
        changed_files: Vec::new(),
        commits: Vec::new(),
        timeline,
        anchors,
    }
}

fn sample_diff() -> Diff {
    use hallmark_core::{FileDiff, FileStatus, Hunk, LineKind};
    Diff {
        files: vec![FileDiff {
            path: "src/cache.rs".to_owned(),
            status: FileStatus::Modified,
            old_mode: None,
            new_mode: None,
            rename: None,
            binary: None,
            hunks: vec![Hunk::from_parts(
                1,
                1,
                Some("@@ -1,2 +1,3 @@".to_owned()),
                &[
                    (LineKind::Context, "fn get() {"),
                    (LineKind::Added, "    cached()"),
                    (LineKind::Context, "}"),
                ],
            )],
            mode_change_only: false,
        }],
        truncated: false,
    }
}

#[test]
fn store_persists_entries_per_repo_pr_and_reviewer() {
    let dir = std::env::temp_dir().join(format!("hallmark-anchors-{}-test", std::process::id()));
    let path = dir.join("anchors.json");
    let _ = fs::remove_dir_all(&dir);

    let mut store = ReviewAnchorStore::at(&path).expect("create store");
    store
        .record(
            "acme/widget",
            7,
            "alice",
            CommitId("rev1".to_owned()),
            Some("review:1".to_owned()),
            100,
        )
        .expect("record");
    store
        .record(
            "acme/widget",
            7,
            "bob",
            CommitId("rev2".to_owned()),
            None,
            101,
        )
        .expect("record");
    store
        .record(
            "acme/other",
            7,
            "alice",
            CommitId("rev3".to_owned()),
            None,
            102,
        )
        .expect("record");
    assert_eq!(store.entries().len(), 3);

    let reloaded = ReviewAnchorStore::at(&path).expect("reload store");
    assert_eq!(
        reloaded.get("acme/widget", 7, "alice").unwrap().head.0,
        "rev1"
    );
    assert_eq!(
        reloaded.get("acme/widget", 7, "bob").unwrap().head.0,
        "rev2"
    );
    assert_eq!(
        reloaded.get("acme/other", 7, "alice").unwrap().head.0,
        "rev3"
    );

    // Recording a newer head keeps the older SHA as a force-push marker.
    store
        .record(
            "acme/widget",
            7,
            "alice",
            CommitId("rev4".to_owned()),
            Some("review:2".to_owned()),
            200,
        )
        .expect("record new head");
    assert_eq!(
        store
            .get("acme/widget", 7, "alice")
            .unwrap()
            .superseded_heads,
        vec![CommitId("rev1".to_owned())]
    );
    assert!(store.remove("acme/other", 7, "alice").expect("remove"));
    assert!(store.get("acme/other", 7, "alice").is_none());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn anchor_survives_force_push_and_rebase_with_local_store() {
    let timeline = vec![
        timeline_event(
            "review:1",
            TimelineEventKind::Review {
                state: ReviewState::Approved,
                body: "looks good".to_owned(),
            },
            10,
            Some("alice"),
            Some("rev1"),
        ),
        timeline_event(
            "push:1",
            TimelineEventKind::ForcePush {
                from: CommitId("rev1".to_owned()),
                to: CommitId("current".to_owned()),
            },
            20,
            Some("bob"),
            Some("current"),
        ),
    ];
    let comments = vec![
        comment("1", "alice", Some("src/cache.rs"), Some(2)),
        comment("2", "bob", Some("src/cache.rs"), Some(2)),
    ];
    let detail = detail("current", comments, timeline);
    let mut store = ReviewAnchorStore::in_memory();
    store
        .record(
            "acme/widget",
            7,
            "alice",
            CommitId("rev1".to_owned()),
            Some("review:1".to_owned()),
            10,
        )
        .expect("record");
    store
        .note_force_push("acme/widget", 7, "alice", CommitId("rev1".to_owned()))
        .expect("note");

    // Graph after rebase: "rev1" is no longer an ancestor of "current".
    let graph = vec![
        CommitGraphNode {
            sha: CommitId("base".to_owned()),
            parents: vec![],
        },
        CommitGraphNode {
            sha: CommitId("rev1".to_owned()),
            parents: vec![CommitId("base".to_owned())],
        },
        CommitGraphNode {
            sha: CommitId("current".to_owned()),
            parents: vec![CommitId("base".to_owned())],
        },
    ];
    let range = build_review_range(
        &detail,
        "acme/widget",
        7,
        "alice",
        &store,
        sample_diff(),
        &graph,
        30,
    );
    assert_eq!(range.source, AnchorSource::LocalStore);
    assert_eq!(range.from.0, "rev1");
    assert_eq!(range.to.0, "current");
    assert!(range.changed);
    assert_eq!(range.force_pushes, 1);
    assert_eq!(range.anchor_reachable, Some(false));
    assert!(range.rebased);
    assert_eq!(range.commits_since, None);
    assert_eq!(range.diff.files.len(), 1);
    assert_eq!(range.comments_in_context.len(), 1, "only alice's comments");
    assert_eq!(
        range.comments_in_context[0].status,
        CommentContextStatus::Unchanged
    );
    assert!(range.comments_in_context[0].line_still_present);

    // Without a local store, the timeline anchor still finds rev1.
    let empty = ReviewAnchorStore::in_memory();
    let timeline_range = build_review_range(
        &detail,
        "acme/widget",
        7,
        "alice",
        &empty,
        Diff::default(),
        &[],
        30,
    );
    assert_eq!(timeline_range.source, AnchorSource::Timeline);
    assert_eq!(timeline_range.from.0, "rev1");
    assert_eq!(
        timeline_range.comments_in_context[0].status,
        CommentContextStatus::Unchanged
    );
}

#[test]
fn comment_context_detects_moved_and_stale_comments() {
    let comments = vec![
        comment("1", "alice", Some("src/cache.rs"), Some(99)),
        comment("2", "alice", Some("src/old.rs"), Some(2)),
        comment("3", "alice", None, None),
    ];
    let contexts = annotate_comments(&comments, "alice", &sample_diff());
    assert_eq!(contexts.len(), 3);
    assert_eq!(contexts[0].status, CommentContextStatus::Moved);
    assert!(contexts[0].in_range_diff);
    assert_eq!(contexts[1].status, CommentContextStatus::Stale);
    assert!(!contexts[1].in_range_diff);
    assert_eq!(contexts[2].status, CommentContextStatus::Discussion);
}

#[test]
fn commit_graph_counts_new_commits_when_anchor_is_reachable() {
    let graph = vec![
        CommitGraphNode {
            sha: CommitId("base".to_owned()),
            parents: vec![],
        },
        CommitGraphNode {
            sha: CommitId("rev1".to_owned()),
            parents: vec![CommitId("base".to_owned())],
        },
        CommitGraphNode {
            sha: CommitId("rev2".to_owned()),
            parents: vec![CommitId("rev1".to_owned())],
        },
        CommitGraphNode {
            sha: CommitId("current".to_owned()),
            parents: vec![CommitId("rev2".to_owned())],
        },
    ];
    let mut range = ReviewRange {
        repo_slug: "acme/widget".to_owned(),
        number: 7,
        reviewer: "alice".to_owned(),
        from: CommitId("rev1".to_owned()),
        to: CommitId("current".to_owned()),
        source: AnchorSource::LocalStore,
        review_event_id: None,
        changed: true,
        force_pushes: 0,
        rebased: true,
        anchor_reachable: None,
        commits_since: None,
        events: Vec::new(),
        comments_in_context: Vec::new(),
        diff: Diff::default(),
    };
    range = range.with_diff(sample_diff(), &graph);
    assert_eq!(range.anchor_reachable, Some(true));
    assert!(!range.rebased);
    assert_eq!(range.commits_since, Some(2));
}

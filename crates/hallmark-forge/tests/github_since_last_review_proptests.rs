//! Property-based tests for #50: review anchors survive generated rebase/force-push scenarios.

#![forbid(unsafe_code)]

use std::fs;

use hallmark_core::{Author, Comment, CommitId, Diff, DiffSide, PullRequest, ReviewState};
use hallmark_forge::github::since_last_review::{
    AnchorSource, CommentContextStatus, CommitGraphNode, LastReviewEntry, ReviewAnchorStore,
    ReviewRange, build_review_range,
};
use hallmark_forge::github::timeline::{
    PrDetail, TimelineEvent, TimelineEventKind, timeline_anchors,
};
use proptest::prelude::*;

fn make_comment(id: usize, author: &str, path: Option<&str>, line: Option<u64>) -> Comment {
    Comment {
        id: id.to_string(),
        author: Author {
            name: author.to_owned(),
            email: String::new(),
        },
        body: format!("comment {id}"),
        created_at: 100 + id as i64,
        thread_id: None,
        path: path.map(str::to_owned),
        line,
        side: Some(DiffSide::New),
        suggestion: None,
        resolved: None,
    }
}

fn range_diff() -> Diff {
    use hallmark_core::{FileDiff, FileStatus, Hunk, LineKind};
    let lines: Vec<(LineKind, &str)> = (1..=10)
        .map(|_| (LineKind::Context, "unchanged context"))
        .chain(std::iter::once((LineKind::Added, "new line")))
        .collect();
    let refs: Vec<(LineKind, &str)> = lines;
    Diff {
        files: vec![FileDiff {
            path: "src/a.rs".to_owned(),
            status: FileStatus::Modified,
            old_mode: None,
            new_mode: None,
            rename: None,
            binary: None,
            hunks: vec![Hunk::from_parts(
                1,
                1,
                Some("@@ -1,10 +1,11 @@".to_owned()),
                &refs,
            )],
            mode_change_only: false,
        }],
        truncated: false,
    }
}

fn scenario(
    reviewer: &str,
    pushes: usize,
    rebased: bool,
    comment_lines: &[u64],
) -> (
    PrDetail,
    ReviewAnchorStore,
    Vec<CommitGraphNode>,
    Diff,
    Vec<Comment>,
) {
    let store = ReviewAnchorStore::in_memory();
    let mut graph = vec![
        CommitGraphNode {
            sha: CommitId("base".to_owned()),
            parents: vec![],
        },
        CommitGraphNode {
            sha: CommitId("rev".to_owned()),
            parents: vec![CommitId("base".to_owned())],
        },
    ];
    let mut timeline = vec![TimelineEvent {
        id: "review:1".to_owned(),
        kind: TimelineEventKind::Review {
            state: ReviewState::Approved,
            body: "Reviewed".to_owned(),
        },
        timestamp: 10,
        author: Some(Author {
            name: reviewer.to_owned(),
            email: String::new(),
        }),
        head: Some(CommitId("rev".to_owned())),
        is_anchor: true,
        summary: None,
        url: None,
    }];

    let mut parent = if rebased {
        "base".to_owned()
    } else {
        "rev".to_owned()
    };
    let mut current_head = parent.clone();
    for i in 0..pushes.max(1) {
        let sha = format!("new-{i}");
        graph.push(CommitGraphNode {
            sha: CommitId(sha.clone()),
            parents: vec![CommitId(parent.clone())],
        });
        timeline.push(TimelineEvent {
            id: format!("push:{i}"),
            kind: if rebased && i == 0 {
                TimelineEventKind::ForcePush {
                    from: CommitId("rev".to_owned()),
                    to: CommitId(sha.clone()),
                }
            } else {
                TimelineEventKind::Push {
                    from: CommitId(parent.clone()),
                    to: CommitId(sha.clone()),
                }
            },
            timestamp: 20 + i as i64,
            author: Some(Author {
                name: "author".to_owned(),
                email: String::new(),
            }),
            head: Some(CommitId(sha.clone())),
            is_anchor: true,
            summary: None,
            url: None,
        });
        parent = sha.clone();
        current_head = sha;
    }

    let mut comments = Vec::new();
    for (idx, line) in comment_lines.iter().enumerate() {
        comments.push(make_comment(
            idx + 1,
            reviewer,
            Some("src/a.rs"),
            Some(*line),
        ));
    }
    comments.push(make_comment(900, "someone-else", Some("src/a.rs"), Some(2)));
    comments.push(make_comment(901, reviewer, None, None));

    let pr = PullRequest {
        id: "42".to_owned(),
        number: 42,
        title: "Rebase storm".to_owned(),
        body: String::new(),
        state: ReviewState::Open,
        author: Author {
            name: "author".to_owned(),
            email: String::new(),
        },
        source_branch: "feature".to_owned(),
        target_branch: "main".to_owned(),
        source_repo: None,
        base_commit: CommitId("base".to_owned()),
        head_commit: CommitId(current_head),
        url: String::new(),
        draft: false,
        mergeable: Some(true),
        reviewers: Vec::new(),
        comments: comments.clone(),
        checks: Vec::new(),
        updated_at: None,
        diff: Diff::default(),
    };
    let anchors = timeline_anchors(&timeline, &pr.head_commit);
    let detail = PrDetail {
        pr,
        labels: Vec::new(),
        changed_files: Vec::new(),
        commits: Vec::new(),
        timeline,
        anchors,
    };
    (detail, store, graph, range_diff(), comments)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn review_anchor_survives_all_generated_rebases(
        reviewer in "[a-z]{3,6}",
        pushes in 0_usize..=6,
        rebased in any::<bool>(),
        comment_lines in prop::collection::vec(1_u64..=20, 0..=4),
    ) {
        let (detail, mut store, graph, diff, comments) = scenario(&reviewer, pushes, rebased, &comment_lines);
        store.record(
            "acme/widget", 42, &reviewer,
            CommitId("rev".to_owned()), Some("review:1".to_owned()), 100,
        ).expect("record local anchor");

        let range: ReviewRange = build_review_range(
            &detail, "acme/widget", 42, &reviewer, &store, diff.clone(), &graph,
        );
        prop_assert_eq!(range.source, AnchorSource::LocalStore);
        prop_assert_eq!(&range.from, &CommitId("rev".to_owned()));
        prop_assert_eq!(&range.to, &detail.pr.head_commit);
        prop_assert_eq!(range.changed, range.from != range.to);
        prop_assert_eq!(range.diff, diff);
        prop_assert_eq!(range.anchor_reachable, Some(!rebased));
        prop_assert_eq!(range.rebased, rebased);
        prop_assert_eq!(range.commits_since.is_some(), !rebased);
        prop_assert_eq!(range.events.len(), pushes.max(1));

        // Only the reviewer's own comments appear, with correct context status.
        let expected = comment_lines.len() + 1;
        prop_assert_eq!(range.comments_in_context.len(), expected);
        for context in &range.comments_in_context {
            prop_assert!(context.comment.author.name.eq_ignore_ascii_case(&reviewer));
            if context.comment.path.is_none() {
                prop_assert_eq!(context.status, CommentContextStatus::Discussion);
            } else {
                let line = context.comment.line.unwrap_or(1);
                prop_assert_eq!(context.in_range_diff, true);
                prop_assert_eq!(context.line_still_present, line <= 11);
                prop_assert_eq!(
                    context.status,
                    if line <= 11 {
                        CommentContextStatus::Unchanged
                    } else {
                        CommentContextStatus::Moved
                    }
                );
            }
        }
        prop_assert!(!comments.is_empty());

        // Local persistence round-trip keeps the exact reviewed head.
        let dir = std::env::temp_dir().join(format!("hallmark-pbt-{}-{}", std::process::id(), pushes));
        let path = dir.join("anchors.json");
        let _ = fs::remove_dir_all(&dir);
        let mut persistent = ReviewAnchorStore::at(&path).expect("store at path");
        persistent.record(
            "acme/widget", 42, &reviewer,
            CommitId("rev".to_owned()), Some("review:1".to_owned()), 100,
        ).expect("persist anchor");
        let reloaded = ReviewAnchorStore::at(&path).expect("reload");
        prop_assert_eq!(
            reloaded.get("acme/widget", 42, &reviewer),
            Some(&LastReviewEntry {
                repo_slug: "acme/widget".to_owned(),
                number: 42,
                reviewer: reviewer.clone(),
                head: CommitId("rev".to_owned()),
                recorded_at: 100,
                review_event_id: Some("review:1".to_owned()),
                superseded_heads: Vec::new(),
            })
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

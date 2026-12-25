//! Unit and property-based tests for the Operations Timeline and plain-language undo (#128).

#![forbid(unsafe_code)]

use std::sync::Arc;

use hallmark_app::State;
use hallmark_app::operations_timeline::{
    TimelineBackend, TimelineEntry, TimelineSource, build_preview, format_timestamp, revert_entry,
    simple_diff, visible_entries,
};
use hallmark_app::session::{Session, SessionKind};
use hallmark_app::session_store::AssignmentRecord;
use hallmark_core::{RepoId, VcsBackend};
use hallmark_git::process::block_on;
use hallmark_git::{DiscardApproval, GitBackend, UndoEntryKind};
use hallmark_test::git::GitFixture;
use proptest::prelude::*;

fn session_entry(
    metadata: Option<hallmark_app::operations_timeline::SessionMetadataSnapshot>,
) -> TimelineEntry {
    TimelineEntry {
        id: "session:test".to_owned(),
        description: "Assigned 2 hunks to my-feature".to_owned(),
        detail: "src/a.rs, src/b.rs".to_owned(),
        timestamp: 1_700_000_000,
        session_id: None,
        session_label: "Workspace".to_owned(),
        backend: TimelineBackend::Session,
        source: TimelineSource::SessionAction,
        safe: true,
        warning: None,
        steps: Vec::new(),
        snapshot: None,
        session_metadata: metadata,
        files: vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()],
        target_head: None,
        current_head: None,
        git_op: None,
        jj_restore_op: None,
        jj_op: None,
    }
}

#[test]
fn timeline_entry_row_carries_timestamp_session_and_description() {
    let entry = session_entry(None);
    assert_eq!(
        entry.row_text(),
        "2023-11-14 22:13 UTC · Workspace · Assigned 2 hunks to my-feature"
    );
}

#[test]
fn preview_diff_reports_saved_and_current_lines() {
    let diff = simple_diff("src/a.rs", "before\n", "after\n");
    assert!(diff.contains("-before\n") && diff.contains("+after\n"));
    assert_eq!(format_timestamp(1_700_000_000), "2023-11-14 22:13 UTC");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Undoing a session operation restores the exact captured session metadata, including
    /// selected lane, target branch and lane assignments.
    #[test]
    fn session_operation_then_undo_restores_metadata(
        title in "[a-z][a-z0-9 _-]{2,20}",
        selected_lane in 0_usize..3,
        path_a in "[a-z]{1,8}\\.rs",
        path_b in "[a-z]{1,8}\\.rs",
        diverge in any::<bool>(),
    ) {
        let mut s = State::new(0);
        let session = Session::new(
            SessionKind::BranchLane,
            title.clone(),
            RepoId::new("git:timeline"),
            1_700_000_000,
        );
        let id = s.sessions.add(session).expect("add session");
        if let Some(live) = s.sessions.find_mut(&id) {
            live.selected_lane = selected_lane;
            live.target_branch = Some("main".to_owned());
        }
        for (i, path) in [path_a.clone(), path_b.clone()].iter().enumerate() {
            s.session_store.assignments.push(AssignmentRecord {
                id: format!("a-{i}"),
                session_id: id.clone(),
                lane_id: "lane-1".to_owned(),
                path: path.clone(),
                order: i,
                ..AssignmentRecord::default()
            });
        }
        let before = hallmark_app::operations_timeline::capture_active_session_metadata(&s)
            .expect("active metadata");
        // Perform the operation's session mutation.
        if let Some(live) = s.sessions.find_mut(&id) {
            live.title = format!("{title} edited");
            live.selected_lane = selected_lane.saturating_add(1);
        }
        s.session_store.assignments.clear();
        if diverge {
            // A concurrent session change makes metadata restoration unsafe.
            s.session_store.assignments.push(AssignmentRecord {
                id: "concurrent".to_owned(),
                session_id: id.clone(),
                lane_id: "lane-2".to_owned(),
                path: "concurrent.rs".to_owned(),
                order: 0,
                ..AssignmentRecord::default()
            });
        }
        let mut entry = session_entry(Some(before.clone()));
        entry.session_id = Some(id.clone());
        let result = revert_entry(&mut s, &entry).expect("revert session operation");
        let live = s.sessions.find(&id).expect("session");
        prop_assert!(result.message.contains("Assigned 2 hunks to my-feature"));
        if diverge {
            prop_assert!(result.warnings.iter().any(|w| w.contains("session metadata changed")));
            prop_assert_eq!(live.title.as_str(), format!("{title} edited"));
            prop_assert_eq!(s.session_store.assignments.len(), 1);
        } else {
            prop_assert_eq!(live.title.as_str(), before.title.as_str());
            prop_assert_eq!(live.selected_lane, before.selected_lane);
            prop_assert_eq!(&live.target_branch, &before.target_branch);
            let paths: Vec<&str> = s.session_store.assignments.iter().map(|a| a.path.as_str()).collect();
            prop_assert_eq!(paths, vec![path_a.as_str(), path_b.as_str()]);
        }
    }
}

#[derive(Clone, Debug)]
enum Op {
    Commit { path: usize, line: u32 },
    Discard { path: usize, line: u32 },
}

fn op() -> impl Strategy<Value = Op> {
    (0_usize..2, 1_u32..9, any::<bool>()).prop_map(|(path, line, commit)| {
        if commit {
            Op::Commit { path, line }
        } else {
            Op::Discard { path, line }
        }
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]

    /// Any generated Git operation followed by its Operations Timeline undo restores the prior
    /// HEAD, index and working tree, and produces a snapshot preview of the affected files.
    #[test]
    fn git_operation_then_timeline_undo_restores_state(
        ops in prop::collection::vec(op(), 1..=3),
        nonce in any::<u64>(),
    ) {
        block_on(async {
            let backend = GitBackend::new();
            let fixture = GitFixture::new().expect("fixture");
            let repo = fixture.init("timeline-pbt").expect("init");
            let paths = ["tracked.txt", "other.txt"];
            repo.write_text(paths[0], "base 0\n").expect("write 0");
            repo.write_text(paths[1], "base 1\n").expect("write 1");
            repo.commit_all("initial").expect("initial commit");
            let initial_head = repo.head().expect("initial head");
            let id = backend.open(repo.path()).await.expect("open").id;
            let backend = Arc::new(backend);
            let mut state = State::new(0);
            state.backend = Some(Arc::clone(&backend));
            state.repo_id = Some(id.clone());
            state.headless = true;

            for (step, op) in ops.iter().enumerate() {
                let (path_index, content) = match op {
                    Op::Commit { path, line } | Op::Discard { path, line } => {
                        (*path, format!("step {step}-{nonce} line {line}\n"))
                    }
                };
                let path = paths[path_index];
                let undo_id = match op {
                    Op::Commit { .. } => {
                        repo.write_text(path, &content).expect("write commit content");
                        let message = format!("pbt commit {step}-{nonce}");
                        repo.commit_all(&message).expect("commit");
                        let entries = backend.undo_entries(&id, 40).await.expect("undo entries");
                        entries
                            .into_iter()
                            .find(|e| {
                                e.kind == UndoEntryKind::Reflog
                                    && e.description == format!("Undo: committed: {message}")
                            })
                            .expect("commit undo entry")
                            .id
                    }
                    Op::Discard { .. } => {
                        repo.write_text(path, &content).expect("write discard content");
                        backend
                            .discard_file(&id, path, DiscardApproval::Confirmed)
                            .await
                            .expect("discard")
                            .operation_id()
                    }
                };

                hallmark_app::operations_timeline::refresh(&mut state);
                let entry = visible_entries(&state)
                    .into_iter()
                    .find(|entry| entry.git_op.as_ref() == Some(&undo_id))
                    .expect("timeline entry for operation");
                let preview = build_preview(&state, &entry);
                assert!(!preview.summary.is_empty(), "preview has a summary");
                revert_entry(&mut state, &entry).expect("timeline undo");

                let mut expected = ["base 0\n".to_owned(), "base 1\n".to_owned()];
                if let Op::Discard { .. } = op {
                    expected[path_index] = content.clone();
                }
                assert_eq!(repo.head().expect("head"), initial_head);
                assert_eq!(
                    std::fs::read_to_string(repo.path().join(paths[0])).unwrap(),
                    expected[0]
                );
                assert_eq!(
                    std::fs::read_to_string(repo.path().join(paths[1])).unwrap(),
                    expected[1]
                );
                if matches!(op, Op::Commit { .. }) {
                    assert!(backend.status(&id).await.expect("status").is_clean());
                } else {
                    // A discard undo restores the exact pre-discard work; reset to a clean
                    // baseline before the next generated operation.
                    repo.reset_hard(&initial_head).expect("reset baseline");
                }
            }
        });
    }
}

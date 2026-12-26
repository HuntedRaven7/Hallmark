//! Property-based safety checks for applying and unapplying virtual branch lanes (#124).
//!
//! Every case drives the real `GitBackend` snapshot, stash and byte-exact restore path against
//! an isolated `GitFixture` repository and asserts the central invariant: apply then unapply
//! restores exact working-tree bytes for every file (CRLF, missing final newline, UTF-8 and
//! arbitrary binary payloads included), leaves other lanes' files untouched, and refuses to
//! unapply over uncommitted overlapping edits without changing a single byte.

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use hallmark_app::lane_apply::{self, LanePerformOutcome};
use hallmark_app::lane_board::AppliedLane;
use hallmark_core::OperationId;
use hallmark_git::{GitBackend, process::block_on};
use proptest::prelude::*;
use proptest::string::string_regex;

fn worktree_bytes(root: &std::path::Path, path: &str) -> Vec<u8> {
    fs::read(root.join(path)).expect("read working-tree file")
}

fn payloads() -> impl Strategy<Value = (String, String, bool, bool)> {
    (
        string_regex("[A-Za-z0-9 _+-]{1,24}").unwrap(),
        string_regex("[A-Za-z0-9 _+-]{1,24}").unwrap(),
        any::<bool>(),
        any::<bool>(),
    )
}

fn make_bytes(text: &str, crlf: bool, final_newline: bool) -> Vec<u8> {
    let sep = if crlf { "\r\n" } else { "\n" };
    let mut body = text.to_owned();
    if final_newline {
        body.push_str(sep);
    }
    body.into_bytes()
}

#[test]
fn unapply_refuses_overlapping_uncommitted_edits_without_touching_bytes() {
    let fixture = hallmark_test::git::GitFixture::new().expect("fixture");
    let repo = fixture.init("lane-overlap-refusal").expect("init");
    repo.write_text("lane-a.txt", "base a\n").expect("write a");
    repo.write_text("lane-b.txt", "base b\n").expect("write b");
    repo.commit_all("base").expect("base commit");

    let backend = Arc::new(GitBackend::new());
    let opened = block_on(backend.open(repo.path())).expect("open");
    let lane_a_path = "lane-a.txt".to_owned();
    let paths = vec![lane_a_path.clone()];

    // Staged lane content plus an extra unassigned line in the working tree.
    repo.write_text("lane-a.txt", "lane a\n").expect("stage a");
    repo.stage("lane-a.txt").expect("stage lane a");
    repo.append_file("lane-a.txt", b"unassigned extra\n")
        .expect("append unassigned");

    let applied = lane_apply::perform_apply(
        &backend,
        &opened.id,
        "lane-a",
        "Lane A",
        &paths,
        None,
        None,
        &BTreeMap::new(),
    )
    .expect("apply lane a");
    let applied_bytes = worktree_bytes(repo.path(), "lane-a.txt");
    assert_eq!(applied_bytes, b"lane a\n");
    let snapshot = applied
        .applied
        .clone()
        .expect("applied record")
        .undo_op
        .expect("undo snapshot");

    repo.append_file("lane-a.txt", b"user edit after apply\n")
        .expect("edit after apply");
    let edited = worktree_bytes(repo.path(), "lane-a.txt");
    let mut already = BTreeMap::new();
    already.insert("lane-a".to_owned(), applied.applied.expect("applied lane"));

    let err = lane_apply::perform_unapply(
        &backend,
        &opened.id,
        "lane-a",
        "Lane A",
        &paths,
        &already["lane-a"].files,
        Some(&snapshot),
        &already,
    )
    .expect_err("unapply must refuse overlapping edits");
    assert!(
        err.contains("lane-a.txt") && err.contains("overlapping"),
        "unexpected refusal: {err}"
    );
    assert_eq!(worktree_bytes(repo.path(), "lane-a.txt"), edited);
    assert_eq!(worktree_bytes(repo.path(), "lane-b.txt"), b"base b\n");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn apply_then_unapply_restores_exact_working_tree_bytes(
        (lane_text, extra_text, crlf, final_newline) in payloads(),
        binary in prop::collection::vec(any::<u8>(), 0..24),
        use_binary in any::<bool>(),
    ) {
        let fixture = hallmark_test::git::GitFixture::new().expect("fixture");
        let repo = fixture.init("lane-apply-pbt").expect("init");
        repo.write_text("lane-a.txt", "base a\n").expect("write a");
        repo.write_text("lane-b.txt", "base b\n").expect("write b");
        repo.write_text("untouched.txt", "leave me\n").expect("write untouched");
        repo.commit_all("base").expect("base commit");

        let lane_bytes = if use_binary {
            binary.clone()
        } else {
            make_bytes(&lane_text, crlf, final_newline)
        };
        let extra_bytes = make_bytes(&extra_text, crlf, final_newline);
        let original_a = {
            let mut bytes = lane_bytes.clone();
            bytes.extend_from_slice(&extra_bytes);
            bytes
        };
        repo.write_file("lane-a.txt", &lane_bytes).expect("lane a content");
        repo.stage("lane-a.txt").expect("stage lane a");
        repo.write_text("lane-b.txt", "lane b unassigned\n")
            .expect("lane b content");
        repo.stage("lane-b.txt").expect("stage lane b");
        repo.write_file("lane-a.txt", &original_a)
            .expect("unassigned extra lines");

        let before_a = worktree_bytes(repo.path(), "lane-a.txt");
        let before_b = worktree_bytes(repo.path(), "lane-b.txt");
        let before_untouched = worktree_bytes(repo.path(), "untouched.txt");
        prop_assert_eq!(&before_a, &original_a);

        let backend = Arc::new(GitBackend::new());
        let opened = block_on(backend.open(repo.path())).expect("open");
        let paths = vec!["lane-a.txt".to_owned()];
        let applied: LanePerformOutcome = lane_apply::perform_apply(
            &backend,
            &opened.id,
            "lane-a",
            "Lane A",
            &paths,
            None,
            None,
            &BTreeMap::new(),
        )
        .expect("apply lane a");
        prop_assert_eq!(worktree_bytes(repo.path(), "lane-a.txt"), lane_bytes);
        prop_assert_eq!(worktree_bytes(repo.path(), "lane-b.txt"), before_b.clone());
        prop_assert_eq!(
            worktree_bytes(repo.path(), "untouched.txt"),
            before_untouched.clone()
        );

        let record = applied.applied.expect("applied lane record");
        let undo_op = record.undo_op.clone().expect("apply snapshot");
        let mut already = BTreeMap::new();
        already.insert("lane-a".to_owned(), record);

        let unapplied = lane_apply::perform_unapply(
            &backend,
            &opened.id,
            "lane-a",
            "Lane A",
            &paths,
            &already["lane-a"].files,
            Some(&undo_op),
            &already,
        )
        .expect("unapply lane a");
        prop_assert_eq!(worktree_bytes(repo.path(), "lane-a.txt"), before_a.clone());
        prop_assert_eq!(worktree_bytes(repo.path(), "lane-b.txt"), before_b.clone());
        prop_assert_eq!(
            worktree_bytes(repo.path(), "untouched.txt"),
            before_untouched.clone()
        );
        prop_assert!(unapplied.undo_op.is_some());

        // Both directions are undoable from the Operations Timeline via exact snapshots.
        block_on(backend.undo_operation(
            &opened.id,
            Some(&OperationId(unapplied.undo_op.expect("unapply snapshot"))),
        ))
        .expect("undo unapply");
        prop_assert_eq!(worktree_bytes(repo.path(), "lane-a.txt"), lane_bytes.clone());
        block_on(backend.undo_operation(&opened.id, Some(&OperationId(undo_op))))
            .expect("undo apply");
        prop_assert_eq!(worktree_bytes(repo.path(), "lane-a.txt"), before_a);
        prop_assert_eq!(worktree_bytes(repo.path(), "lane-b.txt"), before_b);
        prop_assert_eq!(worktree_bytes(repo.path(), "untouched.txt"), before_untouched);
    }
}

/// Keeps an `AppliedLane` construction helper close to the invariants it exercises.
#[test]
fn applied_lane_records_are_serde_safe() {
    let record = AppliedLane {
        lane_id: "lane-a".to_owned(),
        lane_title: "Lane A".to_owned(),
        affected: vec!["lane-a.txt".to_owned()],
        files: BTreeMap::from([("lane-a.txt".to_owned(), Some(vec![1, 2, 3]))]),
        undo_op: Some("hallmark-undo:1".to_owned()),
        stash_label: Some("hallmark:auto-stash:lane/lane-a:1".to_owned()),
    };
    let json = serde_json::to_string(&record).expect("serialize");
    let decoded: AppliedLane = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(decoded, record);
}

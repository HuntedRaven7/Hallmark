//! Property-based tests for #26 (resolutions never leave conflict markers) and
//! #27 (an operation followed by its undo restores the prior state).

#![forbid(unsafe_code)]

use hallmark_core::{ConflictResolution, VcsBackend};
use hallmark_git::process::block_on;
use hallmark_git::{
    ConflictKind, DiscardApproval, GitBackend, UndoEntryKind, has_conflict_markers,
    resolve_stage_bytes,
};
use hallmark_test::git::GitFixture;
use proptest::prelude::*;

fn marker_free_line() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9 ._-]{0,24}".prop_map(|s| format!("{s}\n"))
}

fn marker_free_text() -> impl Strategy<Value = String> {
    prop::collection::vec(marker_free_line(), 1..=6).prop_map(|lines| lines.concat())
}

#[derive(Clone, Debug)]
enum Choice {
    Ours,
    Theirs,
    Base,
    Both,
    Custom,
}

fn choice() -> impl Strategy<Value = Choice> {
    prop_oneof![
        Just(Choice::Ours),
        Just(Choice::Theirs),
        Just(Choice::Base),
        Just(Choice::Both),
        Just(Choice::Custom),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// No generated three-way resolution may ever leave conflict markers behind.
    #[test]
    fn resolution_never_leaves_conflict_markers(
        base in marker_free_text(),
        ours in marker_free_text(),
        theirs in marker_free_text(),
        custom in marker_free_text(),
        choice in choice(),
        deleted_ours in any::<bool>(),
        deleted_theirs in any::<bool>(),
    ) {
        let ours_bytes = (!deleted_ours).then_some(ours.as_bytes());
        let theirs_bytes = (!deleted_theirs).then_some(theirs.as_bytes());
        let base_bytes = Some(base.as_bytes());
        let kind = hallmark_git::classify_conflict(ours_bytes, theirs_bytes, base_bytes);
        let resolution = match choice {
            Choice::Ours => ConflictResolution::Ours,
            Choice::Theirs => ConflictResolution::Theirs,
            Choice::Base => ConflictResolution::Base,
            Choice::Both => ConflictResolution::Both,
            Choice::Custom => ConflictResolution::Custom(custom.clone()),
        };
        let resolved = resolve_stage_bytes(kind, &resolution, ours_bytes, theirs_bytes, base_bytes)
            .expect("valid marker-free resolution");
        if let Some(bytes) = resolved {
            let text = String::from_utf8_lossy(&bytes);
            prop_assert!(!has_conflict_markers(&text), "markers remained: {text:?}");
        }
    }

    /// Caller-supplied custom content containing any marker line is always rejected.
    #[test]
    fn custom_resolution_rejects_injected_markers(
        prefix in marker_free_text(),
        suffix in marker_free_text(),
        marker in prop_oneof![
            Just("<<<<<<< HEAD\n"),
            Just("=======\n"),
            Just("||||||| base\n"),
            Just(">>>>>>> other\n"),
        ],
    ) {
        let custom = format!("{prefix}{marker}{suffix}");
        let base = b"base\n".as_slice();
        let ours = b"ours\n".as_slice();
        let theirs = b"theirs\n".as_slice();
        let result = resolve_stage_bytes(
            ConflictKind::Content,
            &ConflictResolution::Custom(custom.clone()),
            Some(ours),
            Some(theirs),
            Some(base),
        );
        prop_assert!(result.is_err(), "accepted markers in {custom:?}");
    }
}

#[derive(Clone, Debug)]
enum Op {
    Commit { path: usize, content: String },
    Discard { path: usize, content: String },
}

fn op() -> impl Strategy<Value = Op> {
    (0_usize..2, marker_free_text(), any::<bool>()).prop_map(|(path, content, commit)| {
        if commit {
            Op::Commit { path, content }
        } else {
            Op::Discard { path, content }
        }
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]

    /// For any generated commit or discard operation, undoing it immediately
    /// restores the exact prior HEAD and tracked working-tree state.
    #[test]
    fn operation_then_undo_restores_prior_state(
        ops in prop::collection::vec(op(), 1..=3),
        nonce in any::<u64>(),
    ) {
        block_on(async {
            let backend = GitBackend::new();
            let fixture = GitFixture::new().expect("fixture");
            let repo = fixture.init("undo-pbt").expect("init");
            let paths = ["tracked.txt", "other.txt"];
            repo.write_text(paths[0], "base 0\n").expect("write 0");
            repo.write_text(paths[1], "base 1\n").expect("write 1");
            repo.commit_all("initial").expect("initial commit");
            let initial_head = repo.head().expect("initial head");
            let id = backend.open(repo.path()).await.expect("open").id;

            for (step, op) in ops.iter().enumerate() {
                let path_index = match op {
                    Op::Commit { path, .. } | Op::Discard { path, .. } => *path,
                };
                let path = paths[path_index];
                let undo_id = match op {
                    Op::Commit { content, .. } => {
                        repo.write_text(path, content).expect("write commit content");
                        let message = format!("pbt commit {step}-{nonce}");
                        repo.commit_all(&message).expect("commit");
                        let entries = backend.undo_entries(&id, 100).await.expect("undo entries");
                        entries
                            .into_iter()
                            .find(|e| {
                                e.kind == UndoEntryKind::Reflog
                                    && e.description == format!("Undo: committed: {message}")
                            })
                            .expect("commit undo entry")
                            .id
                    }
                    Op::Discard { content, .. } => {
                        repo.write_text(path, content).expect("write discard content");
                        backend
                            .discard_file(&id, path, DiscardApproval::Confirmed)
                            .await
                            .expect("discard")
                            .operation_id()
                    }
                };

                backend
                    .undo_operation(&id, Some(&undo_id))
                    .await
                    .expect("undo operation");

                // A commit undo restores the prior HEAD and clean tree; a discard
                // undo restores the exact pre-discard working-tree content.
                let mut expected = ["base 0\n".to_owned(), "base 1\n".to_owned()];
                if let Op::Discard { content, .. } = op {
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
                    // Start the next generated operation from a clean baseline.
                    repo.reset_hard(&initial_head).expect("reset baseline");
                }
            }
        })
    }
}

//! End-to-end tests for #26: guided conflict resolution for merge, rebase,
//! cherry-pick, stash pop, binary and delete/modify conflicts, plus rerere.

#![forbid(unsafe_code)]

use std::fs;

use hallmark_core::{ChangeId, ConflictResolution, ConflictStatus, VcsBackend};
use hallmark_git::process::block_on;
use hallmark_git::{ConflictKind, ConflictOperation, GitBackend, has_conflict_markers};
use hallmark_test::git::{GitFixture, GitRepo, MergeOutcome};

fn open(backend: &GitBackend, repo: &GitRepo) -> hallmark_core::RepoId {
    block_on(async { backend.open(repo.path()).await.expect("open").id })
}

#[test]
fn merge_conflict_ours_theirs_both_custom_continue_and_abort() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let conflict = fixture
            .conflict_fixture("merge-custom")
            .expect("conflict fixture");
        let repo = &conflict.repo;
        let id = open(&backend, repo);

        let session = backend.conflict_session(&id).await.expect("session");
        assert!(!session.can_continue);
        assert!(
            matches!(&session.operation, ConflictOperation::Merge { target } if target.contains("other")),
            "unexpected operation: {:?}",
            session.operation
        );
        assert_eq!(session.conflicts.len(), 1);
        let view = &session.conflicts[0];
        assert_eq!(view.path, "shared.txt");
        assert_eq!(view.status, ConflictStatus::Unresolved);
        assert_eq!(view.kind, ConflictKind::Content);
        assert_eq!(view.marker_start, Some(2));
        assert_eq!(view.marker_end, Some(6));
        assert_eq!(view.marker_count, 1);
        assert_eq!(view.ours.as_deref(), Some("line 1\nmain change\nline 3\n"));
        assert_eq!(
            view.theirs.as_deref(),
            Some("line 1\nother change\nline 3\n")
        );
        assert_eq!(view.base.as_deref(), Some("line 1\nline 2\nline 3\n"));
        assert!(view.explanation.contains("Both sides changed"));
        assert!(!session.rerere.enabled);

        // Trait-level core conflict parsing exposes the same three stages.
        let core = VcsBackend::conflicts(&backend, &id, &ChangeId("working-copy".to_owned()))
            .await
            .expect("core conflicts");
        assert_eq!(core.len(), 1);
        assert_eq!(core[0].path, "shared.txt");
        assert!(core[0].ours.is_some() && core[0].theirs.is_some());

        // Custom resolution must never leave markers behind.
        let err = backend
            .resolve_conflict_view(
                &id,
                "shared.txt",
                ConflictResolution::Custom("<<<<<<< HEAD\nx\n>>>>>>> other".to_owned()),
            )
            .await
            .expect_err("markers rejected");
        assert!(err.to_string().contains("conflict markers"), "{err}");

        let resolved = backend
            .resolve_conflict_view(
                &id,
                "shared.txt",
                ConflictResolution::Custom("hand edited result\n".to_owned()),
            )
            .await
            .expect("custom resolution");
        assert_eq!(resolved.status, ConflictStatus::Resolved);
        assert_eq!(
            resolved.resolved_text.as_deref(),
            Some("hand edited result\n")
        );
        assert!(
            backend
                .conflict_session(&id)
                .await
                .expect("session")
                .can_continue
        );

        let continued = backend.continue_conflict(&id).await.expect("continue");
        assert!(continued.completed, "{continued:?}");
        assert_eq!(continued.remaining, 0);
        assert_eq!(
            fs::read_to_string(repo.path().join("shared.txt")).unwrap(),
            "hand edited result\n"
        );
        assert!(!has_conflict_markers(
            &fs::read_to_string(repo.path().join("shared.txt")).unwrap()
        ));
        assert!(!repo.git_dir().expect("git dir").join("MERGE_HEAD").exists());
        assert!(
            backend
                .conflict_session(&id)
                .await
                .expect("session")
                .conflicts
                .is_empty()
        );

        // Ours, theirs and both resolutions on fresh conflict fixtures.
        for (resolution, expected) in [
            (ConflictResolution::Ours, "line 1\nmain change\nline 3\n"),
            (ConflictResolution::Theirs, "line 1\nother change\nline 3\n"),
            (
                ConflictResolution::Both,
                "line 1\nmain change\nline 3\nline 1\nother change\nline 3\n",
            ),
        ] {
            let fixture = GitFixture::new().expect("fixture");
            let conflict = fixture
                .conflict_fixture("variant")
                .expect("conflict fixture");
            let id = open(&backend, &conflict.repo);
            backend
                .resolve_conflict_view(&id, "shared.txt", resolution.clone())
                .await
                .expect("resolve");
            // Core trait resolution stages the file too.
            let core_conflict =
                VcsBackend::conflicts(&backend, &id, &ChangeId("working-copy".into()))
                    .await
                    .expect("core conflicts");
            assert!(core_conflict.is_empty());
            let continued = backend.continue_conflict(&id).await.expect("continue");
            assert!(continued.completed);
            let content = fs::read_to_string(conflict.repo.path().join("shared.txt")).unwrap();
            assert_eq!(content, expected);
            assert!(!has_conflict_markers(&content));
        }

        // One-click abort restores the pre-merge state.
        let fixture = GitFixture::new().expect("fixture");
        let conflict = fixture
            .conflict_fixture("merge-abort")
            .expect("conflict fixture");
        let id = open(&backend, &conflict.repo);
        let before = conflict.repo.head().expect("head");
        backend
            .resolve_conflict_view(&id, "shared.txt", ConflictResolution::Base)
            .await
            .expect("resolve base");
        let aborted = backend.abort_conflict(&id).await.expect("abort");
        assert!(matches!(aborted.operation, ConflictOperation::Merge { .. }));
        assert_eq!(conflict.repo.head().expect("head after abort"), before);
        assert_eq!(
            fs::read_to_string(conflict.repo.path().join("shared.txt")).unwrap(),
            "line 1\nmain change\nline 3\n"
        );
        assert!(
            backend
                .conflict_session(&id)
                .await
                .expect("session")
                .conflicts
                .is_empty()
        );
    });
}

fn rebase_conflict_repo(
    backend: &GitBackend,
    fixture: &GitFixture,
    name: &str,
) -> (GitRepo, hallmark_core::RepoId) {
    let repo = fixture.init(name).expect("init");
    repo.write_text("shared.txt", "base\n").expect("write");
    repo.commit_all("base").expect("commit base");
    repo.checkout_new("feature").expect("checkout feature");
    repo.write_text("shared.txt", "feature change\n")
        .expect("write feature");
    repo.commit_all("feature: edit shared.txt")
        .expect("commit feature");
    repo.checkout("main").expect("checkout main");
    repo.write_text("shared.txt", "main change\n")
        .expect("write main");
    repo.commit_all("main: edit shared.txt")
        .expect("commit main");
    repo.checkout("feature").expect("back to feature");
    // Open before starting the rebase: HEAD is detached while a rebase is in progress.
    let id = open(backend, &repo);
    assert!(
        !repo.git_raw(["rebase", "main"]).expect("rebase").success(),
        "expected a rebase conflict"
    );
    assert!(!repo.conflicting_files().expect("conflicting").is_empty());
    (repo, id)
}

#[test]
fn rebase_conflict_continue_and_abort() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let (repo, id) = rebase_conflict_repo(&backend, &fixture, "rebase-continue");

        let session = backend.conflict_session(&id).await.expect("session");
        assert!(
            matches!(&session.operation, ConflictOperation::Rebase { onto, .. } if onto.as_deref() == Some("main")),
            "unexpected operation: {:?}",
            session.operation
        );
        assert_eq!(session.conflicts.len(), 1);
        assert!(session.conflicts[0].ours_label.contains("upstream"));
        assert!(session.conflicts[0].theirs_label.contains("replayed"));
        assert!(session.conflicts[0].explanation.contains("shared.txt"));

        // During rebase, Git's `theirs` is the commit being replayed (`feature`).
        backend
            .resolve_conflict_view(&id, "shared.txt", ConflictResolution::Theirs)
            .await
            .expect("resolve theirs");
        let continued = backend.continue_conflict(&id).await.expect("continue");
        assert!(continued.completed, "{continued:?}");
        assert_eq!(
            fs::read_to_string(repo.path().join("shared.txt")).unwrap(),
            "feature change\n"
        );
        assert!(
            !repo
                .git_dir()
                .expect("git dir")
                .join("rebase-merge")
                .exists()
        );
        assert!(
            !repo
                .git_dir()
                .expect("git dir")
                .join("rebase-apply")
                .exists()
        );

        let (abort_repo, id) = rebase_conflict_repo(&backend, &fixture, "rebase-abort");
        let feature_before = abort_repo
            .git(["rev-parse", "refs/heads/feature"])
            .expect("feature oid")
            .stdout_trimmed()
            .to_owned();
        backend
            .resolve_conflict_view(&id, "shared.txt", ConflictResolution::Ours)
            .await
            .expect("resolve ours");
        let aborted = backend.abort_conflict(&id).await.expect("abort");
        assert!(matches!(
            aborted.operation,
            ConflictOperation::Rebase { .. }
        ));
        assert_eq!(abort_repo.branch().expect("branch"), "feature");
        assert_eq!(abort_repo.head().expect("head after abort"), feature_before);
        assert_eq!(
            fs::read_to_string(abort_repo.path().join("shared.txt")).unwrap(),
            "feature change\n"
        );
    });
}

fn cherry_pick_conflict_repo(fixture: &GitFixture, name: &str) -> (GitRepo, String) {
    let repo = fixture.init(name).expect("init");
    repo.write_text("shared.txt", "base\n").expect("write");
    repo.commit_all("base").expect("commit base");
    repo.checkout_new("other").expect("checkout other");
    repo.write_text("shared.txt", "other change\n")
        .expect("write");
    let oid = repo
        .commit_all("other: edit shared.txt")
        .expect("commit other");
    repo.checkout("main").expect("checkout main");
    repo.write_text("shared.txt", "main change\n")
        .expect("write");
    repo.commit_all("main: edit shared.txt")
        .expect("commit main");
    assert!(
        !repo
            .git_raw(["cherry-pick", &oid])
            .expect("cherry-pick")
            .success(),
        "expected a cherry-pick conflict"
    );
    (repo, oid)
}

#[test]
fn cherry_pick_conflict_continue_and_abort() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let (repo, _) = cherry_pick_conflict_repo(&fixture, "cherry-continue");
        let id = open(&backend, &repo);

        let session = backend.conflict_session(&id).await.expect("session");
        assert!(
            matches!(&session.operation, ConflictOperation::CherryPick { target } if target.contains("other: edit")),
            "unexpected operation: {:?}",
            session.operation
        );
        backend
            .resolve_conflict_view(&id, "shared.txt", ConflictResolution::Both)
            .await
            .expect("resolve both");
        let continued = backend.continue_conflict(&id).await.expect("continue");
        assert!(continued.completed, "{continued:?}");
        let content = fs::read_to_string(repo.path().join("shared.txt")).unwrap();
        assert!(content.contains("main change") && content.contains("other change"));
        assert!(!has_conflict_markers(&content));
        assert!(
            !repo
                .git_dir()
                .expect("git dir")
                .join("CHERRY_PICK_HEAD")
                .exists()
        );

        let (abort_repo, _) = cherry_pick_conflict_repo(&fixture, "cherry-abort");
        let before = abort_repo.head().expect("head");
        let id = open(&backend, &abort_repo);
        backend
            .resolve_conflict_view(&id, "shared.txt", ConflictResolution::Theirs)
            .await
            .expect("resolve theirs");
        let aborted = backend.abort_conflict(&id).await.expect("abort");
        assert!(matches!(
            aborted.operation,
            ConflictOperation::CherryPick { .. }
        ));
        assert_eq!(abort_repo.head().expect("head after abort"), before);
        assert_eq!(
            fs::read_to_string(abort_repo.path().join("shared.txt")).unwrap(),
            "main change\n"
        );
    });
}

fn stash_pop_conflict_repo(fixture: &GitFixture, name: &str) -> GitRepo {
    let repo = fixture.init(name).expect("init");
    repo.write_text("shared.txt", "base\n").expect("write");
    repo.commit_all("base").expect("commit base");
    repo.write_text("shared.txt", "stashed edit\n")
        .expect("edit to stash");
    repo.git(["stash", "push", "-q", "-m", "WIP on main"])
        .expect("stash");
    repo.write_text("shared.txt", "main edit\n")
        .expect("advance main");
    repo.commit_all("main: edit shared.txt")
        .expect("commit main");
    repo
}

#[test]
fn stash_pop_conflict_continue_and_abort() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let repo = stash_pop_conflict_repo(&fixture, "stash-continue");
        let id = open(&backend, &repo);

        let popped = backend.stash_pop(&id, None).await.expect("stash pop");
        assert!(!popped.applied_cleanly);
        assert!(popped.stash_kept);
        assert_eq!(popped.conflicts.len(), 1);
        assert_eq!(popped.conflicts[0].kind, ConflictKind::Content);
        assert!(popped.conflicts[0].ours_label.contains("working tree"));
        let session = backend.conflict_session(&id).await.expect("session");
        assert!(
            matches!(&session.operation, ConflictOperation::StashPop { label, .. } if label.as_deref().is_some_and(|l| l.contains("WIP on main"))),
            "unexpected operation: {:?}",
            session.operation
        );
        backend
            .resolve_conflict_view(
                &id,
                "shared.txt",
                ConflictResolution::Custom("combined\n".into()),
            )
            .await
            .expect("resolve");
        let continued = backend.continue_conflict(&id).await.expect("continue");
        assert!(continued.completed, "{continued:?}");
        assert_eq!(
            fs::read_to_string(repo.path().join("shared.txt")).unwrap(),
            "combined\n"
        );
        assert_eq!(
            repo.git(["stash", "list"])
                .expect("stash list")
                .stdout_trimmed(),
            ""
        );

        let abort_repo = stash_pop_conflict_repo(&fixture, "stash-abort");
        let id = open(&backend, &abort_repo);
        let popped = backend.stash_pop(&id, None).await.expect("stash pop");
        assert_eq!(popped.conflicts.len(), 1);
        backend
            .resolve_conflict_view(&id, "shared.txt", ConflictResolution::Both)
            .await
            .expect("resolve");
        let aborted = backend.abort_conflict(&id).await.expect("abort");
        assert!(matches!(
            aborted.operation,
            ConflictOperation::StashPop { .. }
        ));
        assert!(
            aborted
                .warnings
                .iter()
                .any(|w| w.contains("stash was left intact"))
        );
        assert_eq!(
            fs::read_to_string(abort_repo.path().join("shared.txt")).unwrap(),
            "main edit\n"
        );
        assert_eq!(
            backend.status(&id).await.expect("status").to_porcelain(),
            ""
        );
        assert!(
            !abort_repo
                .git(["stash", "list"])
                .expect("stash list")
                .stdout_trimmed()
                .is_empty()
        );
    });
}

#[test]
fn binary_and_delete_modify_conflicts_are_explained_and_resolvable() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");

        // Binary conflict: choose one side, never concatenate or edit as text.
        let repo = fixture.init("binary").expect("init");
        repo.write_binary("blob.bin", &[0, 1, 2]).expect("write");
        repo.commit_all("base").expect("commit base");
        repo.checkout_new("other").expect("checkout other");
        repo.write_binary("blob.bin", &[0, 9, 8])
            .expect("write other");
        repo.commit_all("other: binary").expect("commit other");
        repo.checkout("main").expect("checkout main");
        repo.write_binary("blob.bin", &[0, 3, 4])
            .expect("write main");
        repo.commit_all("main: binary").expect("commit main");
        assert_eq!(
            repo.merge("other").expect("merge"),
            MergeOutcome::Conflict(vec!["blob.bin".to_owned()])
        );
        let id = open(&backend, &repo);
        let session = backend.conflict_session(&id).await.expect("session");
        assert_eq!(session.conflicts.len(), 1);
        let binary = &session.conflicts[0];
        assert_eq!(binary.kind, ConflictKind::Binary);
        assert!(binary.is_binary);
        assert!(binary.ours.is_none() && binary.theirs.is_none());
        assert!(binary.explanation.contains("binary"));
        assert!(session.warnings.iter().any(|w| w.contains("binary")));
        for bad in [
            ConflictResolution::Both,
            ConflictResolution::Custom("text".into()),
        ] {
            let err = backend
                .resolve_conflict_view(&id, "blob.bin", bad)
                .await
                .expect_err("binary combination rejected");
            assert!(err.to_string().contains("binary"), "{err}");
        }
        backend
            .resolve_conflict_view(&id, "blob.bin", ConflictResolution::Theirs)
            .await
            .expect("choose theirs binary");
        assert_eq!(
            fs::read(repo.path().join("blob.bin")).unwrap(),
            vec![0, 9, 8]
        );
        assert!(
            backend
                .continue_conflict(&id)
                .await
                .expect("continue")
                .completed
        );

        // Delete/modify conflict (deleted on theirs, modified on ours).
        let repo = fixture.init("delete-modify").expect("init");
        repo.write_text("note.txt", "base\n").expect("write");
        repo.commit_all("base").expect("commit base");
        repo.checkout_new("other").expect("checkout other");
        repo.delete_file("note.txt").expect("delete");
        repo.commit_all("other: delete").expect("commit other");
        repo.checkout("main").expect("checkout main");
        repo.write_text("note.txt", "main edit\n").expect("edit");
        repo.commit_all("main: edit").expect("commit main");
        assert_eq!(
            repo.merge("other").expect("merge"),
            MergeOutcome::Conflict(vec!["note.txt".to_owned()])
        );
        let id = open(&backend, &repo);
        let session = backend.conflict_session(&id).await.expect("session");
        assert_eq!(session.conflicts[0].kind, ConflictKind::DeleteModify);
        assert!(session.conflicts[0].theirs.is_none());
        assert!(session.conflicts[0].explanation.contains("deleted"));
        assert!(session.warnings.iter().any(|w| w.contains("delete/modify")));
        backend
            .resolve_conflict_view(&id, "note.txt", ConflictResolution::Ours)
            .await
            .expect("keep modified file");
        assert_eq!(
            fs::read_to_string(repo.path().join("note.txt")).unwrap(),
            "main edit\n"
        );
        assert!(
            backend
                .continue_conflict(&id)
                .await
                .expect("continue")
                .completed
        );

        // Delete/modify conflict where ours chose the deletion.
        let repo = fixture.init("modify-delete").expect("init");
        repo.write_text("note.txt", "base\n").expect("write");
        repo.commit_all("base").expect("commit base");
        repo.checkout_new("other").expect("checkout other");
        repo.write_text("note.txt", "other edit\n").expect("edit");
        repo.commit_all("other: edit").expect("commit other");
        repo.checkout("main").expect("checkout main");
        repo.delete_file("note.txt").expect("delete");
        repo.commit_all("main: delete").expect("commit main");
        assert_eq!(
            repo.merge("other").expect("merge"),
            MergeOutcome::Conflict(vec!["note.txt".to_owned()])
        );
        let id = open(&backend, &repo);
        let session = backend.conflict_session(&id).await.expect("session");
        assert_eq!(session.conflicts[0].kind, ConflictKind::DeleteModify);
        assert!(session.conflicts[0].ours.is_none());
        backend
            .resolve_conflict_view(&id, "note.txt", ConflictResolution::Ours)
            .await
            .expect("keep deletion");
        assert!(!repo.path().join("note.txt").exists());
        assert!(
            backend
                .continue_conflict(&id)
                .await
                .expect("continue")
                .completed
        );
    });
}

#[test]
fn rerere_is_respected_and_reuses_recorded_resolution() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("rerere").expect("init");
        repo.git(["config", "--local", "rerere.enabled", "true"])
            .expect("enable rerere");
        repo.write_text("shared.txt", "line 1\nline 2\nline 3\n")
            .expect("write base");
        let base = repo.commit_all("base").expect("base commit");

        repo.checkout_new("other").expect("checkout other");
        repo.write_text("shared.txt", "line 1\nother change\nline 3\n")
            .expect("other edit");
        repo.commit_all("other: edit").expect("commit other");
        repo.checkout("main").expect("checkout main");
        repo.write_text("shared.txt", "line 1\nmain change\nline 3\n")
            .expect("main edit");
        repo.commit_all("main: edit").expect("commit main");

        assert_eq!(
            repo.merge("other").expect("first merge"),
            MergeOutcome::Conflict(vec!["shared.txt".to_owned()])
        );
        let id = open(&backend, &repo);
        let session = backend.conflict_session(&id).await.expect("session");
        assert!(session.rerere.enabled);
        assert!(!session.conflicts[0].rerere_reused);
        backend
            .resolve_conflict_view(
                &id,
                "shared.txt",
                ConflictResolution::Custom("remembered resolution\n".into()),
            )
            .await
            .expect("resolve first conflict");
        assert!(
            backend
                .continue_conflict(&id)
                .await
                .expect("continue")
                .completed
        );
        assert!(
            backend
                .rerere_status(&id)
                .await
                .expect("rerere status")
                .enabled
        );

        // Replay the same three-way conflict on two fresh branches at `base`.
        repo.checkout_new("r1").expect("checkout r1");
        repo.reset_hard(&base).expect("reset r1 to base");
        repo.write_text("shared.txt", "line 1\nmain change\nline 3\n")
            .expect("r1 edit");
        repo.commit_all("r1: edit").expect("commit r1");
        repo.checkout_new("r2").expect("checkout r2");
        repo.reset_hard(&base).expect("reset r2 to base");
        repo.write_text("shared.txt", "line 1\nother change\nline 3\n")
            .expect("r2 edit");
        repo.commit_all("r2: edit").expect("commit r2");
        repo.checkout("r1").expect("checkout r1");
        assert_eq!(
            repo.merge("r2").expect("second merge"),
            MergeOutcome::Conflict(vec!["shared.txt".to_owned()])
        );

        let session = backend.conflict_session(&id).await.expect("session");
        assert!(session.rerere.enabled);
        assert!(
            session.conflicts[0].rerere_reused,
            "rerere did not reuse the recorded resolution: {session:?}"
        );
        assert_eq!(session.conflicts[0].status, ConflictStatus::Resolved);
        assert_eq!(
            session.conflicts[0].resolved_text.as_deref(),
            Some("remembered resolution\n")
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("shared.txt")).unwrap(),
            "remembered resolution\n"
        );
        assert!(
            backend
                .continue_conflict(&id)
                .await
                .expect("continue")
                .completed
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("shared.txt")).unwrap(),
            "remembered resolution\n"
        );
    });
}

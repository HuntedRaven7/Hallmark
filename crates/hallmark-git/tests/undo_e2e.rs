//! End-to-end tests for #27: plain-language undo of rebases, commits, discards
//! and automatic stash backups, restoring HEAD and working tree where safe.

#![forbid(unsafe_code)]

use std::fs;

use hallmark_core::{OperationKind, VcsBackend};
use hallmark_git::process::block_on;
use hallmark_git::{AutoStashOptions, DiscardApproval, GitBackend, UndoEntryKind};
use hallmark_test::git::GitFixture;

fn open(backend: &GitBackend, repo: &hallmark_test::git::GitRepo) -> hallmark_core::RepoId {
    block_on(async { backend.open(repo.path()).await.expect("open").id })
}

#[test]
fn undo_list_describes_rebase_and_restores_head_and_working_tree() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("undo-rebase").expect("init");
        repo.write_text("shared.txt", "base\n").expect("write");
        repo.commit_all("base").expect("commit base");
        repo.checkout_new("feature").expect("checkout feature");
        repo.write_text("a.txt", "a\n").expect("write a");
        repo.commit_all("feature: 1").expect("commit 1");
        repo.write_text("b.txt", "b\n").expect("write b");
        repo.commit_all("feature: 2").expect("commit 2");
        repo.write_text("c.txt", "c\n").expect("write c");
        repo.commit_all("feature: 3").expect("commit 3");
        let before_rebase = repo.head().expect("head before rebase");

        repo.checkout("main").expect("checkout main");
        repo.write_text("shared.txt", "main change\n")
            .expect("write main");
        repo.commit_all("main: edit shared.txt")
            .expect("commit main");
        repo.checkout("feature").expect("back to feature");
        repo.git(["rebase", "main"]).expect("rebase");
        assert_ne!(repo.head().expect("head after rebase"), before_rebase);

        let id = open(&backend, &repo);
        let entries = backend.undo_entries(&id, 50).await.expect("undo entries");
        let rebase = entries
            .iter()
            .find(|e| e.description == "Undo: rebased 3 commits onto main")
            .expect("plain-language rebase undo entry");
        assert_eq!(rebase.kind, UndoEntryKind::Reflog);
        assert_eq!(rebase.operation_kind, OperationKind::Rebase);
        assert_eq!(
            rebase.target_head.as_ref().map(|c| c.0.as_str()),
            Some(before_rebase.as_str())
        );
        assert!(rebase.safe);

        let plan = backend.undo_plan(&id, &rebase.id).await.expect("undo plan");
        assert!(plan.will_restore_head && plan.will_restore_worktree);
        assert!(plan.warnings.is_empty());
        assert!(plan.steps.iter().any(|s| s.contains("HEAD back")));

        let outcome = backend
            .undo_operation(&id, Some(&rebase.id))
            .await
            .expect("undo rebase");
        assert_eq!(
            outcome.restored_head.as_ref().map(|c| c.0.as_str()),
            Some(before_rebase.as_str())
        );
        assert_eq!(repo.head().expect("head after undo"), before_rebase);
        assert_eq!(
            fs::read_to_string(repo.path().join("shared.txt")).unwrap(),
            "base\n"
        );
        assert!(repo.path().join("a.txt").exists());
        assert!(repo.path().join("b.txt").exists());
        assert!(repo.path().join("c.txt").exists());
        assert!(backend.status(&id).await.expect("status").is_clean());

        let remaining = backend
            .undo_entries(&id, 50)
            .await
            .expect("entries after undo");
        assert!(
            !remaining
                .iter()
                .any(|e| e.description.contains("rebased 3 commits")),
            "undone rebase still appears: {remaining:?}"
        );

        // Trait-level operations/undo agree with the plain-language API.
        let ops = VcsBackend::operations(&backend, &id, 20)
            .await
            .expect("operations");
        assert!(ops.iter().any(|op| op.kind == OperationKind::Commit));
    });
}

#[test]
fn discard_snapshots_are_listed_and_recovered() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("undo-discards").expect("init");
        repo.mkdir("src").expect("mkdir");
        repo.write_text("src/a.rs", "a\n").expect("write a");
        repo.write_text("src/b.rs", "b\n").expect("write b");
        repo.write_text("root.txt", "root\n").expect("write root");
        repo.commit_all("base").expect("commit base");

        repo.write_text("src/a.rs", "a edited\n").expect("edit a");
        repo.write_text("src/b.rs", "b edited\n").expect("edit b");
        repo.write_text("root.txt", "root edited\n")
            .expect("edit root");
        let id = open(&backend, &repo);
        let before = backend.status(&id).await.expect("status").to_porcelain();

        let first = backend
            .discard_file(&id, "src/a.rs", DiscardApproval::Confirmed)
            .await
            .expect("discard a");
        let second = backend
            .discard_file(&id, "src/b.rs", DiscardApproval::Confirmed)
            .await
            .expect("discard b");
        assert_eq!(
            fs::read_to_string(repo.path().join("src/a.rs")).unwrap(),
            "a\n"
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("src/b.rs")).unwrap(),
            "b\n"
        );

        let entries = backend.undo_entries(&id, 50).await.expect("undo entries");
        assert!(entries.iter().any(|e| {
            e.kind == UndoEntryKind::DiscardSnapshot
                && e.description == "Undo: discarded changes to src/b.rs"
        }));
        assert!(
            entries
                .iter()
                .any(|e| e.id == second.operation_id() && e.description.contains("src/b.rs"))
        );
        assert!(
            entries
                .iter()
                .any(|e| e.id == first.operation_id() && e.description.contains("src/a.rs"))
        );

        let plan = backend
            .undo_plan(&id, &first.operation_id())
            .await
            .expect("plan");
        assert!(!plan.will_restore_head && plan.will_restore_worktree);
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("replaced by the snapshot"))
        );

        let outcome = backend
            .undo_operation(&id, None)
            .await
            .expect("undo latest discard");
        assert_eq!(outcome.entry.id, second.operation_id());
        assert_eq!(
            fs::read_to_string(repo.path().join("src/b.rs")).unwrap(),
            "b edited\n"
        );
        backend
            .undo_operation(&id, Some(&first.operation_id()))
            .await
            .expect("undo first discard");
        assert_eq!(
            fs::read_to_string(repo.path().join("src/a.rs")).unwrap(),
            "a edited\n"
        );
        assert_eq!(
            backend.status(&id).await.expect("status").to_porcelain(),
            before
        );

        // Trait-level undo restores the latest discard snapshot too.
        let snapshot = backend
            .discard_file(&id, "root.txt", DiscardApproval::Confirmed)
            .await
            .expect("discard root");
        assert_eq!(
            fs::read_to_string(repo.path().join("root.txt")).unwrap(),
            "root\n"
        );
        VcsBackend::undo(&backend, &id, Some(&snapshot.operation_id()))
            .await
            .expect("trait undo");
        assert_eq!(
            fs::read_to_string(repo.path().join("root.txt")).unwrap(),
            "root edited\n"
        );
        assert_eq!(
            backend.status(&id).await.expect("status").to_porcelain(),
            before
        );
    });
}

#[test]
fn unsafe_reflog_undo_warns_and_leaves_working_tree_untouched() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("undo-unsafe").expect("init");
        repo.write_text("file.txt", "one\n").expect("write");
        repo.commit_all("first").expect("first commit");
        let first = repo.head().expect("first oid");
        repo.write_text("file.txt", "two\n").expect("write two");
        repo.commit_all("second").expect("second commit");
        let id = open(&backend, &repo);

        let entries = backend.undo_entries(&id, 50).await.expect("entries");
        let commit_undo = entries
            .iter()
            .find(|e| e.description == "Undo: committed: second")
            .expect("commit undo entry");
        assert!(!commit_undo.safe);
        assert!(
            commit_undo
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("uncommitted")),
            "{commit_undo:?}"
        );

        let plan = backend.undo_plan(&id, &commit_undo.id).await.expect("plan");
        assert!(!plan.warnings.is_empty());
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("uncommitted changes"))
        );

        // Dirty the working tree: undo must refuse with a clear warning, not lose work.
        repo.write_text("file.txt", "precious work\n")
            .expect("dirty");
        let err = backend
            .undo_operation(&id, Some(&commit_undo.id))
            .await
            .expect_err("unsafe undo refused");
        assert!(err.to_string().contains("cannot undo safely"), "{err}");
        assert!(err.to_string().contains("uncommitted changes"), "{err}");
        assert_eq!(
            repo.head().expect("head unchanged"),
            commit_undo.current_head.as_ref().expect("current head").0
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("file.txt")).unwrap(),
            "precious work\n"
        );

        // Recover the dirty work as a discard snapshot, then undo succeeds safely.
        let snapshot = backend
            .discard_file(&id, "file.txt", DiscardApproval::Confirmed)
            .await
            .expect("snapshot dirty work");
        let outcome = backend
            .undo_operation(&id, Some(&commit_undo.id))
            .await
            .expect("undo commit after snapshot");
        assert_eq!(
            outcome.restored_head.as_ref().map(|c| c.0.as_str()),
            Some(first.as_str())
        );
        assert_eq!(repo.head().expect("head after undo"), first);
        assert_eq!(
            fs::read_to_string(repo.path().join("file.txt")).unwrap(),
            "one\n"
        );
        backend
            .undo_operation(&id, Some(&snapshot.operation_id()))
            .await
            .expect("restore discarded work");
        assert_eq!(
            fs::read_to_string(repo.path().join("file.txt")).unwrap(),
            "precious work\n"
        );
    });
}

#[test]
fn automatic_stash_backups_appear_in_undo_list_and_restore_work() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("undo-stash").expect("init");
        repo.write_text("shared.txt", "base\n").expect("write");
        repo.commit_all("base").expect("commit base");
        repo.create_branch("b").expect("create b");
        let id = open(&backend, &repo);

        repo.write_text("draft.txt", "draft work\n").expect("draft");
        let switched = backend
            .switch_with_autostash(
                &id,
                "b",
                AutoStashOptions::default().include_untracked(true),
            )
            .await
            .expect("switch with autostash");
        assert!(backend.status(&id).await.expect("status on b").is_clean());

        let entries = backend.undo_entries(&id, 50).await.expect("entries");
        let backup = entries
            .iter()
            .find(|e| e.kind == UndoEntryKind::StashBackup)
            .expect("stash backup undo entry");
        assert_eq!(
            backup.description,
            "Undo: restored automatic stash for main"
        );
        assert_eq!(backup.stash_branch.as_deref(), Some("main"));
        assert!(backup.detail.contains("hallmark:auto-stash:main:"));

        let outcome = backend
            .undo_operation(&id, Some(&backup.id))
            .await
            .expect("undo restores stash backup");
        assert!(outcome.restored_worktree);
        assert_eq!(
            fs::read_to_string(repo.path().join("draft.txt")).unwrap(),
            "draft work\n"
        );
        assert!(
            backend
                .list_autostashes(&id)
                .await
                .expect("autostashes")
                .is_empty()
        );
        assert_eq!(switched.to_branch, "b");
    });
}

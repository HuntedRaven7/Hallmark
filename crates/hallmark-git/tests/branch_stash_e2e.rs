//! End-to-end tests for #22 (branch management and palette API) and #23
//! (automatic stashing on branch switch, restore and conflict surfacing).

#![forbid(unsafe_code)]

use std::fs;

use hallmark_core::VcsBackend;
use hallmark_git::process::block_on;
use hallmark_git::{
    AutoStashOptions, AutoStashSwitchOutcome, BRANCH_COMMANDS, DeleteBranchApproval, GitBackend,
    GitError, StashAction, branch_command, search_branch_commands,
};
use hallmark_test::git::GitFixture;

#[test]
fn branch_create_from_commit_rename_delete_remote_and_palette_api() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let remote = fixture.bare_remote("origin.git").expect("bare");
        let repo = fixture.init("branches").expect("init");
        repo.write_text("a.txt", "v1\n").expect("write");
        repo.commit_all("first").expect("commit");
        let first_oid = repo.head().expect("first oid");
        repo.write_text("a.txt", "v2\n").expect("write");
        repo.commit_all("second").expect("commit");

        let id = backend.open(repo.path()).await.expect("open").id;

        // Create from an arbitrary older commit, without tracking.
        let old = backend
            .create_branch(&id, "feature/from-old", Some(&first_oid), false)
            .await
            .expect("create from commit");
        assert_eq!(
            old.target.as_ref().map(|t| t.0.as_str()),
            Some(first_oid.as_str())
        );
        assert_eq!(old.upstream, None);
        assert!(!old.is_head);

        // Rename and list.
        let renamed = backend
            .rename_branch(&id, "feature/from-old", "feature/renamed")
            .await
            .expect("rename");
        assert_eq!(renamed.name, "feature/renamed");
        assert!(backend.branch_info(&id, "feature/from-old").await.is_err());
        assert_eq!(
            backend
                .list_branches(&id, false)
                .await
                .expect("list")
                .iter()
                .filter(|b| !b.is_remote)
                .count(),
            2
        );

        // Push main with upstream; another clone publishes a remote branch.
        repo.add_remote("origin", &remote).expect("add remote");
        backend
            .push_branch(&id, "origin", "main", Default::default())
            .await
            .expect("push main");
        repo.git(["branch", "--set-upstream-to=origin/main", "main"])
            .expect("track main");
        let other = fixture.clone_remote(&remote, "other").expect("clone other");
        other.checkout_new("remote-feature").expect("checkout new");
        other
            .write_text("remote.txt", "from other\n")
            .expect("write");
        other.commit_all("other: remote feature").expect("commit");
        other
            .push("origin", "remote-feature")
            .expect("push remote feature");

        backend
            .fetch_remote(&id, "origin", None)
            .await
            .expect("fetch");
        let remotes = backend
            .list_remote_branches(&id)
            .await
            .expect("remote branches");
        assert!(remotes.iter().any(|b| b.name == "origin/remote-feature"));
        assert!(remotes.iter().all(|b| b.is_remote));

        // Create a local branch with tracking to a fetched remote branch, and switch DWIM.
        let tracked = backend
            .create_branch(&id, "remote-feature", None, true)
            .await
            .expect("create tracking branch");
        assert_eq!(
            tracked.upstream.as_ref().map(|u| u.0.as_str()),
            Some("refs/remotes/origin/remote-feature")
        );
        backend
            .switch_branch(&id, "origin/main")
            .await
            .expect_err("main already has a local branch");
        backend
            .delete_branch(&id, "remote-feature", DeleteBranchApproval::Confirmed)
            .await
            .expect("delete local remote-feature");
        let dwim = backend
            .switch_branch(&id, "origin/remote-feature")
            .await
            .expect("switch remote branch");
        assert!(dwim.created_local);
        assert_eq!(dwim.branch, "remote-feature");
        let info = backend
            .branch_info(&id, "remote-feature")
            .await
            .expect("branch info");
        assert_eq!(
            info.upstream.as_ref().map(|u| u.0.as_str()),
            Some("refs/remotes/origin/remote-feature")
        );
        backend
            .switch_branch(&id, "main")
            .await
            .expect("back to main");

        // Deleting a merged branch succeeds without confirmation.
        backend
            .create_branch(&id, "merged", None, false)
            .await
            .expect("create merged");
        let deleted_merged = backend
            .delete_branch(&id, "merged", DeleteBranchApproval::RequireConfirmation)
            .await
            .expect("delete merged");
        assert!(deleted_merged.merged);
        assert_eq!(deleted_merged.warning, None);

        // Deleting an unmerged branch warns until confirmed.
        backend
            .switch_branch(&id, "feature/renamed")
            .await
            .expect("switch renamed");
        repo.write_text("only-on-renamed.txt", "unmerged work\n")
            .expect("write");
        repo.commit_all("unmerged commit").expect("commit");
        backend
            .switch_branch(&id, "main")
            .await
            .expect("back to main");

        let err = backend
            .delete_branch(
                &id,
                "feature/renamed",
                DeleteBranchApproval::RequireConfirmation,
            )
            .await
            .expect_err("unmerged branch warning");
        let warning = match err {
            GitError::UnmergedBranchDelete { name, warning } => {
                assert_eq!(name, "feature/renamed");
                warning
            }
            other => panic!("expected UnmergedBranchDelete, got {other}"),
        };
        assert!(warning.contains("not merged"), "{warning}");
        let deleted_unmerged = backend
            .delete_branch(&id, "feature/renamed", DeleteBranchApproval::Confirmed)
            .await
            .expect("confirmed delete");
        assert!(!deleted_unmerged.merged);
        assert_eq!(deleted_unmerged.warning.as_deref(), Some(warning.as_str()));
        assert!(backend.branch_info(&id, "feature/renamed").await.is_err());

        // Command palette API is exposed for future hallmark-app wiring.
        assert!(BRANCH_COMMANDS.len() >= 5);
        assert_eq!(
            branch_command("branch.delete").unwrap().title,
            "Delete branch"
        );
        assert_eq!(search_branch_commands("create")[0].id, "branch.create");
    });
}

#[test]
fn autostash_switch_restore_conflicts_and_safety() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("autostash").expect("init");
        repo.write_text("shared.txt", "base\n").expect("write");
        repo.commit_all("base").expect("commit");
        repo.create_branch("b").expect("create b");
        let id = backend.open(repo.path()).await.expect("open").id;

        // Dirty tree with staged, unstaged and untracked files on branch main.
        repo.write_text("shared.txt", "work on A\n").expect("edit");
        repo.write_text("staged.txt", "staged on A\n")
            .expect("write");
        repo.stage("staged.txt").expect("stage");
        repo.write_text("notes.txt", "draft\n").expect("untracked");
        let before = backend.status(&id).await.expect("status").to_porcelain();

        let switched = backend
            .switch_with_autostash(
                &id,
                "b",
                AutoStashOptions::default().include_untracked(true),
            )
            .await
            .expect("switch A -> B");
        assert_eq!(switched.from_branch.as_deref(), Some("main"));
        assert_eq!(switched.to_branch, "b");
        let entry = match switched.action {
            StashAction::Stashed(entry) => entry,
            other => panic!("expected Stashed, got {other:?}"),
        };
        assert!(
            entry.label.starts_with("hallmark:auto-stash:main:"),
            "unexpected label: {}",
            entry.label
        );
        assert!(backend.list_autostashes(&id).await.unwrap().len() == 1);
        assert_eq!(
            fs::read_to_string(repo.path().join("shared.txt")).unwrap(),
            "base\n"
        );
        assert!(!repo.path().join("notes.txt").exists());
        assert!(backend.status(&id).await.expect("status on b").is_clean());

        // Return to main: stash is restored exactly, including staged separation.
        let returned: AutoStashSwitchOutcome = backend
            .switch_with_autostash(
                &id,
                "main",
                AutoStashOptions::default().include_untracked(true),
            )
            .await
            .expect("switch B -> A");
        match returned.action {
            StashAction::Restored(restored) => assert_eq!(restored.token, entry.token),
            other => panic!("expected Restored, got {other:?}"),
        }
        assert_eq!(
            backend.status(&id).await.expect("status").to_porcelain(),
            before
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("shared.txt")).unwrap(),
            "work on A\n"
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("notes.txt")).unwrap(),
            "draft\n"
        );
        assert!(backend.list_autostashes(&id).await.unwrap().is_empty());

        // Conflict on restore: main advances while its named stash is pending, so
        // applying the stash on return conflicts; the stash is kept for the resolver.
        repo.delete_file("notes.txt").expect("remove untracked");
        repo.write_text("shared.txt", "A conflicting work\n")
            .expect("edit on A");
        backend
            .switch_with_autostash(&id, "b", AutoStashOptions::default())
            .await
            .expect("stash A again");
        repo.write_text("shared.txt", "B conflicting work\n")
            .expect("edit on B");
        repo.commit_all("B: conflicting edit").expect("commit B");
        let advanced = repo.head().expect("advanced commit");
        repo.git(["update-ref", "refs/heads/main", &advanced])
            .expect("advance main while stash is pending");
        let conflicted = backend
            .switch_with_autostash(&id, "main", AutoStashOptions::default())
            .await
            .expect("switch back to conflicted A");
        let conflict_entry = match conflicted.action {
            StashAction::RestoreConflict {
                entry,
                conflicted_paths,
            } => {
                assert!(conflicted_paths.contains(&"shared.txt".to_owned()));
                entry
            }
            other => panic!("expected RestoreConflict, got {other:?}"),
        };
        assert_eq!(backend.list_autostashes(&id).await.unwrap().len(), 1);
        let conflicts = backend.conflicts(&id).await.expect("conflicts");
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].path, "shared.txt");
        assert!(conflicts[0].marker_start.is_some());
        assert!(conflicts[0].marker_end.is_some());
        assert!(conflicts[0].ours.is_some());
        assert!(conflicts[0].theirs.is_some());
        assert_eq!(
            conflicts[0].status,
            hallmark_core::ConflictStatus::Unresolved
        );

        repo.resolve_conflict("shared.txt", b"resolved\n")
            .expect("resolve");
        backend
            .drop_autostash(&id, &conflict_entry.token)
            .await
            .expect("drop resolved stash");
        assert!(backend.list_autostashes(&id).await.unwrap().is_empty());
        assert!(backend.conflicts(&id).await.expect("conflicts").is_empty());

        // Untracked files are optionally excluded.
        repo.write_text("keep.txt", "untracked\n")
            .expect("untracked");
        backend
            .switch_with_autostash(
                &id,
                "b",
                AutoStashOptions::default().include_untracked(false),
            )
            .await
            .expect("switch without untracked");
        assert_eq!(
            fs::read_to_string(repo.path().join("keep.txt")).unwrap(),
            "untracked\n"
        );
        let stashes = backend.list_autostashes(&id).await.unwrap();
        assert!(stashes.iter().all(|entry| entry.branch == "main"));
        backend
            .switch_with_autostash(
                &id,
                "main",
                AutoStashOptions::default().include_untracked(false),
            )
            .await
            .expect("restore main and consume stash");
        assert!(backend.list_autostashes(&id).await.unwrap().is_empty());

        // Failed switch leaves the working tree and index untouched, with no stash created.
        repo.write_text("shared.txt", "precious\n").expect("edit");
        let porcelain = backend.status(&id).await.expect("status").to_porcelain();
        let err = backend
            .switch_with_autostash(&id, "does-not-exist", AutoStashOptions::default())
            .await
            .expect_err("nonexistent branch");
        assert!(err.to_string().contains("left untouched"), "{err}");
        assert_eq!(
            fs::read_to_string(repo.path().join("shared.txt")).unwrap(),
            "precious\n"
        );
        assert_eq!(
            backend
                .status(&id)
                .await
                .expect("status after failure")
                .to_porcelain(),
            porcelain
        );
        assert!(backend.list_autostashes(&id).await.unwrap().is_empty());
    });
}

/// Regression for proptest case: a path staged as added but deleted from the working
/// tree (`AD`) must stay deleted after `git stash apply --index` on return to A.
#[test]
fn autostash_preserves_staged_addition_deleted_in_worktree() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("ad-state").expect("init");
        repo.write_text("base.txt", "base\n").expect("write");
        repo.commit_all("base").expect("commit");
        repo.create_branch("b").expect("create b");
        let id = backend.open(repo.path()).await.expect("open").id;

        repo.write_binary("added.bin", &[131, 206, 207, 254, 0, 10])
            .expect("write binary");
        repo.stage("added.bin").expect("stage");
        repo.delete_file("added.bin").expect("delete from worktree");
        let before_porcelain = backend.status(&id).await.expect("status").to_porcelain();
        assert_eq!(before_porcelain, "AD added.bin\n");
        let before_index = repo.git(["ls-files", "-s"]).expect("index").stdout;
        assert!(!repo.path().join("added.bin").exists());

        let switched = backend
            .switch_with_autostash(
                &id,
                "b",
                AutoStashOptions::default().include_untracked(true),
            )
            .await
            .expect("A -> B");
        assert!(matches!(switched.action, StashAction::Stashed(_)));
        assert!(backend.status(&id).await.expect("status on b").is_clean());

        let returned = backend
            .switch_with_autostash(
                &id,
                "main",
                AutoStashOptions::default().include_untracked(true),
            )
            .await
            .expect("B -> A");
        assert!(matches!(returned.action, StashAction::Restored(_)));
        assert!(
            !repo.path().join("added.bin").exists(),
            "stash restore resurrected a file deleted from the working tree"
        );
        assert_eq!(
            repo.git(["ls-files", "-s"]).expect("index").stdout,
            before_index
        );
        assert_eq!(
            backend.status(&id).await.expect("status").to_porcelain(),
            before_porcelain
        );
        assert!(backend.list_autostashes(&id).await.unwrap().is_empty());
    });
}

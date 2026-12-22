//! End-to-end tests against real fixture repositories on Linux, macOS and Windows.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use hallmark_core::{CoreError, RefName, VcsBackend, VcsCapability, VcsKind};
use hallmark_git::process::block_on;
use hallmark_git::{
    CancelToken, CloneOptions, CloneProgress, CloneStage, CommandSpec, DiscardApproval, GitBackend,
    GitBackendConfig, GitError, ProcessPoolConfig, WatchConfig, detect_vcs,
};
use hallmark_test::git::GitFixture;

#[test]
fn repository_management_open_clone_add_recent_switch_and_detect() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let source = fixture.init("source").expect("init");
        source.write_text("README.md", "hello\n").expect("write");
        source.commit_all("initial").expect("commit");
        let bare = fixture.bare_remote("remote.git").expect("bare");
        source.add_remote("origin", &bare).expect("add remote");
        source.push("origin", "main").expect("push");

        let source_repo = backend.open(source.path()).await.expect("open source");
        assert_eq!(source_repo.name, "source");
        assert_eq!(
            source_repo.head.as_ref().expect("head").0,
            "refs/heads/main"
        );

        let clone_dest = fixture.root().join("clone");
        let (progress_tx, progress_rx) = mpsc::channel::<CloneProgress>();
        let url = hallmark_git::paths::slash_string(&bare);
        let cloned = backend
            .clone(
                &url,
                &clone_dest,
                CloneOptions::default(),
                Some(progress_tx),
                CancelToken::new(),
            )
            .await
            .expect("clone");
        assert_eq!(cloned.name, "clone");
        assert_eq!(
            backend
                .status(&cloned.id)
                .await
                .expect("status")
                .to_porcelain(),
            ""
        );

        let progress: Vec<CloneProgress> = progress_rx.try_iter().collect();
        assert!(
            progress.iter().any(|p| p.stage == CloneStage::Done),
            "expected completion progress: {progress:?}"
        );

        let recent = backend.recent_repos();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].id, cloned.id);
        assert_eq!(backend.quick_switcher("clone")[0].repo.id, cloned.id);
        assert_eq!(
            backend.switch(&source_repo.id).expect("switch").id,
            source_repo.id
        );
        assert_eq!(backend.registry().active(), Some(source_repo.id.clone()));

        let outcomes = backend
            .registry()
            .add_many(&[clone_dest.clone(), fixture.root().join("does-not-exist")])
            .await;
        assert!(outcomes[0].result.is_ok());
        assert!(outcomes[1].result.is_err());

        // Cancelled clone leaves no partial checkout.
        let cancel = CancelToken::new();
        cancel.cancel();
        let cancelled_dest = fixture.root().join("cancelled-clone");
        let err = backend
            .clone(&url, &cancelled_dest, CloneOptions::default(), None, cancel)
            .await
            .expect_err("cancelled clone");
        assert!(matches!(err, GitError::Cancelled));
        assert!(!cancelled_dest.exists());

        // jj detection and colocation, plus clear diagnostics for the jj backend.
        fs::create_dir(source.path().join(".jj")).expect("create .jj");
        let detection = detect_vcs(source.path()).expect("detect").expect("found");
        assert_eq!(detection.kind, VcsKind::Jj);
        assert!(detection.colocated);
        let jj_err = backend
            .open(source.path())
            .await
            .expect_err("colocated jj repo rejected by git backend");
        assert!(jj_err.to_string().contains("jj"), "unexpected: {jj_err}");
    });
}

#[test]
fn worktrees_and_bare_repositories() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let main_repo = fixture.init("main-repo").expect("init");
        main_repo.write_text("a.txt", "a\n").expect("write");
        main_repo.commit_all("initial").expect("commit");

        let linked = fixture.root().join("linked-worktree");
        main_repo
            .git([
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                linked.to_str().expect("utf8 path"),
            ])
            .expect("add worktree");

        let detected = detect_vcs(&linked).expect("detect").expect("found");
        assert!(detected.linked_worktree);
        let linked_repo = backend.open(&linked).await.expect("open linked worktree");
        assert_eq!(
            linked_repo.head.as_ref().expect("head").0,
            "refs/heads/feature"
        );

        let trees = backend.worktrees(&linked_repo.id).await.expect("worktrees");
        assert_eq!(trees.len(), 2);
        assert_eq!(trees.iter().filter(|t| t.is_main).count(), 1);
        assert!(
            trees
                .iter()
                .all(|t| t.status == hallmark_core::WorktreeStatus::Active)
        );

        let bare = fixture.bare_remote("bare.git").expect("bare");
        let bare_repo = backend.open(&bare).await.expect("open bare");
        let status = backend.status(&bare_repo.id).await.expect("bare status");
        assert!(status.is_bare);
        assert!(status.is_clean());
        let bare_trees = backend
            .worktrees(&bare_repo.id)
            .await
            .expect("bare worktrees");
        assert_eq!(bare_trees.len(), 1);
    });
}

#[test]
fn watcher_refreshes_status_and_handles_ignored_paths() {
    block_on(async {
        let backend = GitBackend::with_config(GitBackendConfig {
            watch: WatchConfig {
                debounce: Duration::from_millis(40),
                ..WatchConfig::default()
            },
            ..GitBackendConfig::default()
        });
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("watched").expect("init");
        repo.write_text(".gitignore", "build/\n")
            .expect("gitignore");
        repo.write_text("tracked.txt", "one\n").expect("write");
        repo.commit_all("initial").expect("commit");

        let opened = backend.open(repo.path()).await.expect("open");
        let watcher = backend.watcher(&opened.id).expect("start watcher");
        let rx = watcher.subscribe();
        if cfg!(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "windows"
        )) {
            assert!(watcher.is_event_driven(), "expected native OS watcher");
        }

        // Ignored paths generate OS events but never appear in status.
        repo.mkdir("build").expect("mkdir");
        repo.write_text("build/out.bin", "ignored\n")
            .expect("write ignored");
        let first = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("first notification");
        assert!(first.status.is_clean(), "ignored path appeared in status");

        repo.write_text("tracked.txt", "two\n").expect("modify");
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_change = false;
        while Instant::now() < deadline {
            match rx.recv_timeout(deadline - Instant::now()) {
                Ok(notification) => {
                    if notification.status.to_porcelain() == " M tracked.txt\n" {
                        assert!(
                            notification.status.within_target(),
                            "status computation exceeded target latency: {:?}",
                            notification.status.elapsed
                        );
                        saw_change = true;
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        watcher.stop();
        assert!(saw_change, "watcher did not publish updated status");
    });
}

#[test]
fn process_pool_runs_hooks_and_credential_helpers() {
    block_on(async {
        let pool =
            std::sync::Arc::new(hallmark_git::ProcessPool::new(ProcessPoolConfig::default()));
        let backend = GitBackend::with_pool(pool);
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("hooks").expect("init");
        repo.write_text("a.txt", "a\n").expect("write");
        repo.commit_all("initial").expect("commit");

        // The pool must not disable hooks or credential helpers via config overrides.
        let hook_path = repo
            .git_dir()
            .expect("git dir")
            .join("hooks")
            .join("pre-commit");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::write(&hook_path, "#!/bin/sh\nprintf hook > hook-ran.txt\n").expect("write hook");
            fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).expect("chmod hook");
        }
        #[cfg(windows)]
        {
            // Git for Windows executes POSIX hooks with its bundled sh; on Windows we
            // additionally assert that no `core.hooksPath` override was injected.
            let _ = hook_path;
        }
        repo.git([
            "config",
            "--local",
            "credential.helper",
            "!echo invoked> cred-helper-ran.txt",
        ])
        .expect("credential helper");

        // Verify the credential helper is invoked by `git credential fill` through the pool.
        let spec = CommandSpec::git(["credential", "fill"], repo.path())
            .expect("git spec")
            .with_stdin(b"protocol=https\nhost=example.invalid\n\n".to_vec());
        // The helper only writes a marker (no credentials in fixtures), so git may still
        // exit non-zero when no terminal prompt can supply credentials; the marker proves
        // the helper ran.
        let _ = backend.pool().submit(spec).expect("submit").await;
        assert!(
            repo.path().join("cred-helper-ran.txt").exists(),
            "credential helper did not run through the process pool"
        );

        // Committing through the pool must run hooks (Unix shells execute the POSIX hook).
        repo.write_text("a.txt", "b\n").expect("edit");
        backend
            .stage_all(&backend.open(repo.path()).await.expect("open").id)
            .await
            .expect("stage");
        let id = backend.registry().active().expect("active");
        backend.commit(&id, "hooked commit").await.expect("commit");
        #[cfg(unix)]
        assert!(
            repo.path().join("hook-ran.txt").exists(),
            "pre-commit hook did not run through the process pool"
        );
        #[cfg(windows)]
        {
            let hooks_path = backend
                .pool()
                .submit(
                    CommandSpec::git(["config", "--get", "core.hooksPath"], repo.path()).unwrap(),
                )
                .unwrap()
                .await;
            assert!(
                hooks_path.is_err(),
                "process pool must not override core.hooksPath"
            );
        }
        let config = repo
            .git(["config", "--local", "--get", "credential.helper"])
            .expect("read credential helper");
        assert!(config.stdout.contains("cred-helper-ran.txt"));
    });
}

#[cfg(unix)]
#[test]
fn process_pool_cancels_a_running_git_process() {
    block_on(async {
        use std::time::Duration as StdDuration;
        let backend = GitBackend::new();
        let cancel = CancelToken::new();
        let spec = CommandSpec::new("sleep", ["30"], ".").with_stderr_sink(mpsc::channel().0);
        let ticket = backend
            .pool()
            .submit_with_cancel(spec, cancel.clone())
            .expect("submit");
        std::thread::sleep(StdDuration::from_millis(60));
        cancel.cancel();
        let started = Instant::now();
        let err = ticket.await.expect_err("cancelled process");
        assert!(matches!(err, GitError::Cancelled));
        assert!(started.elapsed() < StdDuration::from_secs(2));
    });
}

#[test]
fn stage_unstage_stage_all_discard_and_undo() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("staging").expect("init");
        repo.write_text("tracked.txt", "original\n").expect("write");
        repo.write_text("deleted.txt", "delete me\n")
            .expect("write");
        repo.commit_all("initial").expect("commit");

        let id = backend.open(repo.path()).await.expect("open").id;
        repo.write_text("tracked.txt", "modified\n")
            .expect("modify");
        repo.delete_file("deleted.txt").expect("delete");
        repo.write_text("new.txt", "untracked\n")
            .expect("untracked");

        backend
            .stage_file(&id, "new.txt")
            .await
            .expect("stage file");
        assert_eq!(
            backend.status(&id).await.expect("status").to_porcelain(),
            " D deleted.txt\nA  new.txt\n M tracked.txt\n"
        );
        backend
            .unstage_file(&id, "new.txt")
            .await
            .expect("unstage file");
        assert_eq!(
            backend.status(&id).await.expect("status").to_porcelain(),
            " D deleted.txt\n?? new.txt\n M tracked.txt\n"
        );

        backend.stage_all(&id).await.expect("stage all");
        assert_eq!(
            backend.status(&id).await.expect("status").to_porcelain(),
            "D  deleted.txt\nA  new.txt\nM  tracked.txt\n"
        );
        // Restore baseline via backend APIs.
        backend
            .unstage_file(&id, "new.txt")
            .await
            .expect("unstage new");
        backend
            .unstage_file(&id, "deleted.txt")
            .await
            .expect("unstage deleted");
        backend
            .unstage_file(&id, "tracked.txt")
            .await
            .expect("unstage tracked");
        let baseline = backend.status(&id).await.expect("status").to_porcelain();
        assert_eq!(baseline, " D deleted.txt\n?? new.txt\n M tracked.txt\n");

        // Discard requires explicit confirmation.
        let err = backend
            .discard_file(&id, "tracked.txt", DiscardApproval::RequireConfirmation)
            .await
            .expect_err("confirmation required");
        assert!(matches!(err, GitError::ConfirmationRequired { .. }));
        assert_eq!(
            backend.status(&id).await.expect("status").to_porcelain(),
            baseline
        );

        let snapshot = backend
            .discard_file(&id, "tracked.txt", DiscardApproval::Confirmed)
            .await
            .expect("discard");
        assert_eq!(
            backend.status(&id).await.expect("status").to_porcelain(),
            " D deleted.txt\n?? new.txt\n"
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("tracked.txt")).unwrap(),
            "original\n"
        );
        assert!(
            !backend
                .operations(&id, 10)
                .await
                .expect("operations")
                .is_empty()
        );

        backend
            .undo(&id, Some(&snapshot.operation_id()))
            .await
            .expect("undo");
        assert_eq!(
            backend.status(&id).await.expect("status").to_porcelain(),
            baseline
        );

        // Untracked file discard is recoverable too.
        let _snapshot = backend
            .discard_file(&id, "new.txt", DiscardApproval::Confirmed)
            .await
            .expect("discard untracked");
        assert!(!repo.path().join("new.txt").exists());
        backend.undo(&id, None).await.expect("undo untracked");
        assert_eq!(
            fs::read_to_string(repo.path().join("new.txt")).unwrap(),
            "untracked\n"
        );

        // Trait-level whole-file staging and capability guards.
        backend
            .stage_hunks(
                &id,
                &[hallmark_core::HunkSelection {
                    path: "tracked.txt".to_owned(),
                    hunk_index: 0,
                    line_indices: None,
                }],
            )
            .await
            .expect("stage_hunks whole file");
        assert!(
            backend
                .status(&id)
                .await
                .expect("status")
                .entries
                .iter()
                .any(|e| e.path == "tracked.txt"
                    && e.staged != hallmark_git::StageStatus::Unmodified)
        );
        assert!(matches!(
            backend.bookmarks(&id).await,
            Err(CoreError::UnsupportedCapability { .. })
        ));
        assert!(!backend.supports(&[VcsCapability::Bookmarks]));
    });
}

#[test]
fn push_and_fetch_through_trait_use_process_pool() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let remote = fixture.bare_remote("origin.git").expect("bare");
        let a = fixture.init("a").expect("init a");
        a.write_text("file.txt", "v1\n").expect("write");
        a.commit_all("v1").expect("commit");
        a.add_remote("origin", &remote).expect("remote");

        let id_a = backend.open(a.path()).await.expect("open a").id;
        backend
            .push(&id_a, &RefName("refs/heads/main".to_owned()), "origin")
            .await
            .expect("push");

        let b = fixture.clone_remote(&remote, "b").expect("clone b");
        let id_b = backend.open(b.path()).await.expect("open b").id;
        backend.fetch(&id_b, "origin").await.expect("fetch");
        assert_eq!(
            backend.status(&id_b).await.expect("status").to_porcelain(),
            ""
        );
    });
}

/// Verify that path helper accepts nested paths for future modules.
#[test]
fn path_helper_is_portable() {
    block_on(async {
        assert_eq!(
            hallmark_git::paths::validate_rel_path("a/b/c.txt").expect("valid"),
            "a/b/c.txt"
        );
        assert!(Path::new("a/b/c.txt").is_relative());
    });
}

//! End-to-end tests for #20 (commit, amend, sign-off, hooks, signing, editor) and
//! #21 (fetch, pull strategies, ahead/behind, plain-language errors, force-with-lease).

#![forbid(unsafe_code)]

use std::fs;
use std::sync::mpsc;

use hallmark_core::{RefName, VcsBackend};
use hallmark_git::process::block_on;
use hallmark_git::{
    CommitOptions, ForcePushApproval, GitBackend, GitError, PullStrategy, PushOptions, SigningMode,
    strip_template_comments,
};
use hallmark_test::git::GitFixture;

#[test]
fn commit_amend_signoff_hooks_signing_and_editor() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("commits").expect("init");
        repo.write_text("base.txt", "base\n").expect("write");
        repo.commit_all("initial").expect("commit");
        let id = backend.open(repo.path()).await.expect("open").id;

        // Commit staged changes only (unstaged edits stay out of the commit).
        repo.write_text("staged.txt", "staged\n").expect("write");
        repo.stage("staged.txt").expect("stage");
        repo.write_text("unstaged.txt", "unstaged\n")
            .expect("write");
        let outcome = backend
            .commit_with(&id, "feat: add staged file", CommitOptions::default())
            .await
            .expect("commit");
        assert_eq!(outcome.change.title, "feat: add staged file");
        assert_eq!(outcome.change.description, "feat: add staged file");
        assert_eq!(
            outcome.signature.as_deref(),
            Some("N"),
            "fixture config disables signing"
        );
        assert!(repo.path().join("unstaged.txt").exists());
        assert_eq!(
            backend.commit_message(&id).await.expect("message"),
            "feat: add staged file"
        );
        let count_before = repo.log().expect("log").len();

        // Amend: reword with sign-off, then reword-free amend keeps the message.
        repo.write_text("staged.txt", "staged v2\n").expect("edit");
        backend.stage_file(&id, "staged.txt").await.expect("stage");
        let amended = backend
            .amend_commit(
                &id,
                Some("docs: reworded commit"),
                CommitOptions::default().sign_off(true),
            )
            .await
            .expect("amend");
        assert_eq!(amended.change.title, "docs: reworded commit");
        assert_eq!(
            repo.log().expect("log").len(),
            count_before,
            "amend adds no commit"
        );
        let message = backend.commit_message(&id).await.expect("message");
        assert!(message.contains("docs: reworded commit"), "{message}");
        assert!(
            message.contains("Signed-off-by: Hallmark Test <test@hallmark.invalid>"),
            "{message}"
        );

        let amended_again = backend
            .amend_commit(&id, None, CommitOptions::default())
            .await
            .expect("amend no-edit");
        assert_eq!(amended_again.change.title, "docs: reworded commit");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let hook = repo
                .git_dir()
                .expect("git dir")
                .join("hooks")
                .join("pre-commit");

            // Passing hook: output is captured and surfaced to the caller.
            fs::write(
                &hook,
                "#!/bin/sh\nprintf 'HOOK-RAN: checking staged files\\n'\n",
            )
            .expect("write passing hook");
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("chmod hook");
            repo.write_text("staged.txt", "staged v3\n").expect("edit");
            backend.stage_file(&id, "staged.txt").await.expect("stage");
            let hooked = backend
                .commit_with(&id, "feat: hooked", CommitOptions::default())
                .await
                .expect("commit with passing hook");
            assert!(
                hooked.output.contains("HOOK-RAN: checking staged files"),
                "hook output missing: {}",
                hooked.output
            );

            // Rejecting hook: output appears in the error; staged work is preserved.
            fs::write(
                &hook,
                "#!/bin/sh\nprintf 'HOOK-REJECTED: lint failed\\n' >&2\nexit 1\n",
            )
            .expect("write failing hook");
            repo.write_text("staged.txt", "staged v4\n").expect("edit");
            backend.stage_file(&id, "staged.txt").await.expect("stage");
            let err = backend
                .commit_with(&id, "feat: rejected", CommitOptions::default())
                .await
                .expect_err("failing hook");
            assert!(
                err.to_string().contains("HOOK-REJECTED: lint failed"),
                "hook output missing from error: {err}"
            );
            assert_eq!(
                fs::read_to_string(repo.path().join("staged.txt")).unwrap(),
                "staged v4\n"
            );
            assert!(
                backend
                    .commit_with(
                        &id,
                        "feat: rejected",
                        CommitOptions::default().signing(SigningMode::Never)
                    )
                    .await
                    .is_err(),
                "hook should still reject"
            );
            fs::remove_file(&hook).expect("remove hook");

            // Custom commit message editor via GIT_EDITOR.
            let editor_script = fixture.root().join("editor.sh");
            fs::write(
                &editor_script,
                "#!/bin/sh\nprintf 'edited via editor\\n' > \"$1\"\n",
            )
            .expect("write editor");
            fs::set_permissions(&editor_script, fs::Permissions::from_mode(0o755))
                .expect("chmod editor");
            let edited = backend
                .commit_with(
                    &id,
                    "ignored when editor is set",
                    CommitOptions::default().editor(editor_script.to_string_lossy().to_string()),
                )
                .await
                .expect("commit with editor");
            assert_eq!(edited.change.title, "edited via editor");
        }

        // Signing respects git config (commit.gpgsign / gpg.format / user.signingkey).
        repo.git(["config", "--local", "commit.gpgsign", "true"])
            .expect("enable signing");
        repo.git(["config", "--local", "gpg.format", "ssh"])
            .expect("ssh format");
        repo.git(["config", "--local", "user.signingkey", "nonexistent-key"])
            .expect("signing key");
        let config = backend.signing_config(&id).await.expect("signing config");
        assert!(config.gpgsign);
        assert_eq!(config.format.as_deref(), Some("ssh"));
        assert_eq!(config.signingkey.as_deref(), Some("nonexistent-key"));

        repo.write_text("staged.txt", "staged v5\n").expect("edit");
        backend.stage_file(&id, "staged.txt").await.expect("stage");
        assert!(
            backend
                .commit_with(&id, "feat: should fail signing", CommitOptions::default())
                .await
                .is_err(),
            "git config commit.gpgsign=true must be respected"
        );
        let unsigned = backend
            .commit_with(
                &id,
                "feat: explicit no-gpg-sign",
                CommitOptions::default().signing(SigningMode::Never),
            )
            .await
            .expect("explicit never signing");
        assert_eq!(unsigned.signature.as_deref(), Some("N"));

        // Optional commit message template support.
        let template = fixture.root().join("template.txt");
        fs::write(&template, "# Enter message\nfeat: from template\n").expect("template");
        repo.git([
            "config",
            "--local",
            "commit.template",
            template.to_str().unwrap(),
        ])
        .expect("configure template");
        assert_eq!(
            strip_template_comments(
                &backend
                    .commit_template(&id)
                    .await
                    .expect("read template")
                    .unwrap()
            ),
            "feat: from template"
        );

        // VcsBackend::commit remains callable through dynamic dispatch.
        repo.git(["config", "--local", "commit.gpgsign", "false"])
            .expect("disable signing");
        let dyn_backend: &dyn VcsBackend = &backend;
        repo.write_text("staged.txt", "staged v6\n").expect("edit");
        backend.stage_file(&id, "staged.txt").await.expect("stage");
        let trait_change = dyn_backend
            .commit(&id, "chore: via trait")
            .await
            .expect("trait commit");
        assert_eq!(trait_change.title, "chore: via trait");
    });
}

#[test]
fn fetch_pull_strategies_ahead_behind_and_force_with_lease() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let remote = fixture.bare_remote("origin.git").expect("bare");
        let remote_str = remote.to_str().expect("utf8 remote path");
        let remote_topic_oid = || {
            fixture
                .git(["--git-dir", remote_str, "rev-parse", "refs/heads/topic"])
                .expect("remote topic oid")
                .stdout_trimmed()
                .to_owned()
        };

        let a = fixture.init("a").expect("init a");
        a.write_text("shared.txt", "base\n").expect("write");
        a.commit_all("base").expect("commit");
        a.add_remote("origin", &remote).expect("remote");
        let id_a = backend.open(a.path()).await.expect("open a").id;
        let pushed = backend
            .push_branch(
                &id_a,
                "origin",
                "main",
                PushOptions::default().upstream(true),
            )
            .await
            .expect("push main");
        assert_eq!(pushed.remote, "origin");

        let b = fixture.clone_remote(&remote, "b").expect("clone b");
        let id_b = backend.open(b.path()).await.expect("open b").id;

        // A advances the remote; B sees behind only after fetch.
        a.write_text("shared.txt", "from A\n").expect("write");
        a.commit_all("A: edit").expect("commit");
        a.push("origin", "main").expect("push A");
        let before_fetch = backend
            .ahead_behind(&id_b, None)
            .await
            .expect("status before fetch");
        assert_eq!((before_fetch.ahead, before_fetch.behind), (0, 0));

        let (tx, rx) = mpsc::channel();
        let fetched = backend
            .fetch_remote(&id_b, "origin", Some(tx))
            .await
            .expect("fetch");
        assert_eq!(fetched.remote, "origin");
        let _ = rx.try_iter().count();
        let after_fetch = backend
            .ahead_behind(&id_b, None)
            .await
            .expect("status after fetch");
        assert_eq!((after_fetch.ahead, after_fetch.behind), (0, 1));
        let all = backend
            .all_sync_statuses(&id_b)
            .await
            .expect("all statuses");
        assert!(all.iter().any(|s| s.branch == "main" && s.behind == 1));

        // B commits locally -> diverged; ff-only refuses, rebase succeeds linearly.
        b.write_text("b.txt", "from B\n").expect("write");
        b.commit_all("B: add file").expect("commit");
        let diverged = backend
            .ahead_behind(&id_b, None)
            .await
            .expect("diverged status");
        assert_eq!((diverged.ahead, diverged.behind), (1, 1));
        assert!(
            backend
                .pull(&id_b, "origin", Some("main"), PullStrategy::FastForwardOnly)
                .await
                .is_err()
        );
        backend
            .pull(&id_b, "origin", Some("main"), PullStrategy::Rebase)
            .await
            .expect("rebase pull");
        let rebased = backend
            .ahead_behind(&id_b, None)
            .await
            .expect("status after rebase");
        assert_eq!((rebased.ahead, rebased.behind), (1, 0));
        assert_eq!(
            fs::read_to_string(b.path().join("shared.txt")).unwrap(),
            "from A\n"
        );
        assert!(b.path().join("b.txt").exists());

        // Configurable pull strategy from git config.
        b.git(["config", "--local", "pull.rebase", "true"])
            .expect("set pull.rebase");
        assert_eq!(
            backend
                .configured_pull_strategy(&id_b)
                .await
                .expect("strategy"),
            PullStrategy::Rebase
        );
        b.git(["config", "--local", "pull.ff", "only"])
            .expect("set pull.ff");
        assert_eq!(
            backend
                .configured_pull_strategy(&id_b)
                .await
                .expect("strategy"),
            PullStrategy::FastForwardOnly
        );

        // Merge pull integrates a new upstream commit.
        a.write_text("shared.txt", "from A again\n").expect("write");
        a.commit_all("A: second edit").expect("commit");
        a.push("origin", "main").expect("push A");
        backend
            .pull(&id_b, "origin", Some("main"), PullStrategy::Merge)
            .await
            .expect("merge pull");
        let merged = backend
            .ahead_behind(&id_b, None)
            .await
            .expect("status after merge");
        assert_eq!(merged.behind, 0);
        assert_eq!(
            fs::read_to_string(b.path().join("shared.txt")).unwrap(),
            "from A again\n"
        );

        // Force push requires confirmation and uses --force-with-lease.
        backend
            .create_branch(&id_b, "topic", None, false)
            .await
            .expect("create topic");
        backend
            .switch_branch(&id_b, "topic")
            .await
            .expect("switch to topic");
        backend
            .push_branch(
                &id_b,
                "origin",
                "topic",
                PushOptions::default().upstream(true),
            )
            .await
            .expect("push topic");
        let original_topic = b
            .git(["rev-parse", "HEAD"])
            .expect("oid")
            .stdout_trimmed()
            .to_owned();
        b.write_text("b.txt", "rewritten\n").expect("edit");
        b.commit_all("B: rewrite").expect("commit");
        let err = backend
            .push_branch(
                &id_b,
                "origin",
                "topic",
                PushOptions::default().force(ForcePushApproval::RequireConfirmation),
            )
            .await
            .expect_err("force push requires confirmation");
        assert!(
            matches!(err, GitError::ForcePushConfirmation { .. }),
            "{err}"
        );
        assert_eq!(remote_topic_oid(), original_topic);

        backend
            .push_branch(
                &id_b,
                "origin",
                "topic",
                PushOptions::default().force(ForcePushApproval::Confirmed),
            )
            .await
            .expect("confirmed force push");
        let rewritten_topic = b
            .git(["rev-parse", "HEAD"])
            .expect("oid")
            .stdout_trimmed()
            .to_owned();
        assert_eq!(remote_topic_oid(), rewritten_topic);

        // Stale lease refuses to overwrite another clone's commits.
        let c = fixture.clone_remote(&remote, "c").expect("clone c");
        backend
            .switch_branch(&backend.open(c.path()).await.expect("open c").id, "topic")
            .await
            .expect("c switch topic");
        c.write_text("c.txt", "from C\n").expect("write");
        c.commit_all("C: add file").expect("commit");
        c.push("origin", "topic").expect("C pushes topic");

        b.write_text("b.txt", "rewritten again\n").expect("edit");
        b.commit_all("B: second rewrite").expect("commit");
        let err = backend
            .push_branch(
                &id_b,
                "origin",
                "topic",
                PushOptions::default().force(ForcePushApproval::Confirmed),
            )
            .await
            .expect_err("stale force push refused");
        assert!(
            err.to_string().contains("Fetch first") || err.to_string().contains("overwriting"),
            "expected plain-language lease error: {err}"
        );
        assert_eq!(
            remote_topic_oid(),
            c.git(["rev-parse", "HEAD"])
                .expect("c head")
                .stdout_trimmed(),
            "remote must not be clobbered by stale lease"
        );

        // Trait-level push/fetch still use the pool and need no confirmation.
        backend
            .push(&id_a, &RefName("refs/heads/main".to_owned()), "origin")
            .await
            .expect("trait push");
        backend.fetch(&id_b, "origin").await.expect("trait fetch");
    });
}

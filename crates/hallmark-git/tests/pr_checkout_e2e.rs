//! End-to-end tests for #44: one-click PR checkout into a linked worktree.
//!
//! Uses real local bare remotes carrying `refs/pull/<n>/head` and fork branches, with
//! dirty main working trees to prove checkout and cleanup never touch them.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hallmark_git::{
    GitBackend, PrCheckoutManager, PrCheckoutSpec, PrCheckoutTracking, PrHeadSource, ProcessPool,
    process::block_on,
};
use hallmark_test::git::{GitFixture, GitRepo};

fn main_state(repo: &GitRepo) -> (String, String) {
    (
        repo.head().expect("main HEAD"),
        repo.git(["status", "--porcelain", "-uall"])
            .expect("main status")
            .stdout,
    )
}

fn make_dirty(repo: &GitRepo) {
    repo.write_text("README.md", "dirty main edit\n")
        .expect("dirty README");
    repo.write_text("untracked-notes.txt", "keep me\n")
        .expect("untracked file");
}

fn update_ref(fixture: &GitFixture, git_dir: &Path, ref_name: &str, oid: &str) {
    let flag = format!("--git-dir={}", git_dir.display());
    fixture
        .git([flag.as_str(), "update-ref", ref_name, oid])
        .expect("update bare ref");
}

fn setup_base(fixture: &GitFixture) -> (PathBuf, GitRepo, String) {
    let bare = fixture.bare_remote("origin.git").expect("bare remote");
    let main = fixture
        .clone_remote(&bare, "main-work")
        .expect("clone main worktree");
    main.write_text("README.md", "initial\n")
        .expect("write README");
    main.commit_all("initial commit").expect("initial commit");
    main.push("origin", "main").expect("push main");

    main.checkout_new("fix-cache").expect("pr branch");
    main.write_text("src/cache.rs", "pub fn cached() -> bool { true }\n")
        .expect("write PR file");
    let head = main.commit_all("add cache").expect("PR commit");
    main.push("origin", "fix-cache").expect("push PR branch");
    update_ref(fixture, &bare, "refs/pull/7/head", &head);

    main.checkout("main").expect("back to main");
    make_dirty(&main);
    (bare, main, head)
}

#[test]
fn pull_ref_checkout_creates_tracked_worktree_and_cleans_up() {
    block_on(async {
        let fixture = GitFixture::new().expect("fixture");
        let (_, main, head) = setup_base(&fixture);
        let before = main_state(&main);

        let manager = PrCheckoutManager::new(Arc::new(ProcessPool::default()));
        let target = fixture.root().join("review-pr-7");
        let spec = PrCheckoutSpec::new(7, &target);
        assert_eq!(spec.branch, "pr/7");
        assert!(!spec.editable);

        let checkout = manager
            .checkout(main.path(), &spec)
            .await
            .expect("checkout");
        assert_eq!(checkout.number, 7);
        assert_eq!(checkout.branch, "pr/7");
        assert_eq!(checkout.head.0, head);
        assert_eq!(checkout.fetched_ref.0, "refs/remotes/origin/pr/7");
        assert_eq!(checkout.tracking, PrCheckoutTracking::LocalOnly);
        assert_eq!(checkout.upstream(), None);
        assert_eq!(
            checkout.worktree.path.replace('\\', "/"),
            target.to_string_lossy().replace('\\', "/")
        );
        assert_eq!(
            checkout.worktree.head.as_ref().unwrap().0,
            "refs/heads/pr/7"
        );
        assert!(!checkout.worktree.is_main);
        assert_eq!(
            hallmark_git::paths::canonical(&checkout.main_root),
            hallmark_git::paths::canonical(main.path())
        );
        assert_eq!(main_state(&main), before, "main working tree was modified");

        let pr_file = target.join("src/cache.rs");
        assert_eq!(
            std::fs::read_to_string(&pr_file).expect("PR file in worktree"),
            "pub fn cached() -> bool { true }\n"
        );
        assert!(!target.join("untracked-notes.txt").exists());
        let listed = manager.worktrees(main.path()).await.expect("worktree list");
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().any(|(p, h)| {
            hallmark_git::paths::canonical(p) == hallmark_git::paths::canonical(&target)
                && h.as_deref() == Some("refs/heads/pr/7")
        }));

        manager
            .cleanup(main.path(), &checkout)
            .await
            .expect("cleanup");
        assert!(!target.exists());
        assert!(
            !main
                .git_raw(["show-ref", "--verify", "refs/heads/pr/7"])
                .expect("show-ref")
                .success()
        );
        assert_eq!(manager.worktrees(main.path()).await.expect("list").len(), 1);
        assert_eq!(main_state(&main), before);
    });
}

#[test]
fn maintainer_edit_checkout_tracks_source_branch() {
    block_on(async {
        let fixture = GitFixture::new().expect("fixture");
        let (_, main, head) = setup_base(&fixture);
        let before = main_state(&main);

        let manager = PrCheckoutManager::new(Arc::new(ProcessPool::default()));
        let target = fixture.root().join("review-editable");
        let spec = PrCheckoutSpec::new(8, &target)
            .branch("review/fix-cache")
            .head(PrHeadSource::remote_branch("fix-cache"))
            .editable(true);
        let checkout = manager
            .checkout(main.path(), &spec)
            .await
            .expect("checkout");

        assert_eq!(checkout.head.0, head);
        assert!(checkout.editable);
        assert_eq!(
            checkout.tracking,
            PrCheckoutTracking::Upstream {
                remote: "origin".to_owned(),
                branch: "fix-cache".to_owned(),
            }
        );
        assert_eq!(
            checkout.upstream().unwrap().0,
            "refs/remotes/origin/fix-cache"
        );
        let worktree_dir = target.to_string_lossy().into_owned();
        assert_eq!(
            fixture
                .git([
                    "-C",
                    &worktree_dir,
                    "rev-parse",
                    "--abbrev-ref",
                    "--symbolic-full-name",
                    "@{upstream}"
                ])
                .expect("upstream")
                .stdout_trimmed(),
            "origin/fix-cache"
        );
        assert_eq!(main_state(&main), before);

        manager
            .cleanup(main.path(), &checkout)
            .await
            .expect("cleanup");
        assert_eq!(main_state(&main), before);
    });
}

#[test]
fn fork_checkout_works_with_and_without_edit_permission() {
    block_on(async {
        let fixture = GitFixture::new().expect("fixture");
        let (_, main, _) = setup_base(&fixture);
        let before = main_state(&main);

        let fork_bare = fixture.bare_remote("fork.git").expect("fork remote");
        main.checkout_new("fork-work").expect("fork branch");
        main.write_text("fork-only.txt", "from contributor\n")
            .expect("fork file");
        let fork_head = main.commit_all("fork change").expect("fork commit");
        main.git([
            "push",
            "-q",
            &fork_bare.display().to_string(),
            "HEAD:refs/heads/topic",
        ])
        .expect("push fork branch");
        main.checkout("main").expect("back to main");
        // The branch switch carried the uncommitted main edits into the commit above;
        // restore the original dirty state before testing PR checkouts.
        make_dirty(&main);
        assert_eq!(main_state(&main), before, "fork setup dirtied main");

        let manager = PrCheckoutManager::new(Arc::new(ProcessPool::default()));

        // Reviewer without maintainer edit permission: local-only branch, no remote added.
        let read_only_target = fixture.root().join("review-fork-readonly");
        let read_only = manager
            .checkout(
                main.path(),
                &PrCheckoutSpec::new(9, &read_only_target)
                    .branch("pr/9-fork")
                    .head(PrHeadSource::fork(fork_bare.display().to_string(), "topic")),
            )
            .await
            .expect("fork checkout");
        assert_eq!(read_only.head.0, fork_head);
        assert_eq!(read_only.tracking, PrCheckoutTracking::LocalOnly);
        assert_eq!(read_only.added_remote, None);
        assert!(read_only_target.join("fork-only.txt").exists());
        assert_eq!(main_state(&main), before);
        manager
            .cleanup(main.path(), &read_only)
            .await
            .expect("cleanup read-only fork");

        // Maintainer with edit permission: temporary fork remote + upstream tracking, removed on cleanup.
        let editable_target = fixture.root().join("review-fork-editable");
        let editable = manager
            .checkout(
                main.path(),
                &PrCheckoutSpec::new(9, &editable_target)
                    .branch("pr/9-fork-edit")
                    .head(PrHeadSource::fork(fork_bare.display().to_string(), "topic"))
                    .editable(true),
            )
            .await
            .expect("editable fork checkout");
        assert_eq!(
            editable.tracking,
            PrCheckoutTracking::Upstream {
                remote: "hallmark-pr-9".to_owned(),
                branch: "topic".to_owned(),
            }
        );
        assert_eq!(editable.added_remote.as_deref(), Some("hallmark-pr-9"));
        assert!(
            main.git(["remote"])
                .expect("remotes")
                .stdout
                .contains("hallmark-pr-9")
        );
        assert_eq!(main_state(&main), before);

        manager
            .cleanup(main.path(), &editable)
            .await
            .expect("cleanup editable fork");
        assert!(!editable_target.exists());
        assert!(
            !main
                .git(["remote"])
                .expect("remotes")
                .stdout
                .contains("hallmark-pr-9")
        );
        assert_eq!(main_state(&main), before);
    });
}

#[test]
fn backend_checkout_pr_registers_and_cleans_up_worktree() {
    block_on(async {
        let fixture = GitFixture::new().expect("fixture");
        let (_, main, head) = setup_base(&fixture);
        let before = main_state(&main);

        let backend = GitBackend::new();
        let repo = backend
            .registry()
            .open(main.path())
            .await
            .expect("register main");
        let target = fixture.root().join("backend-pr-7");
        let checkout = backend
            .checkout_pr(&repo.id, &PrCheckoutSpec::new(7, &target))
            .await
            .expect("backend checkout");
        assert_eq!(checkout.head.0, head);
        let worktrees = backend
            .registry()
            .worktrees(&repo.id)
            .await
            .expect("registry worktrees");
        assert_eq!(worktrees.len(), 2);
        assert_eq!(main_state(&main), before);

        backend
            .cleanup_pr_checkout(&repo.id, &checkout)
            .await
            .expect("backend cleanup");
        assert_eq!(
            backend
                .registry()
                .worktrees(&repo.id)
                .await
                .expect("worktrees")
                .len(),
            1
        );
        assert_eq!(main_state(&main), before);
    });
}

#[test]
fn cleanup_refuses_to_remove_main_working_tree() {
    block_on(async {
        let fixture = GitFixture::new().expect("fixture");
        let (_, main, _) = setup_base(&fixture);
        let before = main_state(&main);
        let manager = PrCheckoutManager::new(Arc::new(ProcessPool::default()));

        let bogus = hallmark_git::PrCheckout {
            number: 7,
            branch: "main".to_owned(),
            worktree: hallmark_core::Worktree {
                id: hallmark_core::WorktreeId("bogus".to_owned()),
                path: main.path().to_string_lossy().into_owned(),
                head: Some(hallmark_core::RefName("refs/heads/main".to_owned())),
                working_copy: None,
                status: hallmark_core::WorktreeStatus::Active,
                is_main: true,
            },
            head: hallmark_core::CommitId(main.head().expect("head")),
            fetched_ref: hallmark_core::RefName("refs/remotes/origin/pr/7".to_owned()),
            tracking: PrCheckoutTracking::LocalOnly,
            editable: false,
            added_remote: None,
            main_root: main.path().to_path_buf(),
        };
        assert!(manager.cleanup(main.path(), &bogus).await.is_err());
        assert_eq!(main_state(&main), before);
    });
}

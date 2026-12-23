//! Property-based and E2E tests for scripted rebase reorder/squash and ordered cherry-pick.
//!
//! Uses real on-disk `GitFixture` repositories and the same `ProcessPool` path as the UI.

#![forbid(unsafe_code)]

use std::sync::Arc;

use hallmark_core::ConflictResolution;
use hallmark_git::process::ProcessPool;
use hallmark_git::rebase_ops::{
    self, EmptyCommitPolicy, HistoryRewriteError, PublishedApproval, RewriteOutcome,
};
use hallmark_git::{GitBackend, ProcessPoolConfig};
use hallmark_test::git::GitFixture;
use proptest::prelude::*;

fn pool() -> ProcessPool {
    ProcessPool::new(ProcessPoolConfig::default().with_workers(1))
}

fn head_tree(repo: &hallmark_test::git::GitRepo) -> String {
    repo.git(["ls-tree", "-r", "HEAD"]).expect("ls-tree").stdout
}

fn subjects(repo: &hallmark_test::git::GitRepo) -> Vec<String> {
    repo.git(["log", "--format=%s"])
        .expect("log")
        .stdout
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Build a linear chain of `count` commits, each writing to its own independent file.
fn generate_independent_history(
    fixture: &GitFixture,
    name: &str,
    lines: &[i32],
) -> hallmark_test::git::GitRepo {
    let repo = fixture.init(name).expect("init");
    for (i, value) in lines.iter().enumerate() {
        repo.write_text(format!("file_{i}.txt"), &format!("value {value}\n"))
            .expect("write");
        repo.commit_all(&format!("commit {i}: value {value}"))
            .expect("commit");
    }
    repo
}

#[test]
fn reorder_via_scripted_rebase_todo_preserves_tree_and_is_undoable() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("reorder").expect("init");
    repo.write_text("a.txt", "a1\n").expect("write");
    repo.commit_all("base").expect("commit");
    repo.write_text("a.txt", "a2\n").expect("write");
    repo.commit_all("edit a").expect("commit");
    repo.write_text("b.txt", "b1\n").expect("write");
    repo.commit_all("add b").expect("commit");
    let before_tree = head_tree(&repo);
    let before_head = repo.head().expect("head");

    let git_pool = pool();
    let commits = rebase_ops::load_history(&git_pool, repo.path()).await_or_panic();
    assert_eq!(commits.len(), 3);
    assert_eq!(commits[0].subject, "add b");
    assert!(!commits.iter().any(|c| c.published));

    let preview = rebase_ops::plan_reorder(&commits, 0, 1).expect("preview");
    assert!(!preview.requires_confirmation);
    assert_eq!(preview.todo.len(), 3);
    assert!(preview.explanation.contains("Preview"));
    match rebase_ops::apply_rewrite(
        &git_pool,
        repo.path(),
        &preview,
        PublishedApproval::Refuse,
        None,
    )
    .await_or_panic()
    {
        RewriteOutcome::Applied { description, .. } => {
            assert!(description.contains("undo"));
        }
        other => panic!("expected clean reorder, got {other:?}"),
    }
    assert_eq!(subjects(&repo)[0], "edit a");
    assert_eq!(subjects(&repo)[1], "add b");
    assert_eq!(
        head_tree(&repo),
        before_tree,
        "tree content must be preserved"
    );

    let message = rebase_ops::undo_rewrite(&git_pool, repo.path(), None).await_or_panic();
    assert!(message.contains("Undid"));
    assert_eq!(repo.head().expect("head"), before_head);
    assert_eq!(head_tree(&repo), before_tree);
}

#[test]
fn squash_adjacent_commits_combines_messages_preserves_tree_and_is_undoable() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("squash").expect("init");
    repo.write_text("a.txt", "a1\n").expect("write");
    repo.commit_all("base").expect("commit");
    repo.write_text("a.txt", "a2\n").expect("write");
    repo.commit_all("edit a").expect("commit");
    repo.write_text("b.txt", "b1\n").expect("write");
    repo.commit_all("add b").expect("commit");
    let before_tree = head_tree(&repo);
    let before_head = repo.head().expect("head");

    let git_pool = pool();
    let commits = rebase_ops::load_history(&git_pool, repo.path()).await_or_panic();
    let preview =
        rebase_ops::plan_squash(&commits, &commits[0].oid, &commits[1].oid).expect("preview");
    assert!(preview.todo.iter().any(|line| line.starts_with("squash ")));
    let RewriteOutcome::Applied { .. } = rebase_ops::apply_rewrite(
        &git_pool,
        repo.path(),
        &preview,
        PublishedApproval::Refuse,
        None,
    )
    .await_or_panic() else {
        panic!("squash should apply cleanly");
    };
    assert_eq!(subjects(&repo).len(), 2);
    assert_eq!(
        head_tree(&repo),
        before_tree,
        "tree content must be preserved"
    );
    let message = repo
        .git(["log", "-1", "--format=%B"])
        .expect("message")
        .stdout;
    assert!(
        message.contains("edit a") && message.contains("add b"),
        "{message}"
    );

    rebase_ops::undo_rewrite(&git_pool, repo.path(), None).await_or_panic();
    assert_eq!(repo.head().expect("head"), before_head);
    assert_eq!(subjects(&repo).len(), 3);
}

#[test]
fn published_history_is_refused_without_explicit_confirmation() {
    let fixture = GitFixture::new().expect("fixture");
    let remote = fixture.bare_remote("origin.git").expect("bare remote");
    let repo = fixture.init("published").expect("init");
    repo.add_remote("origin", &remote).expect("remote");
    repo.write_text("a.txt", "one\n").expect("write");
    repo.commit_all("first").expect("commit");
    repo.write_text("b.txt", "two\n").expect("write");
    repo.commit_all("second").expect("commit");
    repo.push("origin", "main").expect("push");
    let before_head = repo.head().expect("head");

    let git_pool = pool();
    let commits = rebase_ops::load_history(&git_pool, repo.path()).await_or_panic();
    assert!(commits.iter().all(|c| c.published));
    let preview = rebase_ops::plan_reorder(&commits, 0, 1).expect("preview");
    assert!(preview.requires_confirmation);
    assert_eq!(preview.published.len(), 2);

    let err = rebase_ops::apply_rewrite(
        &git_pool,
        repo.path(),
        &preview,
        PublishedApproval::Refuse,
        None,
    )
    .await_or_panic_err();
    assert!(
        matches!(err, HistoryRewriteError::PublishedHistory(_)),
        "unexpected error: {err:?}"
    );
    assert_eq!(repo.head().expect("head"), before_head);

    let RewriteOutcome::Applied { .. } = rebase_ops::apply_rewrite(
        &git_pool,
        repo.path(),
        &preview,
        PublishedApproval::Confirmed,
        None,
    )
    .await_or_panic() else {
        panic!("confirmed published rewrite should apply");
    };
    assert_eq!(subjects(&repo)[0], "first");
}

#[test]
fn reorder_conflicts_go_through_resolver_and_can_be_undone() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("reorder-conflict").expect("init");
    repo.write_text("shared.txt", "a\nb\n").expect("write");
    repo.commit_all("base").expect("commit");
    repo.write_text("shared.txt", "A\nb\n").expect("write");
    repo.commit_all("first edit").expect("commit");
    repo.write_text("shared.txt", "AA\nb\n").expect("write");
    repo.commit_all("second edit").expect("commit");
    let before_head = repo.head().expect("head");

    let git_pool = pool();
    let commits = rebase_ops::load_history(&git_pool, repo.path()).await_or_panic();
    let preview = rebase_ops::plan_reorder(&commits, 0, 1).expect("preview");
    let RewriteOutcome::Conflict { conflicts, .. } = rebase_ops::apply_rewrite(
        &git_pool,
        repo.path(),
        &preview,
        PublishedApproval::Refuse,
        None,
    )
    .await_or_panic() else {
        panic!("expected conflict when swapping dependent edits");
    };
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].path, "shared.txt");
    assert!(conflicts[0].marker_start.is_some());

    // Swapping dependent edits on the same line surfaces a conflict for each rebased step.
    let RewriteOutcome::Conflict { conflicts, .. } = rebase_ops::resolve_rewrite_conflicts(
        &git_pool,
        repo.path(),
        &[(
            "shared.txt".to_owned(),
            ConflictResolution::Custom("resolved\nb\n".into()),
        )],
    )
    .await_or_panic() else {
        panic!("expected a second conflict on the next rebase step");
    };
    assert_eq!(conflicts.len(), 1);
    let RewriteOutcome::Applied { .. } = rebase_ops::resolve_rewrite_conflicts(
        &git_pool,
        repo.path(),
        &[(
            "shared.txt".to_owned(),
            ConflictResolution::Custom("final\nb\n".into()),
        )],
    )
    .await_or_panic() else {
        panic!("expected rebase to continue after the second resolution");
    };
    assert_eq!(
        std::fs::read_to_string(repo.path().join("shared.txt")).expect("resolved"),
        "final\nb\n"
    );
    rebase_ops::undo_rewrite(&git_pool, repo.path(), None).await_or_panic();
    assert_eq!(repo.head().expect("head"), before_head);
}

#[test]
fn ordered_multi_commit_cherry_pick_conflicts_and_empty_policy() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("cherry").expect("init");
    repo.write_text("base.txt", "base\n").expect("write");
    repo.commit_all("base").expect("commit");
    repo.create_branch("target").expect("branch");
    repo.checkout("target").expect("checkout");
    repo.write_text("target.txt", "target\n").expect("write");
    repo.commit_all("target setup").expect("commit");
    repo.write_text("shared.txt", "target value\n")
        .expect("write");
    repo.commit_all("target shared").expect("commit");

    repo.checkout("main").expect("checkout main");
    repo.write_text("one.txt", "1\n").expect("write");
    repo.commit_all("pick one").expect("commit");
    repo.write_text("two.txt", "2\n").expect("write");
    repo.commit_all("pick two").expect("commit");
    let main_before = repo.head().expect("head");

    let git_pool = pool();
    let commits = rebase_ops::load_history(&git_pool, repo.path()).await_or_panic();
    let selected = vec![commits[1].oid.clone(), commits[0].oid.clone()];
    let preview = rebase_ops::plan_cherry_pick(
        &git_pool,
        repo.path(),
        &selected,
        "target",
        EmptyCommitPolicy::Drop,
    )
    .await_or_panic();
    assert_eq!(preview.subjects, vec!["pick one", "pick two"]);

    let outcome = rebase_ops::apply_cherry_pick(&git_pool, repo.path(), &preview).await_or_panic();
    assert!(
        matches!(outcome, rebase_ops::CherryPickOutcome::Applied { .. }),
        "two independent commits should cherry-pick cleanly: {outcome:?}"
    );
    assert_eq!(repo.branch().expect("branch"), "target");
    assert_eq!(subjects(&repo)[0], "pick two");
    assert_eq!(subjects(&repo)[1], "pick one");
    assert_eq!(
        std::fs::read_to_string(repo.path().join("one.txt")).expect("one"),
        "1\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("two.txt")).expect("two"),
        "2\n"
    );
    rebase_ops::undo_rewrite(&git_pool, repo.path(), None).await_or_panic();
    assert_eq!(repo.branch().expect("branch"), "main");
    assert_eq!(repo.head().expect("head"), main_before);

    // A cherry-pick with conflicting content goes through the resolver.
    repo.checkout("main").expect("main");
    repo.write_text("shared.txt", "main value\n")
        .expect("write");
    repo.commit_all("main shared").expect("commit");
    let conflicting = vec![repo.head().expect("conflict source oid")];
    repo.checkout("target").expect("target");
    let preview = rebase_ops::plan_cherry_pick(
        &git_pool,
        repo.path(),
        &conflicting,
        "target",
        EmptyCommitPolicy::Drop,
    )
    .await_or_panic();
    match rebase_ops::apply_cherry_pick(&git_pool, repo.path(), &preview).await_or_panic() {
        rebase_ops::CherryPickOutcome::Conflict { conflicts, .. } => {
            assert_eq!(conflicts[0].path, "shared.txt");
        }
        other => panic!("expected cherry-pick conflict, got {other:?}"),
    }
    let RewriteOutcome::Applied { .. } = rebase_ops::resolve_rewrite_conflicts(
        &git_pool,
        repo.path(),
        &[(
            "shared.txt".to_owned(),
            ConflictResolution::Custom("merged\n".into()),
        )],
    )
    .await_or_panic() else {
        panic!("expected cherry-pick to continue after resolution");
    };
    assert_eq!(
        std::fs::read_to_string(repo.path().join("shared.txt")).expect("merged"),
        "merged\n"
    );
}

#[test]
fn cherry_pick_handles_empty_commits_and_dirty_working_tree() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("cherry-empty").expect("init");
    repo.write_text("shared.txt", "same\n").expect("write");
    repo.commit_all("base").expect("commit");
    repo.create_branch("target").expect("branch");
    repo.checkout("target").expect("checkout");
    repo.write_text("shared.txt", "same\nupdated\n")
        .expect("write");
    repo.commit_all("target change").expect("commit");
    repo.checkout("main").expect("main");
    repo.write_text("shared.txt", "same\nupdated\n")
        .expect("write");
    repo.commit_all("duplicate change").expect("commit");
    let source = repo.head().expect("head");

    let git_pool = pool();
    let preview = rebase_ops::plan_cherry_pick(
        &git_pool,
        repo.path(),
        std::slice::from_ref(&source),
        "target",
        EmptyCommitPolicy::Drop,
    )
    .await_or_panic();
    let before = repo
        .git(["rev-parse", "target"])
        .expect("target head")
        .stdout_trimmed()
        .to_owned();
    match rebase_ops::apply_cherry_pick(&git_pool, repo.path(), &preview).await_or_panic() {
        rebase_ops::CherryPickOutcome::Applied { .. }
        | rebase_ops::CherryPickOutcome::Empty { .. } => {}
        other => panic!("empty commit should be handled gracefully: {other:?}"),
    }
    let after = repo
        .git(["rev-parse", "target"])
        .expect("target head")
        .stdout_trimmed()
        .to_owned();
    assert_eq!(before, after, "Drop policy should not add an empty commit");

    // Dirty tracked changes must refuse cherry-pick or rewrite without touching HEAD.
    repo.write_text("shared.txt", "unsaved\n").expect("dirty");
    match rebase_ops::apply_cherry_pick(&git_pool, repo.path(), &preview).await_or_panic_err() {
        HistoryRewriteError::DirtyWorkingTree => {}
        other => panic!("expected dirty-tree refusal, got {other:?}"),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(12))]

    #[test]
    fn reorder_and_squash_preserve_final_tree_content(
        lines in prop::collection::vec(-50..50_i32, 3..6),
        from in 0_usize..4,
        to in 0_usize..4,
    ) {
        let fixture = GitFixture::new().expect("fixture");
        let repo = generate_independent_history(&fixture, "pbt-history", &lines);
        let before_tree = head_tree(&repo);
        let git_pool = pool();
        let commits = rebase_ops::load_history(&git_pool, repo.path()).await_or_panic();
        prop_assert_eq!(commits.len(), lines.len());

        let from = from.min(commits.len() - 1);
        let to = to.min(commits.len() - 1);
        if from != to {
            let preview = rebase_ops::plan_reorder(&commits, from, to).expect("reorder preview");
            prop_assert_eq!(preview.todo.len(), commits.len());
            let outcome = rebase_ops::apply_rewrite(
                &git_pool, repo.path(), &preview, PublishedApproval::Refuse, None,
            ).await_or_panic();
            prop_assert!(matches!(outcome, RewriteOutcome::Applied { .. }), "{outcome:?}");
            prop_assert_eq!(head_tree(&repo), before_tree.clone());
        }

        // Re-load history after the reorder and squash one adjacent pair.
        let commits = rebase_ops::load_history(&git_pool, repo.path()).await_or_panic();
        let source = &commits[0].oid;
        let target = &commits[1].oid;
        let preview = rebase_ops::plan_squash(&commits, source, target).expect("squash preview");
        let outcome = rebase_ops::apply_rewrite(
            &git_pool, repo.path(), &preview, PublishedApproval::Refuse, None,
        ).await_or_panic();
        prop_assert!(matches!(outcome, RewriteOutcome::Applied { .. }), "{outcome:?}");
        prop_assert_eq!(head_tree(&repo), before_tree);
    }

    #[test]
    fn ordered_cherry_pick_preserves_all_selected_file_contents(
        values in prop::collection::vec(-20..20_i32, 2..5),
    ) {
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("pbt-cherry").expect("init");
        repo.write_text("target.txt", "target\n").expect("write");
        repo.commit_all("base").expect("commit");
        repo.create_branch("target").expect("branch");
        for (i, value) in values.iter().enumerate() {
            repo.write_text(format!("pick_{i}.txt"), &format!("value {value}\n"))
                .expect("write");
            repo.commit_all(&format!("pick {i}")).expect("commit");
        }
        let git_pool = pool();
        let commits = rebase_ops::load_history(&git_pool, repo.path()).await_or_panic();
        let ordered: Vec<String> = commits.iter().rev().map(|c| c.oid.clone()).collect();
        let preview = rebase_ops::plan_cherry_pick(
            &git_pool, repo.path(), &ordered, "target", EmptyCommitPolicy::Drop,
        ).await_or_panic();
        let outcome = rebase_ops::apply_cherry_pick(&git_pool, repo.path(), &preview).await_or_panic();
        prop_assert!(matches!(outcome, rebase_ops::CherryPickOutcome::Applied { .. }), "{outcome:?}");
        prop_assert_eq!(repo.branch().expect("branch"), "target");
        for (i, value) in values.iter().enumerate() {
            let content = std::fs::read_to_string(repo.path().join(format!("pick_{i}.txt")))
                .expect("cherry-picked file");
            prop_assert_eq!(content, format!("value {value}\n"));
        }
        prop_assert_eq!(
            std::fs::read_to_string(repo.path().join("target.txt")).expect("target file"),
            "target\n"
        );
    }
}

/// Small helper so E2E tests can drive async `hallmark-git` APIs without a tokio runtime.
trait AwaitOrPanic<T>: std::future::Future<Output = Result<T, HistoryRewriteError>> + Sized {
    fn await_or_panic(self) -> T {
        hallmark_git::process::block_on(self).expect("git operation")
    }

    fn await_or_panic_err(self) -> HistoryRewriteError {
        hallmark_git::process::block_on(self)
            .err()
            .expect("expected error")
    }
}

impl<T, F> AwaitOrPanic<T> for F where
    F: std::future::Future<Output = Result<T, HistoryRewriteError>>
{
}

#[test]
fn backend_facade_loads_history_for_registered_repo() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("facade").expect("init");
    repo.write_text("a.txt", "a\n").expect("write");
    repo.commit_all("first").expect("commit");

    let backend = Arc::new(GitBackend::with_pool(Arc::new(pool())));
    let opened = hallmark_git::process::block_on({
        use hallmark_core::VcsBackend as _;
        backend.open(repo.path())
    })
    .expect("open");
    let commits =
        hallmark_git::process::block_on(backend.history_commits(&opened.id)).expect("history");
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].subject, "first");
}

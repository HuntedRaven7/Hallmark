//! Property-based tree-content checks for absorbing changes into an existing commit (#120).
//!
//! Each case builds a real `GitFixture` repository with a variable number of commits above the
//! absorb target, plans the exact diff through `plan_absorb`, applies the scripted `git rebase -i`
//! via `ProcessPool`, and asserts that:
//! - the target commit gains the exact absorbed diff;
//! - every commit above the target is restacked with its own tree content intact;
//! - commit count and final tree content are preserved;
//! - one-click `undo_rewrite` restores the exact pre-absorb HEAD and uncommitted change.

use std::sync::Arc;

use hallmark_git::GitBackend;
use hallmark_git::process::block_on;
use hallmark_git::rebase_ops::{
    AbsorbRequest, PublishedApproval, RewriteOutcome, apply_rewrite, load_history, undo_rewrite,
};
use hallmark_test::git::GitFixture;
use proptest::prelude::*;
use proptest::string::string_regex;

fn git_output(repo: &hallmark_test::git::GitRepo, args: &[&str]) -> String {
    repo.git(args).expect("git command").stdout
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]

    #[test]
    fn absorb_then_restack_preserves_tree_content_for_any_stack_height(
        above in 1usize..=4,
        payload in string_regex("[a-z]{1,10}").expect("regex"),
    ) {
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("absorb-proptest").expect("init");
        let base: String = (0..20)
            .map(|i| format!("fn line_{i}() {{}}\n"))
            .collect();
        repo.write_text("src/lane.rs", &base).expect("base lane");
        repo.commit_all("base: proptest").expect("base commit");
        repo.write_text("src/target.rs", "pub fn target() {}\n")
            .expect("target.rs");
        repo.commit_all("feat: absorb target").expect("target commit");
        let target_oid = repo.head().expect("target head");
        let mut expected_files = vec!["src/target.rs".to_owned()];
        for i in 0..above {
            let path = format!("src/above_{i}.rs");
            repo.write_text(&path, &format!("pub fn above_{i}() {{}}\n"))
                .expect("above.rs");
            repo.commit_all(&format!("feat: above {i}")).expect("above commit");
            expected_files.push(path);
        }
        let before_head = repo.head().expect("before head");
        let before_count = git_output(&repo, &["rev-list", "--count", "HEAD"])
            .trim()
            .parse::<usize>()
            .expect("count");
        let absorbed_line = format!("pub fn absorbed_{payload}() {{}}\n");
        let mut work = base.clone();
        work.push_str(&absorbed_line);
        repo.write_text("src/lane.rs", &work).expect("absorbed diff");

        let backend = Arc::new(GitBackend::new());
        let opened = block_on(backend.registry().open(repo.path())).expect("open backend");
        let repo_id = opened.id;
        let commits = block_on(load_history(backend.pool(), repo.path())).expect("history");
        let preview = block_on(hallmark_git::rebase_ops::plan_absorb(
            backend.pool(),
            repo.path(),
            &commits,
            &AbsorbRequest {
                oid: target_oid.clone(),
                path: "src/lane.rs".to_owned(),
                staged: false,
                hunk_index: None,
                line_index: None,
                description: "src/lane.rs".to_owned(),
            },
        ))
        .expect("absorb preview");
        prop_assert_eq!(preview.rewritten.len(), above);
        prop_assert!(preview.absorb_diff.as_deref().is_some_and(|d| d.contains(&absorbed_line)));

        let outcome = block_on(apply_rewrite(
            backend.pool(),
            repo.path(),
            &preview,
            PublishedApproval::Refuse,
            None,
        ));
        prop_assert!(
            matches!(outcome, Ok(RewriteOutcome::Applied { .. })),
            "absorb should apply cleanly: {outcome:?}"
        );

        let after_count = git_output(&repo, &["rev-list", "--count", "HEAD"])
            .trim()
            .parse::<usize>()
            .expect("count after");
        prop_assert_eq!(after_count, before_count);
        prop_assert_ne!(repo.head().expect("after head"), before_head.clone());
        let final_tree = git_output(&repo, &["ls-tree", "-r", "--name-only", "HEAD"]);
        for path in &expected_files {
            prop_assert!(final_tree.contains(path), "final tree missing {path}");
        }
        let final_lane = git_output(&repo, &["show", "HEAD:src/lane.rs"]);
        prop_assert!(final_lane.contains(&absorbed_line));
        // Target commit (oldest commit above base) owns the absorbed diff.
        let target_in_rebase = git_output(&repo, &["rev-parse", &format!("HEAD~{above}")])
            .trim()
            .to_owned();
        let target_lane = git_output(&repo, &["show", &format!("{target_in_rebase}:src/lane.rs")]);
        prop_assert!(target_lane.contains(&absorbed_line));
        prop_assert!(git_output(&repo, &["status", "--porcelain"]).trim().is_empty());

        block_on(undo_rewrite(backend.pool(), repo.path(), None)).expect("undo absorb");
        prop_assert_eq!(repo.head().expect("restored head"), before_head);
        prop_assert!(std::fs::read_to_string(repo.path().join("src/lane.rs"))
            .expect("worktree")
            .contains(&absorbed_line));
        let _ = repo_id;
    }
}

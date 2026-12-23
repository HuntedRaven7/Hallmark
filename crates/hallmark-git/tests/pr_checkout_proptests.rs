//! Property-based tests for #44: PR checkout and cleanup never change the main working tree.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hallmark_git::{PrCheckoutManager, PrCheckoutSpec, ProcessPool, process::block_on};
use hallmark_test::git::{GitFixture, GitRepo};
use hallmark_test::strategy::{file_content, history_spec, text_content};
use proptest::prelude::*;

fn main_state(repo: &GitRepo) -> (String, String) {
    (
        repo.head().expect("main HEAD"),
        repo.git(["status", "--porcelain", "-uall"])
            .expect("main status")
            .stdout,
    )
}

fn update_pull_ref(fixture: &GitFixture, bare: &Path, number: u64, oid: &str) {
    let flag = format!("--git-dir={}", bare.display());
    fixture
        .git([
            flag.as_str(),
            "update-ref",
            &format!("refs/pull/{number}/head"),
            oid,
        ])
        .expect("update refs/pull/<n>/head");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    /// For arbitrary generated histories, PR numbers, dirty working trees and edit
    /// permissions, a checkout + cleanup cycle leaves main's HEAD and status untouched,
    /// and leaves exactly one registered worktree.
    #[test]
    fn checkout_and_cleanup_never_touch_main_tree(
        spec in history_spec(1),
        dirty_bytes in file_content(),
        tracked_edit in text_content(),
        number in 1_u64..1000,
        editable in any::<bool>(),
    ) {
        let fixture = GitFixture::new().expect("fixture");
        let bare = fixture.bare_remote("origin.git").expect("bare remote");
        let main = fixture.clone_remote(&bare, "main-work").expect("clone");
        main.write_text("README.md", "initial\n").expect("write README");
        let base = main.commit_all("initial commit").expect("initial commit");
        main.push("origin", "main").expect("push main");

        main.checkout_new("pr-source").expect("PR branch");
        spec.materialize(&main).expect("materialize generated history");
        main.write_text("pr-file.txt", "reviewed change\n").expect("PR file");
        let head = main.commit_all("generated PR commit").expect("PR commit");
        main.push("origin", "pr-source").expect("push PR branch");
        update_pull_ref(&fixture, &bare, number, &head);

        main.checkout("main").expect("back to main");
        main.write_file("dirty.bin", &dirty_bytes).expect("dirty untracked");
        main.append_file("README.md", &tracked_edit).expect("dirty tracked");
        let before = main_state(&main);

        let manager = PrCheckoutManager::new(Arc::new(ProcessPool::default()));
        let target: PathBuf = fixture.root().join(format!("review-pr-{number}"));
        let checkout = block_on(manager.checkout(
            main.path(),
            &PrCheckoutSpec::new(number, &target).editable(editable),
        ))
        .expect("checkout PR");

        prop_assert_eq!(checkout.head.0.as_str(), head.as_str());
        prop_assert_eq!(
            hallmark_git::paths::canonical(&checkout.main_root),
            hallmark_git::paths::canonical(main.path())
        );
        prop_assert_eq!(main.head().expect("main HEAD"), base);
        prop_assert_eq!(main_state(&main), before.clone(), "main changed during checkout");
        prop_assert_eq!(
            block_on(manager.worktrees(main.path())).expect("worktrees").len(),
            2
        );

        block_on(manager.cleanup(main.path(), &checkout)).expect("cleanup PR");

        prop_assert_eq!(main_state(&main), before, "main changed during cleanup");
        prop_assert_eq!(
            block_on(manager.worktrees(main.path())).expect("worktrees").len(),
            1
        );
    }

    /// Any generated worktree path overlapping or containing the main tree is rejected.
    #[test]
    fn path_safety_rejects_main_tree_overlaps(
        name in "[a-z]{1,12}",
        suffix in "[a-z0-9]{1,8}",
    ) {
        let main = Path::new("/work/opencode").join(&name);
        for unsafe_target in [
            main.clone(),
            main.join(&suffix),
            main.parent().unwrap().to_path_buf(),
            PathBuf::from("/work/opencode"),
            main.join("..").join(&name),
        ] {
            prop_assert!(
                hallmark_git::resolve_worktree_path(&main, &unsafe_target).is_err(),
                "accepted unsafe target {}", unsafe_target.display()
            );
        }
        let safe = main.parent().unwrap().join(format!("pr-{suffix}"));
        prop_assert!(hallmark_git::resolve_worktree_path(&main, &safe).is_ok());
    }
}

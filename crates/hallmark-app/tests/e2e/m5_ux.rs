//! M5 Standout UX and performance — worktrees and huge-diff virtualization.
//!
//! Exercises real `git worktree` creation and `VcsBackend::worktrees`, then loads a >2,000-line
//! diff in the headless Rune app and verifies `virtual_rows` keeps the mounted row count bounded
//! while scrolling advances the visible window.

use hallmark_core::VcsBackend;
use hallmark_git::{GitBackend, process::block_on};
use hallmark_test::git::GitFixture;
use hallmark_test::headless::{ElementTree, assert_png_diff};

use crate::common::{assert_snapshot, capture, capture_script, repo_app, skip_planned, tree_text};

fn mounted_diff_rows(tree: &ElementTree) -> Vec<usize> {
    let mut rows: Vec<usize> = tree
        .keys()
        .into_iter()
        .filter_map(|key| key.strip_prefix("diff-line-"))
        .filter_map(|index| index.parse().ok())
        .collect();
    rows.sort_unstable();
    rows.dedup();
    rows
}

#[test]
fn m5_worktrees_huge_diff() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("worktrees").expect("init");
    let mut base = String::new();
    for i in 0..2_200 {
        base.push_str(&format!(
            "generated line {i} with padding for a large diff fixture\n"
        ));
    }
    repo.write_text("src/huge.rs", &base).expect("write base");
    repo.commit_all("base: huge file").expect("commit");

    // Real git worktrees, surfaced through the shared VcsBackend::worktrees API.
    let worktree = fixture.root().join("worktrees-pr");
    repo.git([
        "worktree",
        "add",
        "-q",
        "-b",
        "pr-review",
        worktree.to_str().expect("utf8 worktree path"),
    ])
    .expect("worktree add");
    let backend = GitBackend::new();
    let repo_id = block_on(backend.open(repo.path())).expect("open repo").id;
    let worktrees = block_on(backend.worktrees(&repo_id)).expect("list worktrees");
    assert_eq!(worktrees.len(), 2, "expected main worktree + pr worktree");

    let dashboard = capture(
        &repo_app(repo.path(), Some("changes")),
        "m5-ux",
        "worktree-main",
    );
    assert_snapshot(&dashboard, "m5-ux", "worktree-main");
    dashboard
        .tree()
        .expect("tree")
        .assert_text_contains("diff-title", "Hallmark — worktrees")
        .expect("main worktree title");
    let pr_view = capture(
        &repo_app(&worktree, Some("changes")),
        "m5-ux",
        "worktree-pr",
    );
    assert_snapshot(&pr_view, "m5-ux", "worktree-pr");
    assert_png_diff(&dashboard.snap_path, &pr_view.snap_path)
        .expect("worktree branch state renders differently");
    skip_planned(
        "M5 worktree dashboard UI (#62)",
        "real git worktrees and VcsBackend::worktrees are exercised; dashboard view is not registered",
    );

    // Huge diff: >2,000 lines triggers the explicit large-file notice in Changes view.
    let mut edited = base.clone();
    for i in (0..2_200).step_by(2) {
        edited = edited.replace(
            &format!("generated line {i} with padding for a large diff fixture\n"),
            &format!("generated line {i} edited with padding for a large diff fixture\n"),
        );
    }
    repo.write_text("src/huge.rs", &edited)
        .expect("edit huge file");

    let builder = repo_app(repo.path(), Some("changes"));
    let collapsed = capture(&builder, "m5-ux", "huge-collapsed");
    assert_snapshot(&collapsed, "m5-ux", "huge-collapsed");
    let collapsed_tree = collapsed.tree().expect("collapsed tree");
    collapsed_tree
        .assert_text_contains("changes-notice-text", "Large file")
        .expect("large-file notice");
    assert!(
        tree_text(&collapsed).contains("large"),
        "large badge missing"
    );
    assert!(
        mounted_diff_rows(collapsed_tree).len() <= 2,
        "collapsed huge file should only show its header row"
    );

    // alt+o opts into loading the full virtualized diff.
    let loaded = capture_script(
        &builder,
        "m5-ux",
        "huge-loaded",
        "m5_load_large.json",
        36,
        6,
    );
    assert_snapshot(&loaded, "m5-ux", "huge-loaded");
    let loaded_tree = loaded.tree().expect("loaded tree");
    loaded_tree
        .assert_no_warnings()
        .expect("no layout warnings");
    let initial_rows = mounted_diff_rows(loaded_tree);
    assert!(!initial_rows.is_empty(), "no virtual rows mounted");
    assert_eq!(initial_rows[0], 0);
    assert!(
        initial_rows.len() < 300,
        "virtual_rows should mount a bounded window, got {}",
        initial_rows.len()
    );

    // Wheel scrolling advances the mounted window while staying virtualized.
    let scrolled = capture_script(
        &builder,
        "m5-ux",
        "huge-scrolled",
        "m5_scroll_large.json",
        36,
        6,
    );
    assert_snapshot(&scrolled, "m5-ux", "huge-scrolled");
    let scrolled_rows = mounted_diff_rows(scrolled.tree().expect("scrolled tree"));
    assert!(
        scrolled_rows[0] > initial_rows[0],
        "wheel did not advance virtual rows: {} -> {}",
        initial_rows[0],
        scrolled_rows[0]
    );
    assert!(
        scrolled_rows.len() < 300,
        "still virtualized after scroll: {}",
        scrolled_rows.len()
    );
    assert_png_diff(&loaded.snap_path, &scrolled.snap_path)
        .expect("scrolling the huge diff changes the PNG");
}

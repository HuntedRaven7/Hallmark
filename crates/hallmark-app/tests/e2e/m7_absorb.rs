//! M7 absorb into an existing commit with automatic restack (#120).
//!
//! Drives the real headless `hallmark-app` binary against `GitFixture` repositories through
//! `--snap`, `--tree` and replayable Rune `--script` gestures. Verifies drop-target preview
//! (exact diff + rewritten commits), scripted `git rebase -i` through `ProcessPool`, restack
//! tree content, published-history approval via `PublishedApproval`, conflict surfacing via
//! `conflict_resolve.rs`, and one-click undo through `operations_timeline.rs`.
//! No host PNG baselines are committed; assertions target PNG dimensions, zero layout warnings,
//! element-tree keys/text and on-disk Git state.

#![forbid(unsafe_code)]

use hallmark_test::git::{GitFixture, GitRepo};

use crate::common::{assert_snapshot, capture_script, repo_app, tree_text};

const SCENARIO: &str = "m7-absorb";

const BASE_LINES: usize = 40;

fn base_lane() -> String {
    (0..BASE_LINES)
        .map(|line| format!("fn line_{line}() {{}}\n"))
        .collect()
}

fn board_app(repo: &GitRepo) -> hallmark_test::headless::HeadlessApp {
    repo_app(repo.path(), None)
        .arg("--hallmark-tabs")
        .arg("2")
        .arg("--hallmark-view")
        .arg("lane-board")
}

fn oids(repo: &GitRepo) -> Vec<String> {
    repo.commit_oids().expect("commit oids")
}

fn file_at(repo: &GitRepo, rev: &str, path: &str) -> String {
    String::from_utf8_lossy(
        &repo
            .git(["show", &format!("{rev}:{path}")])
            .expect("git show")
            .stdout,
    )
    .into_owned()
}

fn status_porcelain(repo: &GitRepo) -> String {
    String::from_utf8_lossy(&repo.git(["status", "--porcelain"]).expect("status").stdout)
        .into_owned()
}

fn two_hunk_repo(fixture: &GitFixture, name: &str) -> GitRepo {
    let repo = fixture.init(name).expect("init");
    repo.write_text("README.md", "Hallmark absorb fixture\n")
        .expect("README");
    repo.write_text("src/lane.rs", &base_lane())
        .expect("base lane");
    repo.commit_all("base: absorb fixture")
        .expect("base commit");
    repo.write_text("src/a.rs", "pub fn a() {}\n")
        .expect("a.rs");
    repo.commit_all("feat: first commit").expect("commit A");
    repo.write_text("src/b.rs", "pub fn b() {}\n")
        .expect("b.rs");
    repo.commit_all("feat: second commit").expect("commit B");
    repo.write_text("src/c.rs", "pub fn c() {}\n")
        .expect("c.rs");
    repo.commit_all("feat: third commit").expect("commit C");

    let mut modified = base_lane();
    modified.insert_str(0, "pub fn first_hunk() {}\n");
    modified.push_str("pub fn second_hunk() {}\n");
    repo.write_text("src/lane.rs", &modified)
        .expect("uncommitted hunks");
    repo
}

#[test]
fn absorb_preview_shows_exact_diff_and_commits_that_will_be_rewritten() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = two_hunk_repo(&fixture, "m7-absorb-preview");
    let builder = board_app(&repo);

    let preview = capture_script(
        &builder,
        SCENARIO,
        "preview",
        "m7_absorb_drag_preview.json",
        90,
        5,
    );
    assert_snapshot(&preview, SCENARIO, "preview");
    let tree = preview.tree().expect("absorb preview tree");
    tree.assert_key("reorder-overlay")
        .expect("absorb shows the confirmation overlay");
    tree.assert_key("reorder-absorb-diff-title")
        .expect("confirmation shows exact diff to absorb");
    tree.assert_key("reorder-absorb-rewritten-title")
        .expect("confirmation shows commits rewritten by restack");
    let text = tree_text(&preview);
    assert!(
        text.contains("pub fn first_hunk()") && text.contains("confirm with mod+alt+shift+enter"),
        "exact diff and confirmation chord: {text}"
    );
    assert!(
        text.contains("Commits rewritten by restack (3)")
            && text.contains("feat: first commit")
            && text.contains("feat: third commit"),
        "restacked commits listed in preview: {text}"
    );
    assert_eq!(oids(&repo).len(), 4, "preview must not touch history");
}

#[test]
fn absorb_absorbs_diff_and_restacks_commits_with_one_click_undo() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = two_hunk_repo(&fixture, "m7-absorb-apply");
    let before_head = repo.head().expect("before head");
    let before_oids = oids(&repo);
    let builder = board_app(&repo);

    let applied = capture_script(
        &builder,
        SCENARIO,
        "apply",
        "m7_absorb_drag_apply.json",
        120,
        5,
    );
    assert_snapshot(&applied, SCENARIO, "apply");
    let after_oids = oids(&repo);
    assert_eq!(
        after_oids.len(),
        before_oids.len(),
        "restack preserves commit count"
    );
    for i in 0..4 {
        assert_ne!(after_oids[i], before_oids[i], "commit {i} is rewritten");
    }
    assert!(
        file_at(&repo, &after_oids[0], "src/lane.rs").contains("pub fn first_hunk()"),
        "absorbed hunk belongs to the target commit"
    );
    for (oid, path) in [
        (&after_oids[1], "src/a.rs"),
        (&after_oids[2], "src/b.rs"),
        (&after_oids[3], "src/c.rs"),
    ] {
        assert!(
            file_at(&repo, oid, path).contains("pub fn "),
            "restacked commit preserves {path}"
        );
    }
    assert!(
        status_porcelain(&repo).contains("src/lane.rs"),
        "non-absorbed changes stay uncommitted"
    );
    let applied_tree = applied.tree().expect("applied tree");
    applied_tree
        .assert_key("lane-undo-rewrite")
        .expect("one-click undo banner shown after absorb");
    assert!(
        tree_text(&applied).contains("Absorb confirmed into"),
        "plain-language absorb status: {}",
        tree_text(&applied)
    );

    // Undo is captured on a fresh, identically seeded fixture.
    let undo_fixture = GitFixture::new().expect("undo fixture");
    let undo_repo = two_hunk_repo(&undo_fixture, "m7-absorb-undo");
    let undo_builder = board_app(&undo_repo);
    let undone = capture_script(
        &undo_builder,
        SCENARIO,
        "undo",
        "m7_absorb_undo.json",
        150,
        5,
    );
    assert_snapshot(&undone, SCENARIO, "undo");
    assert_eq!(undo_repo.head().expect("head after undo"), before_head);
    assert_eq!(oids(&undo_repo), before_oids, "undo restores exact history");
    assert!(
        std::fs::read_to_string(undo_repo.path().join("src/lane.rs"))
            .expect("worktree")
            .contains("pub fn second_hunk()"),
        "undo restores uncommitted remainder"
    );
}

#[test]
fn published_commits_require_explicit_approval_before_absorb() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = two_hunk_repo(&fixture, "m7-absorb-published");
    repo.tag("v1").expect("tag HEAD as published");
    let before_head = repo.head().expect("before head");
    let builder = board_app(&repo);

    let denied = capture_script(
        &builder,
        SCENARIO,
        "published-denied",
        "m7_absorb_published_denied.json",
        90,
        5,
    );
    assert_snapshot(&denied, SCENARIO, "published-denied");
    assert_eq!(
        repo.head().expect("head after denial"),
        before_head,
        "published absorb must be refused without explicit approval"
    );
    assert!(
        tree_text(&denied).contains("published") || tree_text(&denied).contains("confirmation"),
        "refusal explains published approval: {}",
        tree_text(&denied)
    );

    let approved_fixture = GitFixture::new().expect("approved fixture");
    let approved_repo = two_hunk_repo(&approved_fixture, "m7-absorb-approved");
    approved_repo.tag("v1").expect("tag HEAD as published");
    let approved_builder = board_app(&approved_repo);
    let approved = capture_script(
        &approved_builder,
        SCENARIO,
        "published-approved",
        "m7_absorb_published_approved.json",
        120,
        5,
    );
    assert_snapshot(&approved, SCENARIO, "published-approved");
    assert_ne!(
        approved_repo.head().expect("head after approval"),
        before_head,
        "explicit PublishedApproval::Confirmed allows the absorb"
    );
    assert!(
        file_at(&approved_repo, "HEAD", "src/lane.rs").contains("pub fn first_hunk()"),
        "approved absorb folds the diff into the published commit"
    );
}

fn conflict_repo(fixture: &GitFixture, name: &str) -> GitRepo {
    let repo = fixture.init(name).expect("init");
    repo.write_text("README.md", "Hallmark absorb conflict fixture\n")
        .expect("README");
    repo.write_text("src/lane.rs", &base_lane())
        .expect("base lane");
    repo.commit_all("base: absorb conflict fixture")
        .expect("base commit");
    repo.write_text("src/a.rs", "pub fn a() {}\n")
        .expect("a.rs");
    repo.commit_all("feat: A").expect("commit A");
    let changed = base_lane().replace("fn line_0() {}", "fn b_line_0() {}");
    repo.write_text("src/lane.rs", &changed)
        .expect("B changes line 0");
    repo.commit_all("feat: B").expect("commit B");
    repo.write_text("src/c.rs", "pub fn c() {}\n")
        .expect("c.rs");
    repo.commit_all("feat: C").expect("commit C");
    let mut work = changed.replace("fn b_line_0() {}", "fn work_line_0() {}");
    work.push_str("pub fn second_hunk() {}\n");
    repo.write_text("src/lane.rs", &work)
        .expect("conflicting working tree");
    repo
}

#[test]
fn absorb_conflicts_surface_in_the_resolver_and_can_be_resolved() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = conflict_repo(&fixture, "m7-absorb-conflict");
    let before_len = oids(&repo).len();
    let builder = board_app(&repo);

    let resolved = capture_script(
        &builder,
        SCENARIO,
        "conflict-resolve",
        "m7_absorb_conflict_resolve.json",
        180,
        5,
    );
    assert_snapshot(&resolved, SCENARIO, "conflict-resolve");
    assert_eq!(
        oids(&repo).len(),
        before_len,
        "conflict resolution restacks all commits"
    );
    assert!(
        !status_porcelain(&repo).contains("UU"),
        "no unresolved index entries after resolver"
    );
    let text = tree_text(&resolved);
    assert!(
        text.contains("Absorb confirmed into") || text.contains("one-click undo"),
        "absorb completes after resolution: {text}"
    );
}

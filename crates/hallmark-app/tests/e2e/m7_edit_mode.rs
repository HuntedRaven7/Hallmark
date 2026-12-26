//! M7 edit mode (#123): isolate one commit, show edits in Unassigned, save & exit with
//! dependent rebase and plain-language undo, or cancel with exact working-tree restoration.
//!
//! Drives headless Rune `--snap` / `--tree` and scripted taps/chords against real Git fixtures.
//! Assertions target PNG dimensions, zero layout warnings, element-tree keys/text and on-disk
//! Git state — never host-specific PNG baselines.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use hallmark_test::git::{GitFixture, GitRepo};

use crate::common::{assert_snapshot, capture, capture_script, repo_app};

const SCENARIO: &str = "m7-edit-mode";

fn edit_fixture(fixture: &GitFixture, name: &str) -> GitRepo {
    let repo = fixture.init(name).expect("init");
    repo.write_text("README.md", "Hallmark edit mode fixture\n")
        .expect("write README");
    repo.write_text("src/target.rs", "pub fn target() {}\n")
        .expect("write target");
    repo.commit_all("base: fixture").expect("base commit");
    repo.write_text("src/target.rs", "pub fn target() { original }\n")
        .expect("edit target");
    repo.commit_all("feat: target commit")
        .expect("target commit");
    repo.write_text("src/dependent.rs", "pub fn dependent() {}\n")
        .expect("write dependent");
    repo.commit_all("feat: dependent commit")
        .expect("dependent commit");
    repo
}

fn prior_work(repo: &GitRepo, tracked: bool, staged: bool) {
    if tracked {
        repo.write_text("README.md", "Hallmark edit mode fixture\nprior staged\n")
            .expect("write prior README");
        if staged {
            repo.stage("README.md").expect("stage README");
        }
    }
    repo.write_text("notes/prior.txt", "prior untracked\n")
        .expect("write prior untracked");
}

fn edit_mode_work(repo: &GitRepo) {
    repo.write_text(
        "src/target.rs",
        "pub fn target() { amended in edit mode }\n",
    )
    .expect("write edit-mode target change");
    repo.write_text("src/isolated.txt", "created in edit mode\n")
        .expect("write isolated file");
}

fn builder(repo: &GitRepo) -> hallmark_test::headless::HeadlessApp {
    repo_app(repo.path(), None)
        .arg("--hallmark-tabs")
        .arg("2")
        .arg("--hallmark-view")
        .arg("lane-board")
}

/// Exact bytes of every non-`.git` file in the working tree.
fn working_tree_files(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(dir).expect("read_dir") {
            let entry = entry.expect("entry");
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == ".git" {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out);
            } else {
                let rel = path.strip_prefix(base).expect("relative").to_string_lossy();
                out.insert(rel.replace('\\', "/"), fs::read(&path).expect("read file"));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn fingerprint(repo: &GitRepo) -> (BTreeMap<String, Vec<u8>>, String, String) {
    (
        working_tree_files(repo.path()),
        repo.git(["ls-files", "-s"]).expect("ls-files").stdout,
        repo.git(["status", "--porcelain"]).expect("status").stdout,
    )
}

fn subjects(repo: &GitRepo) -> Vec<String> {
    repo.git(["log", "--format=%s"])
        .expect("log")
        .stdout
        .lines()
        .map(str::to_owned)
        .collect()
}

fn target_short(repo: &GitRepo) -> String {
    let oids = repo.commit_oids().expect("commit_oids");
    oids[1][..7].to_owned()
}

fn session_file(repo: &GitRepo) -> std::path::PathBuf {
    repo.git_dir()
        .expect("git_dir")
        .join("hallmark-edit-mode")
        .join("session.json")
}

#[test]
fn m7_edit_mode_banner_unassigned_save_and_undo() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = edit_fixture(&fixture, "m7-edit-save");
    prior_work(&repo, false, false);
    let before = fingerprint(&repo);
    let before_head = repo.head().expect("head");
    let before_subjects = subjects(&repo);
    let short = target_short(&repo);
    let target_oid = repo.commit_oids().expect("oids")[1].clone();
    let app = builder(&repo);

    let entered = capture_script(&app, SCENARIO, "entered", "m7_edit_mode_enter.json", 60, 5);
    assert_snapshot(&entered, SCENARIO, "entered");
    let entered_tree = entered.tree().expect("enter tree");
    for key in ["edit-mode-banner", "edit-mode-save", "edit-mode-cancel"] {
        entered_tree
            .assert_key(key)
            .expect("prominent edit mode banner");
    }
    assert!(
        entered_tree
            .assert_any_text(&format!("Edit mode: {short} feat: target commit"))
            .is_ok(),
        "banner names the isolated commit: {}",
        crate::common::tree_text(&entered)
    );
    assert_eq!(repo.head().expect("head in edit mode"), target_oid);
    assert!(session_file(&repo).is_file(), "edit-mode session persisted");
    assert!(
        repo.git(["status", "--porcelain"])
            .expect("status")
            .stdout
            .trim()
            .is_empty(),
        "other work must be stashed before isolating the commit"
    );

    edit_mode_work(&repo);
    let editing = capture(&app, SCENARIO, "editing");
    assert_snapshot(&editing, SCENARIO, "editing");
    let editing_tree = editing.tree().expect("editing tree");
    editing_tree
        .assert_key("lane-board-unassigned-title")
        .expect("Unassigned column present");
    editing_tree
        .assert_key("assignment-row-0")
        .expect("unassigned file row");
    assert!(
        editing_tree.assert_any_text("src/isolated.txt").is_ok()
            && editing_tree.assert_any_text("src/target.rs").is_ok(),
        "edit-mode changes shown in Unassigned: {}",
        crate::common::tree_text(&editing)
    );
    editing_tree
        .assert_key("edit-mode-banner")
        .expect("banner remains visible while editing");

    let saved = capture_script(&app, SCENARIO, "saved", "m7_edit_mode_save.json", 60, 5);
    assert_snapshot(&saved, SCENARIO, "saved");
    let saved_tree = saved.tree().expect("saved tree");
    assert!(
        saved_tree.by_key("edit-mode-banner").is_none(),
        "banner disappears after Save & exit"
    );
    saved_tree
        .assert_key("lane-undo-rewrite")
        .expect("plain-language one-click undo button");
    assert!(
        saved_tree
            .assert_any_text("Saved and exited edit mode")
            .is_ok(),
        "save status: {}",
        crate::common::tree_text(&saved)
    );
    assert!(!session_file(&repo).exists(), "session cleaned up on save");
    assert_eq!(
        subjects(&repo),
        before_subjects,
        "dependent commits preserved"
    );
    assert_eq!(
        repo.git(["show", "HEAD~1:src/isolated.txt"])
            .expect("show isolated")
            .stdout,
        "created in edit mode\n",
        "amended target commit contains edit-mode changes"
    );
    assert!(
        repo.git(["show", "HEAD:src/dependent.rs"]).is_ok(),
        "dependent commit replayed onto amended target"
    );
    // Prior uncommitted work is restored byte-exact; edit-mode work is now committed
    // in the amended target and replayed dependents.
    let after = fingerprint(&repo);
    assert_eq!(
        after.0.get("notes/prior.txt"),
        before.0.get("notes/prior.txt"),
        "prior untracked work restored byte-exact"
    );
    assert_eq!(
        after.0.get("README.md"),
        before.0.get("README.md"),
        "prior tracked file restored byte-exact"
    );
    assert_eq!(after.2, before.2, "only prior untracked work remains dirty");
    assert!(repo.git(["diff", "--cached", "--quiet"]).is_ok());
    assert!(repo.git(["diff", "--quiet"]).is_ok());

    // One-click plain-language undo restores the exact pre-edit HEAD.
    let undone = capture_script(&app, SCENARIO, "undo", "m7_edit_mode_undo.json", 60, 5);
    assert_snapshot(&undone, SCENARIO, "undo");
    assert_eq!(repo.head().expect("head after undo"), before_head);
    assert_eq!(subjects(&repo), before_subjects);
    assert_eq!(fingerprint(&repo), before);
}

#[test]
fn m7_edit_mode_cancel_restores_exact_prior_work_tree() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = edit_fixture(&fixture, "m7-edit-cancel");
    prior_work(&repo, true, true);
    let before = fingerprint(&repo);
    let before_head = repo.head().expect("head");
    let before_subjects = subjects(&repo);
    let stashes_before = repo
        .git(["stash", "list"])
        .expect("stash list")
        .stdout
        .lines()
        .count();
    let app = builder(&repo);

    let entered = capture_script(
        &app,
        SCENARIO,
        "cancel-enter",
        "m7_edit_mode_enter.json",
        60,
        5,
    );
    assert_snapshot(&entered, SCENARIO, "cancel-enter");
    edit_mode_work(&repo);

    let cancelled = capture_script(
        &app,
        SCENARIO,
        "cancelled",
        "m7_edit_mode_cancel.json",
        60,
        5,
    );
    assert_snapshot(&cancelled, SCENARIO, "cancelled");
    let tree = cancelled.tree().expect("cancelled tree");
    assert!(
        tree.by_key("edit-mode-banner").is_none(),
        "banner disappears after Cancel"
    );
    assert!(
        tree.assert_any_text("Cancelled edit mode").is_ok(),
        "cancel status: {}",
        crate::common::tree_text(&cancelled)
    );
    assert!(!session_file(&repo).exists());
    assert_eq!(
        fingerprint(&repo),
        before,
        "exact prior working tree restored"
    );
    assert_eq!(repo.head().expect("head"), before_head);
    assert_eq!(subjects(&repo), before_subjects);
    let stashes_after = repo
        .git(["stash", "list"])
        .expect("stash list")
        .stdout
        .lines()
        .count();
    assert!(
        stashes_after > stashes_before,
        "edit-mode work must stay recoverable in a stash"
    );
}

#[test]
fn m7_edit_mode_surfaces_conflicts_and_resolver_finishes() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("m7-edit-conflict").expect("init");
    repo.write_text("shared.txt", "line one\nline two\n")
        .expect("write shared");
    repo.commit_all("base: shared file").expect("base commit");
    repo.write_text("shared.txt", "line one\nbase edit\n")
        .expect("write target change");
    repo.commit_all("feat: target commit")
        .expect("target commit");
    repo.write_text("shared.txt", "line one\ndependent edit\n")
        .expect("write dependent change");
    repo.commit_all("feat: dependent commit")
        .expect("dependent commit");
    let before_subjects = subjects(&repo);
    let app = builder(&repo);

    let entered = capture_script(
        &app,
        SCENARIO,
        "conflict-enter",
        "m7_edit_mode_enter.json",
        60,
        5,
    );
    assert_snapshot(&entered, SCENARIO, "conflict-enter");
    repo.write_text("shared.txt", "line one\nconflicting edit\n")
        .expect("write conflicting edit");

    let conflicted = capture_script(&app, SCENARIO, "conflict", "m7_edit_mode_save.json", 60, 5);
    assert_snapshot(&conflicted, SCENARIO, "conflict");
    let conflict_tree = conflicted.tree().expect("conflict tree");
    for key in [
        "reorder-overlay",
        "reorder-conflicts-title",
        "reorder-conflict-0",
        "reorder-conflict-theirs-0",
        "edit-mode-banner",
    ] {
        conflict_tree.assert_key(key).expect("conflict surfaced");
    }
    assert!(
        conflict_tree.assert_any_text("shared.txt").is_ok(),
        "conflicting path shown"
    );

    let resolved = capture_script(
        &app,
        SCENARIO,
        "resolved",
        "m7_edit_mode_resolve.json",
        60,
        5,
    );
    assert_snapshot(&resolved, SCENARIO, "resolved");
    assert!(
        resolved
            .tree()
            .expect("resolved tree")
            .by_key("edit-mode-banner")
            .is_none(),
        "banner clears after resolution"
    );
    assert!(!session_file(&repo).exists());
    assert_eq!(subjects(&repo), before_subjects);
    assert_eq!(
        repo.git(["show", "HEAD:shared.txt"])
            .expect("show shared")
            .stdout,
        "line one\ndependent edit\n"
    );
}

#[test]
fn m7_edit_mode_commit_card_button_enters_isolation() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = edit_fixture(&fixture, "m7-edit-button");
    let app = builder(&repo);

    let initial = capture(&app, SCENARIO, "button-initial");
    assert_snapshot(&initial, SCENARIO, "button-initial");
    initial
        .tree()
        .expect("initial tree")
        .assert_key("lane-toggle-files-0")
        .expect("commit file toggle");

    let entered = capture_script(
        &app,
        SCENARIO,
        "button-entered",
        "m7_edit_mode_button.json",
        60,
        5,
    );
    assert_snapshot(&entered, SCENARIO, "button-entered");
    let tree = entered.tree().expect("button tree");
    tree.assert_key("commit-action-0-0-edit-mode")
        .expect("Edit commit button on expanded commit card");
    tree.assert_key("edit-mode-banner")
        .expect("Edit commit button enters edit mode");
    assert!(session_file(&repo).is_file());
}

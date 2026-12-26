//! Edit mode (#123) backend invariants with real fixture repositories.
//!
//! Property-based checks cover enter/edit/cancel and enter/edit/save invariants: exact prior
//! working tree restoration, preserved dependent commits, recoverable stash backups and
//! plain-language undo records. E2E checks cover conflict surfacing and resolver completion.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use hallmark_core::{ConflictResolution, VcsBackend};
use hallmark_git::edit_mode::{
    EditModeOutcome, active_session, cancel_edit_mode, resolve_edit_mode_conflicts, save_edit_mode,
};
use hallmark_git::process::block_on;
use hallmark_git::rebase_ops::{PublishedApproval, undo_records};
use hallmark_git::{GitBackend, StashAction, status_at};
use hallmark_test::git::{GitFixture, GitRepo};
use proptest::prelude::*;

fn backend(repo: &GitRepo) -> (GitBackend, hallmark_core::RepoId) {
    let backend = GitBackend::new();
    let opened = block_on(backend.open(repo.path())).expect("open repo");
    (backend, opened.id)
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
    let status = status_at(repo.path()).expect("status");
    let porcelain = status
        .entries
        .iter()
        .map(|e| format!("{} {:?} {:?}", e.path, e.staged, e.unstaged))
        .collect::<Vec<_>>()
        .join("|");
    (
        working_tree_files(repo.path()),
        repo.git(["ls-files", "-s"]).expect("ls-files").stdout,
        porcelain,
    )
}

fn log_subjects(repo: &GitRepo) -> Vec<String> {
    repo.git(["log", "--format=%s"])
        .expect("log")
        .stdout
        .lines()
        .map(str::to_owned)
        .collect()
}

fn commit_file(repo: &GitRepo, path: &str) -> String {
    repo.git(["show", &format!("HEAD:{path}")])
        .expect("show")
        .stdout
}

fn seeded_repo(name: &str, dependent_count: usize) -> GitRepo {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init(name).expect("init");
    repo.write_text("README.md", "Hallmark edit mode fixture\n")
        .expect("write README");
    repo.write_text("src/base.rs", "pub fn base() {}\n")
        .expect("write base");
    repo.commit_all("base: fixture").expect("base commit");
    for i in 0..dependent_count {
        repo.write_text(
            format!("src/step_{i}.rs"),
            &format!("pub fn step_{i}() {{}}\n"),
        )
        .expect("write step");
        repo.commit_all(&format!("feat: dependent {i}"))
            .expect("dependent commit");
    }
    repo
}

fn apply_prior_dirty_work(repo: &GitRepo, seed: u32, staged: bool) {
    repo.write_text(
        "README.md",
        &format!("Hallmark edit mode fixture\nprior-{seed}\n"),
    )
    .expect("write dirty README");
    repo.write_text("notes/prior.txt", &format!("prior notes {seed}\n"))
        .expect("write untracked notes");
    if staged {
        repo.stage("README.md").expect("stage README");
    }
}

fn apply_edit_mode_work(repo: &GitRepo, seed: u32) {
    repo.write_text("src/base.rs", &format!("pub fn base() {{ edit_{seed} }}\n"))
        .expect("write edit-mode change");
    repo.write_text("src/isolated.txt", &format!("isolated {seed}\n"))
        .expect("write isolated file");
}

fn enter_for_target(repo: &GitRepo, target_short: &str) -> hallmark_git::EditModeSession {
    let (backend, repo_id) = backend(repo);
    let git_dir = repo.git_dir().expect("git_dir");
    match block_on(backend.enter_edit_mode(&repo_id, target_short, PublishedApproval::Refuse))
        .expect("enter edit mode")
    {
        EditModeOutcome::Entered { session, action } => {
            assert!(active_session(&git_dir).is_some(), "session persisted");
            assert!(
                session.target_oid.starts_with(target_short)
                    || target_short.starts_with(&session.target_short_id),
                "session target {} should resolve to {target_short}",
                session.target_oid
            );
            if action != StashAction::None {
                assert!(
                    matches!(
                        action,
                        StashAction::Stashed(_) | StashAction::StashedAndRestored { .. }
                    ),
                    "prior work must be stashed safely: {action:?}"
                );
            }
            session
        }
        other => panic!("expected Entered, got {other:?}"),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]

    /// Enter -> edit -> cancel restores the exact prior working tree and index; edit-mode
    /// work is preserved in a recoverable stash rather than discarded.
    #[test]
    fn enter_edit_cancel_restores_exact_prior_state(
        seed in 1_u32..10_000,
        dependent_count in 0_usize..3,
        staged in any::<bool>(),
    ) {
        let name = format!("edit-cancel-{seed}-{dependent_count}-{staged}");
        let repo = seeded_repo(&name, dependent_count);
        apply_prior_dirty_work(&repo, seed, staged);
        let before = fingerprint(&repo);
        let before_head = repo.head().expect("head");
        let before_log = log_subjects(&repo);
        let stashes_before = repo.git(["stash", "list"]).expect("stash list").stdout.len();

        let target_index = (seed as usize) % (dependent_count + 1);
        let target_short = repo
            .git(["rev-list", "--max-count=1", &format!("HEAD~{target_index}")])
            .expect("rev-list")
            .stdout
            .trim()
            .to_owned();
        let session = enter_for_target(&repo, &target_short);
        assert_eq!(session.dependent_oids.len(), target_index);
        let (status_backend, status_repo) = backend(&repo);
        let isolated = block_on(status_backend.status(&status_repo)).expect("status");
        assert!(isolated.entries.is_empty(), "target commit checked out alone");
        apply_edit_mode_work(&repo, seed);

        let (backend, _repo_id) = backend(&repo);
        match block_on(cancel_edit_mode(backend.pool(), repo.path(), &repo.git_dir().expect("git_dir")))
            .expect("cancel edit mode")
        {
            EditModeOutcome::Cancelled { action, .. } => {
                assert!(
                    matches!(action, StashAction::StashedAndRestored { .. } | StashAction::Restored(_)),
                    "prior work must be restored: {action:?}"
                );
            }
            other => panic!("expected Cancelled, got {other:?}"),
        }
        prop_assert_eq!(fingerprint(&repo), before);
        prop_assert_eq!(repo.head().expect("head"), before_head);
        prop_assert_eq!(log_subjects(&repo), before_log);
        prop_assert!(active_session(&repo.git_dir().expect("git_dir")).is_none());
        let stashes_after = repo.git(["stash", "list"]).expect("stash list").stdout.len();
        prop_assert!(stashes_after > stashes_before, "edit work must remain recoverable in a stash");
    }

    /// Enter -> edit -> save amends the isolated target, replays all dependent commits,
    /// restores prior work and leaves a plain-language undo entry.
    #[test]
    fn enter_edit_save_amends_rebases_and_restores(
        seed in 1_u32..10_000,
        dependent_count in 1_usize..3,
        staged in any::<bool>(),
    ) {
        let name = format!("edit-save-{seed}-{dependent_count}-{staged}");
        let repo = seeded_repo(&name, dependent_count);
        apply_prior_dirty_work(&repo, seed, staged);
        let before = fingerprint(&repo);
        let before_head = repo.head().expect("head");
        let before_log = log_subjects(&repo);
        let target_index = seed as usize % (before_log.len() - 1);
        let target_subject = before_log[target_index].clone();
        let dependents = before_log[..target_index].to_vec();

        let target_short = repo.git(["rev-list", "--max-count=1", &format!("HEAD~{target_index}")])
            .expect("rev-list").stdout.trim().to_owned();
        let session = enter_for_target(&repo, &target_short);
        assert_eq!(session.target_subject, target_subject);
        apply_edit_mode_work(&repo, seed);

        let git_dir = repo.git_dir().expect("git_dir");
        let (backend, _repo_id) = backend(&repo);
        match block_on(save_edit_mode(backend.pool(), repo.path(), &git_dir, None))
            .expect("save edit mode")
        {
            EditModeOutcome::Saved { action, .. } => {
                assert!(
                    matches!(action, StashAction::Restored(_) | StashAction::StashedAndRestored { .. }),
                    "prior work restored: {action:?}"
                );
            }
            other => panic!("expected Saved, got {other:?}"),
        }
        // Prior dirty work round-trips byte-exact; edit-mode work is now committed.
        let after = fingerprint(&repo);
        for path in ["README.md", "notes/prior.txt"] {
            prop_assert_eq!(after.0.get(path), before.0.get(path));
        }
        let prior_status: Vec<_> = before
            .2
            .lines()
            .filter(|l| l.contains("README.md") || l.contains("notes/prior.txt"))
            .collect();
        let after_status: Vec<_> = after
            .2
            .lines()
            .filter(|l| l.contains("README.md") || l.contains("notes/prior.txt"))
            .collect();
        prop_assert_eq!(after_status, prior_status);
        prop_assert!(active_session(&git_dir).is_none());
        let after_log = log_subjects(&repo);
        prop_assert_eq!(after_log.len(), before_log.len());
        prop_assert_eq!(&after_log[target_index], &target_subject);
        prop_assert_eq!(&after_log[..target_index], &dependents[..]);
        let undo = undo_records(&git_dir);
        let edit_undo = undo
            .iter()
            .find(|r| r.description.contains("in edit mode"))
            .expect("plain-language edit-mode undo entry must be recorded");
        prop_assert_eq!(&edit_undo.before_head, &before_head);
        prop_assert_eq!(edit_undo.branch.as_deref(), Some("main"));
        // The amended target must contain the isolated edit and keep dependent files.
        prop_assert_eq!(
            repo.git(["show", &format!("HEAD~{target_index}:src/isolated.txt")])
                .expect("show isolated").stdout,
            format!("isolated {seed}\n")
        );
        for i in 0..dependent_count {
            let path = format!("src/step_{i}.rs");
            let needle = format!("step_{i}");
            prop_assert!(commit_file(&repo, &path).contains(&needle));
        }
    }
}

#[test]
fn edit_mode_save_surfaces_conflicts_and_resolver_finishes() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("edit-conflict").expect("init");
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
    let before_log = log_subjects(&repo);

    let target = repo
        .git(["rev-list", "--max-count=1", "HEAD~1"])
        .expect("rev-list")
        .stdout
        .trim()
        .to_owned();
    let _session = enter_for_target(&repo, &target);
    // Edit the isolated commit so the dependent commit conflicts when replayed.
    repo.write_text("shared.txt", "line one\nconflicting edit\n")
        .expect("write conflicting edit");

    let git_dir = repo.git_dir().expect("git_dir");
    let (backend, _repo_id) = backend(&repo);
    let conflict = match block_on(save_edit_mode(backend.pool(), repo.path(), &git_dir, None))
        .expect("save edit mode")
    {
        EditModeOutcome::Conflict {
            conflicts, session, ..
        } => {
            assert!(
                conflicts.iter().any(|c| c.path == "shared.txt"),
                "conflict should name shared.txt: {conflicts:?}"
            );
            assert!(
                active_session(&git_dir).is_some(),
                "session stays active on conflict"
            );
            session
        }
        other => panic!("expected Conflict, got {other:?}"),
    };
    assert_eq!(conflict.dependent_oids.len(), 1);

    // Resolve with the dependent side, finish the rebase and restore the original branch.
    let resolutions = vec![("shared.txt".to_owned(), ConflictResolution::Theirs)];
    match block_on(resolve_edit_mode_conflicts(
        backend.pool(),
        repo.path(),
        &git_dir,
        &resolutions,
    ))
    .expect("resolve conflicts")
    {
        EditModeOutcome::Saved { .. } => {}
        other => panic!("expected Saved after resolution, got {other:?}"),
    }
    assert!(active_session(&git_dir).is_none());
    let after_log = log_subjects(&repo);
    assert_eq!(after_log.len(), before_log.len());
    assert_eq!(after_log[1], "feat: target commit");
    assert_eq!(after_log[0], "feat: dependent commit");
    assert_eq!(
        commit_file(&repo, "shared.txt"),
        "line one\ndependent edit\n"
    );
    assert!(!undo_records(&git_dir).is_empty(), "undo entry recorded");
}

#[test]
fn edit_mode_cancel_on_conflict_aborts_and_restores_prior_tree() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("edit-abort").expect("init");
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
    repo.write_text("notes/prior.txt", "keep me\n")
        .expect("prior work");
    let before = fingerprint(&repo);
    let before_head = repo.head().expect("head");

    let target = repo
        .git(["rev-list", "--max-count=1", "HEAD~1"])
        .expect("rev-list")
        .stdout
        .trim()
        .to_owned();
    let _session = enter_for_target(&repo, &target);
    repo.write_text("shared.txt", "line one\nconflicting edit\n")
        .expect("write conflicting edit");

    let git_dir = repo.git_dir().expect("git_dir");
    let (backend, _) = backend(&repo);
    assert!(matches!(
        block_on(save_edit_mode(backend.pool(), repo.path(), &git_dir, None)).expect("save"),
        EditModeOutcome::Conflict { .. }
    ));
    match block_on(cancel_edit_mode(backend.pool(), repo.path(), &git_dir)).expect("cancel") {
        EditModeOutcome::Cancelled { .. } => {}
        other => panic!("expected Cancelled, got {other:?}"),
    }
    assert_eq!(fingerprint(&repo), before);
    assert_eq!(repo.head().expect("head"), before_head);
    assert!(active_session(&git_dir).is_none());
}

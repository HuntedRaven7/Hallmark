//! End-to-end tests against real Git and jj repositories.
//!
//! #31 asserts that plain Git repos are never given a `.jj/` directory without
//! explicit user consent. #32 exercises the full `JjBackend` surface on a real
//! colocated jj repository.

use std::fs;
use std::path::Path;
use std::process::Command;

use hallmark_core::{
    Bookmark, ChangeId, ConflictResolution, CoreError, HunkSelection, OperationId, OperationKind,
    RefName, VcsBackend,
};
use hallmark_jj::{
    AbsorbRequest, BookmarkCommand, ColocationPrompt, DetectionReport, JjBackend, MIN_JJ_VERSION,
    SplitRequest, SplitSelection, SquashRequest, UndoEntry, find_jj_root,
};
use hallmark_test::git::GitFixture;
use hallmark_test::jj::{JjFixture, is_available};
use proptest::prelude::*;

fn setup_identity(fixture: &JjFixture) {
    fixture
        .jj(["config", "set", "--repo", "user.name", "Hallmark Test"])
        .unwrap();
    fixture
        .jj([
            "config",
            "set",
            "--repo",
            "user.email",
            "test@hallmark.invalid",
        ])
        .unwrap();
}

#[tokio::test]
async fn plain_git_repo_is_never_colocated_without_explicit_consent() {
    let fixture = GitFixture::new().unwrap();
    let plain = fixture.init("plain-git").unwrap();
    let root = plain.path();
    let backend = JjBackend::default();

    // Version is always detected; in CI jj v0.48.0+ is installed on all OSes.
    assert!(backend.version().is_supported(), "{:?}", backend.version());
    assert_eq!(backend.version().version(), Some(MIN_JJ_VERSION));

    // Read-only detection and inspection leave the plain Git repo untouched.
    assert_eq!(backend.detect(root).await.unwrap(), None);
    let report = DetectionReport::inspect(root);
    assert!(!report.is_jj());
    let canonical_root = std::fs::canonicalize(root).unwrap();
    assert_eq!(report.git_root.as_deref(), Some(canonical_root.as_path()));
    assert!(report.can_offer_colocation());
    let prompt: ColocationPrompt = report.colocation_prompt.expect("colocation offer");
    assert_eq!(
        prompt.command,
        vec![
            "jj",
            "git",
            "init",
            "--colocate",
            &prompt.git_root.display().to_string()
        ]
    );
    assert!(prompt.text().contains("Convert to colocated jj"));
    assert!(prompt.text().contains(".jj/"));
    assert!(prompt.text().contains("jj git export"));
    assert!(prompt.text().contains("revert"));
    assert!(!root.join(".jj").exists(), "detection created .jj/!");

    // Approval for another path cannot be used to convert this repository.
    let other = ColocationPrompt::new(fixture.root()).approve();
    assert!(backend.convert_to_colocated(root, &other).await.is_err());
    assert!(
        !root.join(".jj").exists(),
        "unapproved conversion created .jj/!"
    );

    // Only an explicit approval derived from the prompt permits conversion.
    let repo = backend
        .convert_to_colocated(root, &prompt.approve())
        .await
        .unwrap();
    assert!(root.join(".jj").is_dir());
    assert_eq!(find_jj_root(root), Some(root.to_path_buf()));
    assert!(repo.colocated);
    assert_eq!(repo.kind, hallmark_core::VcsKind::Jj);
    assert_eq!(backend.detect(root).await.unwrap().unwrap().id, repo.id);
    assert_eq!(backend.open(root).await.unwrap().id, repo.id);
    assert_eq!(backend.refresh(&repo.id).await.unwrap().id, repo.id);
}

#[tokio::test]
async fn jj_backend_reads_and_writes_against_a_real_colocated_repo() {
    let Some(fixture) = JjFixture::new().unwrap() else {
        eprintln!("skipping jj E2E: jj not on PATH");
        return;
    };
    setup_identity(&fixture);
    let backend = JjBackend::new().unwrap();
    let root = fixture.repo();
    let repo = backend.open(root).await.unwrap();
    assert!(repo.colocated);
    assert_eq!(repo.kind, hallmark_core::VcsKind::Jj);
    assert_eq!(backend.detect(fixture.root()).await.unwrap(), None);

    // Working-copy diff and status.
    fixture.write_text("notes.txt", "one\ntwo\n").unwrap();
    let wc = backend.change(&repo.id, &ChangeId::new("@")).await.unwrap();
    assert!(wc.is_working_copy);
    assert_eq!(wc.kind, hallmark_core::ChangeKind::WorkingCopy);
    assert!(wc.diff.file("notes.txt").is_some());
    wc.diff.validate().unwrap();
    let diff = backend.diff(&repo.id, &ChangeId::new("@")).await.unwrap();
    assert_eq!(diff, wc.diff);

    // describe + commit.
    let described = backend.describe(&repo.id, "add notes").await.unwrap();
    assert_eq!(described.title, "add notes");
    assert_eq!(described.description, "add notes\n");
    let committed = backend.commit(&repo.id, "record notes").await.unwrap();
    assert_eq!(committed.title, "record notes");
    assert_eq!(committed.diff, wc.diff);
    let loaded = backend.change(&repo.id, &committed.id).await.unwrap();
    assert_eq!(loaded.id, committed.id);
    assert_eq!(loaded.diff, wc.diff);
    assert!(!loaded.is_working_copy);
    assert!(
        backend
            .change(&repo.id, &ChangeId::new("@"))
            .await
            .unwrap()
            .diff
            .is_empty()
    );

    // new + restore. Describe the empty working-copy commit left by `commit`
    // so the ancestry has no undescribed commits (jj's push safety check).
    backend.describe(&repo.id, "placeholder").await.unwrap();
    backend
        .new_change(&repo.id, Some("next change"))
        .await
        .unwrap();
    fs::write(root.join("notes.txt"), "one\nchanged\n").unwrap();
    assert!(
        backend
            .diff(&repo.id, &ChangeId::new("@"))
            .await
            .unwrap()
            .file("notes.txt")
            .is_some()
    );
    backend
        .restore(&repo.id, &["notes.txt".to_owned()])
        .await
        .unwrap();
    assert!(
        backend
            .diff(&repo.id, &ChangeId::new("@"))
            .await
            .unwrap()
            .is_empty()
    );

    // Bookmarks and worktrees. Describe the working-copy change first so pushing
    // its bookmark passes jj's "no undescribed commits" safety check.
    backend.describe(&repo.id, "feature work").await.unwrap();
    let created = backend
        .create_bookmark(&repo.id, "feature", Some("@"))
        .await
        .unwrap();
    assert_eq!(created.name, "feature");
    assert!(created.target.is_some());
    assert!(
        backend
            .bookmarks(&repo.id)
            .await
            .unwrap()
            .iter()
            .any(|b| b.name == "feature")
    );
    assert!(backend.branches(&repo.id).await.unwrap().is_empty());
    let worktrees = backend.worktrees(&repo.id).await.unwrap();
    assert_eq!(worktrees.len(), 1);
    assert!(worktrees[0].is_main);

    // Operation log (including DAG parents). Undo is checked last so it does not
    // revert the bookmark/export state asserted below.
    let operations = backend.operations(&repo.id, 20).await.unwrap();
    assert!(!operations.is_empty());
    assert!(operations.iter().all(|o| o.timestamp > 0));
    assert!(operations.iter().any(|o| !o.parents.is_empty()));

    // No staging index: stage_hunks must be rejected with UnsupportedCapability.
    assert!(matches!(
        backend
            .stage_hunks(
                &repo.id,
                &[HunkSelection {
                    path: "notes.txt".to_owned(),
                    hunk_index: 0,
                    line_indices: None
                }]
            )
            .await,
        Err(CoreError::UnsupportedCapability { .. })
    ));
    assert!(matches!(
        backend.unstage_hunks(&repo.id, &[]).await,
        Err(CoreError::UnsupportedCapability { .. })
    ));

    // Colocated Git export keeps the underlying Git refs up to date.
    backend.git_export(&repo.id).await.unwrap();
    let git_ref = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(root.join(".git"))
        .args(["rev-parse", "--verify", "refs/heads/feature"])
        .output()
        .unwrap();
    assert!(
        git_ref.status.success(),
        "jj git export did not create git branch feature: {}",
        String::from_utf8_lossy(&git_ref.stderr)
    );

    // push/fetch against a bare Git remote.
    let remote = GitFixture::new().unwrap();
    let bare = remote.bare_remote("origin").unwrap();
    fixture
        .jj([
            "git",
            "remote",
            "add",
            "origin",
            &bare.display().to_string(),
        ])
        .unwrap();
    backend
        .push(&repo.id, &RefName::new("refs/heads/feature"), "origin")
        .await
        .unwrap();
    backend.fetch(&repo.id, "origin").await.unwrap();
    let bare_check = std::process::Command::new("git")
        .args(["--git-dir"])
        .arg(&bare)
        .args(["rev-parse", "--verify", "refs/heads/feature"])
        .output()
        .unwrap();
    assert!(bare_check.status.success(), "{:?}", bare_check.stderr);

    // Undo the last operation (the fetch) via the op log.
    let undone = backend.undo(&repo.id, None).await.unwrap();
    assert_eq!(undone.kind, OperationKind::Undo);
}

#[tokio::test]
async fn jj_conflicts_are_listed_and_resolvable() {
    let Some(fixture) = JjFixture::new().unwrap() else {
        eprintln!("skipping jj conflict E2E: jj not on PATH");
        return;
    };
    setup_identity(&fixture);
    let backend = JjBackend::new().unwrap();
    let repo = backend.open(fixture.repo()).await.unwrap();

    fixture.write_text("shared.txt", "base\n").unwrap();
    fixture.describe("base").unwrap();
    fixture.new_change().unwrap();
    fixture.write_text("shared.txt", "left\n").unwrap();
    fixture.describe("left").unwrap();
    let left = fixture
        .jj(["log", "--no-graph", "-r", "@", "-T", "change_id ++ \"\\n\""])
        .unwrap()
        .stdout
        .trim()
        .to_owned();
    fixture.jj(["new", "@-"]).unwrap();
    fixture.write_text("shared.txt", "right\n").unwrap();
    fixture.describe("right").unwrap();
    let right = fixture
        .jj(["log", "--no-graph", "-r", "@", "-T", "change_id ++ \"\\n\""])
        .unwrap()
        .stdout
        .trim()
        .to_owned();
    fixture.jj(["new", &left, &right, "-m", "merge"]).unwrap();

    let conflicts = backend
        .conflicts(&repo.id, &ChangeId::new("@"))
        .await
        .unwrap();
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(conflicts[0].path, "shared.txt");
    assert_eq!(conflicts[0].ours.as_deref(), Some("left"));
    assert_eq!(conflicts[0].theirs.as_deref(), Some("right"));
    assert_eq!(conflicts[0].base.as_deref(), Some("base"));

    backend
        .resolve_conflict(
            &repo.id,
            &conflicts[0],
            ConflictResolution::Custom("resolved\n".to_owned()),
        )
        .await
        .unwrap();
    assert!(
        backend
            .conflicts(&repo.id, &ChangeId::new("@"))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        fs::read_to_string(fixture.repo().join("shared.txt")).unwrap(),
        "resolved\n"
    );
}

fn git_ref_exists(git_dir: &Path, name: &str) -> bool {
    Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["rev-parse", "--verify", name])
        .output()
        .is_ok_and(|out| out.status.success())
}

fn git_update_ref(git_dir: &Path, name: &str, target: &str) {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["update-ref", name, target])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", out.stderr);
}

fn git_rev(git_dir: &Path, name: &str) -> String {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["rev-parse", name])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", out.stderr);
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[tokio::test]
async fn jj_bookmarks_create_move_delete_track_and_push() {
    let Some(fixture) = JjFixture::new().unwrap() else {
        eprintln!("skipping jj bookmark E2E: jj not on PATH");
        return;
    };
    setup_identity(&fixture);
    let backend = JjBackend::new().unwrap();
    let repo = backend.open(fixture.repo()).await.unwrap();

    let remote_fixture = GitFixture::new().unwrap();
    let bare = remote_fixture.bare_remote("origin").unwrap();
    fixture
        .jj([
            "git",
            "remote",
            "add",
            "origin",
            &bare.display().to_string(),
        ])
        .unwrap();

    fixture.write_text("a.txt", "a\n").unwrap();
    backend.describe(&repo.id, "base").await.unwrap();
    let base_commit = backend
        .change(&repo.id, &ChangeId::new("@"))
        .await
        .unwrap()
        .commit_id
        .unwrap();

    // Create a local bookmark and push it to the Git remote.
    let created = backend
        .apply_bookmark_command(
            &repo.id,
            BookmarkCommand::Create {
                name: "main".to_owned(),
                rev: Some("@".to_owned()),
            },
        )
        .await
        .unwrap();
    assert!(
        created
            .bookmarks
            .iter()
            .any(|b| b.name == "main" && b.remote.is_none())
    );
    assert_eq!(
        created.operation.unwrap().description,
        "Create bookmark 'main'"
    );

    let pushed = backend
        .apply_bookmark_command(
            &repo.id,
            BookmarkCommand::Push {
                name: "main".to_owned(),
                remote: Some("origin".to_owned()),
            },
        )
        .await
        .unwrap();
    assert_eq!(pushed.operation.unwrap().kind, OperationKind::Push);
    assert!(git_ref_exists(&bare, "refs/heads/main"));
    let view = backend.bookmark_view(&repo.id).await.unwrap();
    assert_eq!(
        view.remote("main", "origin").unwrap().target,
        Some(base_commit.clone())
    );
    assert!(view.local("main").unwrap().is_tracked);

    // Move a bookmark from the base change onto the new working-copy change.
    backend.describe(&repo.id, "feature").await.unwrap();
    fixture.write_text("b.txt", "b\n").unwrap();
    let feature_commit = backend
        .change(&repo.id, &ChangeId::new("@"))
        .await
        .unwrap()
        .commit_id
        .unwrap();
    backend
        .create_bookmark(&repo.id, "feature", Some("@-"))
        .await
        .unwrap();
    let moved = backend
        .apply_bookmark_command(
            &repo.id,
            BookmarkCommand::Move {
                name: "feature".to_owned(),
                rev: "@".to_owned(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        moved
            .bookmarks
            .iter()
            .find(|b| b.name == "feature" && b.remote.is_none())
            .unwrap()
            .target,
        Some(feature_commit.clone())
    );
    assert_eq!(
        moved.operation.unwrap().description,
        "Move bookmark 'feature'"
    );

    // Push the moved bookmark; `VcsBackend::push` accepts fully qualified refs too.
    backend
        .push(&repo.id, &RefName::new("refs/heads/feature"), "origin")
        .await
        .unwrap();
    assert!(git_ref_exists(&bare, "refs/heads/feature"));
    assert_eq!(
        git_rev(&bare, "refs/heads/feature"),
        feature_commit.as_str()
    );

    // Track an untracked remote bookmark (created on the remote by another clone).
    git_update_ref(&bare, "refs/heads/upstream", base_commit.as_str());
    backend.fetch(&repo.id, "origin").await.unwrap();
    let view = backend.bookmark_view(&repo.id).await.unwrap();
    assert!(
        view.untracked_remote
            .iter()
            .any(|b| b.name == "upstream" && b.remote.as_deref() == Some("origin"))
    );

    let tracked = backend
        .apply_bookmark_command(
            &repo.id,
            BookmarkCommand::Track {
                name: "upstream".to_owned(),
                remote: "origin".to_owned(),
            },
        )
        .await
        .unwrap();
    assert!(
        tracked
            .bookmarks
            .iter()
            .any(|b| b.name == "upstream" && b.remote.is_none())
    );
    assert!(view.local("upstream").is_none());
    assert_eq!(
        tracked.operation.unwrap().description,
        "Track remote bookmark 'upstream@origin'"
    );

    // Delete a local tracked bookmark and push the deletion to the Git remote.
    let deleted = backend
        .apply_bookmark_command(
            &repo.id,
            BookmarkCommand::Delete {
                name: "upstream".to_owned(),
            },
        )
        .await
        .unwrap();
    assert!(
        !deleted
            .bookmarks
            .iter()
            .any(|b| b.name == "upstream" && b.remote.is_none())
    );
    assert_eq!(
        deleted.operation.unwrap().description,
        "Delete bookmark 'upstream'"
    );
    backend
        .apply_bookmark_command(
            &repo.id,
            BookmarkCommand::PushDeletions {
                remote: Some("origin".to_owned()),
            },
        )
        .await
        .unwrap();
    assert!(!git_ref_exists(&bare, "refs/heads/upstream"));

    // Untrack a remote bookmark without deleting its local counterpart.
    backend
        .apply_bookmark_command(
            &repo.id,
            BookmarkCommand::Untrack {
                name: "main".to_owned(),
                remote: Some("origin".to_owned()),
            },
        )
        .await
        .unwrap();
    let view = backend.bookmark_view(&repo.id).await.unwrap();
    assert!(!view.remote("main", "origin").unwrap().is_tracked);
    assert!(view.local("main").is_some());

    let ops = backend.bookmark_operations(&repo.id, 40).await.unwrap();
    assert!(
        ops.iter()
            .any(|o| o.description == "Create bookmark 'main'")
    );
    assert!(
        ops.iter()
            .any(|o| o.description == "Push bookmarks to origin")
    );
    for op in &ops {
        assert!(!op.description.is_empty());
    }
    let all: Vec<Bookmark> = backend.bookmarks(&repo.id).await.unwrap();
    assert!(all.iter().all(|b| b.remote.as_deref() != Some("git")));
}

#[tokio::test]
async fn jj_split_by_file_hunk_and_line() {
    let Some(fixture) = JjFixture::new().unwrap() else {
        eprintln!("skipping jj split E2E: jj not on PATH");
        return;
    };
    setup_identity(&fixture);
    let backend = JjBackend::new().unwrap();
    let repo = backend.open(fixture.repo()).await.unwrap();

    // File-level split.
    fixture.write_text("a.txt", "a1\na2\na3\n").unwrap();
    backend.describe(&repo.id, "base").await.unwrap();
    backend
        .new_change(&repo.id, Some("mixed files"))
        .await
        .unwrap();
    fixture.write_text("a.txt", "a1\nA2\na3\n").unwrap();
    fixture.write_text("b.txt", "new b\n").unwrap();
    let split = backend
        .split(
            &repo.id,
            SplitRequest {
                rev: None,
                selection: SplitSelection::Files(vec!["b.txt".to_owned()]),
                selected_message: Some("add b".to_owned()),
                remaining_message: Some("edit a".to_owned()),
            },
        )
        .await
        .unwrap();
    assert_eq!(split.first.title, "add b");
    assert_eq!(split.second.title, "edit a");
    assert!(split.first.diff.file("b.txt").is_some());
    assert!(split.first.diff.file("a.txt").is_none());
    assert!(split.second.diff.file("a.txt").is_some());
    assert!(split.second.diff.file("b.txt").is_none());
    assert_eq!(
        fs::read_to_string(fixture.repo().join("a.txt")).unwrap(),
        "a1\nA2\na3\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo().join("b.txt")).unwrap(),
        "new b\n"
    );

    // Hunk-level split: two distant hunks in one file.
    fixture
        .write_text(
            "a.txt",
            "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n",
        )
        .unwrap();
    backend.describe(&repo.id, "hunk base").await.unwrap();
    backend
        .new_change(&repo.id, Some("two hunks"))
        .await
        .unwrap();
    let original = "ONE\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nTEN\n";
    fixture.write_text("a.txt", original).unwrap();
    let before = backend.diff(&repo.id, &ChangeId::new("@")).await.unwrap();
    assert_eq!(before.file("a.txt").unwrap().hunks.len(), 2);
    let split = backend
        .split(
            &repo.id,
            SplitRequest {
                rev: None,
                selection: SplitSelection::Hunks(vec![HunkSelection {
                    path: "a.txt".to_owned(),
                    hunk_index: 0,
                    line_indices: None,
                }]),
                selected_message: Some("first hunk".to_owned()),
                remaining_message: Some("second hunk".to_owned()),
            },
        )
        .await
        .unwrap();
    assert_eq!(split.first.diff.file("a.txt").unwrap().hunks.len(), 1);
    assert_eq!(split.second.diff.file("a.txt").unwrap().hunks.len(), 1);
    assert_eq!(
        fs::read_to_string(fixture.repo().join("a.txt")).unwrap(),
        original
    );

    // Line-level split: select one added line from a single hunk.
    fixture
        .write_text("a.txt", "l1\nl2\nl3\nl4\nl5\nl6\nl7\n")
        .unwrap();
    backend.describe(&repo.id, "line base").await.unwrap();
    backend
        .new_change(&repo.id, Some("line edits"))
        .await
        .unwrap();
    let final_text = "L1\nL2\nl3\nl4\nL6\nl7\n";
    fixture.write_text("a.txt", final_text).unwrap();
    let diff = backend.diff(&repo.id, &ChangeId::new("@")).await.unwrap();
    let file = diff.file("a.txt").unwrap();
    assert_eq!(file.hunks.len(), 1);
    let line_index = file.hunks[0]
        .lines
        .iter()
        .position(|l| l.text == "L2")
        .unwrap();
    let split = backend
        .split(
            &repo.id,
            SplitRequest {
                rev: None,
                selection: SplitSelection::Lines(vec![HunkSelection {
                    path: "a.txt".to_owned(),
                    hunk_index: 0,
                    line_indices: Some(vec![line_index]),
                }]),
                selected_message: Some("line L2".to_owned()),
                remaining_message: Some("other lines".to_owned()),
            },
        )
        .await
        .unwrap();
    assert_eq!(split.first.title, "line L2");
    assert_eq!(
        fs::read_to_string(fixture.repo().join("a.txt")).unwrap(),
        final_text
    );
    assert!(
        backend
            .operations(&repo.id, 40)
            .await
            .unwrap()
            .iter()
            .any(|o| o.kind == OperationKind::Split && o.description == "Split a change into two")
    );
}

#[tokio::test]
async fn jj_squash_absorb_and_conflicted_changes() {
    let Some(fixture) = JjFixture::new().unwrap() else {
        eprintln!("skipping jj squash/absorb E2E: jj not on PATH");
        return;
    };
    setup_identity(&fixture);
    let backend = JjBackend::new().unwrap();
    let repo = backend.open(fixture.repo()).await.unwrap();

    // Squash the working-copy change into its parent.
    fixture.write_text("a.txt", "a\n").unwrap();
    backend.describe(&repo.id, "parent").await.unwrap();
    backend.new_change(&repo.id, Some("child")).await.unwrap();
    fixture.write_text("b.txt", "b\n").unwrap();
    let squashed = backend
        .squash(&repo.id, SquashRequest::default())
        .await
        .unwrap();
    assert_eq!(squashed.title, "parent");
    assert!(squashed.diff.file("a.txt").is_some());
    assert!(squashed.diff.file("b.txt").is_some());
    assert!(
        backend
            .change(&repo.id, &ChangeId::new("@"))
            .await
            .unwrap()
            .diff
            .is_empty()
    );

    // Absorb a fixup into its ancestor.
    backend.describe(&repo.id, "placeholder").await.unwrap();
    backend
        .new_change(&repo.id, Some("ancestor"))
        .await
        .unwrap();
    fixture.write_text("c.txt", "c1\n").unwrap();
    backend.describe(&repo.id, "ancestor").await.unwrap();
    backend.new_change(&repo.id, Some("fixup")).await.unwrap();
    fixture.write_text("c.txt", "c1\nc2\n").unwrap();
    let absorbed = backend
        .absorb(&repo.id, AbsorbRequest::default())
        .await
        .unwrap();
    assert!(!absorbed.is_empty());
    assert!(
        absorbed
            .iter()
            .any(|c| c.title == "ancestor" && c.diff.file("c.txt").is_some()),
        "{absorbed:?}"
    );
    let ops = backend.operations(&repo.id, 30).await.unwrap();
    assert!(ops.iter().any(|o| o.kind == OperationKind::Squash
        && o.description == "Squash changes into another change"));
    assert!(ops.iter().any(|o| o.kind == OperationKind::Absorb
        && o.description == "Absorb changes into ancestor changes"));

    // Build a first-class conflict and verify squash/absorb preserve it.
    fixture.write_text("shared.txt", "base\n").unwrap();
    backend.describe(&repo.id, "conflict base").await.unwrap();
    backend.new_change(&repo.id, Some("left")).await.unwrap();
    fixture.write_text("shared.txt", "left\n").unwrap();
    let left = backend
        .change(&repo.id, &ChangeId::new("@"))
        .await
        .unwrap()
        .id;
    // `new_change` creates a child of left; instead edit left's parent via jj
    // so `right` becomes a sibling of `left` (a true two-sided conflict).
    fixture.jj(["new", "@-"]).unwrap();
    fixture.write_text("shared.txt", "right\n").unwrap();
    backend.describe(&repo.id, "right").await.unwrap();
    let right = backend
        .change(&repo.id, &ChangeId::new("@"))
        .await
        .unwrap()
        .id;
    fixture
        .jj(["new", left.as_str(), right.as_str(), "-m", "merge"])
        .unwrap();
    let conflicts = backend
        .conflicts(&repo.id, &ChangeId::new("@"))
        .await
        .unwrap();
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(conflicts[0].ours.as_deref(), Some("left"));
    assert_eq!(conflicts[0].theirs.as_deref(), Some("right"));

    // Hunk/line split must refuse to materialize a first-class conflict.
    let refused = backend
        .split(
            &repo.id,
            SplitRequest {
                rev: None,
                selection: SplitSelection::Hunks(vec![HunkSelection {
                    path: "shared.txt".to_owned(),
                    hunk_index: 0,
                    line_indices: None,
                }]),
                ..SplitRequest::default()
            },
        )
        .await;
    assert!(matches!(refused, Err(CoreError::Backend(_))));

    // A follow-up change squashed into the conflicted merge keeps the conflict
    // first-class on the parent.
    backend
        .new_change(&repo.id, Some("followup"))
        .await
        .unwrap();
    fixture.write_text("extra.txt", "extra\n").unwrap();
    let merge = backend
        .squash(&repo.id, SquashRequest::default())
        .await
        .unwrap();
    assert!(merge.has_conflicts);
    assert!(merge.diff.file("extra.txt").is_some());
    assert_eq!(
        backend
            .conflicts(&repo.id, &ChangeId::new(merge.id.as_str()))
            .await
            .unwrap()
            .len(),
        1
    );

    // Absorb into the conflicted ancestor also preserves the conflict.
    backend.new_change(&repo.id, Some("fixup")).await.unwrap();
    fixture.write_text("extra.txt", "extra\nextra2\n").unwrap();
    backend
        .absorb(&repo.id, AbsorbRequest::default())
        .await
        .unwrap();
    assert_eq!(
        backend
            .conflicts(&repo.id, &ChangeId::new(merge.id.as_str()))
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn jj_operation_log_undo_and_restore_to_arbitrary_operation() {
    let Some(fixture) = JjFixture::new().unwrap() else {
        eprintln!("skipping jj undo E2E: jj not on PATH");
        return;
    };
    setup_identity(&fixture);
    let backend = JjBackend::new().unwrap();
    let repo = backend.open(fixture.repo()).await.unwrap();

    let before = backend.operations(&repo.id, 1).await.unwrap()[0].id.clone();
    fixture.write_text("notes.txt", "v1\n").unwrap();
    backend.describe(&repo.id, "step 1").await.unwrap();
    let step_1 = backend.operations(&repo.id, 1).await.unwrap()[0].id.clone();
    fixture.write_text("notes.txt", "v2\n").unwrap();
    backend
        .create_bookmark(&repo.id, "feature", Some("@"))
        .await
        .unwrap();
    let step_2 = backend.operations(&repo.id, 1).await.unwrap()[0].id.clone();

    let history: Vec<UndoEntry> = backend.undo_history(&repo.id, 50).await.unwrap();
    assert!(history.len() >= 4);
    assert!(history.iter().all(|e| e.operation.timestamp > 0));
    assert!(history.iter().any(|e| e.operation.parents.len() == 1));
    assert!(
        history
            .iter()
            .any(|e| e.label == "Create bookmark 'feature'"
                && e.menu_label() == "Undo: Create bookmark 'feature'")
    );
    assert!(history.iter().all(|e| e.restorable));

    // Undo latest operation (the bookmark creation).
    let undone = backend.undo(&repo.id, None).await.unwrap();
    assert_eq!(undone.kind, OperationKind::Undo);
    assert_eq!(undone.description, "Undo the last operation");
    assert!(
        !backend
            .bookmarks(&repo.id)
            .await
            .unwrap()
            .iter()
            .any(|b| b.name == "feature")
    );

    // Redo brings the bookmark back.
    let redone = backend.redo(&repo.id).await.unwrap();
    assert_eq!(redone.kind, OperationKind::Redo);
    assert_eq!(redone.description, "Redo the undone operation");
    assert!(
        backend
            .bookmarks(&repo.id)
            .await
            .unwrap()
            .iter()
            .any(|b| b.name == "feature")
    );

    // Restore to an arbitrary earlier operation (step 1).
    let restored = backend
        .restore_to_operation(&repo.id, &step_1)
        .await
        .unwrap();
    assert_eq!(restored.kind, OperationKind::Restore);
    assert_eq!(
        restored.description,
        "Restore the repository to an earlier operation"
    );
    assert!(
        !backend
            .bookmarks(&repo.id)
            .await
            .unwrap()
            .iter()
            .any(|b| b.name == "feature")
    );
    assert_eq!(
        fs::read_to_string(fixture.repo().join("notes.txt")).unwrap(),
        "v1\n"
    );

    // `VcsBackend::undo(Some(op))` restores to that exact operation too.
    backend
        .undo(
            &repo.id,
            Some(&OperationId::new(step_2.as_str().to_owned())),
        )
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(fixture.repo().join("notes.txt")).unwrap(),
        "v2\n"
    );
    assert!(
        backend
            .bookmarks(&repo.id)
            .await
            .unwrap()
            .iter()
            .any(|b| b.name == "feature")
    );

    // Restore all the way back to before any Hallmark action.
    backend.undo(&repo.id, Some(&before)).await.unwrap();
    assert!(!fixture.repo().join("notes.txt").exists());
    assert!(backend.bookmarks(&repo.id).await.unwrap().is_empty());
    assert!(
        backend
            .diff(&repo.id, &ChangeId::new("@"))
            .await
            .unwrap()
            .is_empty()
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn operation_then_undo_restores_prior_state(
        contents in prop::collection::vec("[a-z]{1,4}\n", 1..4),
        steps in prop::collection::vec((0usize..3, any::<bool>()), 1..4),
    ) {
        let Some(fixture) = JjFixture::new().unwrap() else {
            return Ok(());
        };
        if !is_available() {
            return Ok(());
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            setup_identity(&fixture);
            let backend = JjBackend::new().unwrap();
            let repo = backend.open(fixture.repo()).await.unwrap();
            let baseline_op = backend.operations(&repo.id, 1).await.unwrap()[0]
                .id
                .clone();
            let baseline_diff = backend.diff(&repo.id, &ChangeId::new("@")).await.unwrap();
            let baseline_bookmarks = backend.bookmarks(&repo.id).await.unwrap();

            for (pick, create_bookmark) in steps {
                fixture.write_text("prop.txt", &contents[pick % contents.len()]).unwrap();
                backend.describe(&repo.id, "prop step").await.unwrap();
                if create_bookmark {
                    let _ = backend.create_bookmark(&repo.id, "prop-mark", Some("@")).await;
                }
            }

            let after_op = backend.operations(&repo.id, 1).await.unwrap()[0]
                .id
                .clone();
            prop_assert_ne!(after_op.as_str(), baseline_op.as_str());

            let undo = backend.undo(&repo.id, Some(&baseline_op)).await.unwrap();
            prop_assert_eq!(undo.kind, OperationKind::Restore);
            prop_assert_eq!(undo.description, "Restore the repository to an earlier operation");
            prop_assert_eq!(
                backend.diff(&repo.id, &ChangeId::new("@")).await.unwrap(),
                baseline_diff
            );
            prop_assert_eq!(
                backend.bookmarks(&repo.id).await.unwrap(),
                baseline_bookmarks
            );
            Ok(())
        })?;
    }
}

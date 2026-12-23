//! End-to-end tests against real Git and jj repositories.
//!
//! #31 asserts that plain Git repos are never given a `.jj/` directory without
//! explicit user consent. #32 exercises the full `JjBackend` surface on a real
//! colocated jj repository.

use std::fs;

use hallmark_core::{
    ChangeId, ConflictResolution, CoreError, HunkSelection, OperationKind, RefName, VcsBackend,
};
use hallmark_jj::{ColocationPrompt, DetectionReport, JjBackend, MIN_JJ_VERSION, find_jj_root};
use hallmark_test::git::GitFixture;
use hallmark_test::jj::JjFixture;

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

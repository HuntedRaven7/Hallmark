//! Property-based tests for automatic stashing on branch switch (#23).

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use hallmark_core::VcsBackend;
use hallmark_git::process::block_on;
use hallmark_git::{AutoStashOptions, GitBackend, StashAction, status_at};
use hallmark_test::git::{GitFixture, GitRepo};
use hallmark_test::strategy::{file_content, history_spec, text_content};
use proptest::prelude::*;

#[derive(Clone, Debug)]
enum Mutation {
    Write { path: String, bytes: Vec<u8> },
    Append { path: String, bytes: Vec<u8> },
    Delete(String),
    Stage(String),
}

fn mutation(paths: Vec<String>) -> impl Strategy<Value = Mutation> {
    (
        prop::sample::select(paths),
        file_content(),
        text_content(),
        0_u8..=3,
    )
        .prop_map(|(path, bytes, append, op)| match op {
            0 => Mutation::Write { path, bytes },
            1 => Mutation::Append {
                path,
                bytes: append,
            },
            2 => Mutation::Delete(path),
            _ => Mutation::Stage(path),
        })
}

fn apply(repo: &GitRepo, mutation: &Mutation) {
    match mutation {
        Mutation::Write { path, bytes } => repo.write_file(path, bytes).expect("write"),
        Mutation::Append { path, bytes } => repo.append_file(path, bytes).expect("append"),
        Mutation::Delete(path) => {
            if repo.path().join(path).exists() {
                repo.delete_file(path).expect("delete");
            }
        }
        Mutation::Stage(path) => {
            if repo.path().join(path).exists() {
                repo.stage(path).expect("stage");
            }
        }
    }
}

/// Exact bytes of every file in the working tree (excluding `.git`).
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

fn index_entries(repo: &GitRepo) -> Vec<u8> {
    repo.git(["ls-files", "-s"]).expect("ls-files").stdout
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    /// Switching A -> B -> A with arbitrary staged, unstaged, modified, deleted and
    /// untracked work preserves the exact working tree, index and porcelain status.
    #[test]
    fn switch_a_to_b_to_a_preserves_working_tree(
        spec in history_spec(1),
        mutations in prop::collection::vec(prop::sample::select(vec![
            "a.txt".to_owned(), "b.txt".to_owned(), "dir/c.txt".to_owned(), "d.txt".to_owned()
        ]), 1..=4).prop_flat_map(|paths| prop::collection::vec(mutation(paths), 0..=6)),
    ) {
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("pbt-autostash").expect("init");
        for (path, bytes) in &spec.initial_files {
            repo.write_file(path, bytes).expect("write initial");
        }
        repo.commit_all("initial").expect("initial commit");
        repo.create_branch("b").expect("create b");

        // Extend the mutation path pool with generated initial-file paths.
        let mut paths = vec![
            "a.txt".to_owned(), "b.txt".to_owned(), "dir/c.txt".to_owned(), "d.txt".to_owned()
        ];
        for (path, _) in &spec.initial_files {
            if !paths.contains(path) {
                paths.push(path.clone());
            }
        }
        for m in &mutations {
            apply(&repo, m);
        }

        let before_files = working_tree_files(repo.path());
        let before_index = index_entries(&repo);
        let before_porcelain = status_at(repo.path()).expect("status").to_porcelain();

        block_on(async {
            let backend = GitBackend::new();
            let id = backend.open(repo.path()).await.expect("open").id;
            let options = AutoStashOptions::default().include_untracked(true);

            let to_b = backend
                .switch_with_autostash(&id, "b", options)
                .await
                .expect("switch A -> B");
            prop_assert_eq!(to_b.to_branch, "b");
            prop_assert_eq!(repo.branch().expect("branch on b"), "b");

            let back = backend
                .switch_with_autostash(&id, "main", options)
                .await
                .expect("switch B -> A");
            prop_assert_eq!(back.to_branch, "main");
            prop_assert_eq!(repo.branch().expect("branch on a"), "main");
            prop_assert!(
                !matches!(back.action, StashAction::RestoreConflict { .. } | StashAction::RestoreFailed { .. }),
                "restore did not complete cleanly: {:?}",
                back.action
            );
            prop_assert_eq!(working_tree_files(repo.path()), before_files);
            prop_assert_eq!(index_entries(&repo), before_index);
            prop_assert_eq!(
                status_at(repo.path()).expect("status").to_porcelain(),
                before_porcelain
            );
            prop_assert!(backend.list_autostashes(&id).await.expect("list").is_empty());
            Ok(())
        })?;
    }
}

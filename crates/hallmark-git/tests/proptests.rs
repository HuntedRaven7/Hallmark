//! Property-based tests: `gix` status vs `git status --porcelain`, and
//! stage-then-unstage index round-trips on real generated repositories.

#![forbid(unsafe_code)]

use hallmark_git::status::status_at;
use hallmark_test::git::{GitFixture, GitRepo};
use hallmark_test::strategy::{file_content, history_spec, text_content};
use proptest::prelude::*;

/// Working-tree mutation applied to a generated repository.
#[derive(Clone, Debug)]
enum Mutation {
    Write { path: String, bytes: Vec<u8> },
    Append { path: String, bytes: Vec<u8> },
    Delete(String),
    Stage(String),
    Unstage(String),
}

fn mutation(paths: Vec<String>) -> impl Strategy<Value = Mutation> {
    let path = prop::sample::select(paths);
    (
        path,
        file_content(),
        text_content(),
        prop_oneof![
            4 => Just(0_u8), // Write
            2 => Just(1_u8), // Append
            1 => Just(2_u8), // Delete
            1 => Just(3_u8), // Stage
            1 => Just(4_u8), // Unstage
        ],
    )
        .prop_map(|(path, bytes, append, op)| match op {
            0 => Mutation::Write { path, bytes },
            1 => Mutation::Append {
                path,
                bytes: append,
            },
            2 => Mutation::Delete(path),
            3 => Mutation::Stage(path),
            _ => Mutation::Unstage(path),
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
        Mutation::Unstage(path) => {
            let _ = repo.git(["reset", "-q", "HEAD", "--", path]);
        }
    }
}

fn git_porcelain(repo: &GitRepo) -> String {
    repo.git([
        "-c",
        "status.renames=false",
        "status",
        "--porcelain",
        "-uall",
    ])
    .expect("git status")
    .stdout
}

fn indexed_tree(repo: &GitRepo) -> String {
    repo.git(["ls-files", "-s"])
        .expect("git ls-files -s")
        .stdout
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// `gix` status must agree with `git status --porcelain -uall` on arbitrary
    /// working-tree edits, untracked files, deletions and whole-file staging.
    #[test]
    fn gix_status_matches_git_porcelain(
        spec in history_spec(1),
        mutations in prop::collection::vec(prop::sample::select(vec![
            "a.txt".to_owned(), "b.txt".to_owned(), "dir/c.txt".to_owned(), "d.txt".to_owned()
        ]), 1..=6).prop_flat_map(|paths| prop::collection::vec(mutation(paths), 0..=6)),
    ) {
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("pbt").expect("init");
        for (path, bytes) in &spec.initial_files {
            repo.write_file(path, bytes).expect("write initial");
        }
        repo.commit_all("initial").expect("initial commit");
        for m in &mutations {
            apply(&repo, m);
        }
        let ours = status_at(repo.path()).expect("gix status").to_porcelain();
        let theirs = git_porcelain(&repo);
        prop_assert_eq!(ours, theirs);
    }

    /// Staging then unstaging generated working-tree changes restores the index exactly.
    #[test]
    fn stage_then_unstage_restores_index(
        spec in history_spec(1),
        mutations in prop::collection::vec(prop::sample::select(vec![
            "a.txt".to_owned(), "b.txt".to_owned(), "dir/c.txt".to_owned(), "d.txt".to_owned()
        ]), 1..=5).prop_flat_map(|paths| prop::collection::vec(
            (prop::sample::select(paths), file_content(), any::<bool>()),
            0..=5,
        )),
    ) {
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("roundtrip").expect("init");
        for (path, bytes) in &spec.initial_files {
            repo.write_file(path, bytes).expect("write initial");
        }
        repo.commit_all("initial").expect("initial commit");
        let before = indexed_tree(&repo);

        for (path, bytes, append) in &mutations {
            if *append {
                repo.append_file(path, bytes).expect("append");
            } else {
                repo.write_file(path, bytes).expect("write");
            }
        }
        repo.stage_all().expect("stage all");
        let status = status_at(repo.path()).expect("status after staging");
        for entry in status.entries {
            if entry.staged != hallmark_git::StageStatus::Unmodified {
                let _ = repo.git(["reset", "-q", "HEAD", "--", &entry.path]);
            }
        }
        prop_assert_eq!(indexed_tree(&repo), before);
    }
}

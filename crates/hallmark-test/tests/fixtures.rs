//! Harness self-tests for the git and jj fixture builders.

use hallmark_test::git::{GitFixture, MergeOutcome};
use hallmark_test::jj::JjFixture;
use hallmark_test::strategy::{CommitSpec, FileOp, HistorySpec};

#[test]
fn scripted_history_produces_clean_commits_and_deterministic_hashes() {
    let a = GitFixture::new().expect("fixture a");
    let b = GitFixture::new().expect("fixture b");

    let mut all_oids = Vec::new();
    for fixture in [&a, &b] {
        let repo = fixture.init("work").expect("init");
        repo.mkdir("src").expect("mkdir");
        repo.write_text("src/main.rs", "fn main() {}\n")
            .expect("write");
        let first = repo.commit_all("initial").expect("commit");
        repo.append_file("src/main.rs", b"// more\n")
            .expect("append");
        let second = repo.commit_all("second").expect("commit");
        assert_ne!(first, second);
        assert_eq!(repo.log().expect("log").len(), 2);
        assert_eq!(
            repo.commit_oids().expect("oids"),
            vec![first.clone(), second.clone()]
        );
        assert!(repo.status().expect("status").is_empty());
        assert_eq!(repo.branch().expect("branch"), "main");
        assert!(repo.git_dir().expect("git dir").is_dir());
        all_oids.push((first.clone(), second));

        repo.tag("v0.1").expect("tag");
        repo.create_branch("feature").expect("branch");
        repo.checkout("feature").expect("checkout");
        assert_eq!(repo.branch().expect("branch"), "feature");
        repo.checkout("main").expect("checkout main");
        repo.reset_hard(&first).expect("reset");
        assert_eq!(repo.head().expect("head"), first);
    }
    assert_eq!(
        all_oids[0], all_oids[1],
        "identical scripts must yield identical commit hashes"
    );
}

#[test]
fn crlf_no_newline_eof_binary_and_renames_are_preserved() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.edge_case_repo("edges").expect("edge case repo");

    let crlf = std::fs::read(repo.path().join("crlf.txt")).expect("crlf file");
    assert_eq!(crlf, b"alpha\r\nbeta\r\ngamma\r\n");

    let no_eof = std::fs::read(repo.path().join("no-eof.txt")).expect("no-eof file");
    assert_eq!(no_eof, b"still no trailing newline");

    let blob = std::fs::read(repo.path().join("blob.bin")).expect("binary file");
    assert_eq!(blob, &[0x00, 0x01, 0xff, 0x00, b'B']);

    assert!(!repo.path().join("original.txt").exists());
    assert_eq!(
        std::fs::read_to_string(repo.path().join("renamed.txt")).expect("renamed file"),
        "rename me\n"
    );
    assert!(repo.status().expect("status").is_empty());
    let diff = repo
        .git(["show", "--stat", "--oneline", "HEAD"])
        .expect("show");
    assert!(diff.stdout.contains("renamed.txt"), "{}", diff.stdout);

    repo.delete_file("renamed.txt").expect("delete");
    repo.stage("renamed.txt").expect("stage");
    repo.unstage_all().expect("unstage");
    assert!(repo.status().expect("status").contains("renamed.txt"));
}

#[test]
fn clean_merge_and_conflicting_merge_are_distinguished() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("merges").expect("init");
    repo.write_text("base.txt", "base\n").expect("write");
    repo.commit_all("base").expect("commit");

    repo.create_branch("topic").expect("branch");
    repo.checkout("topic").expect("checkout topic");
    repo.write_text("topic.txt", "topic\n").expect("write");
    repo.commit_all("topic change").expect("commit");

    repo.checkout("main").expect("checkout main");
    repo.write_text("main.txt", "main\n").expect("write");
    repo.commit_all("main change").expect("commit");

    assert_eq!(
        repo.merge("topic").expect("clean merge"),
        MergeOutcome::Clean(repo.head().expect("head"))
    );
    assert!(repo.path().join("topic.txt").exists());
    assert!(repo.path().join("main.txt").exists());

    let conflict = fixture
        .conflict_fixture("conflict")
        .expect("conflict fixture");
    assert_eq!(conflict.conflicted, vec!["shared.txt"]);
    assert_eq!(conflict.branch, "other");
    assert_eq!(
        conflict
            .repo
            .conflicting_files()
            .expect("conflicting files"),
        vec!["shared.txt"]
    );
    conflict
        .repo
        .resolve_conflict("shared.txt", b"resolved\n")
        .expect("resolve");
    assert!(
        conflict
            .repo
            .conflicting_files()
            .expect("still unmerged")
            .is_empty()
    );
    conflict
        .repo
        .commit("resolve conflict")
        .expect("commit merge");
    assert!(conflict.repo.status().expect("status").is_empty());

    let abortable = fixture.conflict_fixture("abort").expect("conflict fixture");
    abortable.repo.merge_abort().expect("merge abort");
    assert!(
        abortable
            .repo
            .conflicting_files()
            .expect("files")
            .is_empty()
    );
}

#[test]
fn bare_remote_push_clone_and_ahead_behind() {
    let fixture = GitFixture::new().expect("fixture");
    let remote = fixture.bare_remote("origin.git").expect("bare remote");
    let repo = fixture.init("local").expect("init");
    repo.write_text("README.md", "hello\n").expect("write");
    repo.commit_all("initial").expect("commit");
    repo.add_remote("origin", &remote).expect("add remote");
    repo.push("origin", "main").expect("push");
    repo.set_upstream("main", "origin").expect("upstream");

    let clone = fixture.clone_remote(&remote, "clone").expect("clone");
    assert_eq!(
        clone.head().expect("clone head"),
        repo.head().expect("head")
    );

    repo.write_text("ahead.txt", "ahead\n").expect("write");
    repo.commit_all("ahead commit").expect("commit");
    assert_eq!(repo.ahead_behind().expect("ahead/behind"), (1, 0));
    repo.push("origin", "main").expect("push ahead commit");

    clone.fetch("origin").expect("fetch");
    clone
        .git(["reset", "-q", "--hard", "origin/main"])
        .expect("sync");
    assert_eq!(clone.head().expect("head"), repo.head().expect("head"));
}

#[test]
fn history_spec_materializes_onto_a_real_repo() {
    let spec = HistorySpec {
        initial_files: vec![("a.txt".to_owned(), b"one\n".to_vec())],
        commits: vec![
            CommitSpec {
                message: "write and append".to_owned(),
                ops: vec![
                    FileOp::Write {
                        path: "a.txt".to_owned(),
                        content: b"one\r\ntwo\r\n".to_vec(),
                    },
                    FileOp::Append {
                        path: "a.txt".to_owned(),
                        content: b"three".to_vec(),
                    },
                ],
            },
            CommitSpec {
                message: "rename and delete".to_owned(),
                ops: vec![
                    FileOp::Rename {
                        from: "a.txt".to_owned(),
                        to: "b.txt".to_owned(),
                    },
                    FileOp::Delete {
                        path: "missing.txt".to_owned(),
                    },
                ],
            },
        ],
    };
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture
        .scripted_history("generated", &spec)
        .expect("materialize");
    assert_eq!(repo.commit_oids().expect("oids").len(), 3);
    assert!(repo.status().expect("status").is_empty());
    assert_eq!(
        std::fs::read(repo.path().join("b.txt")).expect("renamed content"),
        b"one\r\ntwo\r\nthree"
    );
}

#[test]
fn invalid_fixture_paths_are_rejected() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("safe").expect("init");
    assert!(matches!(
        fixture.init("../escape"),
        Err(hallmark_test::TestError::InvalidPath(_))
    ));
    assert!(matches!(
        repo.write_text("../escape.txt", "x"),
        Err(hallmark_test::TestError::InvalidPath(_))
    ));
    assert!(matches!(
        repo.write_text(".git/config", "x"),
        Err(hallmark_test::TestError::InvalidPath(_))
    ));
    assert!(matches!(
        repo.write_text("/etc/passwd", "x"),
        Err(hallmark_test::TestError::InvalidPath(_))
    ));
}

#[test]
fn jj_fixture_is_gated_on_jj_being_installed() {
    // jj is not installed on CI runners; skip cleanly when unavailable.
    let Some(fixture) = JjFixture::new().expect("jj fixture") else {
        assert!(!hallmark_test::jj::is_available());
        return;
    };
    assert!(hallmark_test::jj::is_available());
    fixture.write_text("file.txt", "hello\n").expect("write");
    fixture.describe("initial change").expect("describe");
    fixture.new_change().expect("new change");
    fixture.bookmark_create("main").expect("bookmark");
    fixture.git_export().expect("git export");
    assert!(
        fixture
            .log()
            .expect("log")
            .iter()
            .any(|l| l.contains("initial change"))
    );
}

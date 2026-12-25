//! Property-based safety checks for assigning Unassigned changes to lanes (#119).
//!
//! Every case drives the real `GitBackend` partial staging / `ProcessPool` path against an
//! isolated `GitFixture` repository and asserts the central invariant: assigning and unassigning
//! a file, hunk or line preserves exact working-tree bytes (CRLF, missing final newline, UTF-8
//! and arbitrary binary payloads included) and leaves the index clean when reversed.

use std::fs;
use std::sync::Arc;

use hallmark_app::assignment::{self, AssignmentBackend, assignment_mode, bytes_digest};
use hallmark_app::changes::{self, RepoAction, RepoEvent};
use hallmark_app::lane_board::AssignmentGranularity;
use hallmark_core::{CapabilitySet, VcsCapabilities, VcsBackend};
use hallmark_git::{GitBackend, PartialStaging, process::block_on};
use hallmark_review::risk::RiskConfig;
use proptest::prelude::*;
use proptest::string::string_regex;

fn staged_paths(root: &std::path::Path) -> Vec<String> {
    let out = std::process::Command::new("git")
        .current_dir(root)
        .args(["diff", "--cached", "--name-only"])
        .output()
        .expect("git diff --cached");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn worktree_bytes(root: &std::path::Path, path: &str) -> Vec<u8> {
    fs::read(root.join(path)).expect("read working-tree file")
}

#[test]
fn assignment_mode_is_capability_driven_and_never_assumes_git_index_for_jj() {
    assert_eq!(
        assignment_mode(
            Some(&CapabilitySet::vcs(VcsCapabilities::jj())),
            true
        ),
        assignment::AssignmentMode::JjSplit
    );
    assert_eq!(
        assignment_mode(
            Some(&CapabilitySet::vcs(VcsCapabilities::jj())),
            false
        ),
        assignment::AssignmentMode::Denied
    );
    assert_eq!(
        assignment_mode(
            Some(&CapabilitySet::vcs(VcsCapabilities::git())),
            false
        ),
        assignment::AssignmentMode::GitIndex
    );
}

#[test]
fn conflicting_assignment_surfaces_conflict_resolver_explanations() {
    let fixture = hallmark_test::git::GitFixture::new().expect("fixture");
    let conflict = fixture.conflict_fixture("assignment-conflict").expect("conflict");
    let backend = Arc::new(GitBackend::new());
    let repo = block_on(backend.open(conflict.repo.path())).expect("open conflict repo");
    let path = "shared.txt";
    let before = worktree_bytes(conflict.repo.path(), path);

    let event = changes::perform(
        Some(&backend),
        Some(&repo.id),
        &RiskConfig::default(),
        RepoAction::Assign {
            lane_id: "lane-conflict".to_owned(),
            lane_title: "conflict lane".to_owned(),
            path: path.to_owned(),
            granularity: AssignmentGranularity::File,
            hunk_index: None,
            line_index: None,
            worktree_root: None,
        },
    );
    assert!(
        matches!(event, RepoEvent::Conflicts(ref explanations) if !explanations.is_empty()),
        "conflicted assignment must surface resolver explanations: {event:?}"
    );
    assert_eq!(worktree_bytes(conflict.repo.path(), path), before);
}

#[test]
fn missing_lane_worktree_refuses_assignment_without_touching_main_worktree() {
    let fixture = hallmark_test::git::GitFixture::new().expect("fixture");
    let repo = fixture.init("assignment-missing-worktree").expect("init");
    repo.write_text("README.md", "base\n").expect("README");
    repo.commit_all("base").expect("commit");
    repo.write_text("src/feature.rs", "pub fn work() {}\n")
        .expect("uncommitted");
    let before = worktree_bytes(repo.path(), "src/feature.rs");
    let backend = Arc::new(GitBackend::new());
    let opened = block_on(backend.open(repo.path())).expect("open");

    let event = changes::perform(
        Some(&backend),
        Some(&opened.id),
        &RiskConfig::default(),
        RepoAction::Assign {
            lane_id: "isolated".to_owned(),
            lane_title: "isolated lane".to_owned(),
            path: "src/feature.rs".to_owned(),
            granularity: AssignmentGranularity::File,
            hunk_index: None,
            line_index: None,
            worktree_root: Some(repo.path().join("no-such-worktree")),
        },
    );
    assert!(
        matches!(event, RepoEvent::Error(ref err) if err.contains("worktree is missing")),
        "missing worktree must be refused: {event:?}"
    );
    assert_eq!(worktree_bytes(repo.path(), "src/feature.rs"), before);
    assert!(staged_paths(repo.path()).is_empty());
}

fn text_cases() -> impl Strategy<Value = (Vec<String>, bool, bool)> {
    (
        prop::collection::vec(string_regex("[A-Za-z0-9 _+-]{0,24}").unwrap(), 1..6),
        any::<bool>(),
        any::<bool>(),
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn assign_then_unassign_preserves_exact_working_tree_and_index(
        (lines, crlf, final_newline) in text_cases(),
        binary in prop::collection::vec(any::<u8>(), 0..32),
        use_binary in any::<bool>(),
    ) {
        let fixture = hallmark_test::git::GitFixture::new().expect("fixture");
        let repo = fixture.init("assignment-pbt").expect("init");
        repo.write_text("README.md", "Hallmark assignment property\n")
            .expect("README");
        let base: Vec<String> = (0..8).map(|n| format!("base line {n}")).collect();
        repo.write_text("src/target.txt", &format!("{}\n", base.join("\n")))
            .expect("base file");
        repo.write_text("src/other.txt", "untouched\n").expect("other");
        repo.commit_all("base").expect("base commit");

        let target_bytes = if use_binary {
            binary.clone()
        } else {
            let mut body = lines.clone();
            body.extend(base.iter().cloned());
            let sep = if crlf { "\r\n" } else { "\n" };
            let mut text = body.join(sep);
            if final_newline {
                text.push_str(sep);
            }
            text.into_bytes()
        };
        repo.write_file("src/target.txt", &target_bytes).expect("modify target");
        let before = worktree_bytes(repo.path(), "src/target.txt");
        let other_before = worktree_bytes(repo.path(), "src/other.txt");
        prop_assert_eq!(bytes_digest(&before), bytes_digest(&target_bytes));

        let backend = Arc::new(GitBackend::new());
        let opened = block_on(backend.open(repo.path())).expect("open");
        let risk = RiskConfig::default();

        let assigned = changes::perform(
            Some(&backend),
            Some(&opened.id),
            &risk,
            RepoAction::Assign {
                lane_id: "lane-pbt".to_owned(),
                lane_title: "property lane".to_owned(),
                path: "src/target.txt".to_owned(),
                granularity: AssignmentGranularity::File,
                hunk_index: None,
                line_index: None,
                worktree_root: None,
            },
        );
        let record = match assigned {
            RepoEvent::Assigned(record) => record,
            other => prop_assert!(false, "expected Assigned, got {other:?}"),
        };
        prop_assert_eq!(record.backend, AssignmentBackend::GitIndex);
        prop_assert_eq!(worktree_bytes(repo.path(), "src/target.txt"), before);
        prop_assert_eq!(worktree_bytes(repo.path(), "src/other.txt"), other_before);
        prop_assert_eq!(staged_paths(repo.path()), vec!["src/target.txt".to_owned()]);

        let unassigned = changes::perform(
            Some(&backend),
            Some(&opened.id),
            &risk,
            RepoAction::Unassign {
                path: "src/target.txt".to_owned(),
                key: Some(record.key),
                granularity: AssignmentGranularity::File,
                staged_hunk_index: record.staged_hunk_index,
                staged_line_indices: record.staged_line_indices,
                worktree_root: None,
            },
        );
        prop_assert!(
            matches!(unassigned, RepoEvent::Unassigned { .. }),
            "expected Unassigned, got {unassigned:?}"
        );
        prop_assert_eq!(worktree_bytes(repo.path(), "src/target.txt"), before);
        prop_assert_eq!(worktree_bytes(repo.path(), "src/other.txt"), other_before);
        prop_assert!(
            staged_paths(repo.path()).is_empty(),
            "index must return to HEAD after unassignment"
        );
    }
}

#[test]
fn hunk_and_line_assign_unassign_preserve_working_tree_and_index() {
    let fixture = hallmark_test::git::GitFixture::new().expect("fixture");
    let repo = fixture.init("assignment-partial").expect("init");
    let original: String = (0..40)
        .map(|index| format!("line {index}\n"))
        .collect();
    repo.write_text("src/lane.rs", &original).expect("base file");
    repo.commit_all("base").expect("base commit");

    let mut modified = original.clone();
    modified.insert_str(0, "pub fn first_hunk() {}\n");
    modified.push_str("pub fn second_hunk() {}\n");
    repo.write_text("src/lane.rs", &modified).expect("two hunks");
    let before = worktree_bytes(repo.path(), "src/lane.rs");

    let backend = Arc::new(GitBackend::new());
    let opened = block_on(backend.open(repo.path())).expect("open");
    let partial = PartialStaging::new(Arc::clone(backend.pool()));
    let diff = block_on(partial.unstaged_diff(repo.path())).expect("unstaged diff");
    let file = diff.file("src/lane.rs").expect("file diff");
    assert_eq!(file.hunks.len(), 2);

    for granularity in [AssignmentGranularity::Hunk, AssignmentGranularity::Line] {
        let line_index = if granularity == AssignmentGranularity::Line {
            Some(0)
        } else {
            None
        };
        let assigned = changes::perform(
            Some(&backend),
            Some(&opened.id),
            &RiskConfig::default(),
            RepoAction::Assign {
                lane_id: "lane-partial".to_owned(),
                lane_title: "partial lane".to_owned(),
                path: "src/lane.rs".to_owned(),
                granularity,
                hunk_index: Some(0),
                line_index,
                worktree_root: None,
            },
        );
        let RepoEvent::Assigned(record) = assigned else {
            panic!("expected Assigned for {granularity:?}, got {assigned:?}");
        };
        assert_eq!(worktree_bytes(repo.path(), "src/lane.rs"), before);
        assert_eq!(staged_paths(repo.path()), vec!["src/lane.rs".to_owned()]);
        let staged_diff = block_on(partial.staged_diff(repo.path())).expect("staged diff");
        let staged_text = format!("{:?}", staged_diff);
        if granularity == AssignmentGranularity::Hunk {
            assert!(staged_text.contains("pub fn first_hunk()"));
            assert!(!staged_text.contains("pub fn second_hunk()"));
        } else {
            assert!(staged_text.contains("pub fn first_hunk()"));
            assert!(!staged_text.contains("pub fn second_hunk()"));
        }

        let unassigned = changes::perform(
            Some(&backend),
            Some(&opened.id),
            &RiskConfig::default(),
            RepoAction::Unassign {
                path: "src/lane.rs".to_owned(),
                key: Some(record.key),
                granularity,
                staged_hunk_index: record.staged_hunk_index,
                staged_line_indices: record.staged_line_indices,
                worktree_root: None,
            },
        );
        assert!(
            matches!(unassigned, RepoEvent::Unassigned { .. }),
            "expected Unassigned for {granularity:?}, got {unassigned:?}"
        );
        assert_eq!(worktree_bytes(repo.path(), "src/lane.rs"), before);
        assert!(
            staged_paths(repo.path()).is_empty(),
            "index must be clean after {granularity:?} unassign"
        );
    }
}

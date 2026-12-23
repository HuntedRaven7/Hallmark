//! Unit and property-based checks for the `gix` history graph.
//!
//! The property tests compare our graph's commit order, parent edges and drawn lane topology with
//! `git log --graph --date-order` on real generated repositories containing branches and merges.

#![forbid(unsafe_code)]

use hallmark_git::history::{GraphJunction, HistoryFilter, HistoryGraph, LoadOptions};
use hallmark_test::git::{GitFixture, GitRepo};
use hallmark_test::proptest::prelude::*;

/// Parses the commit rows of `git log --graph --date-order` into `(oid, parents)` in drawn order.
///
/// Graph drawing characters (`*`, `|`, `/`, `\`, `-`, `_`, `.`) contain no hex digits, so the
/// first hex digit starts `%H %P` on every commit row, including merge/branch junction lines.
fn git_graph_topology(repo: &GitRepo) -> Vec<(String, Vec<String>)> {
    let out = repo
        .git([
            "log",
            "--graph",
            "--date-order",
            "--format=%H %P",
            "HEAD",
            "--all",
        ])
        .expect("git log --graph");
    let mut rows = Vec::new();
    for line in out.stdout.lines() {
        let Some(start) = line.find(|c: char| c.is_ascii_hexdigit()) else {
            continue;
        };
        let mut parts = line[start..].split_whitespace();
        let Some(oid) = parts.next() else {
            continue;
        };
        if oid.len() != 40 || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        rows.push((oid.to_owned(), parts.map(str::to_owned).collect()));
    }
    rows
}

/// Creates a repo with `branches` feature branches merged back into `main`.
fn branched_repo(fixture: &GitFixture, name: &str, branches: usize) -> GitRepo {
    let repo = fixture.init(name).expect("init");
    repo.write_text("README.md", "base\n")
        .expect("write README");
    repo.commit_all("base: README").expect("base commit");

    for i in 0..branches {
        let side = format!("feature-{i}");
        repo.create_branch(&side).expect("create branch");
        repo.checkout(&side).expect("checkout side");
        repo.write_text(
            format!("src/feature_{i}.rs"),
            &format!("pub fn feature_{i}() {{}}\n"),
        )
        .expect("write feature file");
        repo.commit_all(&format!("feature {i}: add module"))
            .expect("feature commit");

        repo.checkout("main").expect("checkout main");
        repo.write_text(format!("docs/note_{i}.md"), &format!("note {i}\n"))
            .expect("write docs");
        repo.commit_all(&format!("main: document {i}"))
            .expect("main commit");
        let outcome = repo.merge(&side).expect("merge side");
        assert!(
            format!("{outcome:?}").contains("Clean"),
            "expected clean merge: {outcome:?}"
        );
    }
    repo
}

/// Verifies that every parent drawn on a branch lane is eventually reached by a commit marker.
fn assert_lane_edges(graph: &HistoryGraph) {
    let positions: std::collections::HashMap<&str, (usize, usize)> = graph
        .nodes
        .iter()
        .enumerate()
        .map(|(row, node)| (node.id.as_str(), (row, node.lane)))
        .collect();

    for (row, node) in graph.nodes.iter().enumerate() {
        let mut assigned = vec![node.lane];
        for junction in &node.junctions {
            match *junction {
                GraphJunction::Branch { to_lane } | GraphJunction::Merge { from_lane: to_lane } => {
                    assigned.push(to_lane);
                }
            }
        }
        let first_parent_merged = node
            .junctions
            .iter()
            .any(|j| matches!(j, GraphJunction::Merge { .. }));
        for (parent_index, parent) in node.parents.iter().enumerate() {
            let Some(&(parent_row, parent_lane)) = positions.get(parent.as_str()) else {
                continue;
            };
            assert!(
                parent_row > row,
                "parent {} must be drawn below child {}",
                node.short_id,
                parent
            );
            assert!(
                assigned.contains(&parent_lane),
                "parent {} of {} is drawn in lane {}, not among {:?}",
                parent,
                node.short_id,
                parent_lane,
                assigned
            );
            if parent_index == 0 && !first_parent_merged {
                assert_eq!(
                    parent_lane, node.lane,
                    "first parent of {} should continue in its lane",
                    node.short_id
                );
            }
        }
    }
}

#[test]
fn graph_from_gix_matches_git_log_graph_on_branched_history() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = branched_repo(&fixture, "branched", 3);
    let graph = HistoryGraph::from_repo(repo.path()).expect("gix graph");

    let git_rows = git_graph_topology(&repo);
    assert_eq!(graph.nodes.len(), git_rows.len());
    for (node, (oid, parents)) in graph.nodes.iter().zip(&git_rows) {
        assert_eq!(node.id, *oid, "commit order diverged from git log --graph");
        assert_eq!(
            node.parents, *parents,
            "parent topology for {}",
            node.short_id
        );
        assert_eq!(node.short_id, oid[..7]);
    }
    assert!(graph.nodes.iter().any(|n| n.is_merge()));
    assert!(graph.nodes.iter().any(|n| !n.refs.is_empty()));
    assert!(
        graph.lanes >= 2,
        "expected multiple lanes, got {}",
        graph.lanes
    );
    graph.validate_topology().expect("topology invariants");
    assert_lane_edges(&graph);
}

#[test]
fn filters_by_author_path_and_message() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("filters").expect("init");
    repo.write_text("src/main.rs", "fn main() {}\n")
        .expect("write");
    repo.stage_all().expect("stage");
    repo.git([
        "commit",
        "-q",
        "--author",
        "Ada <ada@hallmark.invalid>",
        "-m",
        "add entry point",
    ])
    .expect("commit Ada");
    repo.write_text("docs/guide.md", "guide\n").expect("write");
    repo.stage_all().expect("stage");
    repo.git([
        "commit",
        "-q",
        "--author",
        "Grace <grace@hallmark.invalid>",
        "-m",
        "write docs",
    ])
    .expect("commit Grace");

    let mut graph = HistoryGraph::from_repo_with_options(
        repo.path(),
        LoadOptions {
            include_paths: true,
            ..LoadOptions::default()
        },
    )
    .expect("graph");
    let git_rows = git_graph_topology(&repo);
    assert_eq!(graph.nodes.len(), git_rows.len());

    let ada = graph.filter(&HistoryFilter {
        author: "ada".into(),
        ..HistoryFilter::default()
    });
    assert_eq!(ada.len(), 1);
    assert_eq!(graph.nodes[ada[0]].author, "Ada");

    let docs = graph.filter(&HistoryFilter {
        path: "docs/".into(),
        ..HistoryFilter::default()
    });
    assert_eq!(docs.len(), 1);
    assert!(graph.nodes[docs[0]].message.contains("docs"));

    let entry = graph.filter(&HistoryFilter {
        message: "ENTRY".into(),
        ..HistoryFilter::default()
    });
    assert_eq!(entry.len(), 1);
    assert!(
        graph.nodes[entry[0]]
            .changed_paths
            .iter()
            .any(|p| p == "src/main.rs")
    );

    // Also exercise the deferred path-loading route.
    for node in &mut graph.nodes {
        node.changed_paths.clear();
    }
    graph.attach_paths(repo.path()).expect("attach paths");
    let main_rs = graph.filter(&HistoryFilter {
        path: "main.rs".into(),
        ..HistoryFilter::default()
    });
    assert_eq!(main_rs.len(), 1);
}

#[test]
fn synthetic_graph_scales_to_100k_commits() {
    let graph = HistoryGraph::synthetic(120_000);
    assert_eq!(graph.nodes.len(), 120_000);
    assert!(graph.lanes >= 2);
    graph.validate_topology().expect("synthetic topology");
    let hits = graph.filter(&HistoryFilter {
        author: "grace".into(),
        path: "src/history.rs".into(),
        message: "graph".into(),
    });
    assert!(!hits.is_empty() && hits.len() < 5_000);
    assert_lane_edges(&graph);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(12))]

    #[test]
    fn graph_topology_matches_git_log_graph(branches in 1usize..=4) {
        let fixture = GitFixture::new().expect("fixture");
        let repo = branched_repo(&fixture, "prop", branches);
        let graph = HistoryGraph::from_repo(repo.path()).expect("gix graph");
        let git_rows = git_graph_topology(&repo);

        prop_assert_eq!(graph.nodes.len(), git_rows.len());
        for (node, (oid, parents)) in graph.nodes.iter().zip(&git_rows) {
            prop_assert_eq!(&node.id, oid);
            prop_assert_eq!(&node.parents, parents);
        }
        graph.validate_topology().expect("valid topology");
        assert_lane_edges(&graph);
    }
}

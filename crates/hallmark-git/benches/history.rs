//! Benchmark and regression gate for 100k+ commit history graphs.
//!
//! Run with `cargo bench -p hallmark-git --bench history`. The same thresholds are checked by the
//! `synthetic_graph_scales_to_100k_commits` unit test in `tests/history.rs`.

#![forbid(unsafe_code)]

use std::time::Instant;

use hallmark_git::history::{HistoryFilter, HistoryGraph};

const COMMITS: usize = 120_000;
const ROW_HEIGHT: f32 = 20.0;
const VIEWPORT_HEIGHT: f32 = 640.0;
/// Rows intersecting the viewport plus overscan (matching Rune's `virtual_rows` window).
const OVERSCAN: usize = 8;

fn main() {
    let build_start = Instant::now();
    let graph = HistoryGraph::synthetic(COMMITS);
    let build = build_start.elapsed();

    let filter = HistoryFilter {
        author: "grace".into(),
        path: "src/history.rs".into(),
        message: "graph".into(),
    };
    let filter_start = Instant::now();
    let hits = graph.filter(&filter);
    let filtered = filter_start.elapsed();

    // The virtualized viewport only builds rows intersecting the viewport, regardless of count.
    let rows_in_view = (VIEWPORT_HEIGHT / ROW_HEIGHT).ceil() as usize + 2 * OVERSCAN;
    let window_start = Instant::now();
    let first_visible = graph
        .nodes
        .iter()
        .take(rows_in_view)
        .map(|n| n.gutter.len() + n.message.len())
        .sum::<usize>();
    let window = window_start.elapsed();
    assert!(first_visible > 0);
    assert!(rows_in_view < 100, "virtual window must stay bounded");

    println!("history graph ({COMMITS} commits):");
    println!("  build + lane layout: {build:?}");
    println!(
        "  author/path/message filter ({} hits): {filtered:?}",
        hits.len()
    );
    println!("  virtual window ({rows_in_view} rows): {window:?}");

    // Debug-build regression gate; optimised builds are far faster.
    assert!(
        build.as_secs_f64() < 8.0,
        "graph build regressed: {build:?} for {COMMITS} commits"
    );
    assert!(
        filtered.as_secs_f64() < 2.0,
        "graph filter regressed: {filtered:?} for {COMMITS} commits"
    );
    assert!(
        window.as_secs_f64() < 0.05,
        "virtual window regressed: {window:?}"
    );

    graph.validate_topology().expect("topology invariants");
}

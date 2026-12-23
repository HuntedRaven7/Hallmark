//! Benchmark and responsiveness regression gate for #49's CI logs viewer.
//!
//! Auto-discovered by Cargo as a bench target (libtest harness). Run with
//! `cargo bench -p hallmark-forge --bench ci_logs`. The same assertions are compiled by
//! `cargo clippy --workspace --all-targets` in CI.

#![forbid(unsafe_code)]

use std::time::Instant;

use hallmark_forge::github::checks::{CiLogView, LogViewport, SearchOptions};

const LINES: usize = 200_000;
const VIEWPORT_ROWS: usize = 60;
const TOKEN: &str = "ghu_bench_example_token_not_a_secret";

#[test]
fn large_log_parsing_search_and_viewport_stay_fast() {
    let mut raw = String::with_capacity(LINES * 64);
    raw.push_str("##[group]Run cargo test --workspace\n");
    for i in 0..LINES {
        raw.push_str(&format!(
            "2026-12-22T09:00:00Z \x1b[32mtest case_{i} ... ok\x1b[0m token={TOKEN}\n"
        ));
        if i == LINES / 2 {
            raw.push_str("##[endgroup]\n##[group]Collect failures\n");
        }
    }
    raw.push_str("##[error]1 test failed\n##[endgroup]\n");

    let secrets = [TOKEN];
    let start = Instant::now();
    let mut view = CiLogView::parse("9001", &raw, &secrets, false);
    let parse = start.elapsed();

    let search_start = Instant::now();
    let hits = view.search(
        "case_199999",
        SearchOptions {
            case_sensitive: false,
            max_matches: 10,
        },
    );
    let search = search_start.elapsed();

    let viewport_start = Instant::now();
    let rows = view.viewport_rows(LogViewport::new(0, VIEWPORT_ROWS));
    let viewport = viewport_start.elapsed();

    assert_eq!(rows.len(), VIEWPORT_ROWS);
    let toggle_start = Instant::now();
    assert!(view.toggle_step(0, true));
    let collapsed_rows = view.visible_rows().len();
    let toggle = toggle_start.elapsed();

    println!("CI logs ({LINES} lines, {} bytes):", raw.len());
    println!("  parse + ANSI + redaction: {parse:?}");
    println!("  search ({} hits): {search:?}", hits.len());
    println!("  virtual viewport ({VIEWPORT_ROWS} rows): {viewport:?}");
    println!("  collapse step ({collapsed_rows} visible rows): {toggle:?}");

    assert_eq!(view.lines.len(), LINES + 5);
    assert_eq!(view.steps.len(), 2);
    assert_eq!(hits.len(), 1);
    assert!(!format!("{:?}", view).contains(TOKEN));
    assert!(collapsed_rows < 10);

    // Debug-build regression gates; optimized builds are substantially faster.
    assert!(
        parse.as_secs_f64() < 10.0,
        "log parsing regressed: {parse:?}"
    );
    assert!(
        search.as_secs_f64() < 2.0,
        "log search regressed: {search:?}"
    );
    assert!(
        viewport.as_secs_f64() < 2.0,
        "viewport slicing regressed: {viewport:?}"
    );
    assert!(
        toggle.as_secs_f64() < 2.0,
        "step collapse regressed: {toggle:?}"
    );
}

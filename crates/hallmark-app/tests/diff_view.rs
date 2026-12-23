//! Headless Rune E2E checks for the shared diff viewer and visual history graph.
//!
//! Snapshots are generated into a temporary directory and validated as real PNGs; mode/toggle
//! transitions must produce visibly different pixels, and the element tree is asserted for
//! accessibility keys, roles and labels. Cross-OS font rasterisation differs, so no binary
//! baseline PNG is committed.

#![forbid(unsafe_code)]

use std::path::Path;

use hallmark_app::history::HistoryState;
use hallmark_app::{State, headless_runtime};
use hallmark_git::history::{HistoryFilter, HistoryGraph, LoadOptions};
use hallmark_test::git::GitFixture;
use hallmark_test::headless::{HeadlessApp, InputScript, assert_png_diff, assert_png_size};
use rune::{Key, KeyEvent, Mods};

fn script_path(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("scripts/smoke")
        .join(name)
}

#[test]
fn diff_viewer_renders_unified_and_side_by_side_png_snapshots() {
    let app = HeadlessApp::discover().expect("built hallmark-app binary");
    let root = std::env::temp_dir().join(format!("hallmark-diff-e2e-{}", std::process::id()));
    let unified = app
        .clone()
        .size(900, 640)
        .capture(&root.join("unified"))
        .expect("unified capture");
    let png = unified.png().expect("unified PNG");
    assert_png_size(&png.path, 1800, 1280).expect("Rune scale 2");
    let tree = unified.tree().expect("unified element tree");
    tree.assert_no_warnings().expect("no layout warnings");
    for key in [
        "diff-viewer",
        "diff-controls",
        "diff-mode-toggle",
        "diff-whitespace-toggle",
        "diff-crlf-toggle",
        "diff-syntax-toggle",
        "diff-word-toggle",
        "diff-viewport",
        "diff-rows",
        "diff-line-0",
        "diff-annotation-count",
    ] {
        tree.assert_key(key).expect("key present");
    }
    tree.assert_text_contains("diff-mode-toggle", "Unified")
        .expect("unified mode label");

    let mut script = InputScript::new();
    script.step(serde_json::json!({"t": 0.1, "type": "shortcut", "chord": "mod+d"}));
    let side = app
        .clone()
        .size(900, 640)
        .run_script(&script, &root.join("side-by-side"))
        .expect("side-by-side capture");
    let side_tree = side.tree().expect("side-by-side tree");
    side_tree.assert_key("diff-left-2").expect("left gutter");
    side_tree.assert_key("diff-right-2").expect("right gutter");
    side_tree
        .assert_text_contains("diff-mode-toggle", "Side-by-side")
        .expect("side-by-side mode label");
    assert_png_diff(&side.snap_path, &unified.snap_path).expect("mode toggle changes PNG");

    // Whitespace, CRLF and syntax toggles each change the rendered pixels.
    let mut toggles = InputScript::new();
    toggles
        .step(serde_json::json!({"t": 0.1, "type": "shortcut", "chord": "mod+shift+w"}))
        .step(serde_json::json!({"t": 0.2, "type": "shortcut", "chord": "mod+shift+m"}))
        .step(serde_json::json!({"t": 0.3, "type": "shortcut", "chord": "mod+shift+s"}));
    let styled = app
        .run_script(&toggles, &root.join("toggles"))
        .expect("toggles capture");
    assert_png_diff(&styled.snap_path, &unified.snap_path).expect("toggles change PNG");
    let styled_tree = styled.tree().expect("toggles tree");
    styled_tree
        .assert_text_contains("view-status", "Toggle syntax highlighting")
        .expect("syntax toggle command status");
}

#[test]
fn history_graph_renders_png_and_live_filters() {
    let app = HeadlessApp::discover().expect("built hallmark-app binary");
    let root = std::env::temp_dir().join(format!("hallmark-history-e2e-{}", std::process::id()));
    let base = app
        .clone()
        .size(900, 640)
        .capture(&root.join("base"))
        .expect("base capture");
    assert_png_size(&base.png().expect("base PNG").path, 1800, 1280).expect("size");

    let mut open = InputScript::new();
    open.step(serde_json::json!({"t": 0.1, "type": "shortcut", "chord": "mod+3"}));
    let history = app
        .clone()
        .size(900, 640)
        .run_script(&open, &root.join("history"))
        .expect("history capture");
    let tree = history.tree().expect("history tree");
    tree.assert_no_warnings().expect("no layout warnings");
    for key in [
        "history-graph",
        "history-controls",
        "history-author-input",
        "history-path-input",
        "history-message-input",
        "history-clear-filters",
        "history-viewport",
        "history-rows",
        "history-row-0",
        "history-gutter-0",
        "history-match-count",
    ] {
        tree.assert_key(key).expect("history key present");
    }
    tree.assert_text_contains("history-match-count", "2000/2000 commits")
        .expect("unfiltered history count");
    assert_png_diff(&history.snap_path, &base.snap_path).expect("history view changes PNG");

    // Focus message search (mod+f), type a substring and check the filter narrows rows.
    let mut filter = InputScript::new();
    filter
        .step(serde_json::json!({"t": 0.1, "type": "shortcut", "chord": "mod+3"}))
        .step(serde_json::json!({"t": 0.2, "type": "shortcut", "chord": "mod+f"}))
        .text(0.3, "refactor");
    let filtered = app
        .run_script(&filter, &root.join("filtered"))
        .expect("filtered capture");
    let filtered_tree = filtered.tree().expect("filtered tree");
    filtered_tree
        .assert_text_contains("history-match-count", "/2000 commits")
        .expect("filtered count");
    let count_text = filtered_tree
        .text_for_key("history-match-count")
        .unwrap_or("");
    assert!(
        !count_text.starts_with("2000/"),
        "filter should reduce commit count: {count_text}"
    );
    assert_png_diff(&filtered.snap_path, &history.snap_path).expect("filter changes PNG");
}

#[test]
fn real_gix_graph_renders_branches_and_merges_in_headless_runtime() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("viewer-history").expect("init");
    repo.write_text("src/main.rs", "fn main() {}\n")
        .expect("write");
    repo.commit_all("base: main").expect("commit");
    repo.create_branch("feature").expect("branch");
    repo.checkout("feature").expect("checkout");
    repo.write_text("src/feature.rs", "pub fn feature() {}\n")
        .expect("write");
    repo.commit_all("add feature").expect("commit");
    repo.checkout("main").expect("checkout");
    repo.write_text("docs/readme.md", "docs\n").expect("write");
    repo.commit_all("update docs").expect("commit");
    repo.merge("feature").expect("merge");

    let graph = HistoryGraph::from_repo_with_options(
        repo.path(),
        LoadOptions {
            include_paths: true,
            ..LoadOptions::default()
        },
    )
    .expect("gix graph");
    assert!(graph.nodes.iter().any(|n| n.is_merge()));
    assert!(graph.lanes >= 2);

    let mut state = State::new(100);
    let mut history = HistoryState::new(0);
    history.set_graph(graph);
    state.history = history;
    let mut rt = headless_runtime(state);
    assert!(
        rt.find("history-viewport").is_none(),
        "Changes view is default"
    );

    rt.key(KeyEvent {
        key: Key::Command('3'),
        mods: Mods::CMD,
    });
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("history-viewport").is_some());
    assert!(rt.find("history-gutter-0").is_some());
    let tree = rt.accessibility_json().to_string();
    assert!(tree.contains("update docs"), "tree: {tree}");

    rt.state.history.set_filter(HistoryFilter {
        path: "src/feature.rs".into(),
        ..HistoryFilter::default()
    });
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
    assert_eq!(rt.state.history.row_count(), 1);
    assert!(rt.find("history-row-0").is_some());
    assert!(rt.find("history-row-1").is_none());
}

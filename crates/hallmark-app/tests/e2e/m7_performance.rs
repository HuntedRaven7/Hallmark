//! M7 Workspace UI — performance regression assertions (#135).
//!
//! Verifies bounded virtualization of lanes, commit rails and 30+ session tabs, tab switching
//! and huge-diff streaming in the focus pane using headless PNG dimensions, zero layout warnings,
//! and element-tree keys/text/node counts (no committed host PNG baselines).

#![forbid(unsafe_code)]

use std::fs;

use hallmark_test::headless::{
    HeadlessApp, HeadlessRun, InputScript, assert_png_diff, assert_png_size,
};
use serde_json::{Value, json};

use crate::common::{PNG_HEIGHT, PNG_WIDTH, app, capture};

const SCENARIO: &str = "m7-performance";
const NODE_LIMIT: usize = 1_200;

fn assert_capture(run: &HeadlessRun) {
    let tree = run.tree().expect("element tree");
    tree.assert_no_warnings().expect("no layout warnings");
    let png = run.png().expect("PNG snapshot");
    assert_png_size(&png.path, PNG_WIDTH, PNG_HEIGHT).expect("Rune scale 2");
    assert!(
        tree.elements.len() < NODE_LIMIT,
        "mounted element tree must stay bounded: {}",
        tree.elements.len()
    );
}

fn script_capture(
    builder: &HeadlessApp,
    name: &str,
    steps: &InputScript,
    frames: usize,
) -> HeadlessRun {
    let out = crate::common::artifact_root(SCENARIO).join(name);
    fs::create_dir_all(&out).expect("create output dir");
    let script_path = out.join("script.json");
    steps.write(&script_path).expect("write script");
    builder
        .clone()
        .script_file(&script_path)
        .frames(frames)
        .every(5)
        .capture(&out)
        .expect("headless capture")
}

fn key_press(t: f64, name: &str, cmd: bool, shift: bool, alt: bool) -> Value {
    json!({"t": t, "type": "key", "name": name, "cmd": cmd, "shift": shift, "alt": alt})
}

fn board_app(tabs: usize) -> HeadlessApp {
    app()
        .arg("--hallmark-tabs")
        .arg(tabs.to_string())
        .arg("--hallmark-view")
        .arg("lane-board")
}

#[test]
fn m7_performance_36_tabs_and_lane_board_mount_bounded_nodes() {
    let builder = board_app(36);
    let initial = capture(&builder, SCENARIO, "36-tabs");
    assert_capture(&initial);
    let tree = initial.tree().expect("36-tab tree");
    for key in [
        "session-tab-strip",
        "session-tabs-viewport",
        "session-tabs-columns",
        "lane-board",
        "lane-board-lanes-viewport",
        "lane-board-lanes-rows",
        "lane-board-unassigned-viewport",
        "lane-board-unassigned-rows",
        "lane-commit-rail-0",
        "lane-commit-rail-stroke-0",
        "lane-commit-empty-0",
    ] {
        tree.assert_key(key).expect("ADR 0001 nesting key");
    }
    assert!(
        tree.assert_any_text("36 session tabs").is_ok(),
        "demo session count status missing"
    );
    let mounted_tabs = tree
        .keys()
        .into_iter()
        .filter(|k| k.starts_with("session-tab-demo-"))
        .count();
    assert!(
        mounted_tabs > 0 && mounted_tabs < 20,
        "virtual_cols must bound mounted tabs with 36 open: {mounted_tabs}"
    );
    let lane_cards = tree
        .keys()
        .into_iter()
        .filter(|k| k.starts_with("lane-card-"))
        .count();
    assert!(
        lane_cards > 0 && lane_cards < 10,
        "lanes bounded: {lane_cards}"
    );
}

#[test]
fn m7_performance_tab_switching_and_scrolling_stay_bounded() {
    let builder = board_app(36);
    let initial = capture(&builder, SCENARIO, "switch-initial");
    assert_capture(&initial);

    let mut steps = InputScript::new();
    steps
        .step(key_press(0.10, "2", true, false, true))
        .step(key_press(0.25, "Right", false, false, true))
        .step(key_press(0.40, "9", true, false, true))
        .wheel(0.55, "lane-board-lanes-viewport", 0.0, -2_000.0);
    let switched = script_capture(&builder, "switch", &steps, 70);
    assert_capture(&switched);
    let tree = switched.tree().expect("switched tree");
    assert!(
        tree.assert_any_text("Session tab:").is_ok(),
        "switching tabs should report the active session"
    );
    assert_png_diff(
        &initial.png().expect("initial").path,
        &switched.png().expect("switched").path,
    )
    .expect("tab switching and scrolling should change the render");
}

#[test]
fn m7_performance_focus_pane_huge_diff_streams_bounded_nodes() {
    let builder = app()
        .arg("--hallmark-view")
        .arg("focus")
        .arg("--hallmark-tabs")
        .arg("36")
        .arg("--hallmark-huge-diff")
        .arg("120000");
    let initial = capture(&builder, SCENARIO, "huge-focus");
    assert_capture(&initial);
    let tree = initial.tree().expect("huge focus tree");
    for key in [
        "focus-huge-diff-viewer",
        "focus-huge-diff-viewport",
        "focus-huge-diff-rows",
        "focus-huge-diff-stats",
    ] {
        tree.assert_key(key).expect("streaming focus key");
    }
    tree.assert_text_contains("focus-huge-diff-stats", "120000 rows")
        .expect("streaming row count");
    let mounted = tree
        .keys()
        .into_iter()
        .filter(|k| k.starts_with("focus-huge-diff-line-"))
        .count();
    assert!(
        mounted > 0 && mounted <= hallmark_app::huge_diff::MAX_MOUNTED_ROWS,
        "huge diff window must stay bounded: {mounted}"
    );
    assert!(tree.by_key("focus-huge-diff-line-119999").is_none());

    let scrolled = script_capture(
        &builder,
        "huge-focus-scroll",
        InputScript::new().wheel(0.10, "focus-huge-diff-viewport", 0.0, -1_600.0),
        60,
    );
    assert_capture(&scrolled);
    let scrolled_rows = scrolled
        .tree()
        .expect("scrolled tree")
        .keys()
        .into_iter()
        .filter(|k| k.starts_with("focus-huge-diff-line-"))
        .count();
    assert!(
        scrolled_rows > 0 && scrolled_rows <= hallmark_app::huge_diff::MAX_MOUNTED_ROWS,
        "huge diff window must stay bounded after scroll: {scrolled_rows}"
    );
    assert_png_diff(
        &initial.png().expect("initial").path,
        &scrolled.png().expect("scrolled").path,
    )
    .expect("scrolling the streaming diff changes the PNG");
}

//! M7 Workspace UI — Focus pane: staged/unstaged/outgoing diff, side-by-side review,
//! gutter annotations, reviewed marks, lane selection and huge-diff streaming (#125).
//!
//! Assertions target PNG dimensions, zero layout warnings, element-tree keys/text and dynamic
//! properties (focused state, mounted row counts) rather than host-specific PNG baselines.

#![forbid(unsafe_code)]

use std::fs;

use hallmark_test::git::GitFixture;
use hallmark_test::headless::{
    HeadlessApp, HeadlessRun, InputScript, assert_png_diff, assert_png_size,
};
use serde_json::{Value, json};

use crate::common::{PNG_HEIGHT, PNG_WIDTH, app, script};

const SCENARIO: &str = "m7-focus-pane";

fn assert_capture(run: &HeadlessRun) {
    let tree = run.tree().expect("element tree");
    tree.assert_no_warnings().expect("no layout warnings");
    let png = run.png().expect("PNG");
    assert_png_size(&png.path, PNG_WIDTH, PNG_HEIGHT).expect("Rune scale 2");
}

fn focus_app(repo: &std::path::Path) -> HeadlessApp {
    app()
        .env("HALLMARK_REPO", repo)
        .arg("--hallmark-view")
        .arg("focus")
        .arg("--hallmark-tabs")
        .arg("2")
}

fn key_press(t: f64, name: &str, cmd: bool, shift: bool, alt: bool) -> Value {
    json!({"t": t, "type": "key", "name": name, "cmd": cmd, "shift": shift, "alt": alt})
}

fn raw_tree(run: &HeadlessRun) -> Value {
    serde_json::from_str(&fs::read_to_string(&run.tree_path).expect("tree.json"))
        .expect("valid tree JSON")
}

fn focused_key(run: &HeadlessRun) -> Option<String> {
    raw_tree(run)["elements"]
        .as_array()
        .and_then(|elements| {
            elements
                .iter()
                .find(|element| element["focused"].as_bool().unwrap_or(false))
        })
        .and_then(|element| element["key"].as_str().map(str::to_owned))
}

fn script_capture(
    builder: HeadlessApp,
    name: &str,
    steps: &InputScript,
    frames: usize,
) -> HeadlessRun {
    let out = crate::common::artifact_root(SCENARIO).join(name);
    fs::create_dir_all(&out).expect("create output dir");
    let script_path = out.join("script.json");
    steps.write(&script_path).expect("write script");
    builder
        .script_file(&script_path)
        .frames(frames)
        .every(5)
        .capture(&out)
        .expect("headless capture")
}

fn setup_repo(fixture: &GitFixture, name: &str) -> hallmark_test::git::GitRepo {
    let remote = fixture
        .bare_remote(&format!("{name}-origin.git"))
        .expect("bare remote");
    let repo = fixture.clone_remote(&remote, name).expect("clone");
    let base: String = (0..40).map(|i| format!("line {i}\n")).collect();
    repo.write_text("src/lib.rs", &base).expect("write src");
    repo.write_text("tests/legacy.rs", "#[test] fn old() {}\n")
        .expect("write test");
    repo.commit_all("base").expect("commit base");
    repo.push("origin", "main").expect("push base");
    repo.fetch("origin").expect("fetch");
    repo.set_upstream("main", "origin").expect("upstream");

    // One outgoing commit that deletes a test (produces a risk flag in the outgoing diff).
    repo.delete_file("tests/legacy.rs").expect("delete test");
    repo.commit_all("delete stale test")
        .expect("commit outgoing");

    // A staged edit and a separate unstaged edit so both sections have real diffs.
    repo.write_text("src/lib.rs", &base.replace("line 1\n", "line 1 staged\n"))
        .expect("edit staged");
    repo.stage("src/lib.rs").expect("stage");
    repo.write_text("README.md", "# Focus pane\n")
        .expect("write readme");

    // Wildcard agent finding anchored to the added line so it renders in the gutter on every diff.
    let findings = json!({
        "findings": {
            "findings": [{
                "id": "finding-focus-1",
                "source_agent": "codex",
                "severity": "warning",
                "location": {
                    "path": "tests/legacy.rs",
                    "side": "old",
                    "old_line": 1,
                    "new_line": null,
                    "end_old_line": null,
                    "end_new_line": null,
                    "hunk_index": 0
                },
                "message": "Check the deleted test",
                "diff_key": "*"
            }]
        }
    });
    repo.write_text(".hallmark/agent-review.json", &findings.to_string())
        .expect("write agent findings");
    repo
}

#[test]
fn m7_focus_pane_board_sources_annotations_and_keyboard() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = setup_repo(&fixture, "m7-focus-board");
    let builder = focus_app(repo.path());

    let initial = crate::common::capture(&builder, SCENARIO, "board");
    assert_capture(&initial);
    let tree = initial.tree().expect("tree");
    for key in [
        "session-tab-strip",
        "lane-board",
        "unassigned-column",
        "unassigned-viewport",
        "lanes-column",
        "lanes-viewport",
        "focus-column",
        "focus-header",
        "focus-lane-title",
        "focus-source-staged",
        "focus-source-unstaged",
        "focus-source-outgoing",
        "focus-hunk-status",
        "focus-mark-reviewed",
        "focus-lane-select-0",
        "focus-commit-0-0",
        "diff-viewport",
        "diff-controls",
        "diff-mode-toggle",
        "diff-viewer",
    ] {
        tree.assert_key(key).expect("board key");
    }
    tree.assert_text("focus-source-unstaged", "Unstaged")
        .expect("default source");
    assert!(
        tree.keys().iter().any(|k| k.starts_with("diff-gutter-")),
        "mounted diff gutter expected"
    );

    // Selecting an outgoing commit switches the Focus pane to the outgoing diff with risk flags
    // and agent findings in the gutter.
    let commit = script_capture(
        builder.clone(),
        "select-commit",
        InputScript::new().tap(0.10, "focus-commit-0-0"),
        40,
    );
    assert_capture(&commit);
    let tree = commit.tree().expect("tree");
    tree.assert_text("focus-source-outgoing", "Outgoing")
        .expect("outgoing source selected");
    tree.assert_any_text("[F]").expect("risk flag in gutter");
    tree.assert_any_text("[C]")
        .expect("agent finding in gutter");
    assert_png_diff(
        &initial.png().expect("initial").path,
        &commit.png().expect("commit").path,
    )
    .expect("selection changes rendered diff");

    // Keyboard source switching, hunk review mark and side-by-side toggle via command registry.
    let reviewed = script_capture(
        builder.clone(),
        "reviewed-side-by-side",
        InputScript::new()
            .tap(0.10, "focus-source-outgoing")
            .step(key_press(0.20, "r", true, true, false))
            .step(key_press(0.30, "d", true, false, false)),
        60,
    );
    assert_capture(&reviewed);
    let tree = reviewed.tree().expect("tree");
    tree.assert_text_contains("focus-hunk-status", "[✓] reviewed")
        .expect("reviewed hunk status");
    tree.assert_text("diff-mode-toggle", "Side-by-side")
        .expect("side-by-side diff mode");
    assert!(
        tree.keys().iter().any(|k| k.starts_with("diff-reviewed-")),
        "reviewed gutter mark expected"
    );
    assert!(
        tree.keys().iter().any(|k| k.starts_with("diff-left-"))
            && tree.keys().iter().any(|k| k.starts_with("diff-right-")),
        "side-by-side cells expected"
    );
    tree.assert_any_text("[F]")
        .expect("risk flag in side-by-side gutter");
    tree.assert_any_text("[C]")
        .expect("agent finding in side-by-side gutter");

    // Keyboard focus moves cleanly between the three columns with alt+right / alt+left.
    let nav = script_capture(
        builder.clone(),
        "column-focus",
        InputScript::new()
            .step(key_press(0.10, "Right", false, false, true))
            .step(key_press(0.25, "Right", false, false, true))
            .step(key_press(0.40, "Left", false, false, true))
            .step(key_press(0.55, "Left", false, false, true)),
        70,
    );
    assert_capture(&nav);
    assert_eq!(
        focused_key(&nav).as_deref(),
        Some("diff-viewport"),
        "alt+right/alt+left should cycle keyboard focus between columns"
    );

    // Selecting a staged file from the Unassigned column narrows the Focus pane to that file.
    let file_select = script_capture(
        builder,
        "file-select",
        InputScript::new().tap(0.10, "focus-file-0"),
        40,
    );
    assert_capture(&file_select);
    let tree = file_select.tree().expect("tree");
    tree.assert_text("focus-source-staged", "Staged")
        .expect("staged source selected from unassigned column");
    tree.assert_any_text("src/lib.rs")
        .expect("selected staged file in focus diff");
}

#[test]
fn m7_focus_pane_streams_huge_diffs_automatically() {
    let builder = app()
        .arg("--hallmark-view")
        .arg("focus")
        .arg("--hallmark-huge-diff")
        .arg("120000");
    let initial = crate::common::capture(&builder, SCENARIO, "huge");
    assert_capture(&initial);
    let tree = initial.tree().expect("tree");
    for key in [
        "lane-board",
        "focus-column",
        "focus-huge-diff-viewer",
        "focus-huge-diff-viewport",
        "focus-huge-diff-rows",
        "focus-huge-diff-line-0",
        "focus-huge-diff-stats",
    ] {
        tree.assert_key(key).expect("huge focus key");
    }
    tree.assert_text_contains("focus-huge-diff-stats", "120000 rows")
        .expect("streaming row count");
    let mounted = tree
        .keys()
        .iter()
        .filter(|k| k.starts_with("focus-huge-diff-line-"))
        .count();
    assert!(
        mounted > 0 && mounted <= huge_diff_limit(),
        "bounded window: {mounted}"
    );
    assert!(tree.by_key("focus-huge-diff-line-119999").is_none());

    let scrolled = script_capture(
        builder,
        "huge-scroll",
        &script("m7_focus_huge_scroll.json"),
        60,
    );
    assert_capture(&scrolled);
    assert_png_diff(
        &initial.png().expect("initial").path,
        &scrolled.png().expect("scrolled").path,
    )
    .expect("scrolling the streaming diff changes the PNG");
}

fn huge_diff_limit() -> usize {
    hallmark_app::huge_diff::MAX_MOUNTED_ROWS
}

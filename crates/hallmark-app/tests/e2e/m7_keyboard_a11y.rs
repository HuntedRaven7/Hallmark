//! M7 Workspace UI — keyboard map, command palette integration and accessibility (#133).
//!
//! Drives headless Rune `--snap`, `--tree` and scripted keyboard input to verify the grouped
//! shortcut cheat sheet, accessible roles/labels/focus on tabs, lanes, commit cards and drag
//! handles, and keyboard-only alternatives for drag gestures on real Git fixtures.

use hallmark_test::git::GitFixture;
use hallmark_test::headless::HeadlessApp;

use crate::common::{app, assert_snapshot, capture, capture_script, has_command, repo_app};

const SCENARIO: &str = "m7-keyboard";

fn raw_tree_json(run: &hallmark_test::headless::HeadlessRun) -> String {
    std::fs::read_to_string(&run.tree_path).expect("read element tree")
}

fn tabs_app(count: usize) -> HeadlessApp {
    app().arg("--hallmark-tabs").arg(count.to_string())
}

fn roles(tree: &hallmark_test::headless::ElementTree) -> Vec<&str> {
    tree.elements
        .iter()
        .filter_map(|e| e.role.as_deref())
        .collect()
}

fn labels(tree: &hallmark_test::headless::ElementTree) -> Vec<&str> {
    tree.elements
        .iter()
        .filter_map(|e| e.label.as_deref())
        .collect()
}

#[test]
fn m7_grouped_keymap_cheat_sheet_and_command_registry() {
    let builder = tabs_app(4);
    let captured = capture_script(
        &builder,
        SCENARIO,
        "keymap",
        "m7_keyboard_keymap.json",
        60,
        5,
    );
    assert_snapshot(&captured, SCENARIO, "keymap");
    let tree = captured.tree().expect("keymap tree");
    tree.assert_text_contains("keymap-conflicts", "No key conflicts")
        .expect("no default chord conflicts");
    for key in [
        "keymap-viewport",
        "keymap-rows",
        "keymap-drag-alternatives",
        "keymap-group-session",
        "keymap-group-lane",
        "keymap-group-assignment",
        "keymap-group-absorb",
        "keymap-group-edit-mode",
        "keymap-group-timeline",
        "keymap-group-split",
        "keymap-row-tabs.move_left",
        "keymap-row-lane.focus_board",
        "keymap-row-lane.move_right",
        "keymap-row-assignment.to_lane",
        "keymap-row-absorb.into_commit",
        "keymap-row-edit_mode.enter",
        "keymap-row-timeline.next",
        "keymap-row-split.vertical",
    ] {
        tree.assert_key(key).expect("grouped keymap key");
    }
    let keymap_labels = labels(tree);
    for group in [
        "Session shortcuts",
        "Lane shortcuts",
        "Assignment shortcuts",
        "Absorb shortcuts",
        "Edit mode shortcuts",
        "Timeline shortcuts",
        "Split shortcuts",
        "Keyboard alternatives for drags",
    ] {
        assert!(
            keymap_labels.contains(&group),
            "missing keymap group {group:?}"
        );
    }
    assert!(
        keymap_labels
            .iter()
            .any(|l| l.contains("Focus lane board") && l.contains("lane.focus_board")),
        "keymap rows should expose command title, chord and id"
    );
    assert_eq!(
        tree.by_key("keymap-row-palette.open")
            .and_then(|e| e.focused),
        Some(true),
        "focused keymap row should be keyboard focusable"
    );
    assert!(
        roles(tree).contains(&"button"),
        "keymap rows are interactive buttons"
    );

    for command in [
        "tabs.new",
        "tabs.move_left",
        "tabs.move_right",
        "tabs.switch_9",
        "lane.focus_board",
        "lane.next",
        "lane.previous",
        "lane.move_left",
        "lane.move_right",
        "lane.apply",
        "lane.unapply",
        "assignment.focus_unassigned",
        "assignment.to_lane",
        "assignment.to_new_lane",
        "assignment.unassign",
        "absorb.into_commit",
        "absorb.confirm",
        "edit_mode.enter",
        "edit_mode.save",
        "edit_mode.cancel",
        "timeline.next",
        "timeline.previous",
        "timeline.undo",
        "split.horizontal",
        "split.vertical",
        "split.swap",
    ] {
        assert!(has_command(command), "command {command} is registered");
    }

    let initial = capture(&builder, SCENARIO, "tabs-a11y");
    assert_snapshot(&initial, SCENARIO, "tabs-a11y");
    let tab_labels = labels(initial.tree().expect("tabs tree"));
    assert!(
        tab_labels
            .iter()
            .any(|l| l.contains("drag handle") && l.contains("alt+shift+left")),
        "session tabs must announce their drag handle and keyboard alternative: {tab_labels:?}"
    );
}

#[test]
fn m7_accessible_lane_board_roles_labels_and_focus() {
    let builder = tabs_app(6);
    let captured = capture_script(
        &builder,
        SCENARIO,
        "lane-board",
        "m7_keyboard_lane_board.json",
        60,
        5,
    );
    assert_snapshot(&captured, SCENARIO, "lane-board");
    let tree = captured.tree().expect("lane board tree");
    for key in [
        "lane-board",
        "lane-board-banner",
        "lane-board-unassigned",
        "lane-board-lanes",
        "lane-board-focus",
        "lane-board-focus-status",
        "lane-drag-handle-0",
        "lane-drop-zone-0",
    ] {
        tree.assert_key(key).expect("lane board key");
    }
    for role in ["region", "listbox", "group", "button", "list", "status"] {
        assert!(
            roles(tree).contains(&role),
            "missing lane board accessibility role {role:?}"
        );
    }
    let labels = labels(tree);
    for expected in [
        "Accessible lane board",
        "Unassigned changes",
        "Lanes and commit rails",
        "Focus pane",
        "Drag handle for lane",
        "keyboard alternative",
        "Start a commit...",
    ] {
        assert!(
            labels.iter().any(|l| l.contains(expected)),
            "missing lane board label {expected:?}"
        );
    }
    assert_eq!(
        tree.by_key("lane-drag-handle-0").and_then(|e| e.focused),
        Some(true),
        "lane drag handle should accept keyboard focus"
    );
    assert!(
        tree.assert_any_text("Lane 2: Lane 01.1").is_ok(),
        "alt+right should advance the lane selection: {}",
        crate::common::tree_text(&captured)
    );

    let reordered = capture_script(
        &builder,
        SCENARIO,
        "tab-reorder",
        "m7_keyboard_tab_reorder.json",
        60,
        5,
    );
    assert_snapshot(&reordered, SCENARIO, "tab-reorder");
    assert!(
        reordered
            .tree()
            .expect("tab reorder tree")
            .assert_any_text("Moved session tab to position")
            .is_ok(),
        "alt+shift+right is the keyboard alternative for tab drag"
    );
}

#[test]
fn m7_command_palette_finds_and_executes_m7_commands() {
    let builder = app();
    let query = capture_script(
        &builder,
        SCENARIO,
        "palette-query",
        "m7_keyboard_palette_query.json",
        60,
        5,
    );
    assert_snapshot(&query, SCENARIO, "palette-query");
    let tree = query.tree().expect("palette query tree");
    tree.assert_key("command-palette").expect("palette");
    tree.assert_key("palette-results").expect("palette results");
    assert!(
        tree.keys()
            .iter()
            .any(|k| k.starts_with("palette-result-absorb.")),
        "fuzzy search should surface absorb commands: {:?}",
        tree.keys()
    );
    assert!(
        labels(tree)
            .iter()
            .any(|l| l.contains("[Absorb]") || l.contains("[Session]")),
        "palette options should include their command category"
    );

    let executed = capture_script(
        &builder,
        SCENARIO,
        "palette-execute",
        "m7_keyboard_palette_execute.json",
        60,
        5,
    );
    assert_snapshot(&executed, SCENARIO, "palette-execute");
    let executed_tree = executed.tree().expect("palette execute tree");
    executed_tree
        .assert_key("lane-board")
        .expect("Enter should execute the selected lane.focus_board command");
}

/// Creates a Git repo with one uncommitted file for keyboard assignment assertions.
fn dirty_repo_fixture() -> (GitFixture, std::path::PathBuf) {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("keyboard").expect("init repo");
    repo.write_text("README.md", "Hallmark keyboard fixture\n")
        .expect("write README");
    repo.commit_all("base: fixture").expect("base commit");
    repo.write_text("src/lane.rs", "pub fn lane() {}\n")
        .expect("uncommitted change");
    (fixture, repo.path().to_path_buf())
}

#[test]
fn m7_keyboard_alternatives_for_drags_on_a_real_repo() {
    let (_fixture, repo_path) = dirty_repo_fixture();
    let builder = repo_app(&repo_path, Some("changes"))
        .arg("--hallmark-tabs")
        .arg("2");
    let initial = capture(&builder, SCENARIO, "repo-initial");
    assert_snapshot(&initial, SCENARIO, "repo-initial");
    assert!(
        initial
            .tree()
            .expect("repo initial tree")
            .assert_any_text("src/lane.rs")
            .is_ok(),
        "unassigned file should be visible"
    );

    let board = capture_script(
        &builder,
        SCENARIO,
        "repo-lane-board",
        "m7_keyboard_repo_lane_board.json",
        60,
        5,
    );
    assert_snapshot(&board, SCENARIO, "repo-lane-board");
    let board_tree = board.tree().expect("repo lane board tree");
    for key in [
        "lane-board",
        "assignment-drag-handle-0",
        "assignment-row-0",
        "lane-drag-handle-0",
        "lane-drop-zone-0",
        "commit-drag-handle-0-0",
        "commit-card-0-0",
    ] {
        board_tree.assert_key(key).expect("repo lane board key");
    }
    let board_labels = labels(board_tree);
    for expected in [
        "Drag handle for unassigned change src/lane.rs",
        "Drag handle for lane",
        "Drag handle for commit",
        "Commit card",
        "keyboard alternative",
    ] {
        assert!(
            board_labels.iter().any(|l| l.contains(expected)),
            "missing lane board label {expected:?}"
        );
    }
    for role in ["option", "group", "button", "list"] {
        assert!(
            roles(board_tree).contains(&role),
            "missing repo lane board role {role:?}"
        );
    }
    assert_eq!(
        board_tree
            .by_key("assignment-drag-handle-0")
            .and_then(|e| e.focused),
        Some(true),
        "unassigned row drag handle should accept keyboard focus"
    );
    let raw = raw_tree_json(&board);
    assert!(
        raw.contains("\"focusVisible\": true"),
        "focused interactive element should show a visible focus ring"
    );
    for key in [
        "assignment-drag-handle-0",
        "lane-drag-handle-0",
        "commit-drag-handle-0-0",
        "commit-card-0-0",
    ] {
        let marker = format!("\"key\": \"{key}\"");
        let pos = raw
            .find(&marker)
            .unwrap_or_else(|| panic!("{key} in tree JSON"));
        let nearby = &raw[pos.saturating_sub(220)..pos];
        assert!(
            nearby.contains("\"focusable\": true"),
            "{key} must be focusable in the Rune element tree"
        );
    }

    let assigned = capture_script(
        &builder,
        SCENARIO,
        "assign",
        "m7_keyboard_assign.json",
        60,
        5,
    );
    assert_snapshot(&assigned, SCENARIO, "assign");
    let tree = assigned.tree().expect("assign tree");
    assert!(
        tree.assert_any_text("Assigned src/lane.rs to lane").is_ok(),
        "mod+alt+enter should assign the selected file to the focused lane: {}",
        crate::common::tree_text(&assigned)
    );
    assert!(
        tree.assert_any_text("keyboard alternative to drag").is_ok(),
        "assignment status should announce the keyboard alternative"
    );
    let staged = std::process::Command::new("git")
        .current_dir(&repo_path)
        .args(["diff", "--cached", "--name-only"])
        .output()
        .expect("git diff --cached");
    assert_eq!(
        String::from_utf8_lossy(&staged.stdout).trim(),
        "src/lane.rs",
        "keyboard assignment must stage the selected file"
    );

    let absorbed = capture_script(
        &builder,
        SCENARIO,
        "absorb",
        "m7_keyboard_absorb.json",
        60,
        5,
    );
    assert_snapshot(&absorbed, SCENARIO, "absorb");
    assert!(
        absorbed
            .tree()
            .expect("absorb tree")
            .assert_any_text("Absorb confirmed into")
            .is_ok(),
        "alt+shift+e then mod+alt+shift+enter should confirm absorb"
    );

    let edit_mode = capture_script(
        &builder,
        SCENARIO,
        "edit-mode",
        "m7_keyboard_edit_mode.json",
        60,
        5,
    );
    assert_snapshot(&edit_mode, SCENARIO, "edit-mode");
    assert!(
        edit_mode
            .tree()
            .expect("edit mode tree")
            .assert_any_text("Saved and exited edit mode")
            .is_ok(),
        "alt+shift+q then mod+alt+shift+s should enter and leave edit mode"
    );

    let split = capture_script(&builder, SCENARIO, "split", "m7_keyboard_split.json", 60, 5);
    assert_snapshot(&split, SCENARIO, "split");
    assert!(
        split
            .tree()
            .expect("split tree")
            .assert_any_text("Focused split pane")
            .is_ok(),
        "mod+alt+shift+h then alt+shift+g should open and focus a split pane"
    );

    let timeline = capture_script(
        &builder,
        SCENARIO,
        "timeline",
        "m7_keyboard_timeline.json",
        60,
        5,
    );
    assert_snapshot(&timeline, SCENARIO, "timeline");
    assert!(
        timeline
            .tree()
            .expect("timeline tree")
            .assert_any_text("Timeline preview:")
            .is_ok(),
        "mod+alt+i then mod+alt+q should navigate and preview the timeline"
    );
}

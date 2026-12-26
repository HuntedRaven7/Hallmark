//! M7 Workspace UI — split view and repository tab groups (#132).
//!
//! Drives headless Rune `--snap`, `--tree` and scripted pointer/keyboard input to verify the
//! horizontal and vertical split layout, draggable sash, independent focus, swap/close,
//! synchronized hunk comparison, and repository tab groups with per-group target branch,
//! upstream status and keyboard switching. No host-generated PNG baselines are committed;
//! assertions cover PNG dimensions, zero layout warnings, element-tree keys/text and rects.

use crate::common::{app, assert_snapshot, capture, capture_script, has_command, tree_text};

const SCENARIO: &str = "m7-split-groups";

fn split_app(axis: &str, ratio: Option<f32>, sync: bool) -> hallmark_test::headless::HeadlessApp {
    let mut builder = app()
        .arg("--hallmark-tabs")
        .arg("6")
        .arg("--hallmark-split")
        .arg(axis);
    if let Some(ratio) = ratio {
        builder = builder.arg("--hallmark-split-ratio").arg(ratio.to_string());
    }
    if sync {
        builder = builder.arg("--hallmark-split-sync");
    }
    builder
}

fn groups_app(groups: usize) -> hallmark_test::headless::HeadlessApp {
    app().arg("--hallmark-groups").arg(groups.to_string())
}

#[test]
fn m7_split_horizontal_sash_drag_swap_and_close() {
    let builder = split_app("horizontal", Some(0.55), false);
    let initial = capture(&builder, SCENARIO, "horizontal");
    assert_snapshot(&initial, SCENARIO, "horizontal");
    let tree = initial.tree().expect("horizontal split tree");
    for key in [
        "split-view",
        "split-pane-0",
        "split-pane-1",
        "split-pane-header-0",
        "split-pane-header-1",
        "split-pane-title-0",
        "split-pane-title-1",
        "split-pane-focus-0",
        "split-pane-hunk-1",
        "split-sash",
        "split-sash-line",
        "split-controls",
        "split-control-focus",
        "split-control-swap",
        "split-control-sync",
        "split-control-close",
        "split-compare-1",
        "split-compare-hunk-1-0",
        "split-compare-lane-1-0",
        "split-compare-agent-1",
    ] {
        tree.assert_key(key).expect("split element key");
    }
    assert!(
        tree.assert_any_text("Split view horizontal").is_ok(),
        "startup should describe the horizontal split"
    );
    assert_ne!(
        tree.text_for_key("split-pane-title-0"),
        tree.text_for_key("split-pane-title-1"),
        "split panes should show two different sessions for comparison"
    );
    let p0 = tree
        .by_key("split-pane-0")
        .and_then(|e| e.rect)
        .expect("pane 0 rect");
    let p1 = tree
        .by_key("split-pane-1")
        .and_then(|e| e.rect)
        .expect("pane 1 rect");
    assert!(
        p0[2] > p1[2],
        "55% ratio should make the first pane wider: {:?} vs {:?}",
        p0,
        p1
    );
    let left_title = tree.text_for_key("split-pane-title-0").unwrap().to_owned();
    let right_title = tree.text_for_key("split-pane-title-1").unwrap().to_owned();

    let dragged = capture_script(
        &builder,
        SCENARIO,
        "sash-drag",
        "m7_split_sash_drag.json",
        90,
        5,
    );
    assert_snapshot(&dragged, SCENARIO, "sash-drag");
    let tree = dragged.tree().expect("sash drag tree");
    let p0_after = tree
        .by_key("split-pane-0")
        .and_then(|e| e.rect)
        .expect("pane 0 rect after drag");
    assert!(
        p0_after[2] > p0[2] + 40.0,
        "dragging the sash right should widen pane 1: {:?} -> {:?}",
        p0,
        p0_after
    );
    assert_eq!(
        tree.text_for_key("split-control-sync"),
        Some("Sync: on"),
        "sync button should enable synchronized hunk navigation"
    );
    assert!(
        tree.text_for_key("split-pane-hunk-0")
            .is_some_and(|h| h.contains("H2/20"))
            && tree
                .text_for_key("split-pane-hunk-1")
                .is_some_and(|h| h.contains("H2/20")),
        "synchronized hunk navigation should move both panes to hunk 2"
    );
    assert!(
        tree.assert_any_text("Swapped split panes").is_ok(),
        "swap button should swap the panes"
    );
    assert_eq!(
        tree.text_for_key("split-pane-title-0"),
        Some(right_title.as_str()),
        "swap should move the second session into pane 1"
    );
    assert_eq!(
        tree.text_for_key("split-pane-title-1"),
        Some(left_title.as_str()),
        "swap should move the first session into pane 2"
    );

    let vertical = capture_script(
        &builder,
        SCENARIO,
        "vertical",
        "m7_split_vertical.json",
        60,
        5,
    );
    assert_snapshot(&vertical, SCENARIO, "vertical");
    let text = tree_text(&vertical);
    assert!(
        text.contains("Split view vertical"),
        "mod+alt+shift+v should switch to a vertical split: {text}"
    );
    assert!(
        vertical
            .tree()
            .expect("vertical tree")
            .by_key("split-view")
            .is_some(),
        "vertical split should mount the split container"
    );

    let resized = capture_script(
        &builder,
        SCENARIO,
        "sash-keys",
        "m7_split_sash_keys.json",
        60,
        5,
    );
    assert_snapshot(&resized, SCENARIO, "sash-keys");
    let tree = resized.tree().expect("sash key tree");
    assert!(
        tree.assert_any_text("Split sash: pane 1 63% / pane 2 37%")
            .is_ok(),
        "mod+alt+shift+pagedown should resize the sash by keyboard"
    );

    let closed = capture_script(
        &builder,
        SCENARIO,
        "focus-close",
        "m7_split_focus_close.json",
        60,
        5,
    );
    assert_snapshot(&closed, SCENARIO, "focus-close");
    let tree = closed.tree().expect("split close tree");
    assert!(
        tree.assert_any_text("Closed split pane").is_ok(),
        "mod+alt+shift+c should close the split"
    );
    assert!(
        tree.by_key("split-view").is_none(),
        "closing the split should remove the split container"
    );
}

#[test]
fn m7_split_vertical_compare_with_synchronized_hunks() {
    let builder = split_app("vertical", Some(0.5), true);
    let initial = capture(&builder, SCENARIO, "vertical-compare");
    assert_snapshot(&initial, SCENARIO, "vertical-compare");
    let tree = initial.tree().expect("vertical split tree");
    tree.assert_key("split-view").expect("split view");
    tree.assert_key("split-sash").expect("sash");
    tree.assert_key("split-compare-hunks-label-1")
        .expect("comparison hunk label");
    tree.assert_key("split-compare-results-1")
        .expect("agent comparison results");
    assert!(
        tree.assert_any_text("Split view vertical").is_ok(),
        "startup should describe the vertical split"
    );
    assert!(
        tree.assert_any_text("Diff hunks (sync on)").is_ok(),
        "comparison pane should show synchronized hunk mode"
    );
    let mut p0 = [0.0_f64; 4];
    let mut p1 = [0.0_f64; 4];
    for element in &tree.elements {
        if element.key.as_deref() == Some("split-pane-0")
            && let Some(rect) = element.rect
        {
            p0 = rect;
        }
        if element.key.as_deref() == Some("split-pane-1")
            && let Some(rect) = element.rect
        {
            p1 = rect;
        }
    }
    assert!(
        p0[3] > 100.0 && p1[3] > 100.0,
        "both stacked panes should have usable height: {:?} / {:?}",
        p0,
        p1
    );

    let synced = capture_script(
        &builder,
        SCENARIO,
        "compare-sync",
        "m7_split_compare_sync.json",
        90,
        5,
    );
    assert_snapshot(&synced, SCENARIO, "compare-sync");
    let text = tree_text(&synced);
    assert!(
        text.contains("Split hunk: pane 2 → 2/20 (synced)"),
        "tapping a comparison hunk should move both panes in sync: {text}"
    );
    let tree = synced.tree().expect("compare sync tree");
    assert!(
        tree.text_for_key("split-pane-hunk-1")
            .is_some_and(|h| h.contains("H2/20")),
        "both panes should share the synchronized hunk position"
    );
}

#[test]
fn m7_tab_groups_by_repository_and_keyboard_switching() {
    let builder = groups_app(3);
    let initial = capture(&builder, SCENARIO, "groups");
    assert_snapshot(&initial, SCENARIO, "groups");
    let tree = initial.tree().expect("tab groups tree");
    for key in [
        "tab-groups",
        "tab-group-bar",
        "tab-group-_repos_alpha",
        "tab-group-_repos_alpha-name",
        "tab-group-_repos_alpha-target",
        "tab-group-_repos_alpha-upstream",
        "tab-group-_repos_beta",
        "tab-group-_repos_gamma",
        "session-tab-strip",
        "session-tab-group-0-0",
    ] {
        tree.assert_key(key).expect("tab group element key");
    }
    let texts: Vec<&str> = tree
        .elements
        .iter()
        .filter_map(|e| e.text.as_deref())
        .collect();
    for expected in [
        "alpha",
        "beta",
        "gamma",
        "origin/main",
        "origin/develop",
        "origin/trunk",
        "4 upstream",
        "6 upstream",
    ] {
        assert!(
            texts.contains(&expected),
            "missing group text {expected:?} in {texts:?}"
        );
    }
    for command in [
        "tabs.group_next",
        "tabs.group_previous",
        "tabs.group_target",
        "tabs.group_switch_1",
        "tabs.group_switch_2",
        "tabs.group_switch_3",
        "tabs.group_switch_4",
        "split.horizontal",
        "split.vertical",
        "split.swap",
        "split.close",
        "split.sync_navigation",
        "split.sash_decrease",
        "split.sash_increase",
    ] {
        assert!(has_command(command), "command {command} is registered");
    }

    let target = capture_script(
        &builder,
        SCENARIO,
        "group-target",
        "m7_group_next_target.json",
        60,
        5,
    );
    assert_snapshot(&target, SCENARIO, "group-target");
    let text = tree_text(&target);
    assert!(
        text.contains("Group beta target branch"),
        "mod+alt+shift+a should cycle the active group's target branch: {text}"
    );
    assert_eq!(
        target
            .tree()
            .expect("group target tree")
            .text_for_key("tab-group-_repos_beta-target"),
        Some("No target"),
        "per-group target branch should update in the group bar"
    );

    let switched = capture_script(
        &builder,
        SCENARIO,
        "group-switch",
        "m7_group_switch.json",
        60,
        5,
    );
    assert_snapshot(&switched, SCENARIO, "group-switch");
    let tree = switched.tree().expect("group switch tree");
    assert!(
        tree.text_for_key("status-message")
            .is_some_and(|status| status.contains("Repository group: beta")),
        "mod+alt+shift+left should return focus to the beta group"
    );
    tree.assert_key("tab-group-_repos_beta")
        .expect("beta group button");
}

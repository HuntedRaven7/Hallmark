//! M7 Workspace UI — session tab strip (#113).
//!
//! Drives headless Rune `--snap`, `--tree` and scripted key/pointer input over a deterministic
//! seeded session registry (`--hallmark-tabs=N`), asserting PNG rendering, accessibility
//! roles/labels, bounded `virtual_cols` mounting, command chords and menu interactions.

use crate::common::{app, assert_snapshot, capture, capture_script, has_command};

fn tabs_app(count: usize) -> hallmark_test::headless::HeadlessApp {
    app().arg("--hallmark-tabs").arg(count.to_string())
}

#[test]
fn m7_tabs_strip_badges_and_virtualization() {
    let builder = tabs_app(36);
    let initial = capture(&builder, "m7-tabs", "strip");
    assert_snapshot(&initial, "m7-tabs", "strip");
    let tree = initial.tree().expect("strip tree");
    for key in [
        "session-tab-strip",
        "session-tabs-viewport",
        "session-tabs-columns",
        "tabs-new-button",
        "tabs-overflow-button",
        "session-tab-demo-00",
        "session-tab-kind-demo-00",
        "session-tab-repo-demo-00",
        "session-tab-badge-demo-00-changed",
        "session-tab-pin-demo-00",
        "session-tab-close-demo-01",
    ] {
        tree.assert_key(key).expect("tab strip key");
    }
    let roles: Vec<&str> = tree
        .elements
        .iter()
        .filter_map(|e| e.role.as_deref())
        .collect();
    assert!(
        roles.contains(&"tablist") || roles.contains(&"tab-list"),
        "missing tab list role in {roles:?}"
    );
    for role in ["tab", "button", "region"] {
        assert!(roles.contains(&role), "missing role {role:?}");
    }
    let labels: Vec<&str> = tree
        .elements
        .iter()
        .filter_map(|e| e.label.as_deref())
        .collect();
    assert!(labels.contains(&"Session tabs"), "missing tab list label");
    assert!(
        labels
            .iter()
            .any(|l| l.contains("Session 00 — Branch") && l.contains("selected")),
        "active tab label should include the session title and selection state"
    );
    assert!(
        labels
            .iter()
            .any(|l| l.contains("CI failed") && l.contains("changed or unassigned")),
        "tab accessibility labels should describe badges"
    );
    assert!(
        labels.iter().any(|l| l.contains("agent running")),
        "agent running badge should be described"
    );

    let mounted_tabs: Vec<&str> = tree
        .keys()
        .into_iter()
        .filter(|k| k.starts_with("session-tab-demo-"))
        .collect();
    assert!(
        mounted_tabs.len() < 20,
        "virtual_cols should bound mounted tabs: {} ({mounted_tabs:?})",
        mounted_tabs.len()
    );
    for command in [
        "tabs.new",
        "tabs.close",
        "tabs.toggle_pin",
        "tabs.next",
        "tabs.previous",
        "tabs.move_left",
        "tabs.move_right",
        "tabs.overflow",
        "tabs.switch_1",
        "tabs.switch_9",
    ] {
        assert!(has_command(command), "command {command} is registered");
    }
}

#[test]
fn m7_tabs_keyboard_switch_reorder_and_close() {
    let builder = tabs_app(5);
    let switched = capture_script(&builder, "m7-tabs", "switch", "m7_tabs_switch.json", 60, 5);
    assert_snapshot(&switched, "m7-tabs", "switch");
    let tree = switched.tree().expect("switch tree");
    assert!(
        tree.assert_any_text("Moved session tab to position")
            .is_ok(),
        "keyboard reorder should report its new position"
    );

    let created = capture_script(
        &builder,
        "m7-tabs",
        "new-menu",
        "m7_tabs_new_menu.json",
        60,
        5,
    );
    assert_snapshot(&created, "m7-tabs", "new-menu");
    let tree = created.tree().expect("new menu tree");
    assert!(
        tree.assert_any_text("Opened session tab: Branch 2").is_ok(),
        "+ menu should create a new branch lane session"
    );

    let closed = capture_script(&builder, "m7-tabs", "close", "m7_tabs_close.json", 60, 5);
    assert_snapshot(&closed, "m7-tabs", "close");
    let tree = closed.tree().expect("close tree");
    assert!(
        tree.assert_any_text("work preserved").is_ok()
            || tree.assert_any_text("dirty isolated worktree").is_ok(),
        "closing a tab must report preserved work"
    );

    let pinned = capture_script(&builder, "m7-tabs", "pin", "m7_tabs_pin.json", 60, 5);
    assert_snapshot(&pinned, "m7-tabs", "pin");
    assert!(
        pinned
            .tree()
            .expect("pin tree")
            .assert_any_text("Pinned session tab")
            .is_ok(),
        "mod+shift+t should pin the active tab"
    );
}

#[test]
fn m7_tabs_overflow_menu_with_36_tabs() {
    let builder = tabs_app(36);
    let overflow = capture_script(
        &builder,
        "m7-tabs",
        "overflow",
        "m7_tabs_overflow.json",
        60,
        5,
    );
    assert_snapshot(&overflow, "m7-tabs", "overflow");
    let tree = overflow.tree().expect("overflow tree");
    assert!(
        tree.assert_any_text("Session tab: Session 04").is_ok(),
        "overflow menu should switch to the selected session"
    );
    assert!(
        tree.by_key("tabs-overflow-menu").is_none(),
        "overflow menu should close after selecting a tab"
    );

    let scrolled = capture_script(
        &builder,
        "m7-tabs",
        "overflow-scroll",
        "m7_tabs_overflow_scroll.json",
        60,
        5,
    );
    assert_snapshot(&scrolled, "m7-tabs", "overflow-scroll");
    let tree = scrolled.tree().expect("overflow scroll tree");
    tree.assert_key("tabs-overflow-menu")
        .expect("overflow menu");
    let mounted: Vec<&str> = tree
        .keys()
        .into_iter()
        .filter(|k| k.starts_with("tabs-overflow-row-"))
        .collect();
    assert!(
        !mounted.is_empty() && mounted.len() < 30,
        "overflow rows stay virtualized after scroll: {:?}",
        mounted.len()
    );
}

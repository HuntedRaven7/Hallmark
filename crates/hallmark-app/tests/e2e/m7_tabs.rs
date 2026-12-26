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
        "mod+alt+p should pin the active tab"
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

#[test]
fn m7_session_badges_cues_jumps_and_capability_skips() {
    let builder = tabs_app(6);
    let captured = capture(&builder, "m7-tabs", "badges");
    assert_snapshot(&captured, "m7-tabs", "badges");
    let tree = captured.tree().expect("badges tree");
    for key in [
        "session-tab-badge-demo-01-ci_report",
        "session-tab-badge-demo-01-review_state",
        "session-tab-badge-demo-01-approvals_needed",
        "session-tab-badge-demo-01-since_last_review",
        "session-tab-badge-demo-02-ci_report",
        "session-tab-badge-demo-04-agent_findings",
    ] {
        tree.assert_key(key).expect("badge key");
    }
    let texts: Vec<&str> = tree
        .elements
        .iter()
        .filter_map(|e| e.text.as_deref())
        .collect();
    for cue in ["[X]2m30s", "[?]REV", "[?]A1", "[R]+3", "[F]2", "[!]CHG"] {
        assert!(
            texts.contains(&cue),
            "missing non-color badge cue {cue} in {texts:?}"
        );
    }
    let labels: Vec<&str> = tree
        .elements
        .iter()
        .filter_map(|e| e.label.as_deref())
        .collect();
    assert!(
        labels
            .iter()
            .any(|l| l.contains("2 required blocking") && l.contains("duration 2m30s")),
        "CI badge should describe blocking/optional checks and duration"
    );
    assert!(
        labels.iter().any(|l| l.contains("check log unavailable")),
        "Gitea capability should report CI log skip reason"
    );
    assert!(
        labels
            .iter()
            .any(|l| l.contains("review thread unavailable")),
        "Gitea capability should report review thread skip reason"
    );

    let jumped = capture_script(
        &builder,
        "m7-tabs",
        "badge-jump",
        "m7_badge_jump.json",
        60,
        5,
    );
    assert_snapshot(&jumped, "m7-tabs", "badge-jump");
    assert!(
        jumped
            .tree()
            .expect("badge jump tree")
            .assert_any_text("Check log: unit (Linux) [7001]")
            .is_ok(),
        "tapping the CI badge should jump to its check log"
    );

    let hc_builder = builder.clone().env("HALLMARK_THEME", "high_contrast");
    let hc = capture(&hc_builder, "m7-tabs", "badges-hc");
    assert_snapshot(&hc, "m7-tabs", "badges-hc");
    let hc_tree = hc.tree().expect("high contrast badges tree");
    let hc_texts: Vec<&str> = hc_tree
        .elements
        .iter()
        .filter_map(|e| e.text.as_deref())
        .collect();
    for cue in ["[X]2m30s", "[?]REV", "[R]+3", "[F]2", "[!]CHG"] {
        assert!(
            hc_texts.contains(&cue),
            "High Contrast must preserve non-color cue {cue}"
        );
    }
    let hc_labels: Vec<&str> = hc_tree
        .elements
        .iter()
        .filter_map(|e| e.label.as_deref())
        .collect();
    assert!(
        hc_labels
            .iter()
            .any(|l| l.contains("check log unavailable")),
        "High Contrast should keep capability skip reasons"
    );
}

#[test]
fn m7_pr_and_agent_session_tabs_switch_and_jump() {
    let builder = tabs_app(6);

    let pr = capture_script(
        &builder,
        "m7-tabs",
        "pr-session",
        "m7_tabs_pr_session.json",
        60,
        5,
    );
    assert_snapshot(&pr, "m7-tabs", "pr-session");
    let tree = pr.tree().expect("PR session tree");
    assert!(
        tree.assert_any_text("Session tab: Session 02 — Pull request")
            .is_ok(),
        "cmd+alt+3 should activate the PR session tab"
    );
    tree.assert_text("session-tab-kind-demo-02", "#")
        .expect("PR tab kind icon");
    tree.assert_text("session-tab-badge-demo-02-ci_report", "[X]1m15s")
        .expect("PR tab CI badge");
    tree.assert_text("session-tab-badge-demo-02-review_state", "[!]CHG")
        .expect("PR tab review decision badge");
    let labels: Vec<&str> = tree
        .elements
        .iter()
        .filter_map(|e| e.label.as_deref())
        .collect();
    assert!(
        labels
            .iter()
            .any(|l| l.contains("Session 02 — Pull request") && l.contains(", selected")),
        "PR session tab should be marked selected"
    );
    assert!(
        labels
            .iter()
            .any(|l| l.contains("changes requested on your PR")),
        "PR session tab should describe review state"
    );

    let agent = capture_script(
        &builder,
        "m7-tabs",
        "agent-session",
        "m7_tabs_agent_session.json",
        60,
        5,
    );
    assert_snapshot(&agent, "m7-tabs", "agent-session");
    let tree = agent.tree().expect("agent session tree");
    assert!(
        tree.assert_any_text("Session tab: Session 04 — Worktree task")
            .is_ok(),
        "cmd+alt+5 should activate the agent session tab"
    );
    tree.assert_text("session-tab-kind-demo-04", "*")
        .expect("agent tab kind icon");
    tree.assert_text("session-tab-badge-demo-04-agent_findings", "[F]2")
        .expect("agent findings badge");
    let labels: Vec<&str> = tree
        .elements
        .iter()
        .filter_map(|e| e.label.as_deref())
        .collect();
    assert!(
        labels
            .iter()
            .any(|l| l.contains("Session 04 — Worktree task") && l.contains(", selected")),
        "agent session tab should be marked selected"
    );
    assert!(
        labels.iter().any(|l| l.contains("agent running")),
        "agent session tab should describe running state"
    );
    assert!(
        labels.iter().any(|l| l.contains("2 open agent finding(s)")),
        "agent session tab should describe open findings"
    );

    // Activating the agent session tab opens its agent review panel and approval badge.
    let panel = capture_script(
        &builder,
        "m7-tabs",
        "agent-panel",
        "m7_tabs_agent_panel.json",
        60,
        5,
    );
    assert_snapshot(&panel, "m7-tabs", "agent-panel");
    let tree = panel.tree().expect("agent panel tree");
    tree.assert_key("agent-review-panel")
        .expect("agent findings review panel");
    tree.assert_text("session-tab-badge-demo-04-agent_findings", "[F]2")
        .expect("agent findings badge");
    tree.assert_text("session-tab-badge-demo-04-agent_approvals", "[A]1")
        .expect("single-use approval badge");
}

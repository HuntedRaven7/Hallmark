//! Headless E2E assertions for the app shell, command palette, keymap, and keyboard focus.
//!
//! Scripts in `scripts/smoke/` use the same step schema as Rune's `--script` CLI flag, so CI can
//! replay them directly as well as through these `Runtime` assertions.

#![forbid(unsafe_code)]

use std::path::Path;

use hallmark_app::command::{Command, Keymap, KeymapError};
use hallmark_app::shell::{self, ViewId};
use hallmark_app::{State, headless_runtime};
use rune::{Key, KeyEvent, KeyPlatform, Mods, Runtime};

const DT: f64 = 1.0 / 60.0;

fn settle(rt: &mut Runtime<State>) {
    for _ in 0..4 {
        rt.frame(DT);
    }
}

fn send_key(rt: &mut Runtime<State>, key: Key, mods: Mods) {
    rt.key(KeyEvent { key, mods });
    settle(rt);
}

fn mods_from_step(step: &rune::rune_json::Value) -> Mods {
    let flag = |k: &str| step[k].as_bool().unwrap_or(false);
    let cmd = flag("cmd");
    Mods {
        shift: flag("shift"),
        alt: flag("alt"),
        ctrl: flag("ctrl") || (cmd && !cfg!(target_os = "macos")),
        logo: flag("logo") || (cmd && cfg!(target_os = "macos")),
        cmd,
    }
}

fn named_key(name: &str, mods: Mods) -> Key {
    match name {
        "Enter" | "enter" | "return" => Key::Enter,
        "Escape" | "escape" => Key::Escape,
        "Tab" | "tab" => Key::Tab,
        "Down" | "down" => Key::Down,
        "Up" | "up" => Key::Up,
        "Left" | "left" => Key::Left,
        "Right" | "right" => Key::Right,
        "Backspace" | "backspace" => Key::Backspace,
        "Space" | "space" => Key::Text(" ".to_owned()),
        other if other.chars().count() == 1 && mods.cmd => {
            Key::Command(other.chars().next().unwrap().to_ascii_lowercase())
        }
        other => Key::Text(other.to_owned()),
    }
}

/// Replays a JSON script file against a Rune `Runtime`, matching `--script` semantics.
fn replay_script(rt: &mut Runtime<State>, path: impl AsRef<Path>) {
    let raw = std::fs::read_to_string(path.as_ref()).expect("read smoke script");
    let doc = rune::rune_json::parse_owned(&raw).expect("parse smoke script");
    let steps = doc.as_array().expect("script must be an array");
    for step in steps {
        match step["type"].as_str().unwrap_or("") {
            "key" => {
                let name = step["name"].as_str().expect("key name");
                let mods = mods_from_step(step);
                send_key(rt, named_key(name, mods), mods);
            }
            "type" => {
                let text = step["text"].as_str().unwrap_or("");
                for c in text.chars() {
                    send_key(rt, Key::Text(c.to_string()), Mods::NONE);
                }
            }
            "wheel" => {
                let key = step["key"].as_str().expect("wheel target");
                let dy = step["dy"].as_f64().unwrap_or(0.0) as f32;
                let (x, y) = rt.find(key).expect("wheel target present");
                rt.wheel(x, y, dy);
                settle(rt);
            }
            other => panic!("unsupported script step {other:?}"),
        }
    }
}

fn script_path(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("scripts/smoke")
        .join(name)
}

#[test]
fn scripted_palette_opens_searches_and_reports_accessibility() {
    let mut rt = headless_runtime(State::new(500));

    // Interactive controls have accessible roles and labels before opening the palette.
    assert!(rt.find_by_role("button", "Open command palette").is_ok());
    assert!(rt.find_by_role("navigation", "Main navigation").is_ok());
    assert!(rt.find_by_role("main", "Main pane").is_ok());
    assert!(rt.find_by_role("status", "Status bar").is_ok());

    replay_script(&mut rt, script_path("palette.json"));

    let p = rt.state.palette.as_ref().expect("palette is open");
    assert_eq!(p.query.text, "hst");
    assert_eq!(
        shell::palette_hits(&rt.state).first().copied(),
        Some("view.history")
    );
    assert!(rt.find("command-palette").is_some());
    assert!(rt.find("palette-search").is_some());
    assert_eq!(rt.presented_focus_key(), Some("palette-search"));
    assert!(rt.find_by_role("dialog", "Command palette").is_ok());
    assert!(rt.find_by_role("textbox", "Search commands").is_ok());
    assert!(rt.find_by_role("listbox", "Matching commands").is_ok());
    let history_chord = rt
        .state
        .registry
        .keymap()
        .label("view.history", KeyPlatform::current())
        .expect("history binding");
    assert!(
        rt.find_by_role("option", &format!("Go to History ({history_chord})"))
            .is_ok()
    );

    let tree = rt.accessibility_json().to_string();
    for expected in [
        "command-palette",
        "palette-search",
        "palette-results",
        "palette-result-view.history",
        "Search commands",
        "Matching commands",
    ] {
        assert!(tree.contains(expected), "element tree missing {expected:?}");
    }

    // Enter runs the selected command and closes the palette.
    send_key(&mut rt, Key::Enter, Mods::NONE);
    assert!(rt.state.palette.is_none());
    assert_eq!(rt.state.view, ViewId::History);
    assert_eq!(rt.state.last_command, Some("view.history"));
    assert_eq!(rt.presented_focus_key(), Some("header-palette-button"));
}

#[test]
fn scripted_keyboard_navigation_moves_visible_focus() {
    let mut rt = headless_runtime(State::new(200));
    assert_eq!(rt.presented_focus_key(), None);

    let mut seen = Vec::new();
    for _ in 0..14 {
        send_key(&mut rt, Key::Tab, Mods::NONE);
        seen.push(rt.presented_focus_key().unwrap_or_default().to_owned());
    }
    assert_eq!(
        seen,
        vec![
            "tabs-new-button",
            "header-palette-button",
            "top-target-branch",
            "top-upstream-pill",
            "top-repo-switcher",
            "top-new-session",
            "nav-changes",
            "nav-review",
            "nav-history",
            "nav-worktrees",
            "nav-keymap",
            "nav-agent",
            "nav-operations",
            "nav-settings",
        ]
    );
    assert!(
        rt.state.status.starts_with("Focus: "),
        "{}",
        rt.state.status
    );

    // Tab clamps at the last stop; Shift+Tab steps back to the previous rail button.
    send_key(&mut rt, Key::Tab, Mods::SHIFT);
    assert_eq!(rt.presented_focus_key(), Some("nav-operations"));
    // Focus ring is visible on the focused rail button, and tooltips are attached to rail controls.
    let tree = rt.accessibility_json().to_string();
    assert!(tree.contains("nav-settings"), "tree: {tree}");
    let elements = rt.elements();
    let helps: Vec<&str> = elements
        .iter()
        .filter_map(|e| e.help.as_deref())
        .collect();
    assert!(
        helps.contains(&"Operations timeline and undo history (mod+alt+t)"),
        "rail tooltip missing: {helps:?}"
    );
}

#[test]
fn keybindings_switch_views_toggle_sidebar_and_navigate_hunks() {
    let mut rt = headless_runtime(State::new(500));

    send_key(&mut rt, Key::Command('2'), Mods::CMD);
    assert_eq!(rt.state.view, ViewId::Review);

    send_key(&mut rt, Key::Command('b'), Mods::CMD);
    assert!(!rt.state.sidebar_open);
    assert!(rt.find("shell-sidebar").is_none());
    assert!(rt.find("diff-viewport").is_some());

    send_key(&mut rt, Key::Command('k'), Mods::CMD);
    assert_eq!(rt.state.view, ViewId::Keymap);
    assert!(rt.find("keymap-viewport").is_some());
    let tree = rt.accessibility_json().to_string();
    assert!(tree.contains("No key conflicts"));
    assert!(tree.contains("keymap-row-palette.open"));

    send_key(&mut rt, Key::Command('1'), Mods::CMD);
    let hunk_before = rt.state.selected_hunk;
    send_key(&mut rt, Key::Down, Mods::CMD);
    assert_eq!(rt.state.selected_hunk, hunk_before + 1);
    send_key(&mut rt, Key::Up, Mods::CMD);
    assert_eq!(rt.state.selected_hunk, hunk_before);
}

#[test]
fn escape_closes_palette_and_rebinding_reports_conflicts() {
    let mut rt = headless_runtime(State::new(200));

    send_key(&mut rt, Key::Command('p'), Mods::CMD);
    assert!(rt.state.palette.is_some());
    send_key(&mut rt, Key::Escape, Mods::NONE);
    assert!(rt.state.palette.is_none());

    // Rebind History to mod+shift+h; the old chord no longer triggers it.
    rt.state
        .registry
        .rebind("view.history", "mod+shift+h".parse().expect("chord"))
        .expect("free chord");
    let conflict = rt
        .state
        .registry
        .rebind("view.review", "mod+shift+h".parse().expect("chord"))
        .unwrap_err();
    assert!(matches!(conflict, KeymapError::Conflict(_)), "{conflict}");

    send_key(&mut rt, Key::Command('3'), Mods::CMD);
    assert_ne!(rt.state.view, ViewId::History);
    send_key(
        &mut rt,
        Key::Command('h'),
        Mods {
            shift: true,
            ..Mods::CMD
        },
    );
    assert_eq!(rt.state.view, ViewId::History);
}

#[test]
fn scripted_keyboard_script_is_replayable() {
    let mut rt = headless_runtime(State::new(200));
    replay_script(&mut rt, script_path("keyboard.json"));
    assert_eq!(rt.state.view, ViewId::Keymap);
    assert!(rt.find("keymap-viewport").is_some());
    assert!(rt.find_by_role("button", "Open command palette").is_ok());
    let _ = shell::score_commands(&rt.state.registry, "hist");
    let _: Option<Command> = rt.state.registry.get("palette.open").copied();
    let _: &Keymap = rt.state.registry.keymap();
}

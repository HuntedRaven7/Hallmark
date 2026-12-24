//! M7 Ubuntu-style headerbar and Linux desktop integration (#139).
//!
//! Drives the real headless `hallmark-app` binary on Linux, macOS and Windows, asserting PNG
//! dimensions, zero layout warnings, headerbar/window-control element-tree keys, the Yaru Mixed
//! chrome variant, GTK/gsettings accent + color-scheme resolution in System mode and capability
//! gating for the keyring and desktop portal file chooser. No host-generated PNG baselines are
//! committed: assertions are portable across the three CI runners.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use hallmark_test::headless::{ElementTree, HeadlessApp, InputScript};

use crate::common::{app, artifact_root, assert_snapshot, capture, os_key};

const SCENARIO: &str = "m7-desktop-chrome";

fn config_dir() -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "hallmark-m7-desktop-chrome-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join(".hallmark")).expect("create config dir");
    dir
}

fn assert_headerbar_keys(tree: &ElementTree) {
    for key in [
        "hallmark-window",
        "headerbar",
        "diff-header",
        "diff-title",
        "header-palette-button",
        "session-tab-strip",
        "workspace-top-bar",
        "top-target-branch",
        "top-upstream-pill",
        "top-repo-switcher",
        "top-new-session",
        "shell-sidebar",
        "shell-body",
        "shell-status",
    ] {
        tree.assert_key(key).unwrap_or_else(|err| {
            panic!("{SCENARIO}/{}: {err}", os_key());
        });
    }
    // Rune draws the OS controls it supports and reports their reserved space via chrome_insets:
    // traffic lights on the leading edge (macOS), caption buttons on the trailing edge (Windows),
    // desktop-layout controls on Linux with a client-side frame, or the in-app fallback cluster
    // when neither OS controls nor server decorations are present.
    match os_key() {
        "macos" => {
            tree.assert_key("headerbar-leading-inset")
                .expect("macOS traffic lights reserve leading space");
            assert!(
                tree.by_key("headerbar-window-controls").is_none(),
                "macOS must not duplicate Rune's traffic lights"
            );
        }
        "windows" => {
            tree.assert_key("headerbar-trailing-inset")
                .expect("Windows caption buttons reserve trailing space");
            assert!(
                tree.by_key("headerbar-window-controls").is_none(),
                "Windows must not duplicate Rune's caption buttons"
            );
        }
        _ => {
            tree.assert_key("headerbar-window-controls")
                .expect("headless Linux shows Ubuntu-style in-app window controls");
            for key in ["window-close", "window-minimize", "window-maximize"] {
                tree.assert_key(key).expect("window control button");
            }
        }
    }
}

fn status_text(run: &hallmark_test::headless::HeadlessRun) -> String {
    run.tree()
        .expect("element tree")
        .elements
        .iter()
        .find(|element| element.key.as_deref() == Some("status-message"))
        .and_then(|element| element.text.clone())
        .unwrap_or_default()
}

fn palette_script(search: &str) -> InputScript {
    InputScript::from_json(&format!(
        r#"[
          {{"t": 0.10, "type": "key", "name": "p", "cmd": true}},
          {{"t": 0.25, "type": "type", "text": {search:?}}},
          {{"t": 0.90, "type": "key", "name": "Enter"}}
        ]"#
    ))
    .expect("valid palette script")
}

fn capture_palette(
    builder: &HeadlessApp,
    name: &str,
    search: &str,
) -> hallmark_test::headless::HeadlessRun {
    let dir = artifact_root(SCENARIO).join(format!("{name}.json"));
    palette_script(search)
        .write(&dir)
        .expect("write palette script");
    let scripted = builder.clone().script_file(dir).frames(120).every(10);
    let run = crate::common::capture(&scripted, SCENARIO, name);
    assert_snapshot(&run, SCENARIO, name);
    run
}

#[test]
fn m7_headerbar_mixed_variant_and_window_controls() {
    let dir = config_dir();
    let builder = app().env("HALLMARK_CONFIG_DIR", &dir);

    let default = capture(&builder, SCENARIO, "headerbar-default");
    assert_snapshot(&default, SCENARIO, "headerbar-default");
    assert_headerbar_keys(default.tree().expect("default headerbar tree"));

    let mixed = capture(
        &builder.env("HALLMARK_THEME", "mixed"),
        SCENARIO,
        "headerbar-mixed",
    );
    assert_snapshot(&mixed, SCENARIO, "headerbar-mixed");
    let tree = mixed.tree().expect("mixed headerbar tree");
    assert_headerbar_keys(tree);
    assert!(
        status_text(&mixed).starts_with("Theme: Yaru Mixed"),
        "Mixed variant status: {:?}",
        status_text(&mixed)
    );
    assert_ne!(
        default.png().expect("default PNG").bytes,
        mixed.png().expect("mixed PNG").bytes,
        "Yaru Mixed must visibly change the headerbar chrome"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn m7_system_mode_follows_gtk_theme_and_accent_on_all_oses() {
    let dir = config_dir();
    let builder = app()
        .env("HALLMARK_CONFIG_DIR", &dir)
        .env("HALLMARK_THEME", "system");

    let dark_blue = capture(
        &builder
            .clone()
            .env("HALLMARK_SYSTEM_DARK", "1")
            .env("HALLMARK_GTK_THEME", "Yaru-blue-dark")
            .env("HALLMARK_SYSTEM_ACCENT", "blue"),
        SCENARIO,
        "system-dark-blue",
    );
    assert_snapshot(&dark_blue, SCENARIO, "system-dark-blue");
    assert_headerbar_keys(dark_blue.tree().expect("system dark tree"));
    assert_eq!(status_text(&dark_blue), "Theme: Yaru Dark · Blue");

    let light_purple = capture(
        &builder
            .clone()
            .env("HALLMARK_SYSTEM_DARK", "0")
            .env("HALLMARK_GTK_THEME", "Yaru-purple")
            .env("HALLMARK_SYSTEM_ACCENT", "purple"),
        SCENARIO,
        "system-light-purple",
    );
    assert_snapshot(&light_purple, SCENARIO, "system-light-purple");
    assert_headerbar_keys(light_purple.tree().expect("system light tree"));
    assert_eq!(status_text(&light_purple), "Theme: Yaru Light · Purple");
    assert_ne!(
        dark_blue.png().expect("dark blue PNG").bytes,
        light_purple.png().expect("light purple PNG").bytes
    );

    let high_contrast = capture(
        &builder
            .env("HALLMARK_SYSTEM_DARK", "1")
            .env("HALLMARK_SYSTEM_ACCENT", "blue")
            .env("HALLMARK_SYSTEM_HIGH_CONTRAST", "1"),
        SCENARIO,
        "system-high-contrast",
    );
    assert_snapshot(&high_contrast, SCENARIO, "system-high-contrast");
    assert_headerbar_keys(high_contrast.tree().expect("system HC tree"));
    assert_eq!(
        status_text(&high_contrast),
        "Theme: Yaru High Contrast · Blue"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn m7_settings_mixed_and_capability_gated_file_dialog() {
    let dir = config_dir();
    let builder = app().env("HALLMARK_CONFIG_DIR", &dir);

    let mut settings_steps = InputScript::new();
    settings_steps
        .tap(0.10, "nav-settings")
        .tap(0.35, "settings-mixed-theme");
    let script_path = artifact_root(SCENARIO).join("settings-mixed.json");
    settings_steps
        .write(&script_path)
        .expect("write settings script");
    let scripted = builder.clone().script_file(script_path).frames(90).every(5);
    let settings = crate::common::capture(&scripted, SCENARIO, "settings-mixed");
    assert_snapshot(&settings, SCENARIO, "settings-mixed");
    let tree = settings.tree().expect("settings tree");
    for key in [
        "settings-desktop-line-0",
        "settings-desktop-line-1",
        "settings-desktop-line-2",
        "settings-mixed-theme",
        "settings-follow-system",
        "settings-open-repository",
    ] {
        tree.assert_key(key).expect("desktop settings key");
    }
    assert!(
        status_text(&settings).starts_with("Theme: Yaru Mixed"),
        "settings Yaru Mixed action: {:?}",
        status_text(&settings)
    );
    let raw = std::fs::read_to_string(&settings.tree_path).expect("read settings tree");
    assert!(
        raw.contains("Keyring: in-memory (headless)"),
        "headless keyring capability should be reported"
    );
    assert!(
        raw.contains("Window controls:"),
        "window-control capability should be reported"
    );
    assert!(
        raw.contains("File chooser: unavailable"),
        "headless file-chooser capability should be reported"
    );

    // Headless runs have no desktop portal file chooser: the command degrades with a status.
    let chooser = capture_palette(&builder, "file-dialog-gated", "Open repository");
    assert_eq!(
        status_text(&chooser),
        "File chooser unavailable in headless mode"
    );
    let _ = fs::remove_dir_all(dir);
}

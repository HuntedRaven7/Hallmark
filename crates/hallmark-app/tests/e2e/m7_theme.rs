//! M7 theming E2E: headless theme switching, persistence, custom theme recovery and PNG/tree checks.
//!
//! Drives the real `hallmark-app` binary through Rune's `--script` input replay to invoke
//! `theme.cycle_mode`, `theme.select_accent` and `theme.reset` via the command palette, then
//! verifies both the rendered PNG/element tree and the `.hallmark/theme.json` files on disk.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use hallmark_test::git::GitFixture;
use hallmark_test::headless::{HeadlessApp, HeadlessRun, InputScript};

use crate::common::{app, artifact_root, assert_snapshot, capture, has_command, repo_app};

fn status_text(run: &HeadlessRun) -> String {
    run.tree()
        .expect("element tree")
        .elements
        .iter()
        .find(|element| element.key.as_deref() == Some("status-message"))
        .and_then(|element| element.text.clone())
        .unwrap_or_default()
}

fn config_dir() -> std::path::PathBuf {
    // Both E2E scenarios run in parallel in the same process, so each needs a unique config dir.
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("hallmark-m7-theme-e2e-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join(".hallmark")).expect("create theme config dir");
    dir
}

fn write_config(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create config parent");
    }
    fs::write(path, text).expect("write theme config");
}

fn palette_script(search: &str) -> InputScript {
    // Rune replays `type` events over several frames, so leave generous time between opening
    // the palette, typing the short query, and pressing Enter.
    InputScript::from_json(&format!(
        r#"[
          {{"t": 0.10, "type": "key", "name": "p", "cmd": true}},
          {{"t": 0.25, "type": "type", "text": {search:?}}},
          {{"t": 0.90, "type": "key", "name": "Enter"}}
        ]"#
    ))
    .expect("valid palette script")
}

fn scripted_builder(builder: &HeadlessApp, name: &str, search: &str) -> HeadlessApp {
    let path = artifact_root("m7-theme").join(format!("{name}.json"));
    palette_script(search)
        .write(&path)
        .expect("write input script");
    builder.clone().script_file(path).frames(120).every(10)
}

#[test]
fn m7_theme_runtime_switch_and_persistence() {
    for id in ["theme.cycle_mode", "theme.select_accent", "theme.reset"] {
        assert!(has_command(id), "missing command {id}");
    }

    let dir = config_dir();
    let global = dir.join(".hallmark/theme.json");
    write_config(
        &global,
        r#"{"version":1,"mode":"light","accent":"ubuntu_orange"}"#,
    );
    let builder = app().env("HALLMARK_CONFIG_DIR", &dir);

    let initial = capture(&builder, "m7-theme", "light-default");
    assert_snapshot(&initial, "m7-theme", "light-default");
    initial
        .tree()
        .expect("element tree")
        .assert_key("status-message")
        .expect("status message");

    // Palette → Cycle theme mode: Light → Dark, persisted to the global theme.json.
    let cycle = scripted_builder(&builder, "cycle-mode", "cyc");
    let run = capture(&cycle, "m7-theme", "cycle-mode");
    assert_snapshot(&run, "m7-theme", "cycle-mode");
    run.tree()
        .expect("element tree")
        .assert_key("status-message")
        .expect("status message");
    let persisted = fs::read_to_string(&global).expect("persisted theme.json");
    assert!(
        persisted.contains("\"mode\": \"dark\""),
        "theme mode was not persisted: {persisted}"
    );
    assert!(
        !persisted.contains("#") && !persisted.contains("token"),
        "config must not store color tokens or secrets: {persisted}"
    );

    // Palette → Select next accent: Ubuntu Orange → Bark.
    let accent = scripted_builder(&builder, "select-accent", "acc");
    let run = capture(&accent, "m7-theme", "select-accent");
    assert_snapshot(&run, "m7-theme", "select-accent");
    let persisted = fs::read_to_string(&global).expect("persisted theme.json");
    assert!(
        persisted.contains("\"accent\": \"bark\""),
        "accent was not persisted: {persisted}"
    );

    // Palette → Reset theme to default: Yaru Light / Ubuntu Orange.
    let reset = scripted_builder(&builder, "reset", "reset");
    let run = capture(&reset, "m7-theme", "reset");
    assert_snapshot(&run, "m7-theme", "reset");
    let persisted = fs::read_to_string(&global).expect("persisted theme.json");
    assert!(
        persisted.contains("\"mode\": \"light\"")
            && persisted.contains("\"accent\": \"ubuntu_orange\""),
        "theme was not reset: {persisted}"
    );

    // Startup theme override: status text and rendered PNG change for a dark/accent selection.
    let startup_dark = capture(
        &builder.env("HALLMARK_THEME", "dark:blue"),
        "m7-theme",
        "startup-dark",
    );
    assert_snapshot(&startup_dark, "m7-theme", "startup-dark");
    assert!(
        status_text(&startup_dark).contains("Theme: Yaru Dark · Blue"),
        "expected startup theme status, got: {:?}",
        status_text(&startup_dark)
    );
    assert_ne!(
        initial.png().expect("light PNG").bytes,
        startup_dark.png().expect("dark PNG").bytes,
        "theme switch must visibly change the rendered PNG"
    );
}

#[test]
fn m7_theme_per_repo_override_and_corrupt_config_recovery() {
    let dir = config_dir();
    let global = dir.join(".hallmark/theme.json");
    write_config(
        &global,
        r#"{"version":1,"mode":"light","accent":"ubuntu_orange"}"#,
    );

    let fixture = GitFixture::new().expect("git fixture");
    let repo = fixture.init("theme-repo").expect("init repo");
    let repo_config = repo.path().join(".hallmark/theme.json");
    write_config(
        &repo_config,
        r#"{"version":1,"mode":"mixed","accent":"purple"}"#,
    );

    let builder = repo_app(repo.path(), None).env("HALLMARK_CONFIG_DIR", &dir);
    let run = capture(&builder, "m7-theme", "mixed-repo");
    assert_snapshot(&run, "m7-theme", "mixed-repo");

    let cycle = scripted_builder(&builder, "repo-cycle", "cyc");
    let run = capture(&cycle, "m7-theme", "repo-cycle");
    assert_snapshot(&run, "m7-theme", "repo-cycle");
    let repo_persisted = fs::read_to_string(&repo_config).expect("repo theme.json");
    assert!(
        repo_persisted.contains("\"mode\": \"high_contrast\"")
            && repo_persisted.contains("\"accent\": \"purple\""),
        "per-repo selection not persisted: {repo_persisted}"
    );
    assert_eq!(
        fs::read_to_string(&global).expect("global config"),
        r#"{"version":1,"mode":"light","accent":"ubuntu_orange"}"#,
        "global config must stay untouched when a repo override is active"
    );

    // Corrupt global theme.json: safe fallback to Yaru Light, valid PNG/tree.
    write_config(&global, "{ not valid json");
    let run = capture(
        &app().env("HALLMARK_CONFIG_DIR", &dir),
        "m7-theme",
        "corrupt-recovery",
    );
    assert_snapshot(&run, "m7-theme", "corrupt-recovery");
    assert!(status_text(&run).contains("View: Changes"));

    // An invalid custom theme file reports its error without breaking rendering.
    let bad_custom = dir.join(".hallmark/bad.toml");
    write_config(&bad_custom, "bg = \"not-hex-color\"\n");
    write_config(
        &global,
        &format!(
            r#"{{"version":1,"mode":"dark","custom_theme":{:?}}}"#,
            bad_custom.to_string_lossy()
        ),
    );
    let run = capture(
        &app().env("HALLMARK_CONFIG_DIR", &dir),
        "m7-theme",
        "invalid-custom",
    );
    assert_snapshot(&run, "m7-theme", "invalid-custom");
    let status = status_text(&run);
    assert!(
        status.contains("custom theme ignored"),
        "expected custom theme error in status, got: {status}"
    );
    let _ = fs::remove_dir_all(dir);

    // Explicit high-contrast startup override renders a valid PNG and tree.
    let hc = capture(
        &app().env("HALLMARK_THEME", "high_contrast:blue"),
        "m7-theme",
        "high-contrast",
    );
    assert_snapshot(&hc, "m7-theme", "high-contrast");
    assert!(
        status_text(&hc).contains("Theme: Yaru High Contrast · Blue"),
        "expected high contrast status"
    );
}

/// Headless light/dark PNG + element-tree snapshots for every M7 workspace surface.
///
/// Captures run on Linux, macOS and Windows in CI; `assert_snapshot` checks PNG dimensions and
/// layout warnings, and compares against committed per-OS baselines when present.
#[test]
fn m7_theme_yaru_light_and_dark_snapshots() {
    let dir = config_dir();
    let global = dir.join(".hallmark/theme.json");
    write_config(
        &global,
        r#"{"version":1,"mode":"light","accent":"ubuntu_orange"}"#,
    );
    let base = app()
        .env("HALLMARK_CONFIG_DIR", &dir)
        .arg("--hallmark-tabs")
        .arg("3");

    for view in ["changes", "review", "history", "worktrees", "keymap"] {
        let light_builder = base
            .clone()
            .env("HALLMARK_VIEW", view)
            .env("HALLMARK_THEME", "light");
        let dark_builder = base
            .clone()
            .env("HALLMARK_VIEW", view)
            .env("HALLMARK_THEME", "dark");
        let light_name = format!("light-{view}");
        let dark_name = format!("dark-{view}");

        let light = capture(&light_builder, "m7-theme-yaru", &light_name);
        assert_snapshot(&light, "m7-theme-yaru", &light_name);
        assert!(
            status_text(&light).contains("Theme: Yaru Light"),
            "expected Yaru Light status on {view}, got {:?}",
            status_text(&light)
        );

        let dark = capture(&dark_builder, "m7-theme-yaru", &dark_name);
        assert_snapshot(&dark, "m7-theme-yaru", &dark_name);
        assert!(
            status_text(&dark).contains("Theme: Yaru Dark"),
            "expected Yaru Dark status on {view}, got {:?}",
            status_text(&dark)
        );

        assert_ne!(
            light.png().expect("light PNG").bytes,
            dark.png().expect("dark PNG").bytes,
            "Yaru Light and Yaru Dark must visibly differ on {view}"
        );
    }

    let _ = fs::remove_dir_all(dir);
}

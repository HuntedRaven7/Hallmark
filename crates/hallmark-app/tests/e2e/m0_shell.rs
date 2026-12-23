//! M0 Foundation — app shell, command palette and keyboard model.
//!
//! Drives the default 2,000-line synthetic diff (no repository needed) through headless Rune
//! `--snap`, `--tree` and `--script`, asserting element-tree keys, accessibility roles, focus
//! navigation and deterministic PNG rendering.

use hallmark_test::headless::assert_png_eq;

use crate::common::{app, assert_snapshot, capture, capture_script, has_command, skip_planned};

#[test]
fn m0_shell_palette_keyboard() {
    let builder = app();
    let initial = capture(&builder, "m0-shell", "initial");
    assert_snapshot(&initial, "m0-shell", "initial");
    let tree = initial.tree().expect("initial tree");
    for key in [
        "hallmark-window",
        "diff-header",
        "diff-title",
        "diff-line-count",
        "diff-viewport",
        "diff-controls",
        "header-palette-button",
        "shell-sidebar",
        "nav-changes",
        "nav-review",
        "nav-history",
        "nav-keymap",
        "view-status",
        "shell-status",
        "status-command-count",
    ] {
        tree.assert_key(key).expect("shell key present");
    }
    tree.assert_text_contains("diff-line-count", "2000 lines")
        .expect("virtualized diff line count");

    // Deterministic rendering: the same inputs produce byte-identical PNGs on the same OS.
    let repeat = capture(&builder, "m0-shell", "repeat");
    assert_png_eq(&initial.snap_path, &repeat.snap_path)
        .expect("headless PNG capture is deterministic");

    // Command palette: cmd+p opens, typing filters to "Go to History", Enter switches views.
    let palette = capture_script(&builder, "m0-shell", "palette", "m0_palette.json", 60, 5);
    assert_snapshot(&palette, "m0-shell", "palette");
    let palette_tree = palette.tree().expect("palette tree");
    for key in ["command-palette", "palette-search", "palette-results"] {
        palette_tree.assert_key(key).expect("palette key");
    }
    assert!(
        palette_tree
            .keys()
            .iter()
            .any(|k| k.starts_with("palette-result-")),
        "palette should list matching commands"
    );
    let executed = capture_script(
        &builder,
        "m0-shell",
        "palette-execute",
        "m0_palette_execute.json",
        60,
        5,
    );
    assert_snapshot(&executed, "m0-shell", "palette-execute");
    executed
        .tree()
        .expect("executed tree")
        .assert_text("view-title", "History")
        .expect("palette Enter ran Go to History");

    // Keyboard: Tab navigation, cmd+d side-by-side toggle, cmd+Down hunk nav, cmd+k keymap,
    // cmd+b sidebar toggle.
    let keyboard = capture_script(&builder, "m0-shell", "keyboard", "m0_keyboard.json", 60, 5);
    assert_snapshot(&keyboard, "m0-shell", "keyboard");
    let keyboard_tree = keyboard.tree().expect("keyboard tree");
    keyboard_tree
        .assert_key("keymap-viewport")
        .expect("keymap view");
    keyboard_tree
        .assert_text_contains("keymap-conflicts", "No key conflicts")
        .expect("keymap reports no conflicts");
    assert!(
        keyboard_tree
            .keys()
            .iter()
            .any(|k| k.starts_with("keymap-row-")),
        "keymap should list commands"
    );

    // Palette/keyboard commands are implemented in M0; assert the registry rather than silently
    // passing if a chord is removed.
    for command in [
        "palette.open",
        "palette.execute",
        "shell.focus_next",
        "shell.toggle_sidebar",
        "view.changes",
        "view.review",
        "view.history",
        "view.keymap",
        "diff.next_hunk",
    ] {
        assert!(has_command(command), "M0 command {command} is registered");
    }
    skip_planned(
        "M0 custom keybinding editor UI",
        "keymap view is read-only; chords are bound in CommandRegistry",
    );
}

//! Keeps `docs/keyboard.md` in sync with `default_commands()`.
//!
//! The reference is generated from [`CommandRegistry`] introspection rather than maintained by
//! hand, so adding or rebinding a command fails CI until the docs are regenerated:
//!
//! ```sh
//! HALLMARK_UPDATE_KEYBOARD_DOCS=1 cargo test -p hallmark-app --test keyboard_reference
//! ```

use std::fmt::Write as _;
use std::path::PathBuf;

use hallmark_app::command::{Command, CommandRegistry};
use hallmark_app::shell::default_commands;
use hallmark_app::theme;
use rune::KeyPlatform;

const HEADER: &str = r#"# Keyboard shortcuts

<!-- Generated from `default_commands()` in `../crates/hallmark-app/src/shell.rs` by
     `../crates/hallmark-app/tests/keyboard_reference.rs`. Do not edit by hand.
     Run `HALLMARK_UPDATE_KEYBOARD_DOCS=1 cargo test -p hallmark-app --test keyboard_reference`
     to regenerate after changing commands. -->

Hallmark's command registry (`../crates/hallmark-app/src/command.rs`) gives every action a stable
command id, title, category and default chord. Press `mod+p` to open the command palette and
search by title, category or id; `mod+k` opens the in-app keybindings view.

## Platform modifier notes

- Chords are stored in Rune's canonical form (`mod+p`, `alt+shift+l`, ...). `mod` is
  `ChordMod::Primary`: **⌘ (Command) on macOS** and **Ctrl on Linux and Windows**. `alt` is
  Option (⌥) on macOS and Alt on Linux/Windows.
- The **Settings chord** column is the canonical string accepted by `Chord::parse` and
  `Keymap`; **macOS** and **Linux / Windows** columns show `Chord::label_on` for each
  platform. On macOS, `⌘` and `⌃` (Ctrl) are different physical keys; `mod` uses `⌘`.
- Bindings can be changed with `CommandRegistry::rebind` or a user `Keymap`; conflicts in
  default chords are rejected on all three platforms. Persisting user keymaps in the desktop
  settings UI is planned for M1.
- Non-command text editing keys (arrow keys, Home/End, Backspace, ...) are handled by the
  focused text field; see the [user guide](user-guide.md) for view-specific workflows.

## Default commands

Commands are grouped by category in registration order.
"#;

fn render() -> String {
    let mut all_commands = default_commands();
    all_commands.extend(theme::commands());
    let registry = CommandRegistry::new(all_commands).expect("built-in commands");
    for platform in [KeyPlatform::Linux, KeyPlatform::Mac, KeyPlatform::Windows] {
        assert!(
            registry.conflicts(platform).is_empty(),
            "default chords conflict on {platform:?}: {:?}",
            registry.conflicts(platform)
        );
    }

    let mut categories: Vec<(&'static str, Vec<&Command>)> = Vec::new();
    for command in registry.commands() {
        assert!(
            registry.keymap().binding(command.id).is_some(),
            "command {} has no default chord",
            command.id
        );
        if let Some((_, entries)) = categories
            .iter_mut()
            .find(|(category, _)| *category == command.category)
        {
            entries.push(command);
        } else {
            categories.push((command.category, vec![command]));
        }
    }

    let mut out = String::from(HEADER);
    out.push('\n');
    for (index, (category, entries)) in categories.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let _ = writeln!(out, "## {category}\n");
        let _ = writeln!(
            out,
            "| Command | Settings chord | macOS | Linux / Windows | Command ID |"
        );
        let _ = writeln!(out, "| --- | --- | --- | --- | --- |");
        for command in entries {
            let chord = registry
                .keymap()
                .binding(command.id)
                .expect("checked above");
            let _ = writeln!(
                out,
                "| {} | `{}` | `{}` | `{}` | `{}` |",
                command.title,
                chord,
                chord.label_on(KeyPlatform::Mac),
                chord.label_on(KeyPlatform::Linux),
                command.id,
            );
        }
    }
    out
}

fn doc_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/keyboard.md")
}

#[test]
fn keyboard_reference_is_up_to_date() {
    let expected = render();
    let path = doc_path();
    if std::env::var_os("HALLMARK_UPDATE_KEYBOARD_DOCS").is_some() {
        std::fs::write(&path, &expected).expect("write docs/keyboard.md");
        return;
    }
    // Git may check out docs with CRLF on Windows; compare LF-normalized text.
    let actual = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .replace("\r\n", "\n");
    assert_eq!(
        actual, expected,
        "docs/keyboard.md is stale; run \
         `HALLMARK_UPDATE_KEYBOARD_DOCS=1 cargo test -p hallmark-app --test keyboard_reference` \
         to regenerate.\n--- expected ---\n{expected}\n--- actual ---\n{actual}"
    );
}

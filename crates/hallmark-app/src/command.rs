//! Command registry, configurable keymap, and fuzzy palette matching.
//!
//! Every Hallmark action is a [`Command`] with a stable [`CommandId`], a human title, a category,
//! and a default [`Chord`]. Feature modules (Changes view, staging, review, …) register their
//! commands by contributing `Command` values to [`CommandRegistry::register`]; no other part of
//! the shell needs to know their ids or keybindings.

use std::collections::BTreeMap;
use std::fmt;

use rune::{Chord, KeyEvent, KeyPlatform, Tx};

use crate::State;

/// Stable identifier for a command, used in keymaps, tests, and element keys.
pub type CommandId = &'static str;

/// One action in the Hallmark shell.
#[derive(Clone, Copy)]
pub struct Command {
    pub id: CommandId,
    pub title: &'static str,
    pub category: &'static str,
    /// Default chord. Users can rebind it through [`CommandRegistry::rebind`].
    pub chord: Chord,
    /// Handler invoked when the command is executed by key, palette, or press.
    pub run: fn(&mut State, &mut Tx),
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Command")
            .field("id", &self.id)
            .field("title", &self.title)
            .field("category", &self.category)
            .field("chord", &self.chord.to_string())
            .finish_non_exhaustive()
    }
}

/// Two commands bound to the same physical keys on a platform.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyConflict {
    pub chord: String,
    pub first: CommandId,
    pub second: CommandId,
}

/// Errors from registering commands or changing bindings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeymapError {
    UnknownCommand(CommandId),
    DuplicateCommand(CommandId),
    Conflict(KeyConflict),
}

impl fmt::Display for KeymapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownCommand(id) => write!(f, "keymap references unknown command {id:?}"),
            Self::DuplicateCommand(id) => write!(f, "command {id:?} is already registered"),
            Self::Conflict(c) => write!(
                f,
                "key conflict: {} is bound to both {:?} and {:?}",
                c.chord, c.first, c.second
            ),
        }
    }
}

impl std::error::Error for KeymapError {}

/// A configurable map from [`CommandId`] to [`Chord`].
///
/// Chords are stored in Rune's canonical form (`"mod+p"`), so a single keymap works across
/// macOS (⌘), Linux and Windows (Ctrl). Conflicts are checked with [`Chord::same_keys`], which
/// resolves `mod` and `ctrl`/`super` aliases for the active platform.
#[derive(Clone, Debug, Default)]
pub struct Keymap {
    bindings: BTreeMap<CommandId, Chord>,
}

impl Keymap {
    pub fn new(bindings: impl IntoIterator<Item = (CommandId, Chord)>) -> Self {
        Self {
            bindings: bindings.into_iter().collect(),
        }
    }

    pub fn binding(&self, id: CommandId) -> Option<Chord> {
        self.bindings.get(id).copied()
    }

    pub fn set(&mut self, id: CommandId, chord: Chord) -> Option<Chord> {
        self.bindings.insert(id, chord)
    }

    pub fn iter(&self) -> impl Iterator<Item = (CommandId, Chord)> + '_ {
        self.bindings.iter().map(|(&id, &chord)| (id, chord))
    }

    /// Binds `id` to `chord` unless another command already owns those keys on `platform`.
    pub fn bind(
        &mut self,
        id: CommandId,
        chord: Chord,
        platform: KeyPlatform,
    ) -> Result<(), KeymapError> {
        if let Some(conflict) = self.find_conflict(id, chord, platform) {
            return Err(KeymapError::Conflict(conflict));
        }
        self.bindings.insert(id, chord);
        Ok(())
    }

    /// All chords bound to more than one command on `platform`.
    pub fn conflicts(&self, platform: KeyPlatform) -> Vec<KeyConflict> {
        let entries: Vec<(CommandId, Chord)> = self.iter().collect();
        let mut out = Vec::new();
        for (i, (first, a)) in entries.iter().enumerate() {
            for (second, b) in entries.iter().skip(i + 1) {
                if a.same_keys(b, platform) {
                    out.push(KeyConflict {
                        chord: a.to_string(),
                        first,
                        second,
                    });
                }
            }
        }
        out
    }

    fn find_conflict(
        &self,
        id: CommandId,
        chord: Chord,
        platform: KeyPlatform,
    ) -> Option<KeyConflict> {
        self.iter().find_map(|(other, bound)| {
            (other != id && bound.same_keys(&chord, platform)).then(|| KeyConflict {
                chord: chord.to_string(),
                first: id,
                second: other,
            })
        })
    }

    /// First command whose binding matches `ev` on `platform`.
    pub fn lookup(&self, ev: &KeyEvent, platform: KeyPlatform) -> Option<CommandId> {
        self.iter()
            .find(|&(_, chord)| chord.matches_on(ev, platform))
            .map(|(id, _)| id)
    }

    /// Layout-aware variant of [`Self::lookup`], used when a `Tx` is available.
    pub fn lookup_tx(&self, ev: &KeyEvent, tx: &Tx) -> Option<CommandId> {
        self.iter()
            .find(|&(_, chord)| chord.matches_tx(ev, tx))
            .map(|(id, _)| id)
    }

    /// Display label for `id`'s current binding (for the palette and keymap view).
    pub fn label(&self, id: CommandId, platform: KeyPlatform) -> Option<String> {
        self.binding(id).map(|chord| chord.label_on(platform))
    }
}

/// A set of commands plus the active (possibly user-modified) keymap.
#[derive(Clone, Debug)]
pub struct CommandRegistry {
    commands: Vec<Command>,
    keymap: Keymap,
}

impl CommandRegistry {
    /// Builds a registry from `commands`, rejecting duplicate ids or conflicting default chords.
    pub fn new(commands: impl IntoIterator<Item = Command>) -> Result<Self, KeymapError> {
        let mut registry = Self {
            commands: Vec::new(),
            keymap: Keymap::default(),
        };
        for command in commands {
            registry.register(command)?;
        }
        Ok(registry)
    }

    pub fn commands(&self) -> &[Command] {
        &self.commands
    }

    pub fn keymap(&self) -> &Keymap {
        &self.keymap
    }

    pub fn get(&self, id: CommandId) -> Option<&Command> {
        self.commands.iter().find(|c| c.id == id)
    }

    /// Adds a command with its default keybinding. Feature crates/modules call this from
    /// [`crate::default_commands`] or at startup to extend the shell.
    pub fn register(&mut self, command: Command) -> Result<(), KeymapError> {
        if self.get(command.id).is_some() {
            return Err(KeymapError::DuplicateCommand(command.id));
        }
        self.keymap
            .bind(command.id, command.chord, KeyPlatform::current())?;
        self.commands.push(command);
        Ok(())
    }

    /// Changes one command's binding atomically, leaving the keymap untouched on conflict.
    pub fn rebind(&mut self, id: CommandId, chord: Chord) -> Result<(), KeymapError> {
        if self.get(id).is_none() {
            return Err(KeymapError::UnknownCommand(id));
        }
        self.keymap.bind(id, chord, KeyPlatform::current())
    }

    /// Installs a whole user keymap. Unknown command ids are rejected; duplicate chords are
    /// *allowed* here and returned so the UI can report them without losing the user's config.
    pub fn set_keymap(&mut self, keymap: Keymap) -> Result<Vec<KeyConflict>, KeymapError> {
        for (id, _) in keymap.iter() {
            if self.get(id).is_none() {
                return Err(KeymapError::UnknownCommand(id));
            }
        }
        let conflicts = keymap.conflicts(KeyPlatform::current());
        self.keymap = keymap;
        Ok(conflicts)
    }

    /// Conflicts in the active keymap on `platform` (empty for a valid keymap).
    pub fn conflicts(&self, platform: KeyPlatform) -> Vec<KeyConflict> {
        self.keymap.conflicts(platform)
    }

    /// Command bound to `ev`, if any.
    pub fn lookup(&self, ev: &KeyEvent, platform: KeyPlatform) -> Option<&Command> {
        let id = self.keymap.lookup(ev, platform)?;
        self.get(id)
    }

    pub fn lookup_tx(&self, ev: &KeyEvent, tx: &Tx) -> Option<&Command> {
        let id = self.keymap.lookup_tx(ev, tx)?;
        self.get(id)
    }

    /// Fuzzy-filtered commands for the palette, ordered best match first.
    pub fn search(&self, query: &str, platform: KeyPlatform) -> Vec<SearchHit<'_>> {
        let mut hits: Vec<SearchHit<'_>> = self
            .commands
            .iter()
            .enumerate()
            .filter_map(|(order, command)| {
                let score = match fuzzy_score(query, command.title) {
                    Some(score) => score,
                    None => {
                        fuzzy_score(query, &format!("{} {}", command.category, command.id))? / 2
                    }
                };
                Some(SearchHit {
                    command,
                    chord: self.keymap.label(command.id, platform),
                    score,
                    order,
                })
            })
            .collect();
        hits.sort_by(|a, b| b.score.cmp(&a.score).then(a.order.cmp(&b.order)));
        hits
    }
}

/// One result row in the command palette.
#[derive(Clone, Debug)]
pub struct SearchHit<'a> {
    pub command: &'a Command,
    pub chord: Option<String>,
    pub score: u32,
    order: usize,
}

/// Case-insensitive fuzzy subsequence score, or `None` when `query` does not match.
///
/// Rewards consecutive characters, word starts (`"open command palette"` → `"ocp"`), and
/// camel-case boundaries, and gently prefers shorter candidates.
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<u32> {
    let q: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    if q.is_empty() {
        return Some(1);
    }
    let chars: Vec<char> = candidate.chars().collect();
    let mut qi = 0;
    let mut score = 0u32;
    let mut prev_match = false;
    for (ci, &original) in chars.iter().enumerate() {
        if qi == q.len() {
            break;
        }
        let lower = original.to_lowercase().next().unwrap_or(original);
        if lower == q[qi] {
            score += 10;
            if prev_match {
                score += 8;
            }
            let word_start = ci == 0
                || !chars[ci - 1].is_alphanumeric()
                || (chars[ci - 1].is_lowercase() && original.is_uppercase());
            if word_start {
                score += 12;
            }
            qi += 1;
            prev_match = true;
        } else {
            prev_match = false;
        }
    }
    (qi == q.len()).then(|| score.saturating_sub(chars.len() as u32 / 4))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::{
        command_palette, default_commands, focus_next, focus_previous, open_history,
    };
    use rune::{ChordKey, ChordMod};

    fn cmd(id: CommandId, chord: &str) -> Command {
        Command {
            id,
            title: id,
            category: "Test",
            chord: chord.parse().expect("valid chord"),
            run: |_, _| {},
        }
    }

    #[test]
    fn fuzzy_score_ranks_word_starts_and_contiguous_matches() {
        assert_eq!(fuzzy_score("", "Open command palette"), Some(1));
        assert_eq!(fuzzy_score("xyz", "Open command palette"), None);
        let ocp = fuzzy_score("ocp", "Open command palette").expect("subsequence");
        let pal = fuzzy_score("pal", "Open command palette").expect("subsequence");
        assert!(ocp > 0 && pal > 0);
        assert!(
            fuzzy_score("pal", "Open command palette")
                > fuzzy_score("pal", "A very long path to panel settings"),
            "shorter/tighter match should win"
        );
        assert!(fuzzy_score("OCP", "Open command palette").expect("case-insensitive") == ocp);
    }

    #[test]
    fn registry_finds_commands_by_chord_and_searches_by_title() {
        let registry = CommandRegistry::new([
            cmd("palette.open", "mod+p"),
            cmd("view.changes", "mod+1"),
            cmd("view.history", "mod+3"),
        ])
        .expect("valid defaults");
        let ev = KeyEvent {
            key: rune::Key::Command('p'),
            mods: rune::Mods::CMD,
        };
        assert_eq!(
            registry.lookup(&ev, KeyPlatform::Linux).map(|c| c.id),
            Some("palette.open")
        );
        let hits = registry.search("vp", KeyPlatform::Linux);
        assert_eq!(hits[0].command.id, "view.changes");
        assert_eq!(hits[0].chord.as_deref(), Some("mod+1"));
        assert_eq!(registry.search("nothing", KeyPlatform::Linux).len(), 0);
    }

    #[test]
    fn rebind_is_configurable_and_reports_conflicts_without_mutating() {
        let mut registry = CommandRegistry::new([
            Command {
                id: "shell.open",
                title: "Open",
                category: "Shell",
                chord: Chord::new(ChordKey::Char('o')).with(ChordMod::Primary),
                run: |_, _| {},
            },
            Command {
                id: "shell.close",
                title: "Close",
                category: "Shell",
                chord: Chord::new(ChordKey::Char('c')).with(ChordMod::Primary),
                run: |_, _| {},
            },
        ])
        .expect("valid defaults");

        // Same physical key written with a platform-specific alias is still a conflict.
        let conflict = registry
            .rebind("shell.close", "ctrl+o".parse().expect("valid chord"))
            .unwrap_err();
        assert!(matches!(conflict, KeymapError::Conflict(_)), "{conflict}");
        assert_eq!(
            registry
                .keymap()
                .binding("shell.close")
                .unwrap()
                .to_string(),
            "mod+c"
        );

        registry
            .rebind("shell.close", "mod+shift+c".parse().expect("valid chord"))
            .expect("free chord");
        assert_eq!(
            registry
                .keymap()
                .binding("shell.close")
                .unwrap()
                .to_string(),
            "mod+shift+c"
        );
        assert_eq!(
            registry.rebind("shell.unknown", "mod+z".parse().expect("valid chord")),
            Err(KeymapError::UnknownCommand("shell.unknown"))
        );
    }

    #[test]
    fn set_keymap_reports_conflicts_for_display() {
        let mut registry = CommandRegistry::new([
            Command {
                id: "a",
                title: "A",
                category: "Shell",
                chord: "mod+a".parse().expect("chord"),
                run: |_, _| {},
            },
            Command {
                id: "b",
                title: "B",
                category: "Shell",
                chord: "mod+b".parse().expect("chord"),
                run: |_, _| {},
            },
        ])
        .expect("defaults");
        let conflicts = registry
            .set_keymap(Keymap::new([
                ("a", "mod+x".parse().expect("chord")),
                ("b", "ctrl+x".parse().expect("chord")),
            ]))
            .expect("known commands");
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].first, "a");
        assert_eq!(conflicts[0].second, "b");
        assert_eq!(registry.conflicts(KeyPlatform::current()).len(), 1);
    }

    #[test]
    fn builtin_registry_has_no_conflicts_and_every_command_has_a_binding() {
        let registry = CommandRegistry::new(default_commands()).expect("built-in commands");
        assert!(registry.commands().len() >= 10);
        assert!(registry.conflicts(KeyPlatform::Linux).is_empty());
        assert!(registry.conflicts(KeyPlatform::Mac).is_empty());
        assert!(registry.conflicts(KeyPlatform::Windows).is_empty());
        for command in registry.commands() {
            assert!(registry.keymap().binding(command.id).is_some());
        }
        type Handler = fn(&mut State, &mut Tx);
        assert_eq!(
            registry.get("palette.open").map(|c| c.run as Handler),
            Some(command_palette as Handler)
        );
        assert_eq!(
            registry.get("shell.focus_next").map(|c| c.run as Handler),
            Some(focus_next as Handler)
        );
        assert_eq!(
            registry
                .get("shell.focus_previous")
                .map(|c| c.run as Handler),
            Some(focus_previous as Handler)
        );
        assert_eq!(
            registry.get("view.history").map(|c| c.run as Handler),
            Some(open_history as Handler)
        );
    }
}

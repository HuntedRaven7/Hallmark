//! Hallmark's Rune UI: app shell, command palette, keyboard model, and virtualized diff viewer.
//!
//! The M0 spike's 2,000-line generated unified diff remains the main pane's content, so CI can
//! verify GPU text rendering, large-buffer scrolling, PNG snapshots and element-tree dumps
//! without a display server. On top of it sits the shell: command registry, configurable keymap,
//! fuzzy command palette, keyboard focus navigation, and accessible roles/labels.

#![forbid(unsafe_code)]

pub mod command;
pub mod diff_view;
pub mod history;
pub mod shell;
pub mod syntax;
pub mod word_diff;

use command::{CommandId, CommandRegistry};
use shell::{PaletteState, ViewId};

pub use shell::{app, app_spec, headless_runtime, run};

/// One line of a unified diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    /// Sign of the line in the diff: `'+'` (added), `'-'` (removed), `' '` (context), `'@'` (hunk).
    pub kind: char,
    pub text: String,
}

/// The app's state, shared by the windowed binary and headless tests.
pub struct State {
    pub title: String,
    pub lines: Vec<DiffLine>,
    /// Line indices of hunk headers, for keyboard hunk navigation.
    pub hunk_lines: Vec<usize>,
    pub selected_hunk: usize,
    pub diff_view: diff_view::DiffViewerState,
    pub history: history::HistoryState,
    pub view: ViewId,
    pub sidebar_open: bool,
    pub palette: Option<PaletteState>,
    pub registry: CommandRegistry,
    pub status: String,
    pub last_command: Option<CommandId>,
}

impl Default for State {
    fn default() -> Self {
        Self::new(2_000)
    }
}

impl State {
    /// Generates a deterministic synthetic diff with `line_count` rows.
    pub fn new(line_count: usize) -> Self {
        let mut lines = Vec::with_capacity(line_count);
        let mut hunk_lines = Vec::new();
        for i in 0..line_count {
            if i % 100 == 0 {
                hunk_lines.push(i);
                lines.push(DiffLine {
                    kind: '@',
                    text: format!("@@ -{},0 +{},0 @@", i + 1, i + 1),
                });
                continue;
            }
            let kind = match i % 7 {
                0 | 1 => '+',
                2 | 3 => '-',
                _ => ' ',
            };
            let indent = if i % 3 == 0 { "  " } else { " " };
            let crlf = if matches!(kind, '+' | '-') { "\r" } else { "" };
            lines.push(DiffLine {
                kind,
                text: format!(
                    "{kind}{indent}fn review_change_{i}() -> Result<Diff, Error> {{{crlf}"
                ),
            });
        }
        let diff_view = diff_view::DiffViewerState::from_unified_lines(&lines, &hunk_lines);
        Self {
            title: "Hallmark — Diff".to_owned(),
            lines,
            hunk_lines,
            diff_view,
            history: history::HistoryState::new(2_000),
            selected_hunk: 0,
            view: ViewId::Changes,
            sidebar_open: true,
            palette: None,
            registry: CommandRegistry::new(shell::default_commands()).expect("built-in commands"),
            status: format!("View: {}", ViewId::Changes.label()),
            last_command: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_a_large_deterministic_diff() {
        let a = State::new(2_000);
        let b = State::new(2_000);
        assert_eq!(a.lines.len(), 2_000);
        assert_eq!(a.lines, b.lines);
        assert_eq!(a.lines[0].kind, '@');
        assert_eq!(a.hunk_lines.len(), 20);
    }

    #[test]
    fn headless_frame_builds_the_diff_view() {
        let state = State::new(500);
        let rt = headless_runtime(state);
        assert!(rt.find("hallmark-window").is_some());
        assert!(rt.find("diff-header").is_some());
        assert!(rt.find("diff-viewport").is_some());
        let tree = rt.accessibility_json().to_string();
        assert!(tree.contains("Hallmark"), "tree: {tree}");
    }

    fn mounted_row_indices(rt: &rune::Runtime<State>) -> Vec<usize> {
        let mut indices: Vec<usize> = rt
            .elements()
            .iter()
            .filter_map(|e| e.key.as_deref())
            .filter_map(|k| k.strip_prefix("diff-line-"))
            .filter_map(|n| n.parse().ok())
            .collect();
        indices.sort_unstable();
        indices.dedup();
        indices
    }

    #[test]
    fn scrolls_a_large_buffer_without_mounting_every_row() {
        let mut rt = headless_runtime(State::new(2_000));
        let initial = mounted_row_indices(&rt);
        assert!(!initial.is_empty(), "no diff rows mounted");
        assert!(
            initial.len() < 300,
            "virtual_rows should mount a window of rows, not all 2000: {}",
            initial.len()
        );
        assert_eq!(initial[0], 0);

        let (x, y) = rt.find("diff-viewport").expect("diff viewport");
        rt.wheel(x, y, -4_000.0);
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        let scrolled = mounted_row_indices(&rt);
        assert!(
            scrolled[0] > initial[0],
            "wheel did not scroll the virtualized diff: {} -> {}",
            initial[0],
            scrolled[0]
        );
        assert!(
            scrolled.len() < 300,
            "still virtualized after scroll: {}",
            scrolled.len()
        );
    }
}

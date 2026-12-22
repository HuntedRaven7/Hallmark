//! Hallmark's Rune UI.
//!
//! The M0 spike app is a minimal, headless-testable diff viewer: it renders a large
//! generated unified diff with virtualized rows and a scroll viewport, so CI can verify
//! GPU text rendering, large-buffer scrolling, PNG snapshots and element-tree dumps
//! without a display server.

#![forbid(unsafe_code)]

use std::borrow::Cow;

use rune::tok::{self, space, type_};
use rune::{AppSpec, Cx, El, GrowthSpec, ScrollSpec, col, row, text};

/// One line of a unified diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    /// Sign of the line in the diff: `'+'` (added), `'-'` (removed), `' '` (context), `'@'` (hunk).
    pub kind: char,
    pub text: String,
}

/// The spike app's state.
pub struct State {
    pub title: String,
    pub lines: Vec<DiffLine>,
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
        lines.push(DiffLine {
            kind: '@',
            text: "@@ -1,0 +1,§ @@".replace('§', &line_count.to_string()),
        });
        for i in 1..line_count {
            let kind = match i % 7 {
                0 | 1 => '+',
                2 | 3 => '-',
                _ => ' ',
            };
            lines.push(DiffLine {
                kind,
                text: format!("{kind} fn review_change_{i}() -> Result<Diff, Error> {{"),
            });
        }
        Self {
            title: "Hallmark — Diff".to_owned(),
            lines,
        }
    }
}

fn view(s: &State, _: &mut Cx<State>) -> El {
    let t = tok::theme(true);
    let count = s.lines.len();

    col()
        .key("hallmark-window")
        .w_full()
        .h_full()
        .fill(t.bg)
        .child(
            row()
                .key("diff-header")
                .w_full()
                .h(44.0)
                .px(space::S3)
                .gap(space::S3)
                .items_center()
                .fill(t.card)
                .border(1.0, t.card_border)
                .child(
                    text(s.title.as_str())
                        .key("diff-title")
                        .font(type_::TITLE)
                        .color(t.text),
                )
                .child(
                    text(format!("{count} lines"))
                        .key("diff-line-count")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        )
        .child(
            col()
                .key("diff-viewport")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(
                    col()
                        .key("diff-rows")
                        .w_full()
                        .growth(GrowthSpec::default())
                        .virtual_rows(
                            count,
                            20.0,
                            |_s: &State, i| Cow::Owned(format!("diff-line-{i}")),
                            move |s: &State, i| {
                                let line = &s.lines[i];
                                let color = match line.kind {
                                    '+' => tok::accent(2, true),
                                    '-' => tok::accent(0, true),
                                    _ => t.text_secondary,
                                };
                                row()
                                    .h(20.0)
                                    .px(space::S3)
                                    .gap(space::S3)
                                    .child(
                                        text(format!("{:>4}", i + 1))
                                            .font(type_::MONO_CAPTION)
                                            .color(t.text_secondary),
                                    )
                                    .child(
                                        text(line.kind)
                                            .key("gutter")
                                            .font(type_::MONO_CAPTION)
                                            .color(color),
                                    )
                                    .child(
                                        text(line.text.as_str())
                                            .font(type_::MONO_CAPTION)
                                            .color(color),
                                    )
                            },
                        ),
                ),
        )
}

/// Builds the Rune app spec used both by the windowed binary and headless tests.
pub fn app_spec() -> AppSpec<State> {
    AppSpec::new("Hallmark", (900.0, 640.0), State::default, view)
}

/// Launches the Rune app (or processes headless CLI flags such as `--snap` and `--tree`).
pub fn run() {
    rune::run(app_spec());
}

/// Builds a headless runtime for integration tests without opening a window.
#[cfg(test)]
pub fn headless_runtime(state: State) -> rune::Runtime<State> {
    let env = rune::Env {
        system_dark: true,
        scale: 1.0,
    };
    let mut rt = rune::Runtime::new(state, view, (900.0, 640.0), env);
    rt.frame(0.0);
    rt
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

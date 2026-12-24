//! Visual history graph view: gutter, commit rows, live author/path/message filters and virtual
//! scrolling. Graph extraction lives in `hallmark-git::history`; this module owns only UI state
//! and rendering so a frame never performs repository I/O.

use std::borrow::Cow;
use std::path::Path;

use hallmark_git::history::{GraphNode, HistoryFilter, HistoryGraph, LoadOptions};
use rune::tok::{space, type_};
use rune::{
    Chord, ChordKey, ChordMod, Color, Cx, DragPayload, El, GrowthSpec, PayloadHoverPhase,
    ScrollSpec, Tx, col, el, row, text, text_input,
};

use crate::State;
use crate::command::Command;
use crate::reorder::{self, CommitDrag};
use crate::shell::{ViewId, set_view};
use crate::theme::{self, PaintTokens};

/// Row height in logical points for virtualized commit rows.
pub const HISTORY_ROW_HEIGHT: f32 = 22.0;

/// UI state of the history graph view.
#[derive(Clone, Debug)]
pub struct HistoryState {
    pub graph: HistoryGraph,
    pub author_query: rune::TextEdit,
    pub path_query: rune::TextEdit,
    pub message_query: rune::TextEdit,
    /// Indices into [`Self::graph`] matching the current filter, in graph order.
    pub visible: Vec<usize>,
    /// Index into [`Self::visible`].
    pub selected: usize,
    applied: HistoryFilter,
    dirty: bool,
}

impl Default for HistoryState {
    fn default() -> Self {
        Self::new(2_000)
    }
}

impl HistoryState {
    /// Creates a history state with a deterministic synthetic graph (no repository I/O).
    pub fn new(commit_count: usize) -> Self {
        let graph = HistoryGraph::synthetic(commit_count);
        let mut state = Self {
            graph,
            author_query: rune::TextEdit::new(""),
            path_query: rune::TextEdit::new(""),
            message_query: rune::TextEdit::new(""),
            visible: Vec::new(),
            selected: 0,
            applied: HistoryFilter::default(),
            dirty: true,
        };
        state.sync_filters();
        state
    }

    /// Loads a real graph with `gix` (call off the UI frame loop).
    pub fn from_repo(
        path: &Path,
        options: LoadOptions,
    ) -> Result<Self, hallmark_git::history::HistoryError> {
        let graph = HistoryGraph::from_repo_with_options(path, options)?;
        let mut state = Self::new(0);
        state.set_graph(graph);
        Ok(state)
    }

    /// Replaces the graph and recomputes filtered rows.
    pub fn set_graph(&mut self, graph: HistoryGraph) {
        self.graph = graph;
        self.dirty = true;
        self.sync_filters();
    }

    /// Current filter derived from the three text inputs.
    pub fn filter(&self) -> HistoryFilter {
        HistoryFilter {
            author: self.author_query.text.clone(),
            path: self.path_query.text.clone(),
            message: self.message_query.text.clone(),
        }
    }

    /// Sets all three filters programmatically (used by commands and tests).
    pub fn set_filter(&mut self, filter: HistoryFilter) {
        self.author_query = rune::TextEdit::new(&filter.author);
        self.path_query = rune::TextEdit::new(&filter.path);
        self.message_query = rune::TextEdit::new(&filter.message);
        self.sync_filters();
    }

    /// Recomputes `visible` when the text inputs changed. Cheap (O(1)) on unchanged frames.
    pub fn sync_filters(&mut self) -> bool {
        let filter = self.filter();
        if !self.dirty && filter == self.applied {
            return false;
        }
        self.applied = filter;
        self.dirty = false;
        self.visible = self.graph.filter(&self.applied);
        self.selected = self.selected.min(self.visible.len().saturating_sub(1));
        true
    }

    /// Number of visible commit rows.
    pub fn row_count(&self) -> usize {
        self.visible.len()
    }

    /// Currently selected commit node, if any.
    pub fn selected_node(&self) -> Option<&GraphNode> {
        self.visible
            .get(self.selected)
            .and_then(|&index| self.graph.nodes.get(index))
    }

    /// Selects a row index into [`Self::visible`].
    pub fn select_index(&mut self, index: usize) {
        if !self.visible.is_empty() {
            self.selected = index.min(self.visible.len() - 1);
        }
    }

    /// Moves selection one row down (towards older commits).
    pub fn select_next(&mut self) {
        if !self.visible.is_empty() {
            self.selected = (self.selected + 1).min(self.visible.len() - 1);
        }
    }

    /// Moves selection one row up (towards newer commits).
    pub fn select_previous(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }
}

const fn primary_key(key: ChordKey) -> Chord {
    Chord::new(key).with(ChordMod::Primary)
}

const fn alt_key(key: ChordKey) -> Chord {
    Chord::new(key).with(ChordMod::Alt)
}

/// Navigation and filter commands registered in the shell's [`crate::command::CommandRegistry`].
pub fn commands() -> Vec<Command> {
    vec![
        Command {
            id: "history.focus_search",
            title: "Focus history message search",
            category: "History",
            chord: primary_key(ChordKey::Char('f')),
            run: focus_message,
        },
        Command {
            id: "history.focus_author",
            title: "Focus history author filter",
            category: "History",
            chord: alt_key(ChordKey::Char('a')),
            run: focus_author,
        },
        Command {
            id: "history.focus_path",
            title: "Focus history path filter",
            category: "History",
            chord: alt_key(ChordKey::Char('p')),
            run: focus_path,
        },
        Command {
            id: "history.clear_filters",
            title: "Clear history filters",
            category: "History",
            chord: primary_key(ChordKey::Char('f')).with(ChordMod::Shift),
            run: clear_filters,
        },
        Command {
            id: "history.next_commit",
            title: "Next commit in history",
            category: "History",
            chord: alt_key(ChordKey::Down),
            run: next_commit,
        },
        Command {
            id: "history.previous_commit",
            title: "Previous commit in history",
            category: "History",
            chord: alt_key(ChordKey::Up),
            run: previous_commit,
        },
        Command {
            id: "history.open_commit",
            title: "Open selected commit diff",
            category: "History",
            chord: alt_key(ChordKey::Enter),
            run: open_commit,
        },
    ]
}

fn open_history(s: &mut State, tx: &mut Tx) {
    s.history.sync_filters();
    set_view(s, tx, ViewId::History);
}

pub fn focus_message(s: &mut State, tx: &mut Tx) {
    open_history(s, tx);
    tx.focus("history-message-input", true);
    s.status = "Focus: Filter by message".to_owned();
}

pub fn focus_author(s: &mut State, tx: &mut Tx) {
    open_history(s, tx);
    tx.focus("history-author-input", true);
    s.status = "Focus: Filter by author".to_owned();
}

pub fn focus_path(s: &mut State, tx: &mut Tx) {
    open_history(s, tx);
    tx.focus("history-path-input", true);
    s.status = "Focus: Filter by path".to_owned();
}

pub fn clear_filters(s: &mut State, tx: &mut Tx) {
    s.history.set_filter(HistoryFilter::default());
    open_history(s, tx);
    s.status = "History filters cleared".to_owned();
}

pub fn next_commit(s: &mut State, _: &mut Tx) {
    s.history.select_next();
    if let Some(node) = s.history.selected_node() {
        s.status = format!("Commit {} {}", node.short_id, node.message);
    }
}

pub fn previous_commit(s: &mut State, _: &mut Tx) {
    s.history.select_previous();
    if let Some(node) = s.history.selected_node() {
        s.status = format!("Commit {} {}", node.short_id, node.message);
    }
}

pub fn open_commit(s: &mut State, tx: &mut Tx) {
    if let Some(node) = s.history.selected_node() {
        s.status = format!("Opened commit {} {}", node.short_id, node.message);
        set_view(s, tx, ViewId::Review);
    }
}

fn on_clear_press(s: &mut State, tx: &mut Tx) {
    clear_filters(s, tx);
}

fn filter_input(
    key: &'static str,
    label: &'static str,
    placeholder: &'static str,
    edit: &rune::TextEdit,
    selector: fn(&mut State) -> &mut rune::TextEdit,
    p: &PaintTokens,
) -> El {
    text_input(edit, type_::MONO_CAPTION.lh(24.0))
        .key(key)
        .label(label)
        .placeholder(placeholder, p.text_secondary)
        .single_line()
        .w(132.0)
        .px(space::S2)
        .radius(p.radius_sm)
        .fill(p.input_bg)
        .border(1.0, p.card_border)
        .color(p.text)
        .on_edit(selector)
}

/// Renders the virtualized history graph into the shell's main pane.
pub fn view(s: &State, _: &mut Cx<State>) -> El {
    let p = s.theme.paint();
    let clear = theme::focus_ring(
        row()
            .key("history-clear-filters")
            .role("button")
            .label("Clear history filters")
            .h(24.0)
            .px(space::S2)
            .center_y()
            .radius(p.radius_sm)
            .fill(p.control)
            .border(1.0, p.card_border)
            .child(text("Clear").font(type_::MONO_CAPTION).color(p.text))
            .on_press(on_clear_press),
        &p,
    );

    let controls = row()
        .key("history-controls")
        .role("toolbar")
        .label("History filters")
        .w_full()
        .h(32.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.separator)
        .child(filter_input(
            "history-author-input",
            "Filter by author",
            "Author…",
            &s.history.author_query,
            |st| &mut st.history.author_query,
            &p,
        ))
        .child(filter_input(
            "history-path-input",
            "Filter by path",
            "Path…",
            &s.history.path_query,
            |st| &mut st.history.path_query,
            &p,
        ))
        .child(filter_input(
            "history-message-input",
            "Filter by message",
            "Message…",
            &s.history.message_query,
            |st| &mut st.history.message_query,
            &p,
        ))
        .child(el().grow(1.0));
    let meta = row()
        .key("history-meta")
        .w_full()
        .h(26.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.card)
        .border(1.0, p.separator)
        .child(clear)
        .child(
            text(format!(
                "{}/{} · L{}",
                s.history.row_count(),
                s.history.graph.nodes.len(),
                s.history.graph.lanes
            ))
            .key("history-match-count")
            .font(type_::MONO_CAPTION)
            .color(p.text_secondary),
        )
        .child(el().grow(1.0))
        .child(
            text(format!("Drag: {}", s.reorder.mode.label()))
                .key("history-drag-mode")
                .font(type_::MONO_CAPTION)
                .color(p.accent),
        );

    let viewport = col()
        .key("history-viewport")
        .role("region")
        .label("Commit history graph")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .child(
            col()
                .key("history-rows")
                .w_full()
                .growth(GrowthSpec::default())
                .virtual_rows(
                    s.history.row_count(),
                    HISTORY_ROW_HEIGHT,
                    |_s: &State, i| Cow::Owned(format!("history-row-{i}")),
                    |s: &State, i| render_row(s, i),
                ),
        );

    col()
        .key("history-graph")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(controls)
        .child(meta)
        .child(reorder::cherry_targets_view(s, &p))
        .child(viewport)
}

fn render_row(s: &State, i: usize) -> El {
    let p = s.theme.paint();
    let Some(&node_index) = s.history.visible.get(i) else {
        return row().h(HISTORY_ROW_HEIGHT);
    };
    let Some(node) = s.history.graph.nodes.get(node_index) else {
        return row().h(HISTORY_ROW_HEIGHT);
    };
    let selected = i == s.history.selected;
    let commit_index = s.reorder.index_of(&node.id);
    let hovered = commit_index.is_some_and(|idx| s.reorder.drop_hover == Some(idx));
    let label = format!("{} {} {}", node.short_id, node.author, node.message);
    let mut base = row()
        .h(HISTORY_ROW_HEIGHT)
        .w_full()
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(if selected {
            p.accent_selection_bg
        } else if hovered {
            p.success_bg
        } else {
            Color::TRANSPARENT
        })
        .border(
            1.0,
            if selected {
                p.accent_selection_border
            } else if hovered {
                p.success
            } else {
                Color::TRANSPARENT
            },
        )
        .role("row")
        .label(label)
        .focusable(true)
        .on_press(move |st: &mut State, _: &mut Tx| {
            st.history.select_index(i);
            st.status = format!(
                "Selected commit {}",
                st.history.graph.nodes[node_index].short_id
            );
        });

    if let Some(commit_index) = commit_index {
        base = base
            .on_drag_payload(move |st: &State| reorder::drag_payload_for(st, commit_index))
            .accepts_payload(|_: &State, p: &DragPayload| p.is::<CommitDrag>())
            .on_payload_hover(move |st: &mut State, hover, _tx| {
                if hover.entered() {
                    st.reorder.drop_hover = Some(commit_index);
                } else if matches!(hover.phase(), PayloadHoverPhase::Leave)
                    && st.reorder.drop_hover == Some(commit_index)
                {
                    st.reorder.drop_hover = None;
                }
            })
            .on_payload_drop_as(move |st: &mut State, drag: &CommitDrag, _point, tx| {
                reorder::on_commit_drop(st, drag, commit_index, tx);
            });
    }

    let mut r = theme::focus_ring(
        base.child(
            text(node.gutter.as_str())
                .key(format!("history-gutter-{i}"))
                .font(type_::MONO_CAPTION)
                .color(p.accent),
        )
        .child(
            text(node.short_id.as_str())
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        )
        .child(
            text(node.author.as_str())
                .font(type_::MONO_CAPTION)
                .color(p.secondary_accent),
        )
        .child(
            text(node.message.as_str())
                .key(format!("history-message-{i}"))
                .font(type_::BODY)
                .color(p.text),
        ),
        &p,
    );
    if node.is_merge() {
        r = r.child(
            text("merge")
                .font(type_::MONO_CAPTION)
                .color(p.secondary_accent),
        );
    }
    for reference in &node.refs {
        r = r.child(
            text(reference.as_str())
                .key(format!("history-ref-{i}-{reference}"))
                .font(type_::MONO_CAPTION)
                .color(p.accent),
        );
    }
    r.child(el().grow(1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_and_navigation_update_visible_rows() {
        let mut state = HistoryState::new(100);
        assert_eq!(state.row_count(), 100);
        state.set_filter(HistoryFilter {
            author: "Grace".into(),
            ..HistoryFilter::default()
        });
        assert_eq!(state.row_count(), 25);
        assert!(state.selected_node().is_some_and(|n| n.author == "Grace"));
        state.select_next();
        assert_eq!(state.selected, 1);
        state.select_previous();
        assert_eq!(state.selected, 0);

        state.set_filter(HistoryFilter {
            path: "src/diff_view.rs".into(),
            message: "graph".into(),
            ..HistoryFilter::default()
        });
        assert!(!state.visible.is_empty());
        assert!(state.visible.len() < 5_000);
        state.set_filter(HistoryFilter::default());
        assert_eq!(state.row_count(), 100);
    }

    #[test]
    fn registry_contains_history_navigation_commands() {
        use crate::command::CommandRegistry;
        use crate::shell::default_commands;
        let registry = CommandRegistry::new(default_commands()).expect("commands");
        for id in [
            "history.focus_search",
            "history.focus_author",
            "history.focus_path",
            "history.clear_filters",
            "history.next_commit",
            "history.previous_commit",
            "history.open_commit",
        ] {
            assert!(registry.get(id).is_some(), "missing command {id}");
        }
    }
}

//! Split view and side-by-side session comparison (M7, issue #132).
//!
//! Builds on [`crate::lane_board::SplitAxis`] and the `split.*` command family: two panes share
//! the window's main body, have independent focus/session/hunk/lane selection, a draggable sash
//! with a keyboard alternative, swap/close commands and an optional synchronized hunk navigation
//! mode for comparing diffs, lanes and agent results.
//!
//! No I/O happens here. All state is serde-safe so [`crate::session_store`] can persist the split
//! layout with the rest of the workspace.

use serde::{Deserialize, Serialize};

use crate::State;
use crate::command::Command;
use crate::lane_board::SplitAxis;
use crate::session::SessionId;
use crate::shell::ViewId;
use crate::tabs;
use crate::theme::{self, PaintTokens};
use rune::tok::{space, type_};
use rune::{Cursor, Cx, Drag, El, Orientation, Phase, Tx, col, el, memo, row, text};

/// Minimum fraction of the split container owned by the first pane.
pub const MIN_SPLIT_RATIO: f32 = 0.2;
/// Maximum fraction of the split container owned by the first pane.
pub const MAX_SPLIT_RATIO: f32 = 0.8;
/// Hit width (horizontal split) or height (vertical split) of the draggable sash.
pub const SASH_SIZE: f32 = 8.0;
/// Bounded number of hunk rows rendered in a comparison pane.
pub const MAX_COMPARE_HUNKS: usize = 8;
/// Bounded number of lane rows rendered in a comparison pane.
pub const MAX_COMPARE_LANES: usize = 6;

const fn mod_alt_shift_key(key: rune::ChordKey) -> rune::Chord {
    rune::Chord::new(key)
        .with(rune::ChordMod::Primary)
        .with(rune::ChordMod::Alt)
        .with(rune::ChordMod::Shift)
}

const fn alt_shift_key(key: rune::ChordKey) -> rune::Chord {
    rune::Chord::new(key)
        .with(rune::ChordMod::Alt)
        .with(rune::ChordMod::Shift)
}

/// Selection state owned by one split pane, preserved across focus switches and persistence.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SplitPaneState {
    pub session_id: Option<SessionId>,
    pub selected_hunk: usize,
    pub selected_lane: usize,
    pub view: String,
}

/// Serde-safe layout state for the split comparison view.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SplitViewState {
    /// Fraction of the split container given to pane 1 (`0.2..=0.8`).
    pub ratio: f32,
    /// Independent selection for pane 1 and pane 2.
    pub panes: [SplitPaneState; 2],
    /// Whether the sash is currently held by a drag gesture.
    #[serde(skip)]
    pub sash_dragging: bool,
}

impl Default for SplitViewState {
    fn default() -> Self {
        Self {
            ratio: 0.5,
            panes: [SplitPaneState::default(), SplitPaneState::default()],
            sash_dragging: false,
        }
    }
}

impl SplitViewState {
    /// Clamps a user-supplied split ratio to the usable range.
    #[must_use]
    pub fn clamp_ratio(ratio: f32) -> f32 {
        if ratio.is_finite() {
            ratio.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO)
        } else {
            0.5
        }
    }
}

/// Snapshots the active session's selection into the focused pane.
pub fn sync_from_active(s: &mut State) {
    if s.lane_board.split.is_none() {
        return;
    }
    let focus = s.lane_board.split_focus.min(1);
    let pane = &mut s.split_view.panes[focus];
    pane.session_id = s.sessions.active_id().cloned();
    pane.selected_hunk = s.selected_hunk;
    pane.selected_lane = if s.view == ViewId::Focus {
        s.focus_pane.selected_lane
    } else {
        s.sessions
            .active()
            .map_or(0, |session| session.selected_lane)
    };
    pane.view = view_label(s.view).to_owned();
}

fn view_label(view: ViewId) -> &'static str {
    match view {
        ViewId::Changes => "changes",
        ViewId::Review => "review",
        ViewId::History => "history",
        ViewId::Worktrees => "worktrees",
        ViewId::Keymap => "keymap",
        ViewId::Focus => "focus",
        ViewId::AgentTask => "agent_task",
        ViewId::PullRequest => "pr_review",
    }
}

fn short_repo(repo: &str) -> String {
    let name = repo.rsplit(['/', '\\']).next().unwrap_or(repo).trim();
    if name.is_empty() {
        "workspace".to_owned()
    } else {
        name.chars().take(14).collect()
    }
}

fn title_for(s: &State, pane: usize) -> String {
    let id = s.split_view.panes[pane].session_id.as_ref();
    id.and_then(|id| s.sessions.find(id))
        .map_or_else(|| "No session".to_owned(), |session| session.title.clone())
}

/// Opens a horizontal or vertical split, placing a second session beside the active one when
/// available so two diffs/lanes/agent results can be compared immediately.
pub fn open_split(s: &mut State, _tx: &mut Tx, axis: SplitAxis) {
    save_outgoing(s);
    s.lane_board.split = Some(axis);
    s.lane_board.split_focus = 0;
    s.lane_board.last_keyboard_alternative = Some("split.open".to_owned());
    let active = s.sessions.active_id().cloned();
    let candidate = active
        .as_ref()
        .and_then(|id| s.sessions.find(id))
        .and_then(|session| {
            s.sessions
                .sessions()
                .iter()
                .find(|other| other.id != session.id && other.repo_id == session.repo_id)
        })
        .or_else(|| {
            active.as_ref().and_then(|id| {
                s.sessions
                    .sessions()
                    .iter()
                    .find(|other| Some(&other.id) != Some(id))
            })
        })
        .map(|session| session.id.clone());
    let hunk = s.selected_hunk;
    s.split_view.panes[0] = SplitPaneState {
        session_id: active.clone(),
        selected_hunk: hunk,
        selected_lane: s
            .sessions
            .active()
            .map_or(0, |session| session.selected_lane),
        view: view_label(s.view).to_owned(),
    };
    s.split_view.panes[1] = SplitPaneState {
        session_id: candidate.clone(),
        selected_hunk: hunk,
        selected_lane: candidate
            .as_ref()
            .and_then(|id| s.sessions.find(id))
            .map_or(0, |session| session.selected_lane),
        view: view_label(s.view).to_owned(),
    };
    if s.lane_board.split_sync {
        s.split_view.panes[1].selected_hunk = hunk;
    }
    s.set_status(format!(
        "Split view {}: {} | {}",
        axis.label(),
        title_for(s, 0),
        title_for(s, 1)
    ));
}

fn save_outgoing(s: &mut State) {
    if s.lane_board.split.is_some() {
        sync_from_active(s);
    }
    tabs::save_active(s);
}

/// Closes the split and returns to the single main pane.
pub fn close_split(s: &mut State, _tx: &mut Tx) {
    save_outgoing(s);
    s.lane_board.split = None;
    s.split_view.sash_dragging = false;
    s.set_status("Closed split pane");
}

/// Swaps the two panes and moves focus to the pane that took the active session.
pub fn swap_split(s: &mut State, tx: &mut Tx) {
    if s.lane_board.split.is_none() {
        s.set_status("No split pane to swap");
        return;
    }
    save_outgoing(s);
    s.split_view.panes.swap(0, 1);
    s.lane_board.split_focus = 1 - s.lane_board.split_focus;
    let focus = s.lane_board.split_focus;
    if let Some(id) = s.split_view.panes[focus].session_id.clone()
        && s.sessions.find(&id).is_some()
    {
        tabs::activate(s, tx, &id);
    }
    s.set_status(format!("Swapped split panes; focus {}", focus + 1));
}

/// Moves focus to the next (`delta = 1`) or previous (`delta = -1`) pane.
pub fn focus_split(s: &mut State, tx: &mut Tx, delta: isize) {
    if s.lane_board.split.is_none() {
        open_split(s, tx, SplitAxis::Horizontal);
    }
    save_outgoing(s);
    let focus = (s.lane_board.split_focus as isize + delta).rem_euclid(2) as usize;
    s.lane_board.split_focus = focus;
    if let Some(id) = s.split_view.panes[focus].session_id.clone()
        && s.sessions.find(&id).is_some()
        && s.sessions.active_id() != Some(&id)
    {
        tabs::activate(s, tx, &id);
    }
    let hunk = s.split_view.panes[focus].selected_hunk;
    let count = s.diff_view.hunks().len();
    if count > 0 {
        s.selected_hunk = hunk.min(count - 1);
        s.diff_view.select_hunk(s.selected_hunk);
    }
    s.set_status(format!("Focused split pane {}", focus + 1));
}

/// Toggles synchronized hunk navigation between the two panes.
pub fn toggle_split_sync(s: &mut State, _tx: &mut Tx) {
    s.lane_board.split_sync = !s.lane_board.split_sync;
    if s.lane_board.split_sync {
        let hunk = s.split_view.panes[s.lane_board.split_focus.min(1)].selected_hunk;
        s.split_view.panes[0].selected_hunk = hunk;
        s.split_view.panes[1].selected_hunk = hunk;
    }
    s.set_status(format!(
        "Synchronized hunk navigation: {}",
        if s.lane_board.split_sync { "on" } else { "off" }
    ));
}

/// Adjusts the sash ratio from the keyboard (negative shrinks pane 1, positive grows it).
pub fn adjust_sash(s: &mut State, delta: f32) {
    if s.lane_board.split.is_none() {
        s.set_status("No split pane to resize");
        return;
    }
    let next = SplitViewState::clamp_ratio(s.split_view.ratio + delta);
    s.split_view.ratio = next;
    s.set_status(format!(
        "Split sash: pane 1 {}% / pane 2 {}%",
        (next * 100.0).round() as i32,
        ((1.0 - next) * 100.0).round() as i32
    ));
}

/// Sets a single pane's hunk selection, propagating to both panes when sync is enabled.
pub fn set_pane_hunk(s: &mut State, pane: usize, hunk: usize) {
    let count = s.diff_view.hunks().len();
    if count == 0 {
        return;
    }
    let hunk = hunk.min(count - 1);
    let pane = pane.min(1);
    s.split_view.panes[pane].selected_hunk = hunk;
    if s.lane_board.split_sync {
        let other = 1 - pane;
        s.split_view.panes[other].selected_hunk = hunk;
    }
    if pane == s.lane_board.split_focus.min(1) {
        s.selected_hunk = hunk;
        s.diff_view.select_hunk(hunk);
        match s.view {
            ViewId::Changes => s.changes.selected_line = s.diff_view.selected_anchor().cloned(),
            ViewId::Review => s.pre_push.selected_hunk = hunk,
            ViewId::Focus => s.focus_pane.selected_hunk = hunk,
            _ => {}
        }
    }
    s.set_status(format!(
        "Split hunk: pane {} → {}/{} ({})",
        pane + 1,
        hunk + 1,
        count,
        if s.lane_board.split_sync {
            "synced"
        } else {
            "independent"
        }
    ));
}

/// Steps the focused pane's hunk by `delta`, honoring synchronized hunk navigation.
pub fn step_hunk(s: &mut State, delta: isize) -> bool {
    if s.lane_board.split.is_none() {
        return false;
    }
    let count = s.diff_view.hunks().len();
    if count == 0 {
        return true;
    }
    let focus = s.lane_board.split_focus.min(1);
    let current = s.split_view.panes[focus].selected_hunk;
    let next = if delta >= 0 {
        current.saturating_add_signed(delta).min(count - 1)
    } else {
        current.saturating_sub(delta.unsigned_abs()).min(count - 1)
    };
    set_pane_hunk(s, focus, next);
    true
}

/// Sets a pane's selected lane without changing the other pane's focus.
pub fn set_pane_lane(s: &mut State, tx: &mut Tx, pane: usize, lane: usize) {
    let pane = pane.min(1);
    s.split_view.panes[pane].selected_lane = lane;
    if let Some(id) = s.split_view.panes[pane].session_id.clone() {
        let _ = s.sessions.select_lane(&id, lane);
        if pane == s.lane_board.split_focus.min(1) && s.view == ViewId::Focus {
            s.focus_pane.selected_lane = lane;
            crate::focus_pane::sync_view(s);
        }
        tabs::sync_badges(s);
        let title = s
            .sessions
            .find(&id)
            .and_then(|session| session.active_lane())
            .map_or_else(|| format!("lane {}", lane + 1), |l| l.title.clone());
        s.set_status(format!("Split pane {} lane: {title}", pane + 1));
    } else {
        tx.live_only();
    }
}

/// Handles diff navigation commands while a split is active.
#[must_use]
pub fn handle_shared_command(s: &mut State, _tx: &mut Tx, id: &str) -> bool {
    match id {
        "diff.next_hunk" => step_hunk(s, 1),
        "diff.previous_hunk" => step_hunk(s, -1),
        _ => false,
    }
}

/// Commands registered by the split view (category `Split`).
#[must_use]
pub fn commands() -> Vec<Command> {
    vec![
        Command {
            id: "split.horizontal",
            title: "Split view horizontally",
            category: "Split",
            chord: mod_alt_shift_key(rune::ChordKey::Char('h')),
            run: |s, tx| open_split(s, tx, SplitAxis::Horizontal),
        },
        Command {
            id: "split.vertical",
            title: "Split view vertically",
            category: "Split",
            chord: mod_alt_shift_key(rune::ChordKey::Char('v')),
            run: |s, tx| open_split(s, tx, SplitAxis::Vertical),
        },
        Command {
            id: "split.close",
            title: "Close split pane",
            category: "Split",
            chord: mod_alt_shift_key(rune::ChordKey::Char('c')),
            run: close_split,
        },
        Command {
            id: "split.swap",
            title: "Swap split panes",
            category: "Split",
            chord: mod_alt_shift_key(rune::ChordKey::Char('w')),
            run: swap_split,
        },
        Command {
            id: "split.focus_next",
            title: "Focus next split pane",
            category: "Split",
            chord: alt_shift_key(rune::ChordKey::Char('g')),
            run: |s, tx| focus_split(s, tx, 1),
        },
        Command {
            id: "split.focus_previous",
            title: "Focus previous split pane",
            category: "Split",
            chord: alt_shift_key(rune::ChordKey::Char('v')),
            run: |s, tx| focus_split(s, tx, -1),
        },
        Command {
            id: "split.sync_navigation",
            title: "Toggle synchronized hunk navigation",
            category: "Split",
            chord: mod_alt_shift_key(rune::ChordKey::Char('y')),
            run: toggle_split_sync,
        },
        Command {
            id: "split.sash_decrease",
            title: "Shrink first split pane",
            category: "Split",
            chord: mod_alt_shift_key(rune::ChordKey::PageUp),
            run: |s, _tx| adjust_sash(s, -0.08),
        },
        Command {
            id: "split.sash_increase",
            title: "Grow first split pane",
            category: "Split",
            chord: mod_alt_shift_key(rune::ChordKey::PageDown),
            run: |s, _tx| adjust_sash(s, 0.08),
        },
    ]
}

/// Wraps the active main-body element into a two-pane split layout with a draggable sash.
///
/// The focused pane renders the normal interactive body (`focused_body`); the other pane renders a
/// bounded comparison view of its own session's hunk, lane and agent state. Only one pane mounts
/// the main-body keys, so element keys stay unique across both panes.
#[must_use]
pub fn view(s: &State, _cx: &mut Cx<State>, focused_body: El) -> El {
    let Some(axis) = s.lane_board.split else {
        return focused_body;
    };
    let p = s.theme.paint();
    let ratio = SplitViewState::clamp_ratio(s.split_view.ratio);
    let focus = s.lane_board.split_focus.min(1);
    let (first, second) = if focus == 0 {
        (
            pane_view(s, &p, 0, true, Some(focused_body)),
            pane_view(s, &p, 1, false, None),
        )
    } else {
        (
            pane_view(s, &p, 0, false, None),
            pane_view(s, &p, 1, true, Some(focused_body)),
        )
    };
    let span = memo::layout("split-view").map(|rect| match axis {
        SplitAxis::Horizontal => rect[2],
        SplitAxis::Vertical => rect[3],
    });
    let sash = sash_view(s, &p, axis, span);
    let mut split = if axis == SplitAxis::Horizontal {
        row()
            .key("split-view")
            .role("group")
            .label("Horizontal split view")
            .w_full()
            .h_full()
            .min_w(0.0)
            .min_h(0.0)
            .child(
                el().key("split-pane-0")
                    .grow(ratio)
                    .min_w(0.0)
                    .min_h(0.0)
                    .h_full()
                    .child(first),
            )
            .child(sash)
            .child(
                el().key("split-pane-1")
                    .grow(1.0 - ratio)
                    .min_w(0.0)
                    .min_h(0.0)
                    .h_full()
                    .child(second),
            )
    } else {
        col()
            .key("split-view")
            .role("group")
            .label("Vertical split view")
            .w_full()
            .h_full()
            .min_w(0.0)
            .min_h(0.0)
            .child(
                el().key("split-pane-0")
                    .grow(ratio)
                    .min_w(0.0)
                    .min_h(0.0)
                    .w_full()
                    .child(first),
            )
            .child(sash)
            .child(
                el().key("split-pane-1")
                    .grow(1.0 - ratio)
                    .min_w(0.0)
                    .min_h(0.0)
                    .w_full()
                    .child(second),
            )
    };
    if s.split_view.sash_dragging {
        split = split.fill(p.accent_subtle);
    }
    split
}

fn pane_view(s: &State, p: &PaintTokens, index: usize, focused: bool, body: Option<El>) -> El {
    let pane = &s.split_view.panes[index];
    let session = pane.session_id.as_ref().and_then(|id| s.sessions.find(id));
    let title = title_for(s, index);
    let repo = session.map_or_else(
        || "workspace".to_owned(),
        |session| short_repo(session.repo_id.as_str()),
    );
    let kind = session.map_or("Session", |session| session.kind.label());
    let count = s.diff_view.hunks().len();
    let hunk = pane.selected_hunk.min(count.saturating_sub(1));
    let header = row()
        .key(format!("split-pane-header-{index}"))
        .role("status")
        .label(format!(
            "Pane {}: {} ({}), {} hunk {}, {}",
            index + 1,
            title,
            kind,
            if focused { "focused" } else { "inactive" },
            if count == 0 { 0 } else { hunk + 1 },
            if focused { "active" } else { "comparison" }
        ))
        .h(26.0)
        .w_full()
        .min_w(0.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(if focused {
            p.accent_selection_bg
        } else {
            p.header_bg
        })
        .border(
            1.0,
            if focused {
                p.accent_selection_border
            } else {
                p.separator
            },
        )
        .child(
            text(format!("P{}", index + 1))
                .key(format!("split-pane-focus-{index}"))
                .font(type_::MONO_CAPTION)
                .color(if focused {
                    p.header_accent
                } else {
                    p.text_secondary
                }),
        )
        .child(
            text(title.as_str())
                .key(format!("split-pane-title-{index}"))
                .font(type_::LABEL)
                .color(if focused { p.text_selected } else { p.text })
                .truncate_fade(),
        )
        .child(el().grow(1.0).min_w(0.0))
        .child(
            text(format!(
                "{repo} · H{}/{}",
                if count == 0 { 0 } else { hunk + 1 },
                count
            ))
            .key(format!("split-pane-hunk-{index}"))
            .font(type_::MONO_CAPTION)
            .color(p.header_text_secondary)
            .truncate(),
        );
    let content = match body {
        Some(body) => el()
            .key(format!("split-pane-body-{index}"))
            .w_full()
            .h_full()
            .min_w(0.0)
            .min_h(0.0)
            .clip_x()
            .child(body),
        None => compare_pane(s, p, index),
    };
    col()
        .key(format!("split-pane-column-{index}"))
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(header)
        .child(
            el().key(format!("split-pane-content-{index}"))
                .w_full()
                .grow(1.0)
                .min_w(0.0)
                .min_h(0.0)
                .child(content),
        )
}

/// Bounded comparison summary for the unfocused pane: diff hunks, lanes and agent findings.
fn compare_pane(s: &State, p: &PaintTokens, index: usize) -> El {
    let pane = &s.split_view.panes[index];
    let session = pane.session_id.as_ref().and_then(|id| s.sessions.find(id));
    let hunks = s.diff_view.hunks();
    let mut body = col()
        .key(format!("split-compare-{index}"))
        .role("region")
        .label(format!("Comparison pane {}", index + 1))
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .padding(space::S2)
        .gap(space::S1)
        .clip_x()
        .scroll(rune::ScrollSpec::default());
    let summary = format!(
        "{} · {} · {} hunk(s) · {} lane(s)",
        session.map_or_else(|| "No session".to_owned(), |session| session.title.clone()),
        session.map_or_else(
            || "Session".to_owned(),
            |session| { session.kind.label().to_owned() }
        ),
        hunks.len(),
        session.map_or(0, |session| session.lanes.len())
    );
    body = body.child(
        text(summary)
            .key(format!("split-compare-summary-{index}"))
            .font(type_::SECTION)
            .color(p.text_secondary)
            .truncate_fade(),
    );
    body = body.child(
        text(format!(
            "Diff hunks (sync {})",
            if s.lane_board.split_sync { "on" } else { "off" }
        ))
        .key(format!("split-compare-hunks-label-{index}"))
        .font(type_::MONO_CAPTION)
        .color(p.accent),
    );
    let selected = pane.selected_hunk.min(hunks.len().saturating_sub(1));
    for (i, hunk) in hunks.iter().enumerate().take(MAX_COMPARE_HUNKS) {
        let active = i == selected;
        let label = hunk
            .header
            .clone()
            .unwrap_or_else(|| format!("hunk {}", i + 1));
        let key = format!("split-compare-hunk-{index}-{i}");
        let run_pane = index;
        body = body.child(theme::focus_ring(
            row()
                .key(key)
                .role("button")
                .label(format!("Pane {} hunk {}: {}", index + 1, i + 1, label))
                .h(24.0)
                .w_full()
                .min_w(0.0)
                .px(space::S2)
                .gap(space::S2)
                .items_center()
                .fill(if active { p.accent_subtle } else { p.card })
                .border(1.0, if active { p.accent } else { p.separator })
                .child(
                    text(format!("H{}", i + 1))
                        .font(type_::MONO_CAPTION)
                        .color(if active { p.accent } else { p.text_secondary }),
                )
                .child(
                    text(label)
                        .font(type_::MONO_CAPTION)
                        .color(p.text)
                        .truncate_fade(),
                )
                .on_press(move |st: &mut State, tx: &mut Tx| {
                    set_pane_hunk(st, run_pane, i);
                    tx.live_only();
                }),
            p,
        ));
    }
    if let Some(session) = session {
        body = body.child(
            text("Lanes")
                .key(format!("split-compare-lanes-label-{index}"))
                .font(type_::MONO_CAPTION)
                .color(p.accent),
        );
        for (i, lane) in session.lanes.iter().enumerate().take(MAX_COMPARE_LANES) {
            let active = i
                == pane
                    .selected_lane
                    .min(session.lanes.len().saturating_sub(1));
            let key = format!("split-compare-lane-{index}-{i}");
            let lane_title = lane.title.clone();
            let run_pane = index;
            body = body.child(theme::focus_ring(
                row()
                    .key(key)
                    .role("button")
                    .label(format!("Pane {} lane {}: {lane_title}", index + 1, i + 1))
                    .h(24.0)
                    .w_full()
                    .min_w(0.0)
                    .px(space::S2)
                    .gap(space::S2)
                    .items_center()
                    .fill(if active { p.accent_subtle } else { p.card })
                    .border(1.0, if active { p.accent } else { p.separator })
                    .child(
                        text(format!("L{}", i + 1))
                            .font(type_::MONO_CAPTION)
                            .color(if active { p.accent } else { p.text_secondary }),
                    )
                    .child(
                        text(lane_title.as_str())
                            .font(type_::LABEL)
                            .color(p.text)
                            .truncate_fade(),
                    )
                    .on_press(move |st: &mut State, tx: &mut Tx| {
                        set_pane_lane(st, tx, run_pane, i);
                    }),
                p,
            ));
        }
        let agent = session.agent.as_deref().unwrap_or("none");
        let findings = s
            .tabs
            .states
            .get(&session.id)
            .and_then(|tab| tab.agent_findings.as_ref())
            .map_or(0, |findings| findings.open);
        let target = session.target_branch.as_deref().unwrap_or("no target");
        body = body.child(
            text(format!(
                "Agent: {agent} · findings: {findings} · target: {target} · {}{} upstream",
                session.badges.behind,
                if session.badges.ahead > 0 {
                    format!(" (+{} local)", session.badges.ahead)
                } else {
                    String::new()
                }
            ))
            .key(format!("split-compare-agent-{index}"))
            .font(type_::MONO_CAPTION)
            .color(p.text_secondary)
            .truncate_fade(),
        );
        body = body.child(
            text(format!("Agent results: {findings} open finding(s)"))
                .key(format!("split-compare-results-{index}"))
                .font(type_::LABEL)
                .color(p.info),
        );
    } else {
        body = body.child(
            text("Agent results: no session")
                .key(format!("split-compare-results-{index}"))
                .font(type_::LABEL)
                .color(p.info),
        );
    }
    body
}

fn sash_view(s: &State, p: &PaintTokens, axis: SplitAxis, span: Option<f32>) -> El {
    let label = format!(
        "Resize split panes; drag sash or use split.sash_decrease / split.sash_increase; {}% / {}%",
        (s.split_view.ratio * 100.0).round() as i32,
        ((1.0 - s.split_view.ratio) * 100.0).round() as i32
    );
    let color = if s.split_view.sash_dragging {
        p.accent
    } else {
        p.border_strong
    };
    let mut sash = el()
        .key("split-sash")
        .role("separator")
        .orientation(match axis {
            SplitAxis::Horizontal => Orientation::Vertical,
            SplitAxis::Vertical => Orientation::Horizontal,
        })
        .label(label)
        .range_value(
            f64::from(s.split_view.ratio),
            f64::from(MIN_SPLIT_RATIO),
            f64::from(MAX_SPLIT_RATIO),
        )
        .hit()
        .cursor(match axis {
            SplitAxis::Horizontal => Cursor::ResizeEw,
            SplitAxis::Vertical => Cursor::ResizeNs,
        })
        .hover_fill(p.accent_hover)
        .on_drag(
            move |st: &mut State, d: &mut Drag, tx: &mut Tx| match d.phase {
                Phase::Down => {
                    d.data = st.split_view.ratio;
                    d.data_rect[0] = span.unwrap_or(900.0);
                    st.split_view.sash_dragging = true;
                }
                Phase::Move => {
                    let span = d.data_rect[0].max(1.0);
                    let delta = match axis {
                        SplitAxis::Horizontal => d.dx,
                        SplitAxis::Vertical => d.dy,
                    };
                    let next = SplitViewState::clamp_ratio(d.data + delta / span);
                    if (next - st.split_view.ratio).abs() > 0.001 {
                        st.split_view.ratio = next;
                        tx.instant();
                    }
                }
                Phase::Up => {
                    st.split_view.sash_dragging = false;
                    let next = st.split_view.ratio;
                    st.set_status(format!(
                        "Split sash: pane 1 {}% / pane 2 {}%",
                        (next * 100.0).round() as i32,
                        ((1.0 - next) * 100.0).round() as i32
                    ));
                }
            },
        );
    sash = match axis {
        SplitAxis::Horizontal => sash.w(SASH_SIZE).min_w(SASH_SIZE).h_full(),
        SplitAxis::Vertical => sash.h(SASH_SIZE).min_h(SASH_SIZE).w_full(),
    };
    let line = el()
        .key("split-sash-line")
        .fill(color)
        .a11y_hidden()
        .transition(rune::Transition::none());
    let line = match axis {
        SplitAxis::Horizontal => line.w(2.0).min_w(2.0).h_full(),
        SplitAxis::Vertical => line.h(2.0).min_h(2.0).w_full(),
    };
    sash.child(line.center())
}

/// Renders the split-view toolbar controls shown in the view header when a split is active.
#[must_use]
pub fn header_controls(s: &State, p: &PaintTokens) -> Option<El> {
    s.lane_board.split?;
    let sync = s.lane_board.split_sync;
    let mut bar = row()
        .key("split-controls")
        .role("toolbar")
        .label("Split pane controls")
        .gap(space::S1)
        .items_center();
    for (key, label, run) in [
        (
            "split-control-focus",
            if s.lane_board.split_focus == 0 {
                "Focus: P1"
            } else {
                "Focus: P2"
            },
            focus_toggle as fn(&mut State, &mut Tx),
        ),
        (
            "split-control-swap",
            "Swap",
            swap_split as fn(&mut State, &mut Tx),
        ),
        (
            "split-control-sync",
            if sync { "Sync: on" } else { "Sync: off" },
            toggle_split_sync as fn(&mut State, &mut Tx),
        ),
        (
            "split-control-close",
            "Close",
            close_split as fn(&mut State, &mut Tx),
        ),
    ] {
        bar = bar.child(theme::focus_ring(
            row()
                .key(key)
                .role("button")
                .label(label)
                .h(22.0)
                .px(space::S2)
                .center_y()
                .radius(p.radius_sm)
                .fill(p.control)
                .border(1.0, p.card_border)
                .child(text(label).font(type_::MONO_CAPTION).color(
                    if sync && key == "split-control-sync" {
                        p.success
                    } else {
                        p.header_text
                    },
                ))
                .on_press(run),
            p,
        ));
    }
    Some(bar)
}

fn focus_toggle(s: &mut State, tx: &mut Tx) {
    focus_split(s, tx, 1);
}

/// Seeds a deterministic split comparison for headless E2E captures.
pub fn seed_demo_split(s: &mut State, axis: SplitAxis, ratio: f32, sync: bool) {
    if s.sessions.len() < 2 {
        tabs::seed_demo_sessions(s, 4);
    }
    let mut tx = Tx::default();
    open_split(s, &mut tx, axis);
    s.split_view.ratio = SplitViewState::clamp_ratio(ratio);
    s.lane_board.split_sync = sync;
    if sync {
        s.split_view.panes[1].selected_hunk = s.split_view.panes[0].selected_hunk;
    }
    s.set_status(format!(
        "Split view {}: {} | {}",
        axis.label(),
        title_for(s, 0),
        title_for(s, 1)
    ));
    tabs::sync_groups(s);
    tabs::sync_badges(s);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::CommandRegistry;
    use crate::shell::default_commands;
    use rune::KeyPlatform;

    fn state_with(count: usize) -> State {
        let mut s = State::new(20);
        tabs::seed_demo_sessions(&mut s, count);
        s
    }

    #[test]
    fn split_commands_are_registered_and_conflict_free() {
        let mut all = default_commands();
        all.extend(crate::theme::commands());
        let registry = CommandRegistry::new(all).expect("built-in commands");
        for platform in [KeyPlatform::Linux, KeyPlatform::Mac, KeyPlatform::Windows] {
            assert!(
                registry.conflicts(platform).is_empty(),
                "{platform:?}: {:?}",
                registry.conflicts(platform)
            );
        }
        for command in commands() {
            assert_eq!(registry.get(command.id).unwrap().category, "Split");
        }
        assert_eq!(
            registry.get("split.horizontal").unwrap().chord.to_string(),
            "mod+alt+shift+h"
        );
    }

    #[test]
    fn open_focus_swap_close_and_sash_resize() {
        let mut s = state_with(4);
        let mut tx = Tx::default();
        assert!(s.lane_board.split.is_none());

        crate::shell::execute(&mut s, &mut tx, "split.horizontal");
        assert_eq!(s.lane_board.split, Some(SplitAxis::Horizontal));
        assert_eq!(s.lane_board.split_focus, 0);
        assert_ne!(
            s.split_view.panes[0].session_id,
            s.split_view.panes[1].session_id
        );
        let first_focused = s.split_view.panes[0].session_id.clone();
        let second = s.split_view.panes[1].session_id.clone();

        crate::shell::execute(&mut s, &mut tx, "split.focus_next");
        assert_eq!(s.lane_board.split_focus, 1);
        assert_eq!(s.sessions.active_id(), second.as_ref());

        crate::shell::execute(&mut s, &mut tx, "split.swap");
        assert_eq!(s.lane_board.split_focus, 0);
        assert_eq!(s.sessions.active_id(), second.as_ref());
        assert_eq!(s.split_view.panes[0].session_id, second);
        assert_eq!(s.split_view.panes[1].session_id, first_focused);

        adjust_sash(&mut s, 0.1);
        assert!((s.split_view.ratio - 0.6).abs() < 0.001);
        adjust_sash(&mut s, 10.0);
        assert!((s.split_view.ratio - MAX_SPLIT_RATIO).abs() < 0.001);

        crate::shell::execute(&mut s, &mut tx, "split.vertical");
        assert_eq!(s.lane_board.split, Some(SplitAxis::Vertical));
        crate::shell::execute(&mut s, &mut tx, "split.close");
        assert!(s.lane_board.split.is_none());
        assert!(!s.split_view.sash_dragging);
    }

    #[test]
    fn synchronized_hunk_navigation_updates_both_panes_only_when_enabled() {
        let mut s = State::new(300);
        tabs::seed_demo_sessions(&mut s, 3);
        let mut tx = Tx::default();
        crate::shell::execute(&mut s, &mut tx, "split.horizontal");
        assert!(!s.lane_board.split_sync);
        assert_eq!(s.split_view.panes[0].selected_hunk, 0);
        assert_eq!(s.split_view.panes[1].selected_hunk, 0);

        // Independent navigation moves only the focused pane.
        crate::shell::execute(&mut s, &mut tx, "diff.next_hunk");
        assert_eq!(s.split_view.panes[0].selected_hunk, 1);
        assert_eq!(s.split_view.panes[1].selected_hunk, 0);

        crate::shell::execute(&mut s, &mut tx, "split.sync_navigation");
        assert!(s.lane_board.split_sync);
        assert_eq!(s.split_view.panes[1].selected_hunk, 1);
        crate::shell::execute(&mut s, &mut tx, "diff.next_hunk");
        assert_eq!(s.split_view.panes[0].selected_hunk, 2);
        assert_eq!(s.split_view.panes[1].selected_hunk, 2);

        crate::shell::execute(&mut s, &mut tx, "diff.previous_hunk");
        assert_eq!(s.split_view.panes[0].selected_hunk, 1);
        assert_eq!(s.split_view.panes[1].selected_hunk, 1);
        assert!(s.status.contains("synced"));
    }

    #[test]
    fn headless_frame_renders_panes_sash_and_bounded_compare_rows() {
        let mut s = state_with(6);
        seed_demo_split(&mut s, SplitAxis::Horizontal, 0.62, true);
        let rt = crate::headless_runtime(s);
        let tree = rt.accessibility_json().to_string();
        for key in [
            "split-view",
            "split-pane-0",
            "split-pane-1",
            "split-pane-header-0",
            "split-pane-header-1",
            "split-pane-title-0",
            "split-pane-title-1",
            "split-sash",
            "split-controls",
            "split-control-swap",
            "split-control-sync",
            "split-control-close",
            "split-compare-1",
            "split-compare-hunk-1-0",
            "split-compare-lane-1-0",
        ] {
            assert!(tree.contains(key), "missing {key} in {tree}");
        }
        assert!(
            tree.contains("Split view horizontal"),
            "status should describe the split"
        );
        let elements = rt.elements();
        let p0 = elements
            .iter()
            .find(|e| e.key.as_deref() == Some("split-pane-0"))
            .map(|e| e.rect)
            .expect("pane 0 rect");
        let p1 = elements
            .iter()
            .find(|e| e.key.as_deref() == Some("split-pane-1"))
            .map(|e| e.rect)
            .expect("pane 1 rect");
        assert!(
            p0[2] > p1[2],
            "ratio 0.62 should make pane 0 wider: {:?} vs {:?}",
            p0,
            p1
        );
    }
}

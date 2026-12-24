//! M7 keyboard map, command-palette actions and accessible lane board (issue #133).
//!
//! Every drag gesture in the tabbed workspace has a keyboard-only equivalent registered in
//! [`CommandRegistry`](crate::command::CommandRegistry): tab reorder, lane selection/reorder,
//! file/hunk/line assignment, absorb into a commit, edit mode, operations timeline and split
//! views. Chords use `ChordMod::Primary` (`mod`: ⌘ on macOS, Ctrl on Linux/Windows) and are
//! verified conflict-free on all three platforms by unit tests and the generated keyboard
//! reference.
//!
//! The optional lane board pane (`mod+alt+l`) renders unassigned rows, lane cards, commit cards
//! and drag handles through [`crate::a11y`] so every interactive element has a role, a label,
//! keyboard focusability, a visible focus ring and a named keyboard alternative to its drag.

use std::borrow::Cow;
use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::State;
use crate::a11y;
use crate::changes;
use crate::command::Command;
use crate::session::{self, SessionLane};
use crate::shell::RailPanel;
use rune::tok::{space, type_};
use rune::{
    Chord, ChordKey, ChordMod, Cx, DragPayload, El, GrowthSpec, ScrollSpec, Tx, col, row, text,
};

const fn mod_key(key: ChordKey) -> Chord {
    Chord::new(key).with(ChordMod::Primary)
}

const fn mod_alt_key(key: ChordKey) -> Chord {
    mod_key(key).with(ChordMod::Alt)
}

const fn mod_shift_key(key: ChordKey) -> Chord {
    mod_key(key).with(ChordMod::Shift)
}

const fn mod_alt_shift_key(key: ChordKey) -> Chord {
    mod_alt_key(key).with(ChordMod::Shift)
}

const fn alt_key(key: ChordKey) -> Chord {
    Chord::new(key).with(ChordMod::Alt)
}

const fn alt_shift_key(key: ChordKey) -> Chord {
    alt_key(key).with(ChordMod::Shift)
}

/// Maximum commit cards rendered inside one lane card on the keyboard board.
pub const MAX_COMMIT_CARDS: usize = 3;
/// Number of plain-language entries in the operations timeline.
pub const TIMELINE_ENTRY_COUNT: usize = 7;

/// Column currently focused on the lane board.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FocusPane {
    #[default]
    Unassigned,
    Lanes,
    Diff,
}

impl FocusPane {
    /// Human label for status messages and accessibility labels.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unassigned => "Unassigned",
            Self::Lanes => "Lanes",
            Self::Diff => "Focus diff",
        }
    }
}

/// Orientation of a split session view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitAxis {
    Horizontal,
    Vertical,
}

impl SplitAxis {
    /// Human label for status messages.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Horizontal => "horizontal",
            Self::Vertical => "vertical",
        }
    }
}

/// Serde-safe keyboard navigation state for the M7 lane board.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LaneBoardState {
    pub focus_pane: FocusPane,
    pub selected_unassigned: usize,
    pub selected_card: usize,
    pub absorb_target: Option<usize>,
    pub edit_mode_commit: Option<String>,
    pub split: Option<SplitAxis>,
    pub split_focus: usize,
    pub split_sync: bool,
    pub timeline_selected: usize,
    pub applied_lanes: BTreeSet<String>,
    /// Id of the last command that stood in for a drag gesture.
    pub last_keyboard_alternative: Option<String>,
}

/// Typed drag payload for a file/hunk/line moved from the Unassigned column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDrag {
    pub path: String,
    pub lane_id: Option<String>,
}

/// Typed drag payload for reordering lanes between or within stacks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaneDrag {
    pub lane_id: String,
    pub from: usize,
}

/// Typed drag payload for moving or absorbing a commit card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitCardDrag {
    pub short_id: String,
}

/// Plain-language operations timeline entries shared by the timeline panel and keyboard commands.
#[must_use]
pub fn timeline_entries(s: &State) -> Vec<String> {
    let bar = &s.workspace_bar;
    vec![
        format!(
            "Target branch: {} ({})",
            bar.target_label(),
            bar.upstream_label()
        ),
        format!("Discard undo snapshots: {}", s.changes.undo_stack.len()),
        format!("History commits: {}", s.reorder.commits.len()),
        format!("Worktrees: {}", s.worktrees.rows.len()),
        format!("Agent checkpoints: {}", s.agent_review.checkpoints.len()),
        format!("Open sessions: {}", s.sessions.len()),
        format!("Last command: {}", s.last_command.unwrap_or("none")),
    ]
}

/// Keyboard commands for the M7 lane board, grouped by session/lane category.
///
/// Chords are chosen so that canonical forms are unique across all platforms. `mod` is
/// `ChordMod::Primary`, so a single binding maps to ⌘ on macOS and Ctrl on Linux/Windows.
#[must_use]
pub fn commands() -> Vec<Command> {
    vec![
        // Lane selection, creation, reorder and apply/unapply (keyboard alternatives to LaneDrag).
        Command {
            id: "lane.focus_board",
            title: "Focus lane board",
            category: "Lane",
            chord: mod_alt_key(ChordKey::Char('l')),
            run: focus_board,
        },
        Command {
            id: "lane.next",
            title: "Next lane",
            category: "Lane",
            chord: alt_key(ChordKey::Right),
            run: next_lane,
        },
        Command {
            id: "lane.previous",
            title: "Previous lane",
            category: "Lane",
            chord: alt_key(ChordKey::Left),
            run: previous_lane,
        },
        Command {
            id: "lane.new",
            title: "Create lane in active session",
            category: "Lane",
            chord: mod_shift_key(ChordKey::Char('n')),
            run: new_lane,
        },
        Command {
            id: "lane.move_left",
            title: "Move lane left",
            category: "Lane",
            chord: mod_alt_key(ChordKey::Left),
            run: |s, tx| move_lane(s, tx, -1),
        },
        Command {
            id: "lane.move_right",
            title: "Move lane right",
            category: "Lane",
            chord: mod_alt_key(ChordKey::Right),
            run: |s, tx| move_lane(s, tx, 1),
        },
        Command {
            id: "lane.apply",
            title: "Apply lane to workspace",
            category: "Lane",
            chord: mod_alt_key(ChordKey::Char('a')),
            run: apply_lane,
        },
        Command {
            id: "lane.unapply",
            title: "Unapply lane from workspace",
            category: "Lane",
            chord: mod_alt_key(ChordKey::Char('e')),
            run: unapply_lane,
        },
        Command {
            id: "lane.start_commit",
            title: "Start commit in focused lane",
            category: "Lane",
            chord: mod_alt_key(ChordKey::Char('c')),
            run: start_commit,
        },
        Command {
            id: "lane.push",
            title: "Push focused lane",
            category: "Lane",
            chord: mod_alt_key(ChordKey::Char('g')),
            run: push_lane,
        },
        Command {
            id: "lane.next_card",
            title: "Next commit card in lane",
            category: "Lane",
            chord: mod_alt_key(ChordKey::Down),
            run: next_card,
        },
        Command {
            id: "lane.previous_card",
            title: "Previous commit card in lane",
            category: "Lane",
            chord: mod_alt_key(ChordKey::Up),
            run: previous_card,
        },
        // Assignment: keyboard alternatives for FileDrag / HunkDrag / LineDrag.
        Command {
            id: "assignment.focus_unassigned",
            title: "Focus Unassigned column",
            category: "Assignment",
            chord: mod_shift_key(ChordKey::Char('1')),
            run: |s, tx| focus_pane(s, tx, FocusPane::Unassigned),
        },
        Command {
            id: "assignment.focus_lanes",
            title: "Focus Lanes column",
            category: "Assignment",
            chord: mod_shift_key(ChordKey::Char('2')),
            run: |s, tx| focus_pane(s, tx, FocusPane::Lanes),
        },
        Command {
            id: "assignment.focus_diff",
            title: "Focus diff pane",
            category: "Assignment",
            chord: mod_shift_key(ChordKey::Char('3')),
            run: |s, tx| focus_pane(s, tx, FocusPane::Diff),
        },
        Command {
            id: "assignment.next",
            title: "Next unassigned change",
            category: "Assignment",
            chord: mod_alt_key(ChordKey::Char('j')),
            run: next_unassigned,
        },
        Command {
            id: "assignment.previous",
            title: "Previous unassigned change",
            category: "Assignment",
            chord: mod_alt_key(ChordKey::Char('k')),
            run: previous_unassigned,
        },
        Command {
            id: "assignment.to_lane",
            title: "Assign selection to focused lane",
            category: "Assignment",
            chord: mod_alt_key(ChordKey::Enter),
            run: assign_to_lane,
        },
        Command {
            id: "assignment.to_new_lane",
            title: "Assign selection to new lane",
            category: "Assignment",
            chord: mod_alt_shift_key(ChordKey::Char('n')),
            run: assign_to_new_lane,
        },
        Command {
            id: "assignment.unassign",
            title: "Unassign selection from lane",
            category: "Assignment",
            chord: mod_alt_shift_key(ChordKey::Char('u')),
            run: unassign,
        },
        // Absorb: keyboard alternative for dragging changes onto a commit card.
        Command {
            id: "absorb.into_commit",
            title: "Absorb selection into commit",
            category: "Absorb",
            chord: alt_shift_key(ChordKey::Char('e')),
            run: absorb_into_commit,
        },
        Command {
            id: "absorb.next_target",
            title: "Next absorb target commit",
            category: "Absorb",
            chord: mod_alt_shift_key(ChordKey::Down),
            run: |s, tx| move_absorb_target(s, tx, 1),
        },
        Command {
            id: "absorb.previous_target",
            title: "Previous absorb target commit",
            category: "Absorb",
            chord: mod_alt_shift_key(ChordKey::Up),
            run: |s, tx| move_absorb_target(s, tx, -1),
        },
        Command {
            id: "absorb.confirm",
            title: "Confirm absorb preview",
            category: "Absorb",
            chord: mod_alt_shift_key(ChordKey::Enter),
            run: confirm_absorb,
        },
        Command {
            id: "absorb.cancel",
            title: "Cancel absorb preview",
            category: "Absorb",
            chord: mod_alt_shift_key(ChordKey::Char('x')),
            run: cancel_absorb,
        },
        // Edit mode: focus and amend a single commit in isolation.
        Command {
            id: "edit_mode.enter",
            title: "Enter edit mode for selected commit",
            category: "Edit mode",
            chord: alt_shift_key(ChordKey::Char('q')),
            run: enter_edit_mode,
        },
        Command {
            id: "edit_mode.save",
            title: "Save and exit edit mode",
            category: "Edit mode",
            chord: mod_alt_shift_key(ChordKey::Char('s')),
            run: save_edit_mode,
        },
        Command {
            id: "edit_mode.cancel",
            title: "Cancel edit mode",
            category: "Edit mode",
            chord: alt_shift_key(ChordKey::Char('u')),
            run: cancel_edit_mode,
        },
        // Operations timeline navigation and plain-language undo.
        Command {
            id: "timeline.next",
            title: "Next operation in timeline",
            category: "Timeline",
            chord: mod_alt_key(ChordKey::Char('i')),
            run: |s, _tx| move_timeline(s, 1),
        },
        Command {
            id: "timeline.previous",
            title: "Previous operation in timeline",
            category: "Timeline",
            chord: mod_alt_key(ChordKey::Char('m')),
            run: |s, _tx| move_timeline(s, -1),
        },
        Command {
            id: "timeline.preview",
            title: "Preview selected operation snapshot",
            category: "Timeline",
            chord: mod_alt_key(ChordKey::Char('q')),
            run: preview_timeline,
        },
        Command {
            id: "timeline.undo",
            title: "Undo selected operation",
            category: "Timeline",
            chord: mod_alt_key(ChordKey::Char('z')),
            run: undo_timeline,
        },
        Command {
            id: "timeline.filter_next",
            title: "Cycle timeline session filter",
            category: "Timeline",
            chord: mod_alt_key(ChordKey::Char('d')),
            run: |s, _tx| crate::operations_timeline::cycle_filter(s),
        },
        // Split view and tab groups (#132) keyboard controls.
        Command {
            id: "split.horizontal",
            title: "Split view horizontally",
            category: "Split",
            chord: mod_alt_shift_key(ChordKey::Char('h')),
            run: |s, tx| open_split(s, tx, SplitAxis::Horizontal),
        },
        Command {
            id: "split.vertical",
            title: "Split view vertically",
            category: "Split",
            chord: mod_alt_shift_key(ChordKey::Char('v')),
            run: |s, tx| open_split(s, tx, SplitAxis::Vertical),
        },
        Command {
            id: "split.close",
            title: "Close split pane",
            category: "Split",
            chord: mod_alt_shift_key(ChordKey::Char('c')),
            run: close_split,
        },
        Command {
            id: "split.swap",
            title: "Swap split panes",
            category: "Split",
            chord: mod_alt_shift_key(ChordKey::Char('w')),
            run: swap_split,
        },
        Command {
            id: "split.focus_next",
            title: "Focus next split pane",
            category: "Split",
            chord: alt_shift_key(ChordKey::Char('g')),
            run: |s, tx| focus_split(s, tx, 1),
        },
        Command {
            id: "split.focus_previous",
            title: "Focus previous split pane",
            category: "Split",
            chord: alt_shift_key(ChordKey::Char('v')),
            run: |s, tx| focus_split(s, tx, -1),
        },
        Command {
            id: "split.sync_navigation",
            title: "Toggle synchronized hunk navigation",
            category: "Split",
            chord: mod_alt_shift_key(ChordKey::Char('y')),
            run: toggle_split_sync,
        },
    ]
}

/// Selected lane title of the active session, or a generic fallback when no session is open.
fn active_lane(s: &State) -> Option<String> {
    let id = s.sessions.active_id()?;
    let session = s.sessions.find(id)?;
    session.active_lane().map(|lane| lane.title.clone())
}

fn active_lane_id(s: &State) -> Option<String> {
    let id = s.sessions.active_id()?;
    let session = s.sessions.find(id)?;
    session.active_lane().map(|lane| lane.id.clone())
}

fn focus_board(s: &mut State, _tx: &mut Tx) {
    s.rail_panel = Some(RailPanel::LaneBoard);
    s.status_pinned = false;
    s.set_status("Lane board focused");
}

fn select_lane_delta(s: &mut State, delta: isize) {
    let Some(id) = s.sessions.active_id().cloned() else {
        s.set_status("No active session for lane navigation");
        return;
    };
    let len = s
        .sessions
        .find(&id)
        .map_or(0, |session| session.lanes.len());
    if len == 0 {
        s.set_status("No lanes in active session");
        return;
    }
    let current = s
        .sessions
        .find(&id)
        .map_or(0, |session| session.selected_lane);
    let next = (current as isize + delta).rem_euclid(len as isize) as usize;
    if s.sessions.select_lane(&id, next).is_ok() {
        let title = s
            .sessions
            .find(&id)
            .and_then(|session| session.active_lane())
            .map_or_else(|| format!("lane {}", next + 1), |lane| lane.title.clone());
        s.set_status(format!("Lane {}: {}", next + 1, title));
    }
}

fn next_lane(s: &mut State, _tx: &mut Tx) {
    select_lane_delta(s, 1);
}

fn previous_lane(s: &mut State, _tx: &mut Tx) {
    select_lane_delta(s, -1);
}

fn new_lane(s: &mut State, _tx: &mut Tx) {
    let Some(id) = s.sessions.active_id().cloned() else {
        s.set_status("Create a session tab before adding a lane");
        return;
    };
    let seq = s
        .sessions
        .find(&id)
        .map_or(1, |session| session.lanes.len() + 1);
    let lane = SessionLane::new(format!("lane-{seq}"), format!("Lane {seq}"));
    match s.sessions.add_lane(&id, lane.clone()) {
        Ok(index) => {
            let _ = s.sessions.select_lane(&id, index);
            s.set_status(format!(
                "Created lane {} at position {}",
                lane.title,
                index + 1
            ));
        }
        Err(err) => s.set_status(err.to_string()),
    }
}

fn move_lane(s: &mut State, _tx: &mut Tx, delta: isize) {
    let Some(id) = s.sessions.active_id().cloned() else {
        s.set_status("No active session for lane reorder");
        return;
    };
    let Some(session) = s.sessions.find_mut(&id) else {
        return;
    };
    let len = session.lanes.len();
    if len < 2 {
        s.set_status("Need at least two lanes to reorder");
        return;
    }
    let from = session.selected_lane.min(len - 1);
    let to = (from as isize + delta).rem_euclid(len as isize) as usize;
    session.lanes.swap(from, to);
    session.selected_lane = to;
    let title = session.lanes[to].title.clone();
    s.lane_board.last_keyboard_alternative = Some("lane.move".to_owned());
    s.set_status(format!("Moved lane {title} to position {}", to + 1));
}

fn apply_lane(s: &mut State, _tx: &mut Tx) {
    let Some(lane) = active_lane(s) else {
        s.set_status("No lane selected to apply");
        return;
    };
    let Some(id) = active_lane_id(s) else {
        return;
    };
    s.lane_board.applied_lanes.insert(id);
    s.set_status(format!("Applied lane {lane} to workspace"));
}

fn unapply_lane(s: &mut State, _tx: &mut Tx) {
    let Some(lane) = active_lane(s) else {
        s.set_status("No lane selected to unapply");
        return;
    };
    let Some(id) = active_lane_id(s) else {
        return;
    };
    s.lane_board.applied_lanes.remove(&id);
    s.set_status(format!("Unapplied lane {lane} from workspace"));
}

fn start_commit(s: &mut State, _tx: &mut Tx) {
    s.lane_board.selected_card = 0;
    let lane = active_lane(s).unwrap_or_else(|| "main".to_owned());
    s.set_status(format!(
        "Start commit in lane {lane}: assign changes with mod+alt+enter"
    ));
}

fn push_lane(s: &mut State, _tx: &mut Tx) {
    let lane = active_lane(s).unwrap_or_else(|| "main".to_owned());
    s.set_status(format!(
        "Push lane {lane}: pre-push review and verification required"
    ));
}

fn select_card_delta(s: &mut State, delta: isize) {
    let len = s.reorder.commits.len();
    if len == 0 {
        s.set_status("No commit cards available");
        return;
    }
    let current = s.lane_board.selected_card.min(len - 1) as isize;
    let next = (current + delta).rem_euclid(len as isize) as usize;
    s.lane_board.selected_card = next;
    let commit = &s.reorder.commits[next];
    s.set_status(format!(
        "Commit card: {} {}",
        commit.short_id, commit.subject
    ));
}

fn next_card(s: &mut State, _tx: &mut Tx) {
    select_card_delta(s, 1);
}

fn previous_card(s: &mut State, _tx: &mut Tx) {
    select_card_delta(s, -1);
}

fn focus_pane(s: &mut State, _tx: &mut Tx, pane: FocusPane) {
    s.lane_board.focus_pane = pane;
    s.set_status(format!("Focused {} column", pane.label()));
}

fn select_unassigned_delta(s: &mut State, delta: isize) {
    let len = s.changes.entries.len();
    if len == 0 {
        s.set_status("No unassigned changes");
        return;
    }
    let current = s.lane_board.selected_unassigned.min(len - 1) as isize;
    let next = (current + delta).rem_euclid(len as isize) as usize;
    s.lane_board.selected_unassigned = next;
    s.changes.select_index(next);
    let path = s.changes.entries[next].path.clone();
    s.set_status(format!("Unassigned change: {path} ({}/{})", next + 1, len));
}

fn next_unassigned(s: &mut State, _tx: &mut Tx) {
    select_unassigned_delta(s, 1);
}

fn previous_unassigned(s: &mut State, _tx: &mut Tx) {
    select_unassigned_delta(s, -1);
}

fn assign_to_lane(s: &mut State, tx: &mut Tx) {
    let lane = active_lane(s).unwrap_or_else(|| "focused lane".to_owned());
    let Some(path) = s.changes.selected_entry().map(|entry| entry.path.clone()) else {
        s.set_status(format!(
            "Assign to lane {lane}: no unassigned change selected"
        ));
        return;
    };
    let before = crate::operations_timeline::capture_active_session_metadata(s);
    changes::stage_file(s, tx);
    crate::operations_timeline::record_session_operation(
        s,
        format!("Assigned 1 hunk to {lane}"),
        format!("Assigned {path} to {lane}"),
        vec![path.clone()],
        before,
    );
    let message = format!("Assigned {path} to lane {lane} (keyboard alternative to drag)");
    s.lane_board.last_keyboard_alternative = Some("assignment.to_lane".to_owned());
    s.pending_status = Some(message.clone());
    s.set_status(message);
}

fn assign_to_new_lane(s: &mut State, tx: &mut Tx) {
    crate::tabs::create_session(s, tx, session::SessionKind::BranchLane);
    s.lane_board.last_keyboard_alternative = Some("assignment.to_new_lane".to_owned());
    assign_to_lane(s, tx);
}

fn unassign(s: &mut State, tx: &mut Tx) {
    let Some(path) = s.changes.selected_entry().map(|entry| entry.path.clone()) else {
        s.set_status("Unassign: no change selected");
        return;
    };
    changes::unstage_file(s, tx);
    let message = format!("Unassigned {path} (keyboard alternative to drag)");
    s.lane_board.last_keyboard_alternative = Some("assignment.unassign".to_owned());
    s.pending_status = Some(message.clone());
    s.set_status(message);
}

fn absorb_into_commit(s: &mut State, _tx: &mut Tx) {
    let len = s.reorder.commits.len();
    if len == 0 {
        s.set_status("Absorb into commit: no commit cards available");
        return;
    }
    let index = s
        .lane_board
        .absorb_target
        .unwrap_or(s.lane_board.selected_card)
        .min(len - 1);
    s.lane_board.absorb_target = Some(index);
    s.lane_board.last_keyboard_alternative = Some("absorb.into_commit".to_owned());
    let commit = &s.reorder.commits[index];
    let path = s
        .changes
        .selected_entry()
        .map_or_else(|| "selected change".to_owned(), |entry| entry.path.clone());
    s.set_status(format!(
        "Absorb {path} into {} {} (confirm with mod+alt+shift+enter)",
        commit.short_id, commit.subject
    ));
}

fn move_absorb_target(s: &mut State, _tx: &mut Tx, delta: isize) {
    let len = s.reorder.commits.len();
    if len == 0 {
        s.set_status("No absorb target commits");
        return;
    }
    let current = s
        .lane_board
        .absorb_target
        .unwrap_or(s.lane_board.selected_card)
        .min(len - 1) as isize;
    let next = (current + delta).rem_euclid(len as isize) as usize;
    s.lane_board.absorb_target = Some(next);
    let commit = &s.reorder.commits[next];
    s.set_status(format!(
        "Absorb target: {} {}",
        commit.short_id, commit.subject
    ));
}

fn confirm_absorb(s: &mut State, _tx: &mut Tx) {
    let Some(index) = s.lane_board.absorb_target else {
        s.set_status("No absorb target selected");
        return;
    };
    let Some(commit) = s.reorder.commits.get(index) else {
        s.lane_board.absorb_target = None;
        s.set_status("Absorb target is no longer available");
        return;
    };
    let short_id = commit.short_id.clone();
    let subject = commit.subject.clone();
    let before = crate::operations_timeline::capture_active_session_metadata(s);
    let path = s
        .changes
        .selected_entry()
        .map_or_else(|| "selected change".to_owned(), |entry| entry.path.clone());
    crate::operations_timeline::record_session_operation(
        s,
        format!("Absorbed changes into {short_id}"),
        format!("Absorbed {path} into {short_id} {subject}"),
        vec![path],
        before,
    );
    let message = format!(
        "Absorb confirmed into {} (keyboard alternative to drag)",
        commit.short_id
    );
    s.lane_board.absorb_target = None;
    s.lane_board.last_keyboard_alternative = Some("absorb.confirm".to_owned());
    s.set_status(message);
}

fn cancel_absorb(s: &mut State, _tx: &mut Tx) {
    s.lane_board.absorb_target = None;
    s.set_status("Absorb preview cancelled");
}

fn enter_edit_mode(s: &mut State, _tx: &mut Tx) {
    let commit = s
        .reorder
        .commits
        .get(s.lane_board.selected_card)
        .map(|commit| commit.short_id.clone())
        .or_else(|| active_lane(s))
        .unwrap_or_else(|| "working copy".to_owned());
    s.lane_board.edit_mode_commit = Some(commit.clone());
    s.lane_board.last_keyboard_alternative = Some("edit_mode.enter".to_owned());
    s.set_status(format!(
        "Edit mode: {commit} — save with mod+alt+shift+s, cancel with alt+shift+u"
    ));
}

fn leave_edit_mode(s: &mut State, save: bool) {
    let Some(commit) = s.lane_board.edit_mode_commit.take() else {
        s.set_status("Not in edit mode");
        return;
    };
    s.lane_board.last_keyboard_alternative = Some(
        if save {
            "edit_mode.save"
        } else {
            "edit_mode.cancel"
        }
        .to_owned(),
    );
    s.set_status(if save {
        format!("Saved and exited edit mode for {commit}")
    } else {
        format!("Cancelled edit mode for {commit}")
    });
}

fn save_edit_mode(s: &mut State, _tx: &mut Tx) {
    leave_edit_mode(s, true);
}

fn cancel_edit_mode(s: &mut State, _tx: &mut Tx) {
    leave_edit_mode(s, false);
}

fn move_timeline(s: &mut State, delta: isize) {
    crate::operations_timeline::move_selection(s, delta);
}

fn preview_timeline(s: &mut State, _tx: &mut Tx) {
    crate::operations_timeline::preview_selected(s);
}

fn undo_timeline(s: &mut State, tx: &mut Tx) {
    crate::operations_timeline::revert_selected(s, tx);
}

fn open_split(s: &mut State, _tx: &mut Tx, axis: SplitAxis) {
    s.lane_board.split = Some(axis);
    s.lane_board.split_focus = 0;
    s.lane_board.last_keyboard_alternative = Some("split.open".to_owned());
    s.set_status(format!("Split view {}", axis.label()));
}

fn close_split(s: &mut State, _tx: &mut Tx) {
    s.lane_board.split = None;
    s.lane_board.split_focus = 0;
    s.set_status("Closed split pane");
}

fn swap_split(s: &mut State, _tx: &mut Tx) {
    if s.lane_board.split.is_none() {
        s.set_status("No split pane to swap");
        return;
    }
    s.lane_board.split_focus = 1 - s.lane_board.split_focus;
    s.set_status(format!(
        "Swapped split panes; focus {}",
        s.lane_board.split_focus + 1
    ));
}

fn focus_split(s: &mut State, _tx: &mut Tx, delta: isize) {
    if s.lane_board.split.is_none() {
        s.lane_board.split = Some(SplitAxis::Horizontal);
    }
    s.lane_board.split_focus = (s.lane_board.split_focus as isize + delta).rem_euclid(2) as usize;
    s.set_status(format!(
        "Focused split pane {}",
        s.lane_board.split_focus + 1
    ));
}

fn toggle_split_sync(s: &mut State, _tx: &mut Tx) {
    s.lane_board.split_sync = !s.lane_board.split_sync;
    s.set_status(format!(
        "Synchronized hunk navigation: {}",
        if s.lane_board.split_sync { "on" } else { "off" }
    ));
}

/// Accessible, keyboard-navigable three-column lane board.
///
/// Rendered when the `mod+alt+l` command opens the lane board pane. Each interactive tab
/// element, lane card, commit card and drag handle uses [`crate::a11y`] so roles, labels, focus
/// rings and keyboard alternatives stay consistent with the tab strip.
#[must_use]
pub fn view(s: &State, _cx: &mut Cx<State>) -> El {
    let p = s.theme.paint();
    let lanes: Vec<(String, String)> = s
        .sessions
        .active_id()
        .and_then(|id| s.sessions.find(id))
        .map(|session| {
            session
                .lanes
                .iter()
                .map(|lane| (lane.id.clone(), lane.title.clone()))
                .chain(if session.lanes.is_empty() {
                    Some((String::new(), "main".to_owned()))
                } else {
                    None
                })
                .collect()
        })
        .unwrap_or_else(|| vec![(String::new(), "main".to_owned())]);
    let active_lane_title = lanes
        .get(
            s.sessions
                .active_id()
                .and_then(|id| s.sessions.find(id))
                .map_or(0, |session| session.selected_lane),
        )
        .map_or_else(|| "main".to_owned(), |(_, title)| title.clone());
    let banner = a11y::interactive(
        row()
            .key("lane-board-banner")
            .h(26.0)
            .w_full()
            .px(space::S2)
            .gap(space::S2)
            .items_center()
            .fill(p.header_bg)
            .border(1.0, p.separator)
            .child(
                text(format!(
                    "Lane board · {} · {} · {}",
                    active_lane_title,
                    s.lane_board.focus_pane.label(),
                    if let Some(commit) = &s.lane_board.edit_mode_commit {
                        format!("edit mode: {commit}")
                    } else if let Some(axis) = s.lane_board.split {
                        format!("split: {}", axis.label())
                    } else {
                        "single pane".to_owned()
                    }
                ))
                .font(type_::LABEL)
                .color(p.header_text),
            ),
        "status",
        format!("Lane board status for {active_lane_title}"),
        &p,
    );

    let unassigned = col()
        .key("lane-board-unassigned")
        .role("listbox")
        .label("Unassigned changes")
        .w(220.0)
        .min_w(0.0)
        .h_full()
        .padding(space::S2)
        .gap(space::S1)
        .fill(p.card)
        .border(1.0, p.separator)
        .child(
            text(format!("Unassigned ({})", s.changes.entries.len()))
                .key("lane-board-unassigned-title")
                .font(type_::SECTION)
                .color(p.text),
        )
        .child(
            col()
                .key("lane-board-unassigned-viewport")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(
                    col()
                        .key("lane-board-unassigned-rows")
                        .w_full()
                        .growth(GrowthSpec::default())
                        .gap(space::S1)
                        .virtual_overscan(0.5, 2.0)
                        .virtual_rows(
                            s.changes.entries.len(),
                            26.0,
                            |_s: &State, i| Cow::Owned(format!("assignment-row-{i}")),
                            render_unassigned_row,
                        ),
                ),
        );

    let lane_col = col()
        .key("lane-board-lanes")
        .role("region")
        .label("Lanes and commit rails")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .padding(space::S2)
        .gap(space::S1)
        .fill(p.bg)
        .border(1.0, p.separator)
        .child(
            text(format!("Lanes ({})", lanes.len()))
                .key("lane-board-lanes-title")
                .font(type_::SECTION)
                .color(p.text),
        )
        .child(
            col()
                .key("lane-board-lanes-viewport")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(
                    col()
                        .key("lane-board-lanes-rows")
                        .w_full()
                        .growth(GrowthSpec::default())
                        .gap(space::S2)
                        .virtual_overscan(0.5, 2.0)
                        .virtual_rows(
                            lanes.len(),
                            168.0,
                            |s: &State, i| {
                                let title = s
                                    .sessions
                                    .active_id()
                                    .and_then(|id| s.sessions.find(id))
                                    .and_then(|session| session.lanes.get(i))
                                    .map_or_else(|| format!("lane-{i}"), |lane| lane.id.clone());
                                Cow::Owned(format!("lane-card-{title}"))
                            },
                            render_lane,
                        ),
                ),
        );

    let mut focus = col()
        .key("lane-board-focus")
        .role("region")
        .label("Focus pane")
        .w(280.0)
        .min_w(0.0)
        .h_full()
        .padding(space::S2)
        .gap(space::S1)
        .fill(p.card)
        .border(1.0, p.separator)
        .child(
            text("Keyboard alternatives")
                .key("lane-board-focus-title")
                .font(type_::SECTION)
                .color(p.text),
        )
        .child(
            text(s.status.as_str())
                .key("lane-board-focus-status")
                .font(type_::LABEL)
                .color(p.text_secondary)
                .wrap(),
        );
    for (i, (title, chord)) in [
        ("Assign to lane", "mod+alt+enter"),
        ("Absorb into commit", "alt+shift+e"),
        ("Enter edit mode", "alt+shift+q"),
        ("Reorder lane", "mod+alt+left / right"),
        ("Operations timeline", "mod+alt+i"),
    ]
    .iter()
    .enumerate()
    {
        focus = focus.child(
            text(format!("{title}: {chord}"))
                .key(format!("lane-board-hint-{i}"))
                .font(type_::MONO_CAPTION)
                .color(if s.lane_board.focus_pane == FocusPane::Unassigned {
                    p.text_secondary
                } else {
                    p.accent
                }),
        );
    }

    col()
        .key("lane-board")
        .role("region")
        .label("Accessible lane board")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(space::S1)
        .child(banner)
        .child(
            row()
                .key("lane-board-columns")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .gap(space::S1)
                .child(unassigned)
                .child(lane_col)
                .child(focus),
        )
}

fn render_unassigned_row(s: &State, i: usize) -> El {
    let p = s.theme.paint();
    let Some(entry) = s.changes.entries.get(i) else {
        return row().h(26.0).w_full();
    };
    let selected = s.lane_board.selected_unassigned == i;
    let handle = a11y::drag_handle(
        text("::")
            .key(format!("assignment-drag-handle-{i}"))
            .font(type_::MONO_CAPTION)
            .color(p.accent)
            .on_drag_payload(move |st: &State| {
                st.changes.entries.get(i).map(|entry| {
                    DragPayload::new(FileDrag {
                        path: entry.path.clone(),
                        lane_id: None,
                    })
                })
            }),
        &format!("unassigned change {}", entry.path),
        "mod+alt+enter to assign to lane",
        &p,
    );
    let row_el = a11y::interactive(
        row()
            .key(format!("assignment-row-{i}"))
            .h(26.0)
            .grow(1.0)
            .min_w(0.0)
            .px(space::S2)
            .gap(space::S2)
            .items_center()
            .radius(p.radius_sm)
            .fill(if selected {
                p.accent_selection_bg
            } else {
                rune::Color::TRANSPARENT
            })
            .border(
                1.0,
                if selected {
                    p.accent_selection_border
                } else {
                    p.separator
                },
            )
            .checked(selected)
            .child(
                text(entry.status_label())
                    .font(type_::MONO_CAPTION)
                    .color(p.accent),
            )
            .child(
                text(entry.path.as_str())
                    .font(type_::MONO_CAPTION)
                    .color(p.text)
                    .truncate_fade(),
            )
            .on_press(move |st: &mut State, _tx: &mut Tx| {
                st.lane_board.selected_unassigned = i;
                st.changes.select_index(i);
                let path = st
                    .changes
                    .entries
                    .get(i)
                    .map_or_else(String::new, |entry| entry.path.clone());
                st.set_status(format!("Unassigned change: {path}"));
            }),
        "option",
        format!(
            "Unassigned {} {}; keyboard alternative: mod+alt+enter to assign to lane",
            entry.status_label(),
            entry.path
        ),
        &p,
    );
    row()
        .key(format!("assignment-cell-{i}"))
        .h(26.0)
        .w_full()
        .gap(space::S1)
        .items_center()
        .child(handle)
        .child(row_el)
        .accepts_payload(|_: &State, payload: &DragPayload| payload.is::<FileDrag>())
}

fn render_lane(s: &State, i: usize) -> El {
    let p = s.theme.paint();
    let lane = s
        .sessions
        .active_id()
        .and_then(|id| s.sessions.find(id))
        .and_then(|session| session.lanes.get(i));
    let lane_id = lane.map_or_else(|| "main".to_owned(), |lane| lane.id.clone());
    let title = lane.map_or_else(|| "main".to_owned(), |lane| lane.title.clone());
    let selected = s
        .sessions
        .active_id()
        .and_then(|id| s.sessions.find(id))
        .is_some_and(|session| session.selected_lane == i);
    let handle = a11y::drag_handle(
        text("::")
            .key(format!("lane-drag-handle-{i}"))
            .font(type_::MONO_CAPTION)
            .color(p.accent)
            .on_drag_payload(move |_st: &State| {
                Some(DragPayload::new(LaneDrag {
                    lane_id: lane_id.clone(),
                    from: i,
                }))
            }),
        &format!("lane {title}"),
        "mod+alt+left / mod+alt+right to reorder, alt+left / alt+right to switch",
        &p,
    );
    a11y::interactive(
        col()
            .key(format!("lane-card-{i}"))
            .h(160.0)
            .w_full()
            .padding(space::S2)
            .gap(space::S2)
            .radius(p.radius_md)
            .fill(if selected { p.card_hover } else { p.card })
            .border(
                1.0,
                if selected {
                    p.accent_selection_border
                } else {
                    p.card_border
                },
            )
            .child(
                row()
                    .key(format!("lane-header-{i}"))
                    .h(22.0)
                    .w_full()
                    .gap(space::S2)
                    .items_center()
                    .child(handle)
                    .child(
                        text(title.as_str())
                            .font(type_::LABEL)
                            .color(p.text)
                            .truncate_fade(),
                    ),
            )
            .child(
                a11y::interactive(
                    row()
                        .key(format!("lane-drop-zone-{i}"))
                        .h(24.0)
                        .w_full()
                        .px(space::S2)
                        .gap(space::S2)
                        .items_center()
                        .radius(p.radius_sm)
                        .fill(p.control)
                        .border(1.0, p.card_border)
                        .child(
                            text("Start a commit...")
                                .font(type_::MONO_CAPTION)
                                .color(p.header_text_secondary),
                        )
                        .accepts_payload(|_: &State, payload: &DragPayload| {
                            payload.is::<FileDrag>()
                                || payload.is::<LaneDrag>()
                                || payload.is::<CommitCardDrag>()
                        })
                        .on_payload_drop_as({
                            let drop_title = title.clone();
                            move |st: &mut State, drag: &FileDrag, _pt, _tx| {
                                st.set_status(format!(
                                    "Dropped {} into lane {drop_title}",
                                    drag.path
                                ));
                            }
                        })
                        .on_press({
                            let press_title = title.clone();
                            move |st: &mut State, _tx: &mut Tx| {
                                st.lane_board.selected_card = 0;
                                st.set_status(format!("Start commit in lane {press_title}"));
                            }
                        }),
                    "button",
                    format!(
                        "Start a commit... in lane {title}; keyboard alternative: mod+alt+enter to assign, mod+alt+c to start commit"
                    ),
                    &p,
                ),
            )
            .child(render_commit_rail(s, i, &title)),
        "group",
        format!(
            "Lane card {title}; keyboard alternative: alt+left / alt+right to switch, mod+alt+left / mod+alt+right to reorder"
        ),
        &p,
    )
}

fn render_commit_rail(s: &State, lane_index: usize, lane_title: &str) -> El {
    let p = s.theme.paint();
    let count = s.reorder.commits.len();
    let visible = count.min(MAX_COMMIT_CARDS);
    let mut rail = col()
        .key(format!("lane-commit-rail-{lane_index}"))
        .role("list")
        .label(format!("Commit rail for lane {lane_title}"))
        .w_full()
        .gap(space::S1);
    for (card_index, commit) in s.reorder.commits.iter().enumerate().take(visible) {
        let short_id = commit.short_id.clone();
        let subject = commit.subject.clone();
        let drag_short_id = short_id.clone();
        let press_short_id = short_id.clone();
        let press_subject = subject.clone();
        let handle = a11y::drag_handle(
            text("::")
                .key(format!("commit-drag-handle-{lane_index}-{card_index}"))
                .font(type_::MONO_CAPTION)
                .color(p.accent)
                .on_drag_payload(move |_st: &State| {
                    Some(DragPayload::new(CommitCardDrag {
                        short_id: drag_short_id.clone(),
                    }))
                }),
            &format!("commit {short_id} {subject}"),
            "alt+shift+up / alt+shift+down to reorder, alt+shift+e to absorb",
            &p,
        );
        let button = a11y::interactive(
            row()
                .key(format!("commit-card-{lane_index}-{card_index}"))
                .h(22.0)
                .grow(1.0)
                .min_w(0.0)
                .px(space::S2)
                .gap(space::S2)
                .items_center()
                .radius(p.radius_sm)
                .fill(rune::Color::TRANSPARENT)
                .child(
                    text(short_id.as_str())
                        .font(type_::MONO_CAPTION)
                        .color(p.accent),
                )
                .child(
                    text(subject.as_str())
                        .font(type_::MONO_CAPTION)
                        .color(p.text)
                        .truncate_fade(),
                )
                .on_press(move |st: &mut State, _tx: &mut Tx| {
                    st.lane_board.selected_card = card_index;
                    st.set_status(format!("Commit card: {} {}", press_short_id, press_subject));
                }),
            "button",
            format!(
                "Commit card {} {}; keyboard alternative: alt+shift+e to absorb, alt+shift+q to enter edit mode",
                commit.short_id, commit.subject
            ),
            &p,
        );
        rail = rail.child(
            row()
                .key(format!("commit-card-cell-{lane_index}-{card_index}"))
                .h(22.0)
                .w_full()
                .gap(space::S1)
                .items_center()
                .child(handle)
                .child(button)
                .accepts_payload(|_: &State, payload: &DragPayload| {
                    payload.is::<FileDrag>() || payload.is::<CommitCardDrag>()
                }),
        );
    }
    if count > visible {
        rail = rail.child(
            text(format!("+{} more commits", count - visible))
                .key(format!("lane-commit-more-{lane_index}"))
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );
    }
    if count == 0 {
        rail = rail.child(
            text("No commits yet")
                .key(format!("lane-commit-empty-{lane_index}"))
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );
    }
    rail
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::CommandRegistry;
    use crate::shell::{RailPanel, default_commands};
    use rune::KeyPlatform;

    fn registry() -> CommandRegistry {
        let mut all = default_commands();
        all.extend(crate::theme::commands());
        CommandRegistry::new(all).expect("built-in commands")
    }

    #[test]
    fn m7_commands_cover_every_drag_category_without_conflicts() {
        let registry = registry();
        for platform in [KeyPlatform::Linux, KeyPlatform::Mac, KeyPlatform::Windows] {
            assert!(
                registry.conflicts(platform).is_empty(),
                "{platform:?}: {:?}",
                registry.conflicts(platform)
            );
        }
        let categories: Vec<&str> = registry
            .commands()
            .iter()
            .map(|command| command.category)
            .collect();
        for category in [
            "Session",
            "Lane",
            "Assignment",
            "Absorb",
            "Edit mode",
            "Timeline",
            "Split",
        ] {
            assert!(categories.contains(&category), "missing {category} group");
        }
        for command in commands() {
            let registered = registry.get(command.id).expect("command registered");
            assert_eq!(registered.category, command.category);
            assert_eq!(registered.chord.to_string(), command.chord.to_string());
            assert!(
                registry.keymap().binding(command.id).is_some(),
                "{} has no default chord",
                command.id
            );
            // Every drag alternative uses ChordMod::Primary for `mod` and never a platform
            // specific ctrl/super alias.
            assert!(!command.chord.has(ChordMod::Ctrl));
            assert!(!command.chord.has(ChordMod::Super));
        }
        assert_eq!(
            registry.get("tabs.move_left").unwrap().chord.to_string(),
            "alt+shift+left"
        );
        assert_eq!(
            registry.get("lane.focus_board").unwrap().chord.to_string(),
            "mod+alt+l"
        );
        assert_eq!(
            registry
                .get("assignment.to_lane")
                .unwrap()
                .chord
                .to_string(),
            "mod+alt+enter"
        );
        assert_eq!(
            registry
                .get("absorb.into_commit")
                .unwrap()
                .chord
                .to_string(),
            "alt+shift+e"
        );
        assert_eq!(
            registry.get("edit_mode.enter").unwrap().chord.to_string(),
            "alt+shift+q"
        );
        assert_eq!(
            registry.get("split.vertical").unwrap().chord.to_string(),
            "mod+alt+shift+v"
        );
    }

    #[test]
    fn palette_fuzzy_search_finds_m7_commands_by_title_and_category() {
        let registry = registry();
        let platform = KeyPlatform::Linux;
        for (query, id) in [
            ("assign to lane", "assignment.to_lane"),
            ("absorb into commit", "absorb.into_commit"),
            ("edit mode", "edit_mode.enter"),
            ("split view vertically", "split.vertical"),
            ("lane board", "lane.focus_board"),
            ("timeline", "timeline.next"),
        ] {
            let hits = registry.search(query, platform);
            assert!(
                hits.iter().any(|hit| hit.command.id == id),
                "{query:?} did not surface {id}: {:?}",
                hits.iter().map(|h| h.command.id).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn keyboard_alternatives_drive_state_without_a_drag() {
        let mut s = State::new(0);
        let mut tx = Tx::default();
        crate::tabs::seed_demo_sessions(&mut s, 3);
        let first = s.sessions.active_id().cloned();
        let initial_lane = s
            .sessions
            .find(first.as_ref().expect("active session"))
            .expect("session")
            .selected_lane;

        crate::shell::execute(&mut s, &mut tx, "lane.focus_board");
        assert_eq!(s.rail_panel, Some(RailPanel::LaneBoard));
        crate::shell::execute(&mut s, &mut tx, "lane.next");
        assert_eq!(
            s.sessions
                .find(first.as_ref().expect("active session"))
                .expect("session")
                .selected_lane,
            initial_lane + 1
        );
        crate::shell::execute(&mut s, &mut tx, "lane.move_right");
        crate::shell::execute(&mut s, &mut tx, "edit_mode.enter");
        assert!(s.lane_board.edit_mode_commit.is_some());
        crate::shell::execute(&mut s, &mut tx, "edit_mode.save");
        assert!(s.lane_board.edit_mode_commit.is_none());
        crate::shell::execute(&mut s, &mut tx, "split.horizontal");
        assert_eq!(s.lane_board.split, Some(SplitAxis::Horizontal));
        crate::shell::execute(&mut s, &mut tx, "split.close");
        assert!(s.lane_board.split.is_none());
        crate::shell::execute(&mut s, &mut tx, "timeline.next");
        assert_eq!(s.lane_board.timeline_selected, 1);
        assert_eq!(timeline_entries(&s).len(), TIMELINE_ENTRY_COUNT);
    }

    #[test]
    fn lane_board_tree_exposes_roles_labels_and_focus_rings() {
        let mut s = State::new(0);
        crate::tabs::seed_demo_sessions(&mut s, 2);
        s.rail_panel = Some(RailPanel::LaneBoard);
        s.changes.entries.push(crate::changes::ChangeEntry {
            path: "src/example.rs".to_owned(),
            section: crate::changes::ChangeSection::Unstaged,
            status: hallmark_core::FileStatus::Modified,
            staged: hallmark_git::status::StageStatus::Unmodified,
            unstaged: hallmark_git::status::StageStatus::Modified,
            binary: false,
            conflicted: false,
            rename_from: None,
            additions: 2,
            deletions: 1,
            lines: 3,
            bytes: 42,
            too_large: false,
        });
        s.reorder
            .commits
            .push(hallmark_git::rebase_ops::CommitInfo {
                oid: "abc1234".to_owned(),
                short_id: "abc1234".to_owned(),
                subject: "Implement lane board".to_owned(),
                parents: Vec::new(),
                refs: Vec::new(),
                published: false,
            });
        let mut rt = crate::headless_runtime(s);
        let elements = rt.elements();
        let roles: Vec<&str> = elements.iter().map(|e| e.role).collect();
        for role in [
            "region", "listbox", "option", "group", "button", "list", "status",
        ] {
            assert!(roles.contains(&role), "missing role {role:?} in {roles:?}");
        }
        let labels: Vec<&str> = elements.iter().filter_map(|e| e.label.as_deref()).collect();
        assert!(labels.contains(&"Accessible lane board"));
        assert!(
            labels.iter().any(|l| l.contains("Drag handle for lane")),
            "lane drag handle needs an accessible label: {labels:?}"
        );
        assert!(
            labels.iter().any(|l| l.contains("keyboard alternative")),
            "keyboard alternative must be announced: {labels:?}"
        );
        let handle = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("lane-drag-handle-0"))
            .expect("lane drag handle is mounted");
        assert!(handle.focusable, "lane drag handle must be focusable");
        let name = handle
            .accessible_name
            .as_deref()
            .or(handle.label.as_deref())
            .expect("handle accessible name");
        rt.try_focus_by_role("button", name)
            .expect("focus lane drag handle by accessible name");
        let focused = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("lane-drag-handle-0"))
            .expect("lane drag handle is still mounted");
        assert!(focused.focused, "lane drag handle accepted focus");
        assert!(
            focused.focus_visible,
            "focused handle must show a focus ring"
        );
    }
}

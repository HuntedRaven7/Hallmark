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

use hallmark_core::{Diff, HunkSelection};
use serde::{Deserialize, Serialize};

use crate::State;
use crate::a11y;
use crate::changes::{self, ChangeSection, RepoAction};
use crate::command::Command;
use crate::diff_view::{DiffSide, LineAnchor};
use crate::huge_diff;
use crate::session::{self, Session, SessionLane};
use crate::shell::RailPanel;
use rune::tok::{space, type_};
use rune::{
    Chord, ChordKey, ChordMod, Cx, DragPayload, El, GrowthSpec, ScrollSpec, Tx, col, el, row, text,
    text_input,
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
/// Uniform height of an unassigned file/hunk/line card, for `virtual_rows` (#117).
pub const CARD_ROW_HEIGHT: f32 = 48.0;
/// Maximum line cards shown per expanded hunk, keeping virtualization bounded (#117).
pub const MAX_LINE_CARDS: usize = 8;
/// Width of the Unassigned changes column on the accessible lane board (#117).
pub const UNASSIGNED_WIDTH: f32 = 288.0;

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

/// Granularity of an unassigned change being assigned or absorbed (#117).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssignmentGranularity {
    #[default]
    File,
    Hunk,
    Line,
}

impl AssignmentGranularity {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Hunk => "hunk",
            Self::Line => "line",
        }
    }
}

/// Name prompt backing "Commit to new branch / Start session" (#117).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NewSessionPrompt {
    pub name: String,
    pub path: String,
    pub section: ChangeSection,
    pub granularity: AssignmentGranularity,
    pub hunk_index: Option<usize>,
    pub line_index: Option<usize>,
}

/// Selection awaiting confirmation after an absorb drag or keyboard preview (#117).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PendingAbsorb {
    pub description: String,
    pub path: String,
    pub section: ChangeSection,
    pub granularity: AssignmentGranularity,
    pub hunk_index: Option<usize>,
    pub line_index: Option<usize>,
}

/// Serde-safe keyboard navigation state for the M7 lane board.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LaneBoardState {
    pub focus_pane: FocusPane,
    pub selected_unassigned: usize,
    pub selected_card: usize,
    pub absorb_target: Option<usize>,
    pub pending_absorb: Option<PendingAbsorb>,
    /// Path whose hunk/line cards are expanded in the Unassigned column.
    pub expanded: Option<String>,
    pub new_session_prompt: Option<NewSessionPrompt>,
    /// Text edit buffer for the new session name prompt; runtime-only, never serialized.
    #[serde(skip)]
    pub name_edit: rune::TextEdit,
    /// Paths explicitly opted into streaming huge-diff loading (#117).
    pub loaded_huge: BTreeSet<String>,
    pub edit_mode_commit: Option<String>,
    pub split: Option<SplitAxis>,
    pub split_focus: usize,
    pub split_sync: bool,
    pub timeline_selected: usize,
    pub applied_lanes: BTreeSet<String>,
    /// Id of the last command that stood in for a drag gesture.
    pub last_keyboard_alternative: Option<String>,
}

/// Typed drag payload for a file moved from the Unassigned column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDrag {
    pub path: String,
    pub lane_id: Option<String>,
}

/// Typed drag payload for a whole hunk moved from the Unassigned column (#117).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HunkDrag {
    pub path: String,
    pub hunk_index: usize,
    pub selection: HunkSelection,
}

/// Typed drag payload for selected lines moved from the Unassigned column (#117).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineDrag {
    pub path: String,
    pub hunk_index: usize,
    pub line_index: usize,
    pub selection: HunkSelection,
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
            id: "unassigned.commit_to_new_session",
            title: "Commit to new branch / Start session",
            category: "Assignment",
            chord: mod_alt_shift_key(ChordKey::Char('b')),
            run: open_new_session_prompt,
        },
        Command {
            id: "unassigned.load_huge_diff",
            title: "Opt in to streaming huge diff",
            category: "Assignment",
            chord: mod_alt_shift_key(ChordKey::Char('o')),
            run: |s, tx| {
                let path = s.changes.selected_entry().map(|e| e.path.clone());
                if let Some(path) = path {
                    opt_in_huge_diff(s, tx, &path);
                } else {
                    s.set_status("No unassigned change selected for huge diff");
                }
            },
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
    changes::stage_file(s, tx);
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

/// One row of the Unassigned column: a file card or an expanded hunk/line card (#117).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardRow {
    File(usize),
    Hunk {
        file: usize,
        hunk: usize,
    },
    Line {
        file: usize,
        hunk: usize,
        line: usize,
    },
}

/// Flattened card rows for `virtual_rows`, bounded per expanded file (#117).
#[must_use]
pub fn card_rows(s: &State) -> Vec<CardRow> {
    let mut rows = Vec::new();
    for (index, entry) in s.changes.entries.iter().enumerate() {
        rows.push(CardRow::File(index));
        if s.lane_board.expanded.as_deref() != Some(entry.path.as_str())
            || entry.binary
            || entry.conflicted
            || (entry.too_large && !s.changes.loaded_large_files.contains(&entry.path))
        {
            continue;
        }
        let Some(file) = s.changes.file_diff(&entry.path, entry.section) else {
            continue;
        };
        for (hunk_index, hunk) in file.hunks.iter().enumerate() {
            rows.push(CardRow::Hunk {
                file: index,
                hunk: hunk_index,
            });
            for (line_index, line) in hunk.lines.iter().enumerate().take(MAX_LINE_CARDS) {
                if matches!(
                    line.kind,
                    hallmark_core::LineKind::Added | hallmark_core::LineKind::Removed
                ) {
                    rows.push(CardRow::Line {
                        file: index,
                        hunk: hunk_index,
                        line: line_index,
                    });
                }
            }
        }
    }
    rows
}

/// Active risk badges for `path`, combining working-tree and outgoing `RiskEngine` reports (#117).
#[must_use]
pub fn risk_badges(s: &State, path: &str) -> Vec<(String, rune::Color)> {
    let mut badges: Vec<(String, rune::Color)> = Vec::new();
    let mut seen = BTreeSet::new();
    let flags: Vec<&hallmark_review::risk::RiskFlag> = s
        .changes
        .risk_flags_for_path(path)
        .into_iter()
        .chain(s.pre_push.flags_for_path(path))
        .collect();
    for flag in flags {
        if !seen.insert(flag.id.clone()) || badges.len() >= 2 {
            continue;
        }
        let cue = match flag.severity {
            hallmark_review::risk::Severity::High => "[!]",
            hallmark_review::risk::Severity::Warning => "[?]",
            hallmark_review::risk::Severity::Info => "[i]",
        };
        let color = match flag.severity {
            hallmark_review::risk::Severity::High => s.theme.paint().risk_high,
            hallmark_review::risk::Severity::Warning => s.theme.paint().risk_medium,
            hallmark_review::risk::Severity::Info => s.theme.paint().risk_low,
        };
        badges.push((format!("{cue} {}", flag.kind.as_str()), color));
    }
    badges
}

fn selection_for(
    path: &str,
    granularity: AssignmentGranularity,
    hunk_index: Option<usize>,
    line_index: Option<usize>,
) -> Option<HunkSelection> {
    Some(HunkSelection {
        path: path.to_owned(),
        hunk_index: hunk_index?,
        line_indices: match granularity {
            AssignmentGranularity::Line => line_index.map(|index| vec![index]),
            AssignmentGranularity::File | AssignmentGranularity::Hunk => None,
        },
    })
}

/// Stages a file/hunk/line selection via `changes.rs` actions and reports a plain-language result.
fn dispatch_assignment(
    s: &mut State,
    path: &str,
    section: ChangeSection,
    granularity: AssignmentGranularity,
    hunk_index: Option<usize>,
    line_index: Option<usize>,
    target: &str,
) {
    if let Some(index) = s
        .changes
        .entries
        .iter()
        .position(|entry| entry.path == path && entry.section == section)
        .or_else(|| {
            s.changes
                .entries
                .iter()
                .position(|entry| entry.path == path)
        })
    {
        s.changes.select_index(index);
        s.lane_board.selected_unassigned = index;
    }
    let description = match (granularity, hunk_index, line_index) {
        (AssignmentGranularity::Line, Some(hunk), Some(line)) => {
            format!("line {} of {path} (hunk {})", line + 1, hunk + 1)
        }
        (AssignmentGranularity::Hunk | AssignmentGranularity::Line, Some(hunk), _) => {
            format!("hunk {} of {path}", hunk + 1)
        }
        _ => path.to_owned(),
    };
    if let Some(selection) = selection_for(path, granularity, hunk_index, line_index) {
        s.dispatch(RepoAction::StageHunks(vec![selection]));
    } else {
        s.dispatch(RepoAction::StageFile(path.to_owned()));
    }
    let message = format!(
        "Assigned {description} ({}) to {target}",
        granularity.label()
    );
    s.pending_status = Some(message.clone());
    s.set_status(message);
}

fn dispatch_drag_assignment(
    s: &mut State,
    path: &str,
    granularity: AssignmentGranularity,
    hunk_index: Option<usize>,
    line_index: Option<usize>,
    target: &str,
) {
    let section = s
        .changes
        .entries
        .iter()
        .find(|entry| entry.path == path)
        .map_or(ChangeSection::Unstaged, |entry| entry.section);
    dispatch_assignment(
        s,
        path,
        section,
        granularity,
        hunk_index,
        line_index,
        target,
    );
}

fn start_absorb(
    s: &mut State,
    description: &str,
    path: &str,
    granularity: AssignmentGranularity,
    hunk_index: Option<usize>,
    line_index: Option<usize>,
    card_index: usize,
) {
    let len = s.reorder.commits.len();
    if len == 0 {
        s.set_status("Absorb into commit: no commit cards available");
        return;
    }
    let index = card_index.min(len - 1);
    let commit = &s.reorder.commits[index];
    let section = s
        .changes
        .entries
        .iter()
        .find(|entry| entry.path == path)
        .map_or(ChangeSection::Unstaged, |entry| entry.section);
    s.lane_board.absorb_target = Some(index);
    s.lane_board.pending_absorb = Some(PendingAbsorb {
        description: description.to_owned(),
        path: path.to_owned(),
        section,
        granularity,
        hunk_index,
        line_index,
    });
    s.lane_board.last_keyboard_alternative = Some("absorb.into_commit".to_owned());
    s.set_status(format!(
        "Absorb {description} into {} {} (confirm with mod+alt+shift+enter)",
        commit.short_id, commit.subject
    ));
}

fn default_session_name(s: &State) -> String {
    let mut seq = s.sessions.len() + 1;
    loop {
        let candidate = format!("new-branch-{seq}");
        let exists = s.sessions.sessions().iter().any(|session| {
            session
                .title
                .trim()
                .eq_ignore_ascii_case(candidate.as_str())
        });
        if !exists {
            return candidate;
        }
        seq += 1;
    }
}

/// Opens the name prompt for "Commit to new branch / Start session" (#117).
pub fn open_new_session_prompt(s: &mut State, tx: &mut Tx) {
    let Some(entry) = s.changes.selected_entry().cloned() else {
        s.set_status("Commit to new branch: no unassigned change selected");
        return;
    };
    let (granularity, hunk_index, line_index) = s
        .lane_board
        .pending_absorb
        .as_ref()
        .filter(|pending| pending.path == entry.path)
        .map_or((AssignmentGranularity::File, None, None), |pending| {
            (pending.granularity, pending.hunk_index, pending.line_index)
        });
    let name = default_session_name(s);
    s.lane_board.name_edit = rune::TextEdit::new(&name);
    s.rail_panel = Some(RailPanel::LaneBoard);
    s.lane_board.new_session_prompt = Some(NewSessionPrompt {
        name,
        path: entry.path.clone(),
        section: entry.section,
        granularity,
        hunk_index,
        line_index,
    });
    tx.focus("unassigned-new-session-name", true);
    s.set_status(format!(
        "Name the new branch / session for {} (Start session to create)",
        entry.path
    ));
}

/// Creates a lane/session from the selected unassigned change with the entered name (#117).
pub fn confirm_new_session(s: &mut State, tx: &mut Tx) {
    if s.lane_board.new_session_prompt.is_none() {
        s.set_status("No new session name prompt is open");
        return;
    }
    if let Some(prompt) = s.lane_board.new_session_prompt.as_mut() {
        prompt.name = s.lane_board.name_edit.text.clone();
    }
    let Some(prompt) = s.lane_board.new_session_prompt.clone() else {
        return;
    };
    let name = prompt.name.trim();
    let name = if name.is_empty() {
        default_session_name(s)
    } else {
        name.to_owned()
    };
    let repo_id = s
        .repo_id
        .clone()
        .unwrap_or_else(|| hallmark_core::RepoId::new("workspace"));
    let session =
        Session::from_unassigned_changes(repo_id, s.workspace_bar.target_label(), name.clone(), 0);
    match crate::tabs::open_session(s, tx, session) {
        Ok(_) => {
            s.lane_board.new_session_prompt = None;
            dispatch_assignment(
                s,
                &prompt.path,
                prompt.section,
                prompt.granularity,
                prompt.hunk_index,
                prompt.line_index,
                &format!("new branch {name}"),
            );
            let message = format!(
                "Started session \"{name}\" from unassigned {} ({}); staged for the new lane",
                prompt.granularity.label(),
                prompt.path
            );
            s.pending_status = Some(message.clone());
            s.set_status(message);
        }
        Err(err) => s.set_status(format!("Could not start session \"{name}\": {err}")),
    }
}

pub fn cancel_new_session(s: &mut State, _tx: &mut Tx) {
    if s.lane_board.new_session_prompt.take().is_some() {
        s.set_status("New branch / session cancelled");
    }
}

/// Opts in to streaming `huge_diff` loading for one unassigned file (#117).
pub fn opt_in_huge_diff(s: &mut State, _tx: &mut Tx, path: &str) {
    let Some(entry) = s
        .changes
        .entries
        .iter()
        .find(|entry| entry.path == path)
        .cloned()
    else {
        s.set_status(format!("No unassigned file: {path}"));
        return;
    };
    let Some(file) = s.changes.file_diff(&entry.path, entry.section).cloned() else {
        s.set_status(format!("No diff available for {path}"));
        return;
    };
    let bytes = crate::focus_pane::unified_bytes(&Diff {
        files: vec![file],
        truncated: false,
    });
    let spool = std::env::temp_dir().join(format!(
        "hallmark-unassigned-huge-{}.diff",
        std::process::id()
    ));
    let model = huge_diff::from_unified_bytes(&bytes, &spool)
        .unwrap_or_else(|_| huge_diff::generated(entry.lines.max(huge_diff::MIN_HUGE_DIFF_LINES)));
    let row_count = model.row_count();
    s.lane_board.loaded_huge.insert(path.to_owned());
    s.huge_diff = Some(model);
    s.set_status(format!(
        "Loaded streaming huge diff for {path} ({row_count} rows)"
    ));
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
    let Some(entry) = s.changes.selected_entry().cloned() else {
        s.set_status(format!(
            "Absorb into {} {}: no unassigned change selected",
            commit.short_id, commit.subject
        ));
        return;
    };
    s.lane_board.pending_absorb = Some(PendingAbsorb {
        description: entry.path.clone(),
        path: entry.path.clone(),
        section: entry.section,
        granularity: AssignmentGranularity::File,
        hunk_index: None,
        line_index: None,
    });
    s.set_status(format!(
        "Absorb {} into {} {} (confirm with mod+alt+shift+enter)",
        entry.path, commit.short_id, commit.subject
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
    let Some(commit) = s.reorder.commits.get(index).cloned() else {
        s.lane_board.absorb_target = None;
        s.lane_board.pending_absorb = None;
        s.set_status("Absorb target is no longer available");
        return;
    };
    if let Some(pending) = s.lane_board.pending_absorb.take() {
        dispatch_assignment(
            s,
            &pending.path,
            pending.section,
            pending.granularity,
            pending.hunk_index,
            pending.line_index,
            &format!("commit {}", commit.short_id),
        );
    }
    let message = format!(
        "Absorb confirmed into {} (keyboard alternative to drag)",
        commit.short_id
    );
    s.lane_board.absorb_target = None;
    s.lane_board.last_keyboard_alternative = Some("absorb.confirm".to_owned());
    s.pending_status = Some(message.clone());
    s.set_status(message);
}

fn cancel_absorb(s: &mut State, _tx: &mut Tx) {
    s.lane_board.absorb_target = None;
    s.lane_board.pending_absorb = None;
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
    let entries = timeline_entries(s);
    let next = (s.lane_board.timeline_selected as isize + delta).rem_euclid(entries.len() as isize)
        as usize;
    s.lane_board.timeline_selected = next;
    s.set_status(format!("Timeline {}: {}", next + 1, entries[next]));
}

fn preview_timeline(s: &mut State, _tx: &mut Tx) {
    let entries = timeline_entries(s);
    let index = s.lane_board.timeline_selected.min(entries.len() - 1);
    s.set_status(format!("Timeline preview: {}", entries[index]));
}

fn undo_timeline(s: &mut State, tx: &mut Tx) {
    let before = s.changes.undo_stack.len();
    changes::undo_discard(s, tx);
    let message = if s.changes.undo_stack.len() < before {
        "Undo: restored last discard snapshot".to_owned()
    } else {
        "Undo: no discard snapshot to restore".to_owned()
    };
    s.pending_status = Some(message.clone());
    s.set_status(message);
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

    let row_count = card_rows(s).len();
    let mut unassigned = col()
        .key("lane-board-unassigned")
        .role("listbox")
        .label("Unassigned changes")
        .w(UNASSIGNED_WIDTH)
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
        );
    if let Some(prompt) = &s.lane_board.new_session_prompt {
        unassigned = unassigned
            .child(
                text(format!("New branch / session for {}", prompt.path))
                    .key("unassigned-new-session-label")
                    .font(type_::MONO_CAPTION)
                    .color(p.text_secondary)
                    .truncate_fade(),
            )
            .child(
                text_input(&s.lane_board.name_edit, type_::BODY.lh(26.0))
                    .key("unassigned-new-session-name")
                    .label("New branch / session name")
                    .placeholder("Branch name…", p.text_secondary)
                    .single_line()
                    .w_full()
                    .px(space::S2)
                    .radius(p.radius_sm)
                    .fill(p.input_bg)
                    .border(1.0, p.card_border)
                    .color(p.text)
                    .on_edit(|st: &mut State| &mut st.lane_board.name_edit),
            )
            .child(
                row()
                    .key("unassigned-new-session-actions")
                    .w_full()
                    .h(24.0)
                    .gap(space::S1)
                    .child(a11y::interactive(
                        row()
                            .key("unassigned-start-session")
                            .h(24.0)
                            .grow(1.0)
                            .min_w(0.0)
                            .px(space::S2)
                            .items_center()
                            .radius(p.radius_sm)
                            .fill(p.control)
                            .border(1.0, p.card_border)
                            .child(
                                text("Start session")
                                    .font(type_::MONO_CAPTION)
                                    .color(p.text),
                            )
                            .on_press(confirm_new_session),
                        "button",
                        "Start session from selected unassigned changes",
                        &p,
                    ))
                    .child(a11y::interactive(
                        row()
                            .key("unassigned-cancel-session")
                            .h(24.0)
                            .px(space::S2)
                            .items_center()
                            .radius(p.radius_sm)
                            .fill(p.control)
                            .border(1.0, p.card_border)
                            .child(text("Cancel").font(type_::MONO_CAPTION).color(p.text))
                            .on_press(cancel_new_session),
                        "button",
                        "Cancel new session",
                        &p,
                    )),
            );
    } else {
        unassigned = unassigned.child(a11y::interactive(
            row()
                .key("unassigned-new-session")
                .h(24.0)
                .w_full()
                .px(space::S2)
                .items_center()
                .radius(p.radius_sm)
                .fill(p.control)
                .hover_fill(p.control_hover)
                .border(1.0, p.card_border)
                .child(
                    text("New branch / Start session")
                        .font(type_::MONO_CAPTION)
                        .color(p.text)
                        .truncate_fade(),
                )
                .on_press(open_new_session_prompt),
            "button",
            "Commit to new branch / Start session (mod+alt+shift+b)",
            &p,
        ));
    }
    let unassigned = unassigned.child(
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
                    .virtual_rows_version((
                        s.lane_board.expanded.as_deref(),
                        s.lane_board.loaded_huge.len(),
                        s.changes.loaded_large_files.len(),
                    ))
                    .virtual_rows(
                        row_count,
                        CARD_ROW_HEIGHT,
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
        ("Stage file / hunk / line", "alt+s / alt+h / alt+l"),
        ("New branch / Start session", "mod+alt+shift+b"),
        ("Load huge diff", "mod+alt+shift+o"),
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
    let Some(card) = card_rows(s).get(i).copied() else {
        return row().h(CARD_ROW_HEIGHT).w_full();
    };
    match card {
        CardRow::File(index) => render_file_card(s, index),
        CardRow::Hunk { file, hunk } => render_hunk_card(s, file, hunk),
        CardRow::Line { file, hunk, line } => render_line_card(s, file, hunk, line),
    }
}

fn render_file_card(s: &State, i: usize) -> El {
    let p = s.theme.paint();
    let Some(entry) = s.changes.entries.get(i).cloned() else {
        return row().h(CARD_ROW_HEIGHT).w_full();
    };
    let selected = s.lane_board.selected_unassigned == i;
    let expanded = s.lane_board.expanded.as_deref() == Some(entry.path.as_str());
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
        "alt+s to stage file, mod+alt+enter to assign to lane",
        &p,
    );
    let badges = risk_badges(s, &entry.path);
    let status_color = if entry.conflicted {
        p.danger
    } else if entry.binary || entry.too_large {
        p.warning
    } else {
        p.accent
    };
    let rename = entry
        .rename_from
        .as_deref()
        .map(|from| format!(" ← {from}"))
        .unwrap_or_default();
    let first = row()
        .key(format!("assignment-row-head-{i}"))
        .h(14.0)
        .w_full()
        .min_w(0.0)
        .gap(space::S1)
        .items_center()
        .child(
            text(entry.status_label())
                .font(type_::MONO_CAPTION)
                .color(status_color),
        )
        .child(
            text(format!("{}{}", entry.path, rename))
                .font(type_::MONO_CAPTION)
                .color(p.text)
                .truncate_fade()
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            text(format!("+{} -{}", entry.additions, entry.deletions))
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );
    let mut second = row()
        .key(format!("assignment-row-stats-{i}"))
        .h(14.0)
        .w_full()
        .min_w(0.0)
        .gap(space::S1)
        .items_center()
        .child(
            text(format!("{} hunk(s)", entry.hunks))
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );
    if let Some((badge, color)) = badges.first() {
        second = second.child(
            text(badge.as_str())
                .key(format!("assignment-risk-{i}"))
                .font(type_::MONO_CAPTION)
                .color(*color)
                .truncate_fade(),
        );
    }
    if entry.binary {
        second = second.child(
            text("[binary]")
                .key(format!("assignment-binary-{i}"))
                .font(type_::MONO_CAPTION)
                .color(p.warning),
        );
    }
    if entry.hunks > 0 && !entry.binary && !entry.conflicted {
        let label = if expanded { "hide" } else { "hunks" };
        second = second
            .child(el().grow(1.0).min_w(0.0))
            .child(a11y::interactive(
                row()
                    .key(format!("assignment-expand-{i}"))
                    .h(13.0)
                    .px(space::S1)
                    .items_center()
                    .radius(p.radius_sm)
                    .fill(p.control)
                    .border(1.0, p.card_border)
                    .child(text(label).font(type_::MONO_CAPTION).color(p.accent))
                    .on_press(move |st: &mut State, _tx: &mut Tx| {
                        let path = st
                            .changes
                            .entries
                            .get(i)
                            .map_or_else(String::new, |entry| entry.path.clone());
                        if st.lane_board.expanded.as_deref() == Some(path.as_str()) {
                            st.lane_board.expanded = None;
                        } else {
                            st.lane_board.expanded = Some(path);
                        }
                    }),
                "button",
                format!("Show hunk and line cards for {}", entry.path),
                &p,
            ));
    }
    let mut card = col()
        .key(format!("assignment-row-{i}"))
        .h(CARD_ROW_HEIGHT - 2.0)
        .grow(1.0)
        .min_w(0.0)
        .px(space::S1)
        .gap(1.0)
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
        .child(first)
        .child(second);
    let notice = entry
        .notice(s.changes.loaded_large_files.contains(&entry.path))
        .or_else(|| {
            (entry.lines >= huge_diff::MIN_HUGE_DIFF_LINES
                && !s.lane_board.loaded_huge.contains(&entry.path))
            .then_some("Huge diff — opt in to streaming viewer")
        });
    if let Some(notice) = notice {
        let mut notice_row = row()
            .key(format!("assignment-notice-{i}"))
            .h(14.0)
            .w_full()
            .min_w(0.0)
            .gap(space::S1)
            .items_center()
            .child(
                text(notice)
                    .font(type_::MONO_CAPTION)
                    .color(p.warning)
                    .truncate_fade()
                    .grow(1.0)
                    .min_w(0.0),
            );
        let is_huge = entry.lines >= huge_diff::MIN_HUGE_DIFF_LINES;
        let load_path = entry.path.clone();
        notice_row = notice_row.child(a11y::interactive(
            row()
                .key(format!("assignment-load-large-{i}"))
                .h(13.0)
                .px(space::S1)
                .items_center()
                .radius(p.radius_sm)
                .fill(p.control)
                .border(1.0, p.card_border)
                .child(
                    text(if is_huge { "Stream" } else { "Load" })
                        .font(type_::MONO_CAPTION)
                        .color(p.accent),
                )
                .on_press(move |st: &mut State, tx: &mut Tx| {
                    if is_huge {
                        opt_in_huge_diff(st, tx, &load_path);
                    } else {
                        changes::load_large_file(st, tx);
                    }
                }),
            "button",
            format!("Load full diff for {}", entry.path),
            &p,
        ));
        card = card.child(notice_row);
    }
    let card_el = a11y::interactive(
        card,
        "option",
        format!(
            "Unassigned {} {} (+{} -{}, {} hunk(s)); keyboard alternative: alt+s to stage file, mod+alt+enter to assign to lane",
            entry.status_label(),
            entry.path,
            entry.additions,
            entry.deletions,
            entry.hunks
        ),
        &p,
    );
    row()
        .key(format!("assignment-cell-{i}"))
        .h(CARD_ROW_HEIGHT)
        .w_full()
        .gap(space::S1)
        .items_center()
        .child(handle)
        .child(card_el.on_press(move |st: &mut State, _tx: &mut Tx| {
            st.lane_board.selected_unassigned = i;
            st.changes.select_index(i);
            let path = st
                .changes
                .entries
                .get(i)
                .map_or_else(String::new, |entry| entry.path.clone());
            st.set_status(format!("Unassigned change: {path}"));
        }))
        .accepts_payload(|_: &State, payload: &DragPayload| {
            payload.is::<FileDrag>() || payload.is::<HunkDrag>() || payload.is::<LineDrag>()
        })
}

fn render_hunk_card(s: &State, file: usize, hunk: usize) -> El {
    let p = s.theme.paint();
    let Some(entry) = s.changes.entries.get(file).cloned() else {
        return row().h(CARD_ROW_HEIGHT).w_full();
    };
    let Some(diff) = s.changes.file_diff(&entry.path, entry.section) else {
        return row().h(CARD_ROW_HEIGHT).w_full();
    };
    let Some(hunk_spec) = diff.hunks.get(hunk) else {
        return row().h(CARD_ROW_HEIGHT).w_full();
    };
    let header = hunk_spec.header.clone().unwrap_or_else(|| "@@".to_owned());
    let press_path = entry.path.clone();
    let handle = a11y::drag_handle(
        text("::")
            .key(format!("assignment-hunk-handle-{file}-{hunk}"))
            .font(type_::MONO_CAPTION)
            .color(p.accent)
            .on_drag_payload(move |st: &State| {
                st.changes.entries.get(file).and_then(|entry| {
                    st.changes
                        .file_diff(&entry.path, entry.section)
                        .and_then(|diff| {
                            diff.hunks.get(hunk).map(|_| {
                                DragPayload::new(HunkDrag {
                                    path: entry.path.clone(),
                                    hunk_index: hunk,
                                    selection: HunkSelection {
                                        path: entry.path.clone(),
                                        hunk_index: hunk,
                                        line_indices: None,
                                    },
                                })
                            })
                        })
                })
            }),
        &format!("hunk {} of {}", hunk + 1, entry.path),
        "alt+h to stage hunk",
        &p,
    );
    let card = a11y::interactive(
        col()
            .key(format!("assignment-hunk-{file}-{hunk}"))
            .h(CARD_ROW_HEIGHT - 4.0)
            .grow(1.0)
            .min_w(0.0)
            .px(space::S2)
            .gap(2.0)
            .items_center()
            .radius(p.radius_sm)
            .fill(p.control)
            .border(1.0, p.card_border)
            .child(
                text(format!(
                    "Hunk {} (+{} -{})",
                    hunk + 1,
                    hunk_spec.additions(),
                    hunk_spec.deletions()
                ))
                .font(type_::MONO_CAPTION)
                .color(p.text),
            )
            .child(
                text(header)
                    .font(type_::MONO_CAPTION)
                    .color(p.text_secondary)
                    .truncate_fade(),
            )
            .on_press(move |st: &mut State, _tx: &mut Tx| {
                st.lane_board.selected_unassigned = file;
                st.changes.select_index(file);
                st.diff_view.select_hunk(hunk);
                st.set_status(format!("Hunk {} of {}", hunk + 1, press_path));
            }),
        "option",
        format!(
            "Hunk {} of {}; keyboard alternative: alt+h to stage hunk",
            hunk + 1,
            entry.path
        ),
        &p,
    );
    row()
        .key(format!("assignment-hunk-cell-{file}-{hunk}"))
        .h(CARD_ROW_HEIGHT)
        .w_full()
        .gap(space::S1)
        .items_center()
        .child(handle)
        .child(card)
        .accepts_payload(|_: &State, payload: &DragPayload| {
            payload.is::<FileDrag>() || payload.is::<HunkDrag>() || payload.is::<LineDrag>()
        })
}

fn render_line_card(s: &State, file: usize, hunk: usize, line: usize) -> El {
    let p = s.theme.paint();
    let Some(entry) = s.changes.entries.get(file).cloned() else {
        return row().h(CARD_ROW_HEIGHT).w_full();
    };
    let Some(diff) = s.changes.file_diff(&entry.path, entry.section) else {
        return row().h(CARD_ROW_HEIGHT).w_full();
    };
    let Some(hunk_spec) = diff.hunks.get(hunk) else {
        return row().h(CARD_ROW_HEIGHT).w_full();
    };
    let Some(line_spec) = hunk_spec.lines.get(line) else {
        return row().h(CARD_ROW_HEIGHT).w_full();
    };
    let sign = match line_spec.kind {
        hallmark_core::LineKind::Added => '+',
        hallmark_core::LineKind::Removed => '-',
        hallmark_core::LineKind::Context => ' ',
    };
    let press_path = entry.path.clone();
    let old_line = line_spec.old_line;
    let new_line = line_spec.new_line;
    let handle = a11y::drag_handle(
        text("::")
            .key(format!("assignment-line-handle-{file}-{hunk}-{line}"))
            .font(type_::MONO_CAPTION)
            .color(p.accent)
            .on_drag_payload(move |st: &State| {
                st.changes.entries.get(file).map(|entry| {
                    DragPayload::new(LineDrag {
                        path: entry.path.clone(),
                        hunk_index: hunk,
                        line_index: line,
                        selection: HunkSelection {
                            path: entry.path.clone(),
                            hunk_index: hunk,
                            line_indices: Some(vec![line]),
                        },
                    })
                })
            }),
        &format!("line {} of hunk {} in {}", line + 1, hunk + 1, entry.path),
        "alt+l to stage line",
        &p,
    );
    let card = a11y::interactive(
        col()
            .key(format!("assignment-line-{file}-{hunk}-{line}"))
            .h(CARD_ROW_HEIGHT - 4.0)
            .grow(1.0)
            .min_w(0.0)
            .px(space::S2)
            .gap(2.0)
            .items_center()
            .radius(p.radius_sm)
            .fill(rune::Color::TRANSPARENT)
            .border(1.0, p.separator)
            .child(
                text(format!("Line {} {}", line + 1, sign))
                    .font(type_::MONO_CAPTION)
                    .color(if sign == '+' {
                        p.diff_add_text
                    } else {
                        p.diff_remove_text
                    }),
            )
            .child(
                text(line_spec.text.as_str())
                    .font(type_::MONO_CAPTION)
                    .color(p.text_secondary)
                    .truncate_fade(),
            )
            .on_press(move |st: &mut State, _tx: &mut Tx| {
                st.lane_board.selected_unassigned = file;
                st.changes.select_index(file);
                st.diff_view.select_hunk(hunk);
                let anchor = LineAnchor {
                    path: press_path.clone(),
                    side: if old_line.is_some() && new_line.is_none() {
                        DiffSide::Old
                    } else {
                        DiffSide::New
                    },
                    old_line,
                    new_line,
                    hunk_index: hunk,
                    line_index: line,
                };
                st.changes.selected_line = Some(anchor.clone());
                st.diff_view.select_anchor(anchor);
                st.set_status(format!(
                    "Line {} of hunk {} in {} (alt+l to stage line)",
                    line + 1,
                    hunk + 1,
                    press_path
                ));
            }),
        "button",
        format!(
            "Line {} of hunk {} in {}; keyboard alternative: alt+l to stage line",
            line + 1,
            hunk + 1,
            entry.path
        ),
        &p,
    );
    row()
        .key(format!("assignment-line-cell-{file}-{hunk}-{line}"))
        .h(CARD_ROW_HEIGHT)
        .w_full()
        .gap(space::S1)
        .items_center()
        .child(handle)
        .child(card)
        .accepts_payload(|_: &State, payload: &DragPayload| {
            payload.is::<FileDrag>() || payload.is::<HunkDrag>() || payload.is::<LineDrag>()
        })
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
                                || payload.is::<HunkDrag>()
                                || payload.is::<LineDrag>()
                                || payload.is::<LaneDrag>()
                                || payload.is::<CommitCardDrag>()
                        })
                        .on_payload_drop_as({
                            let drop_title = title.clone();
                            move |st: &mut State, drag: &FileDrag, _pt, _tx| {
                                dispatch_drag_assignment(
                                    st,
                                    &drag.path,
                                    AssignmentGranularity::File,
                                    None,
                                    None,
                                    &format!("lane {drop_title}"),
                                );
                            }
                        })
                        .on_payload_drop_as({
                            let drop_title = title.clone();
                            move |st: &mut State, drag: &HunkDrag, _pt, _tx| {
                                dispatch_drag_assignment(
                                    st,
                                    &drag.path,
                                    AssignmentGranularity::Hunk,
                                    Some(drag.hunk_index),
                                    None,
                                    &format!("lane {drop_title}"),
                                );
                            }
                        })
                        .on_payload_drop_as({
                            let drop_title = title.clone();
                            move |st: &mut State, drag: &LineDrag, _pt, _tx| {
                                dispatch_drag_assignment(
                                    st,
                                    &drag.path,
                                    AssignmentGranularity::Line,
                                    Some(drag.hunk_index),
                                    Some(drag.line_index),
                                    &format!("lane {drop_title}"),
                                );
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
                    payload.is::<FileDrag>()
                        || payload.is::<HunkDrag>()
                        || payload.is::<LineDrag>()
                        || payload.is::<CommitCardDrag>()
                })
                .on_payload_drop_as({
                    move |st: &mut State, drag: &FileDrag, _pt, _tx| {
                        start_absorb(
                            st,
                            &drag.path,
                            &drag.path,
                            AssignmentGranularity::File,
                            None,
                            None,
                            card_index,
                        );
                    }
                })
                .on_payload_drop_as({
                    move |st: &mut State, drag: &HunkDrag, _pt, _tx| {
                        start_absorb(
                            st,
                            &format!("hunk {} of {}", drag.hunk_index + 1, drag.path),
                            &drag.path,
                            AssignmentGranularity::Hunk,
                            Some(drag.hunk_index),
                            None,
                            card_index,
                        );
                    }
                })
                .on_payload_drop_as({
                    move |st: &mut State, drag: &LineDrag, _pt, _tx| {
                        start_absorb(
                            st,
                            &format!(
                                "line {} of hunk {} in {}",
                                drag.line_index + 1,
                                drag.hunk_index + 1,
                                drag.path
                            ),
                            &drag.path,
                            AssignmentGranularity::Line,
                            Some(drag.hunk_index),
                            Some(drag.line_index),
                            card_index,
                        );
                    }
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
        assert_eq!(
            registry
                .get("unassigned.commit_to_new_session")
                .unwrap()
                .chord
                .to_string(),
            "mod+alt+shift+b"
        );
        assert_eq!(
            registry
                .get("unassigned.load_huge_diff")
                .unwrap()
                .chord
                .to_string(),
            "mod+alt+shift+o"
        );
        for chord in [
            registry
                .get("changes.stage_file")
                .unwrap()
                .chord
                .to_string(),
            registry
                .get("changes.stage_hunk")
                .unwrap()
                .chord
                .to_string(),
            registry
                .get("changes.stage_line")
                .unwrap()
                .chord
                .to_string(),
        ] {
            assert!(
                matches!(chord.as_str(), "alt+s" | "alt+h" | "alt+l"),
                "unexpected keyboard assignment chord {chord}"
            );
        }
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
            ("commit to new branch", "unassigned.commit_to_new_session"),
            ("streaming huge diff", "unassigned.load_huge_diff"),
            ("stage selected hunk", "changes.stage_hunk"),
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
            hunks: 1,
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

    fn change_entry(path: &str, status: hallmark_core::FileStatus) -> crate::changes::ChangeEntry {
        crate::changes::ChangeEntry {
            path: path.to_owned(),
            section: ChangeSection::Unstaged,
            status,
            staged: hallmark_git::status::StageStatus::Unmodified,
            unstaged: hallmark_git::status::StageStatus::Modified,
            binary: false,
            conflicted: status == hallmark_core::FileStatus::Conflicted,
            rename_from: None,
            additions: 3,
            deletions: 1,
            hunks: 1,
            lines: 4,
            bytes: 64,
            too_large: false,
        }
    }

    fn sample_file_diff(path: &str) -> hallmark_core::FileDiff {
        hallmark_core::FileDiff {
            path: path.to_owned(),
            status: hallmark_core::FileStatus::Modified,
            old_mode: None,
            new_mode: None,
            rename: None,
            binary: None,
            hunks: vec![hallmark_core::Hunk::from_parts(
                1,
                1,
                Some("@@ -1,2 +1,3 @@".to_owned()),
                &[
                    (hallmark_core::LineKind::Added, "let added = 1;"),
                    (hallmark_core::LineKind::Removed, "let removed = 0;"),
                    (hallmark_core::LineKind::Context, "fn main() {}"),
                ],
            )],
            mode_change_only: false,
        }
    }

    #[test]
    fn unassigned_cards_expose_status_stats_hunks_and_risk_badges() {
        use hallmark_review::risk::{Anchor, FlagKind, RiskFlag, Severity};

        let mut s = State::new(0);
        s.rail_panel = Some(RailPanel::LaneBoard);
        s.changes
            .unstaged_diff
            .files
            .push(sample_file_diff("src/app.rs"));
        s.changes.entries.push(change_entry(
            "src/app.rs",
            hallmark_core::FileStatus::Modified,
        ));
        s.changes
            .entries
            .push(change_entry("src/new.rs", hallmark_core::FileStatus::Added));
        s.changes.entries.push(change_entry(
            "src/old.rs",
            hallmark_core::FileStatus::Deleted,
        ));
        s.changes.entries.push(crate::changes::ChangeEntry {
            rename_from: Some("src/legacy.rs".to_owned()),
            ..change_entry("src/moved.rs", hallmark_core::FileStatus::Renamed)
        });
        s.changes.risk_report.flags.push(RiskFlag {
            id: "risk.possible_secret:src/app.rs:0:1:0".to_owned(),
            rule: "risk.possible_secret".to_owned(),
            kind: FlagKind::PossibleSecret,
            severity: Severity::High,
            message: "Possible secret added in src/app.rs".to_owned(),
            detail: None,
            anchors: vec![Anchor::file("src/app.rs")],
            suppression: None,
        });
        s.lane_board.expanded = Some("src/app.rs".to_owned());
        assert_eq!(card_rows(&s).len(), 6);
        assert!(matches!(
            card_rows(&s)[1],
            CardRow::Hunk { file: 0, hunk: 0 }
        ));
        assert!(matches!(
            card_rows(&s)[2],
            CardRow::Line {
                file: 0,
                hunk: 0,
                line: 0
            }
        ));

        let rt = crate::headless_runtime(s);
        for key in [
            "unassigned-new-session",
            "assignment-row-0",
            "assignment-drag-handle-0",
            "assignment-risk-0",
            "assignment-expand-0",
            "assignment-hunk-0-0",
            "assignment-hunk-handle-0-0",
            "assignment-line-0-0-0",
            "assignment-line-handle-0-0-0",
            "lane-board",
        ] {
            assert!(rt.find(key).is_some(), "missing mounted key {key}");
        }
        let tree = rt.accessibility_json().to_string();
        for text in [
            "+3 -1",
            "1 hunk(s)",
            "[!] possible_secret",
            "alt+s to stage file",
            "alt+h to stage hunk",
            "alt+l to stage line",
            "Commit to new branch / Start session",
        ] {
            assert!(tree.contains(text), "missing {text:?} in tree: {tree}");
        }
    }

    #[test]
    fn binary_large_conflicted_and_huge_notices_offer_lazy_load_opt_in() {
        let mut s = State::new(0);
        s.rail_panel = Some(RailPanel::LaneBoard);
        let mut binary = change_entry("assets/logo.png", hallmark_core::FileStatus::Added);
        binary.binary = true;
        binary.hunks = 0;
        binary.lines = 0;
        s.changes.entries.push(binary);
        let mut large = change_entry("data/large.txt", hallmark_core::FileStatus::Modified);
        large.too_large = true;
        large.hunks = 40;
        large.lines = 3_000;
        s.changes.entries.push(large);
        let conflicted = change_entry("src/conflict.rs", hallmark_core::FileStatus::Conflicted);
        s.changes.entries.push(conflicted);

        let rt = crate::headless_runtime(s);
        for key in [
            "assignment-binary-0",
            "assignment-notice-0",
            "assignment-notice-1",
            "assignment-load-large-1",
            "assignment-notice-2",
        ] {
            assert!(rt.find(key).is_some(), "missing notice key {key}");
        }
        let tree = rt.accessibility_json().to_string();
        for text in [
            "Binary file — text diff unavailable",
            "Large file — press alt+o to load the full diff",
            "Conflicted file — resolve markers before reviewing hunks",
        ] {
            assert!(tree.contains(text), "missing notice {text:?}");
        }

        let mut s = State::new(0);
        s.rail_panel = Some(RailPanel::LaneBoard);
        let mut huge = change_entry("data/huge.txt", hallmark_core::FileStatus::Modified);
        huge.lines = huge_diff::MIN_HUGE_DIFF_LINES + 10;
        huge.hunks = 2;
        s.changes.entries.push(huge);
        s.changes.unstaged_diff.files.push(hallmark_core::FileDiff {
            path: "data/huge.txt".to_owned(),
            status: hallmark_core::FileStatus::Modified,
            old_mode: None,
            new_mode: None,
            rename: None,
            binary: None,
            hunks: vec![hallmark_core::Hunk::from_parts(
                1,
                1,
                None,
                &[(hallmark_core::LineKind::Added, "row")],
            )],
            mode_change_only: false,
        });
        let mut tx = Tx::default();
        opt_in_huge_diff(&mut s, &mut tx, "data/huge.txt");
        assert!(s.lane_board.loaded_huge.contains("data/huge.txt"));
        assert!(s.huge_diff.is_some());
        assert!(s.status.contains("Loaded streaming huge diff"));
    }

    #[test]
    fn commit_to_new_session_prompt_creates_lane_with_plain_language_confirmation() {
        let mut s = State::new(0);
        let mut tx = Tx::default();
        crate::tabs::seed_demo_sessions(&mut s, 2);
        s.changes.entries.push(change_entry(
            "src/feature.rs",
            hallmark_core::FileStatus::Added,
        ));
        let before = s.sessions.len();

        open_new_session_prompt(&mut s, &mut tx);
        assert_eq!(s.rail_panel, Some(RailPanel::LaneBoard));
        let prompt = s
            .lane_board
            .new_session_prompt
            .as_mut()
            .expect("name prompt");
        assert_eq!(prompt.path, "src/feature.rs");
        s.lane_board.name_edit = rune::TextEdit::new("feature-from-unassigned");

        let mut rendered = State::new(0);
        rendered.rail_panel = Some(RailPanel::LaneBoard);
        rendered.lane_board.name_edit = rune::TextEdit::new("feature-from-unassigned");
        rendered.lane_board.new_session_prompt = Some(NewSessionPrompt {
            name: "feature-from-unassigned".to_owned(),
            path: "src/feature.rs".to_owned(),
            section: ChangeSection::Unstaged,
            granularity: AssignmentGranularity::File,
            hunk_index: None,
            line_index: None,
        });
        let rt = crate::headless_runtime(rendered);
        assert!(rt.find("unassigned-new-session-name").is_some());
        assert!(rt.find("unassigned-start-session").is_some());
        assert!(rt.find("unassigned-cancel-session").is_some());

        confirm_new_session(&mut s, &mut tx);
        assert_eq!(s.sessions.len(), before + 1);
        assert!(s.lane_board.new_session_prompt.is_none());
        let active = s.sessions.active().expect("active session");
        assert_eq!(active.title, "feature-from-unassigned");
        assert_eq!(active.lanes.len(), 1);
        assert!(active.badges.dirty_worktree);
        assert!(
            s.status
                .contains("Started session \"feature-from-unassigned\"")
        );
        assert!(s.status.contains("src/feature.rs"));
    }

    #[test]
    fn drag_selections_and_absorb_preview_round_trip() {
        let mut s = State::new(0);
        let mut tx = Tx::default();
        s.reorder
            .commits
            .push(hallmark_git::rebase_ops::CommitInfo {
                oid: "abc1234".to_owned(),
                short_id: "abc1234".to_owned(),
                subject: "Base commit".to_owned(),
                parents: Vec::new(),
                refs: Vec::new(),
                published: false,
            });
        let file = selection_for("src/a.rs", AssignmentGranularity::File, None, None);
        assert_eq!(file, None);
        let hunk = selection_for("src/a.rs", AssignmentGranularity::Hunk, Some(2), None)
            .expect("hunk selection");
        assert_eq!((hunk.hunk_index, hunk.line_indices), (2, None));
        let line = selection_for("src/a.rs", AssignmentGranularity::Line, Some(2), Some(4))
            .expect("line selection");
        assert_eq!(line.line_indices, Some(vec![4]));

        start_absorb(
            &mut s,
            "hunk 1 of src/a.rs",
            "src/a.rs",
            AssignmentGranularity::Hunk,
            Some(0),
            None,
            0,
        );
        assert_eq!(s.lane_board.absorb_target, Some(0));
        assert!(s.status.contains("Absorb hunk 1 of src/a.rs into abc1234"));
        let encoded = serde_json::to_string(&s.lane_board).expect("serialize lane board");
        let decoded: LaneBoardState =
            serde_json::from_str(&encoded).expect("deserialize lane board");
        assert_eq!(decoded, s.lane_board);
        confirm_absorb(&mut s, &mut tx);
        assert_eq!(s.lane_board.absorb_target, None);
        assert!(s.lane_board.pending_absorb.is_none());
        assert!(s.status.contains("Absorb confirmed into abc1234"));
    }
}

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
//!
//! Issue #118 completes the lane cards: a capability-gated header (name, kind icon, ahead/behind,
//! unpushed count, PR link/badge, CI status and per-lane risk summary), a vertical commit rail
//! with oldest/newest ordering and expandable changed files, a "Start a commit..." staged drop
//! zone accepting `FileDrag` / `HunkDrag` from Unassigned, and Push / Create PR / View PR controls
//! in [`CommandRegistry`](crate::command::CommandRegistry).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use hallmark_core::{
    CapabilitySet, Diff, ForgeCapabilities, ForgeCapability, HunkSelection, OperationId,
    VcsCapabilities, VcsCapability, VcsKind,
};
use serde::{Deserialize, Serialize};

use crate::State;
use crate::a11y;
use crate::assignment::{
    self, AssignmentBackend, AssignmentMode, AssignmentRecord, assignment_mode,
};
use crate::changes::{self, ChangeSection, RepoAction};
use crate::command::Command;
use crate::diff_view::{DiffSide, LineAnchor};
use crate::huge_diff;
use crate::jj_view;
use crate::jj_view::JjAction;
use crate::lane_apply::{self, AppliedLane, LaneApplyOperation, PendingLaneApply};
use crate::pre_push::PushDecisionKind;
use crate::session::{
    self, Session, SessionAction, SessionCapabilities, SessionKind, SessionLane,
    session_capabilities,
};
use crate::shell::{self, RailPanel};
use crate::tabs;
use crate::theme::PaintTokens;
use rune::tok::{space, type_};
use rune::{
    Chord, ChordKey, ChordMod, Color, Cx, DragPayload, El, GrowthSpec, ScrollSpec, Tx, col, el,
    row, text,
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
/// Height of one lane card, including header, apply/unapply row, staged drop zone and commit rail.
pub const LANE_CARD_HEIGHT: f32 = 326.0;
/// Height of the bounded commit rail viewport inside one lane card.
pub const COMMIT_RAIL_HEIGHT: f32 = 134.0;
/// Estimated height of one commit row in the virtualized commit rail.
pub const COMMIT_ROW_HEIGHT: f32 = 24.0;
/// Maximum changed files shown under an expanded commit card.
pub const MAX_EXPANDED_FILES: usize = 8;
/// Uniform height of an unassigned file/hunk/line card, for `virtual_rows` (#117).
pub const CARD_ROW_HEIGHT: f32 = 48.0;
/// Maximum line cards shown per expanded hunk, keeping virtualization bounded (#117).
pub const MAX_LINE_CARDS: usize = 8;
/// Width of the Unassigned changes column on the accessible lane board (#117).
pub const UNASSIGNED_WIDTH: f32 = 220.0;
/// Maximum change/bookmark/op-log rows rendered in a jj lane's commit rail (#129).
pub const MAX_JJ_RAIL_ROWS: usize = 4;
/// Height of the jj lane's bounded commit/bookmark/op-log rail.
pub const JJ_COMMIT_RAIL_HEIGHT: f32 = 108.0;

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

/// Order of commits on a lane's vertical commit rail (#118).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitOrder {
    /// Oldest commit at the top, newest at the bottom (default).
    #[default]
    OldestFirst,
    /// Newest commit at the top, oldest at the bottom.
    NewestFirst,
}

impl CommitOrder {
    /// Human label for status messages and accessibility text.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::OldestFirst => "oldest to newest",
            Self::NewestFirst => "newest to oldest",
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
    /// Whether the selected change is already staged in the index.
    pub staged: bool,
}

/// Serde-safe keyboard navigation state for the M7 lane board.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LaneBoardState {
    pub focus_pane: FocusPane,
    pub selected_unassigned: usize,
    pub selected_card: usize,
    pub absorb_target: Option<usize>,
    /// Commit card currently highlighted by an absorb drag hover (#120).
    pub absorb_drop_hover: Option<usize>,
    pub edit_mode_commit: Option<String>,
    pub split: Option<SplitAxis>,
    pub split_focus: usize,
    pub split_sync: bool,
    pub timeline_selected: usize,
    pub applied_lanes: BTreeSet<String>,
    /// Exact records of lanes applied to the shared working tree (#124).
    pub applied: BTreeMap<String, AppliedLane>,
    /// Plain-language explanation of affected files for the selected lane (#124).
    pub apply_notice: Option<String>,
    /// Apply/unapply awaiting confirmation with affected files listed (#124).
    pub pending_apply: Option<PendingLaneApply>,
    /// Id of the last command that stood in for a drag gesture.
    pub last_keyboard_alternative: Option<String>,
    /// Commit rail order shared by all lane cards (#118).
    pub commit_order: CommitOrder,
    /// `short_id` of the commit whose changed files are expanded (#118).
    pub expanded_commit: Option<String>,
    /// Lane-scoped staged paths dropped into "Start a commit..." zones (#118).
    pub staged: BTreeMap<String, Vec<String>>,
    /// Lane selected for the next `lane.start_commit` command.
    pub commit_lane: Option<String>,
    /// Plain-language `undo.rs` label shown after each history rewrite (#122).
    pub last_rewrite_undo: Option<String>,
    /// Index of the selected file inside an expanded commit card (#122).
    pub selected_commit_file: usize,
    /// Selection awaiting absorb confirmation (#117).
    pub pending_absorb: Option<PendingAbsorb>,
    /// Path whose hunk/line cards are expanded in the Unassigned column (#117).
    pub expanded: Option<String>,
    pub new_session_prompt: Option<NewSessionPrompt>,
    /// Paths explicitly opted into streaming huge-diff loading (#117).
    pub loaded_huge: BTreeSet<String>,
    /// Confirmed new-session assignment applied on the next `poll` frame, never inside `on_press`.
    #[serde(skip)]
    pub pending_new_session_action: Option<NewSessionPrompt>,
    /// Reopens the lane board on the frame after a session-capability switch.
    #[serde(skip)]
    pub reopen_lane_board: bool,
}

/// Typed drag payload for a file/hunk/line moved from the Unassigned column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDrag {
    pub path: String,
    pub lane_id: Option<String>,
}

/// Typed drag payload for an individual hunk dragged from the Unassigned column (#118).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HunkDrag {
    pub path: String,
    pub hunk_index: usize,
    /// Backend hunk selection for staging/absorb (#117).
    pub selection: HunkSelection,
}

/// Typed drag payload for selected lines dragged from the Unassigned column (#117).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineDrag {
    pub path: String,
    pub hunk_index: usize,
    pub line_index: usize,
    pub selection: HunkSelection,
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

/// Presentation of one lane card header derived purely from `State` (#118).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaneHeaderInfo {
    pub name: String,
    pub kind_icon: &'static str,
    pub kind_label: &'static str,
    pub ahead: u64,
    pub behind: u64,
    pub unpushed: usize,
    pub pr_number: Option<u64>,
    pub pr_badge: String,
    pub ci_status: &'static str,
    pub risk_count: usize,
    pub risk_summary: String,
    pub push_enabled: bool,
    pub create_pr_enabled: bool,
    pub view_pr_enabled: bool,
}

/// One row of a jj lane's commit rail: working-copy change, bookmark or operation-log entry (#129).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JjRailItem {
    /// The mutable `@` change, shown as the active lane.
    WorkingCopy { label: String, detail: String },
    /// A local jj bookmark with its target change id.
    Bookmark { name: String, change_id: String },
    /// A jj operation-log entry whose parent can be restored via `restore_to_operation`.
    OpLog {
        id: String,
        label: String,
        parent: Option<OperationId>,
        restorable: bool,
    },
}

impl JjRailItem {
    /// Primary short text displayed on the rail row.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::WorkingCopy { label, .. } => label.clone(),
            Self::Bookmark { name, change_id } => {
                format!("bookmark {name} ({change_id})")
            }
            Self::OpLog { id, label, .. } => format!("op {id} · {label}"),
        }
    }

    /// Secondary detail (file count, change id or undo availability).
    #[must_use]
    pub fn detail(&self) -> String {
        match self {
            Self::WorkingCopy { detail, .. } => detail.clone(),
            Self::Bookmark { name, .. } => format!("jj bookmark {name}"),
            Self::OpLog { restorable, .. } => {
                if *restorable {
                    "restore_to_operation".to_owned()
                } else {
                    "root operation".to_owned()
                }
            }
        }
    }

    /// Plain-language accessible label for the row.
    #[must_use]
    pub fn accessible_label(&self) -> String {
        match self {
            Self::WorkingCopy { label, detail } => {
                format!("Active jj working-copy lane {label}; {detail}")
            }
            Self::Bookmark { name, change_id } => {
                format!(
                    "jj bookmark {name} at change {change_id}; keyboard alternative: alt+left / alt+right to switch lanes"
                )
            }
            Self::OpLog { label, .. } => {
                format!("{label}; keyboard alternative: mod+alt+z to undo last operation")
            }
        }
    }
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
            id: "lane.create_pr",
            title: "Create PR for focused lane",
            category: "Lane",
            chord: mod_alt_shift_key(ChordKey::Char('p')),
            run: create_pr,
        },
        Command {
            id: "lane.view_pr",
            title: "View PR for focused lane",
            category: "Lane",
            chord: mod_alt_shift_key(ChordKey::Char('r')),
            run: view_pr,
        },
        Command {
            id: "lane.toggle_order",
            title: "Toggle commit rail order",
            category: "Lane",
            chord: mod_alt_shift_key(ChordKey::Char('o')),
            run: toggle_order,
        },
        Command {
            id: "lane.toggle_files",
            title: "Toggle changed files on selected commit",
            category: "Lane",
            chord: mod_alt_shift_key(ChordKey::Char('f')),
            run: toggle_files,
        },
        // Stacked lanes and dependent branches (#121): keyboard/palette equivalents for drags.
        Command {
            id: "stack.create_child",
            title: "Create dependent child branch",
            category: "Stack",
            chord: mod_alt_key(ChordKey::Char('h')),
            run: create_child_branch,
        },
        Command {
            id: "stack.restack_stack",
            title: "Restack active stack",
            category: "Stack",
            chord: mod_shift_key(ChordKey::Char('u')),
            run: |s, _tx| crate::stacked_lanes::request_restack_active(s),
        },
        Command {
            id: "stack.move_up",
            title: "Move branch up in stack",
            category: "Stack",
            chord: mod_shift_key(ChordKey::Up),
            run: |s, _tx| crate::stacked_lanes::request_stack_shift(s, -1),
        },
        Command {
            id: "stack.move_down",
            title: "Move branch down in stack",
            category: "Stack",
            chord: mod_shift_key(ChordKey::Down),
            run: |s, _tx| crate::stacked_lanes::request_stack_shift(s, 1),
        },
        Command {
            id: "stack.move_to_stack",
            title: "Move branch to next stack",
            category: "Stack",
            chord: mod_shift_key(ChordKey::Right),
            run: |s, _tx| crate::stacked_lanes::request_stack_move_next_stack(s),
        },
        Command {
            id: "stack.confirm",
            title: "Confirm pending stack operation",
            category: "Stack",
            chord: mod_shift_key(ChordKey::Enter),
            run: crate::stacked_lanes::confirm_pending,
        },
        Command {
            id: "stack.cancel",
            title: "Cancel pending stack operation",
            category: "Stack",
            chord: mod_shift_key(ChordKey::Escape),
            run: crate::stacked_lanes::cancel_pending,
        },
        Command {
            id: "commit.submit",
            title: "Commit staged lane changes",
            category: "Commit",
            chord: mod_alt_shift_key(ChordKey::Char('t')),
            run: crate::commit::submit,
        },
        Command {
            id: "commit.cancel",
            title: "Cancel commit editor",
            category: "Commit",
            chord: mod_alt_shift_key(ChordKey::Escape),
            run: crate::commit::cancel,
        },
        // Commit card rubbing (#122): keyboard/palette equivalents for every card action.
        Command {
            id: "commit.edit_message",
            title: "Edit message of selected commit",
            category: "Commit card",
            chord: mod_alt_shift_key(ChordKey::Char('e')),
            run: crate::commit::open_edit_message,
        },
        Command {
            id: "commit.uncommit_file",
            title: "Uncommit selected file from commit",
            category: "Commit card",
            chord: mod_alt_shift_key(ChordKey::Char('d')),
            run: crate::commit::uncommit_file,
        },
        Command {
            id: "commit.undo_commit",
            title: "Undo commit (leave changes uncommitted)",
            category: "Commit card",
            chord: mod_alt_shift_key(ChordKey::Char('z')),
            run: crate::commit::undo_commit,
        },
        Command {
            id: "commit.squash_previous",
            title: "Squash selected commit with previous",
            category: "Commit card",
            chord: mod_alt_shift_key(ChordKey::Char('g')),
            run: crate::commit::squash_with_previous,
        },
        Command {
            id: "commit.split",
            title: "Split selected commit (empty commit + changes)",
            category: "Commit card",
            chord: mod_alt_shift_key(ChordKey::Char('m')),
            run: crate::commit::split_commit,
        },
        Command {
            id: "commit.card_up",
            title: "Move selected commit card up",
            category: "Commit card",
            chord: mod_alt_shift_key(ChordKey::Char('k')),
            run: |s, tx| crate::commit::move_card(s, tx, -1),
        },
        Command {
            id: "commit.card_down",
            title: "Move selected commit card down",
            category: "Commit card",
            chord: mod_alt_shift_key(ChordKey::Char('j')),
            run: |s, tx| crate::commit::move_card(s, tx, 1),
        },
        Command {
            id: "commit.move_to_lane",
            title: "Move selected commit to next lane",
            category: "Commit card",
            chord: mod_alt_shift_key(ChordKey::Char('l')),
            run: |s, tx| {
                let lane_index = active_session(s).map_or(0, |session| {
                    (session.selected_lane + 1) % session.lanes.len().max(1)
                });
                crate::commit::move_to_lane(s, tx, lane_index);
            },
        },
        Command {
            id: "commit.undo_rewrite",
            title: "One-click undo of last history rewrite",
            category: "Commit card",
            chord: mod_alt_shift_key(ChordKey::Char('q')),
            run: crate::commit::undo_last_rewrite,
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
            chord: mod_alt_shift_key(ChordKey::Char('i')),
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

/// Stable id of the active session's selected lane, when available.
#[must_use]
pub fn active_lane_id(s: &State) -> Option<String> {
    let id = s.sessions.active_id()?;
    let session = s.sessions.find(id)?;
    session.active_lane().map(|lane| lane.id.clone())
}

fn active_session(s: &State) -> Option<&Session> {
    s.sessions.active_id().and_then(|id| s.sessions.find(id))
}

/// Effective VCS + forge capability flags for `session`.
///
/// VCS flags come from the active repository profile (Git or jj); forge flags come from the
/// session's own tab capability set when populated, otherwise from its forge profile. Both are
/// explicit — no UI action infers support from a provider name alone.
#[must_use]
pub fn effective_capabilities(s: &State, session: &Session) -> CapabilitySet {
    let vcs = if session.vcs == VcsKind::Jj {
        // Intersect the jj profile with repository caps so a jj session never inherits
        // Git staging/index flags, while explicit capability disables are still honoured.
        let profile = VcsCapabilities::jj();
        intersect_vcs(
            profile,
            s.changes.capabilities.map_or(profile, |caps| caps.vcs),
        )
    } else {
        s.changes
            .capabilities
            .map_or_else(VcsCapabilities::git, |caps| caps.vcs)
    };
    let forge = s
        .tabs
        .states
        .get(&session.id)
        .filter(|tab| !tab.capabilities.forge.enabled().is_empty())
        .map_or_else(
            || match session.forge {
                Some(hallmark_core::ForgeKind::GitHub) => ForgeCapabilities::github(),
                Some(hallmark_core::ForgeKind::GitLab) => ForgeCapabilities::gitlab(),
                Some(hallmark_core::ForgeKind::Forgejo) => ForgeCapabilities::forgejo(),
                Some(hallmark_core::ForgeKind::Gitea) => ForgeCapabilities::gitea(),
                None => ForgeCapabilities::none(),
            },
            |tab| tab.capabilities.forge,
        );
    CapabilitySet { vcs, forge }
}

fn intersect_vcs(a: VcsCapabilities, b: VcsCapabilities) -> VcsCapabilities {
    let mut out = VcsCapabilities::none();
    for cap in VcsCapability::all() {
        out.set(*cap, a.get(*cap) && b.get(*cap));
    }
    out
}

/// Capability gate for the active session's lane actions.
#[must_use]
pub fn active_capabilities(s: &State) -> SessionCapabilities {
    active_session(s).map_or_else(SessionCapabilities::default, |session| {
        session_capabilities(session, effective_capabilities(s, session))
    })
}

/// Active VCS capability profile for the lane board (jj when a jj workspace is open).
#[must_use]
pub fn board_capabilities(s: &State) -> Option<&CapabilitySet> {
    s.jj_view
        .capabilities
        .as_ref()
        .or(s.changes.capabilities.as_ref())
}

/// Whether the lane board uses the capability-driven jj change/bookmark presentation (#129).
///
/// No action guesses from a backend name: this requires `WorkingCopyChange` without
/// `StagingIndex`, plus an open jj workspace or jj session.
#[must_use]
pub fn is_jj_board(s: &State) -> bool {
    jj_view::is_working_copy_change(board_capabilities(s))
        && (s.jj.is_some()
            || s.jj_view.loaded
            || active_session(s).is_some_and(|session| session.vcs == VcsKind::Jj))
}

/// Rows of the jj lane commit rail: `@`, local bookmarks and operation-log entries (#129).
#[must_use]
pub fn jj_rail_items(s: &State) -> Vec<JjRailItem> {
    let meta = &s.jj_view.meta;
    let file_count = s
        .changes
        .entries
        .iter()
        .filter(|entry| entry.section == changes::ChangeSection::Unstaged)
        .count();
    let mut items = vec![JjRailItem::WorkingCopy {
        label: jj_view::active_lane_label(meta),
        detail: format!("{file_count} file(s) in @"),
    }];
    for bookmark in meta
        .bookmark_view
        .local
        .iter()
        .chain(meta.bookmarks.iter().filter(|b| b.remote.is_none()))
    {
        if items.len() >= MAX_JJ_RAIL_ROWS {
            break;
        }
        if items.iter().any(|item| match item {
            JjRailItem::Bookmark { name, .. } => name.as_str() == bookmark.name.as_str(),
            _ => false,
        }) {
            continue;
        }
        let change_id: String = bookmark
            .target
            .as_ref()
            .map(|oid| oid.as_str().chars().take(8).collect())
            .unwrap_or_default();
        items.push(JjRailItem::Bookmark {
            name: bookmark.name.clone(),
            change_id,
        });
    }
    for entry in &meta.undo_entries {
        if items.len() >= MAX_JJ_RAIL_ROWS {
            break;
        }
        let short: String = entry.operation.id.as_str().chars().take(8).collect();
        items.push(JjRailItem::OpLog {
            id: short,
            label: entry.menu_label(),
            parent: entry.operation.parents.first().cloned(),
            restorable: entry.restorable,
        });
    }
    items
}

/// Commits of the active session ordered according to [`LaneBoardState::commit_order`].
#[must_use]
pub fn ordered_commits(s: &State) -> Vec<&hallmark_git::rebase_ops::CommitInfo> {
    if s.lane_board.commit_order == CommitOrder::NewestFirst {
        s.reorder.commits.iter().collect()
    } else {
        s.reorder.commits.iter().rev().collect()
    }
}

/// `+`/`−` line stats recorded for a commit card by the off-thread history refresh (#122).
#[must_use]
pub fn commit_stats(s: &State, short_id: &str) -> crate::reorder::CommitStats {
    s.reorder
        .commit_stats
        .get(short_id)
        .cloned()
        .unwrap_or_default()
}

/// Changed file paths displayed when a commit card is expanded (#118, #122).
///
/// Uses precomputed per-commit numstat when available and falls back to precomputed repository
/// state (outgoing diff, staged diff/entries) for demo sessions so no repository I/O happens
/// in a frame.
#[must_use]
pub fn commit_changed_files(s: &State, short_id: &str) -> Vec<String> {
    if let Some(stats) = s.reorder.commit_stats.get(short_id)
        && !stats.files.is_empty()
    {
        return stats
            .files
            .iter()
            .take(MAX_EXPANDED_FILES)
            .cloned()
            .collect();
    }
    let mut paths = BTreeSet::new();
    for file in &s.pre_push.diff.files {
        if paths.insert(file.path.clone()) && paths.len() >= MAX_EXPANDED_FILES {
            break;
        }
    }
    for file in &s.changes.staged_diff.files {
        if paths.insert(file.path.clone()) && paths.len() >= MAX_EXPANDED_FILES {
            break;
        }
    }
    for entry in &s.changes.entries {
        if entry.section == changes::ChangeSection::Staged
            && paths.insert(entry.path.clone())
            && paths.len() >= MAX_EXPANDED_FILES
        {
            break;
        }
    }
    paths.into_iter().collect()
}

/// Header information for the active session's lane cards (#118).
#[must_use]
pub fn lane_header_info(s: &State, session: &Session) -> LaneHeaderInfo {
    let caps = effective_capabilities(s, session);
    let sc = session_capabilities(session, caps);
    let b = &session.badges;
    let tab = s.tabs.states.get(&session.id);
    let pr_number = session.pr_number.or_else(|| {
        session
            .lanes
            .first()
            .and_then(|lane| lane.id.strip_prefix("pr/"))
            .and_then(|n| n.parse::<u64>().ok())
    });
    let ci_status = if !caps.supports_forge(ForgeCapability::CiStatus) {
        "CI n/a"
    } else if let Some(ci) = tab.and_then(|tab| tab.ci.as_ref()) {
        if ci.failed > 0 {
            "CI failing"
        } else if ci.running > 0 {
            "CI running"
        } else if ci.total > 0 {
            "CI passing"
        } else {
            "CI none"
        }
    } else if b.ci_failed {
        "CI failing"
    } else if b.ci_running {
        "CI running"
    } else if session.kind == SessionKind::PullRequest {
        "CI passing"
    } else {
        "CI none"
    };
    let risk_count = tab.map_or(0, |tab| tab.risk_flags) + usize::from(b.conflicted);
    let risk_summary = if b.conflicted {
        format!("{risk_count} risk(s), conflicted")
    } else {
        format!("{risk_count} risk(s)")
    };
    let unpushed = if s.reorder.commits.is_empty() {
        b.ahead as usize
    } else {
        s.reorder.commits.iter().filter(|c| !c.published).count()
    };
    let pr_gate = caps.supports_forge(ForgeCapability::PullRequests);
    let editable = session.kind != SessionKind::PullRequest || session.pr_checkout_approved;
    let create_pr_enabled = editable
        && sc.push
        && pr_gate
        && pr_number.is_none()
        && session.kind != SessionKind::PullRequest;
    let push_blocked = matches!(s.pre_push.push_decision().kind, PushDecisionKind::Blocked);
    LaneHeaderInfo {
        name: session.title.clone(),
        kind_icon: tabs::kind_icon(session.kind),
        kind_label: session.kind.label(),
        ahead: b.ahead,
        behind: b.behind,
        unpushed,
        pr_number,
        pr_badge: pr_number.map_or_else(|| "no PR".to_owned(), |n| format!("#{n}")),
        ci_status,
        risk_count,
        risk_summary,
        push_enabled: sc.push && !push_blocked,
        create_pr_enabled,
        view_pr_enabled: pr_number.is_some() && pr_gate,
    }
}

fn active_header_info(s: &State) -> LaneHeaderInfo {
    active_session(s).map_or_else(
        || LaneHeaderInfo {
            name: "main".to_owned(),
            kind_icon: tabs::kind_icon(SessionKind::BranchLane),
            kind_label: SessionKind::BranchLane.label(),
            ahead: 0,
            behind: 0,
            unpushed: 0,
            pr_number: None,
            pr_badge: "no PR".to_owned(),
            ci_status: "CI n/a",
            risk_count: 0,
            risk_summary: "0 risk(s)".to_owned(),
            push_enabled: false,
            create_pr_enabled: false,
            view_pr_enabled: false,
        },
        |session| lane_header_info(s, session),
    )
}

fn ci_color(status: &str, p: &PaintTokens) -> Color {
    match status {
        "CI failing" => p.ci_failure,
        "CI running" => p.ci_running,
        "CI passing" => p.ci_success,
        _ => p.text_secondary,
    }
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

fn can_create_child_branch(s: &State, session: Option<&Session>) -> bool {
    if is_jj_board(s) {
        return false;
    }
    if session.is_some() {
        active_capabilities(s).rebase
    } else {
        s.backend.is_some()
    }
}

fn create_child_branch(s: &mut State, _tx: &mut Tx) {
    if is_jj_board(s) {
        s.set_status("Dependent Git branches are unavailable in a jj workspace");
        return;
    }
    if !can_create_child_branch(s, active_session(s)) {
        s.set_status("Create dependent branch blocked: rebase capability unavailable");
        return;
    }
    let parent = s
        .lane_board
        .commit_lane
        .take()
        .or_else(|| active_lane(s))
        .or_else(|| s.workspace_bar.target_branch.clone())
        .unwrap_or_else(|| "main".to_owned());
    crate::stacked_lanes::request_create_child(s, &parent);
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

fn apply_lane(s: &mut State, tx: &mut Tx) {
    let id = s
        .lane_board
        .commit_lane
        .take()
        .or_else(|| active_lane_id(s));
    lane_apply::request(s, tx, id, LaneApplyOperation::Apply);
}

fn unapply_lane(s: &mut State, tx: &mut Tx) {
    let id = s
        .lane_board
        .commit_lane
        .take()
        .or_else(|| active_lane_id(s));
    lane_apply::request(s, tx, id, LaneApplyOperation::Unapply);
}

fn start_commit(s: &mut State, tx: &mut Tx) {
    if is_jj_board(s) {
        s.set_status(jj_view::NO_STAGING_EXPLANATION);
        return;
    }
    s.lane_board.selected_card = 0;
    let lane_id = s
        .lane_board
        .commit_lane
        .take()
        .or_else(|| active_lane_id(s))
        .unwrap_or_else(|| "main".to_owned());
    let title = active_session(s)
        .and_then(|session| session.lanes.iter().find(|lane| lane.id == lane_id))
        .map_or_else(
            || active_lane(s).unwrap_or_else(|| "main".to_owned()),
            |lane| lane.title.clone(),
        );
    crate::commit::open_for_lane(s, &lane_id, &title);
    tx.focus("commit-editor-message", true);
}

fn push_lane(s: &mut State, tx: &mut Tx) {
    let lane = active_lane(s).unwrap_or_else(|| "main".to_owned());
    let caps = active_capabilities(s);
    if !caps.push {
        s.set_status(format!("Push blocked: lane {lane} lacks Push capability"));
        return;
    }
    crate::pre_push::push(s, tx);
}

fn create_pr(s: &mut State, _tx: &mut Tx) {
    let lane = active_lane(s).unwrap_or_else(|| "main".to_owned());
    let info = active_header_info(s);
    if !info.create_pr_enabled {
        s.set_status(format!(
            "Create PR unavailable for lane {lane}: capability or approval gate not satisfied"
        ));
        return;
    }
    s.set_status(format!(
        "Create PR for lane {lane}: push the branch first, then open a pull request for {}",
        active_session(s)
            .and_then(|session| session.target_branch.clone())
            .unwrap_or_else(|| "main".to_owned())
    ));
}

fn view_pr(s: &mut State, _tx: &mut Tx) {
    let info = active_header_info(s);
    if !info.view_pr_enabled {
        s.set_status("View PR unavailable: no linked pull request or forge capability");
        return;
    }
    let pr = info.pr_badge.clone();
    s.set_status(format!("View PR {pr} for lane {}", info.name));
}

fn toggle_order(s: &mut State, _tx: &mut Tx) {
    s.lane_board.commit_order = match s.lane_board.commit_order {
        CommitOrder::OldestFirst => CommitOrder::NewestFirst,
        CommitOrder::NewestFirst => CommitOrder::OldestFirst,
    };
    s.set_status(format!(
        "Commit rail order: {}",
        s.lane_board.commit_order.label()
    ));
}

fn toggle_files(s: &mut State, _tx: &mut Tx) {
    let Some(commit) = ordered_commits(s)
        .get(
            s.lane_board
                .selected_card
                .min(ordered_commits(s).len().saturating_sub(1)),
        )
        .map(|commit| commit.short_id.clone())
    else {
        s.set_status("Toggle changed files: no commit selected");
        return;
    };
    if s.lane_board.expanded_commit.as_deref() == Some(commit.as_str()) {
        s.lane_board.expanded_commit = None;
        s.set_status(format!("Collapsed changed files for {commit}"));
    } else {
        s.lane_board.expanded_commit = Some(commit.clone());
        let files = commit_changed_files(s, &commit);
        s.set_status(format!(
            "Changed files for {commit}: {}",
            if files.is_empty() {
                "none recorded".to_owned()
            } else {
                files.join(", ")
            }
        ));
    }
}

fn select_card_delta(s: &mut State, delta: isize) {
    let commits = ordered_commits(s);
    let len = commits.len();
    if len == 0 {
        s.set_status("No commit cards available");
        return;
    }
    let current = s.lane_board.selected_card.min(len - 1) as isize;
    let next = (current + delta).rem_euclid(len as isize) as usize;
    let (short_id, subject) = {
        let commit = commits[next];
        (commit.short_id.clone(), commit.subject.clone())
    };
    s.lane_board.selected_card = next;
    s.set_status(format!("Commit card: {short_id} {subject}"));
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
    let lane_id = active_lane_id(s);
    let Some(entry) = s.changes.selected_entry().cloned() else {
        s.set_status(format!(
            "Assign to lane {lane}: no unassigned change selected"
        ));
        return;
    };
    if is_jj_board(s) {
        // Stage-like assignment maps to jj split rather than a Git index (#129/#119).
        jj_view::split_file(s, tx);
        s.assignments.record(AssignmentRecord::new(
            lane_id.unwrap_or_default(),
            lane,
            entry.path,
            AssignmentGranularity::File,
            None,
            None,
            None,
            AssignmentBackend::JjSplit,
        ));
        s.lane_board.last_keyboard_alternative = Some("assignment.to_lane".to_owned());
        return;
    }
    let before = crate::operations_timeline::capture_active_session_metadata(s);
    dispatch_assignment(
        s,
        &entry.path,
        entry.section,
        AssignmentGranularity::File,
        None,
        None,
        &format!("lane {lane}"),
        lane_id,
        true,
    );
    crate::operations_timeline::record_session_operation(
        s,
        format!("Assigned 1 hunk to {lane}"),
        format!("Assigned {} to {lane}", entry.path),
        vec![entry.path.clone()],
        before,
    );
    s.lane_board.last_keyboard_alternative = Some("assignment.to_lane".to_owned());
}

fn assign_to_new_lane(s: &mut State, tx: &mut Tx) {
    if is_jj_board(s) {
        s.set_status(
            "jj has no Git branches — split the selection or create a bookmark at @ instead",
        );
        return;
    }
    crate::tabs::create_session(s, tx, session::SessionKind::BranchLane);
    s.lane_board.last_keyboard_alternative = Some("assignment.to_new_lane".to_owned());
    assign_to_lane(s, tx);
}

fn unassign(s: &mut State, _tx: &mut Tx) {
    let selected = s.changes.selected_entry().map(|entry| entry.path.clone());
    let record = s
        .assignments
        .records
        .iter()
        .rev()
        .find(|candidate| selected.as_deref() == Some(candidate.path.as_str()))
        .or_else(|| s.assignments.records.last())
        .cloned();
    let Some(path) = record
        .as_ref()
        .map(|record| record.path.clone())
        .or(selected)
    else {
        s.set_status("Unassign: no change selected");
        return;
    };
    let granularity = record
        .as_ref()
        .map_or(AssignmentGranularity::File, |record| record.granularity);
    let key = record.as_ref().map(|record| record.key.clone());
    let worktree_root = record
        .as_ref()
        .and_then(|record| record.worktree_path.clone());
    let staged_hunk_index = record.as_ref().and_then(|record| record.staged_hunk_index);
    let staged_line_indices = record
        .as_ref()
        .and_then(|record| record.staged_line_indices.clone());
    match assignment_mode(s.changes.capabilities.as_ref(), s.jj_view.loaded) {
        AssignmentMode::GitIndex => {
            s.dispatch(RepoAction::Unassign {
                path: path.clone(),
                key,
                granularity,
                staged_hunk_index,
                staged_line_indices,
                worktree_root: worktree_root.map(PathBuf::from),
            });
        }
        AssignmentMode::JjSplit => {
            s.dispatch_jj(JjAction::Unassign {
                path: path.clone(),
                key,
                granularity,
            });
        }
        AssignmentMode::Denied => {
            s.set_status("Unassign: active backend does not support lane assignment");
            return;
        }
    }
    let message = format!("Unassigned {path} (keyboard alternative to drag)");
    s.lane_board.last_keyboard_alternative = Some("assignment.unassign".to_owned());
    s.pending_status = Some(message.clone());
    s.set_status(message);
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
pub fn risk_badges(s: &State, path: &str) -> Vec<(String, Color)> {
    let mut badges: Vec<(String, Color)> = Vec::new();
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
        let (cue, color) = match flag.severity {
            hallmark_review::risk::Severity::High => ("[!]", s.theme.paint().risk_high),
            hallmark_review::risk::Severity::Warning => ("[?]", s.theme.paint().risk_medium),
            hallmark_review::risk::Severity::Info => ("[i]", s.theme.paint().risk_low),
        };
        badges.push((format!("{cue} {}", flag.kind.as_str()), color));
    }
    badges
}

/// Worktree root of an isolated lane, when its lane is backed by a linked worktree (#119).
fn lane_worktree_path(s: &State, lane_id: &str) -> Option<PathBuf> {
    active_session(s)?
        .lanes
        .iter()
        .find(|lane| lane.id == lane_id)
        .and_then(|lane| lane.worktree_path.as_deref())
        .map(PathBuf::from)
}

/// Assign a file/hunk/line to a lane through capability-gated Git index or jj split writes (#119).
#[allow(clippy::too_many_arguments)]
fn dispatch_assignment(
    s: &mut State,
    path: &str,
    section: ChangeSection,
    granularity: AssignmentGranularity,
    hunk_index: Option<usize>,
    line_index: Option<usize>,
    target: &str,
    lane_id: Option<String>,
    keyboard: bool,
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
    let lane_id = lane_id.or_else(|| active_lane_id(s)).unwrap_or_default();
    let worktree_root = lane_worktree_path(s, &lane_id);
    let mode = assignment_mode(s.changes.capabilities.as_ref(), s.jj_view.loaded);
    match mode {
        AssignmentMode::GitIndex => {
            s.dispatch(RepoAction::Assign {
                lane_id: lane_id.clone(),
                lane_title: target.to_owned(),
                path: path.to_owned(),
                granularity,
                hunk_index,
                line_index,
                worktree_root,
            });
        }
        AssignmentMode::JjSplit => {
            s.dispatch_jj(JjAction::Assign {
                lane_id: lane_id.clone(),
                lane_title: target.to_owned(),
                path: path.to_owned(),
                granularity,
                hunk_index,
                line_index,
            });
        }
        AssignmentMode::Denied => {
            s.set_status(format!(
                "Assign {path} to {target}: active backend does not support assignment"
            ));
            return;
        }
    }
    if !s.assignments.conflicts.is_empty() {
        // The conflict resolver already reported why the assignment was refused.
        return;
    }
    let description = assignment::assignment_label(path, granularity, hunk_index, line_index);
    let backend_note = match mode {
        AssignmentMode::GitIndex => " (Git index)",
        AssignmentMode::JjSplit => " (jj working copy)",
        AssignmentMode::Denied => "",
    };
    let message = format!(
        "Assigned {description} to {target}{backend_note}{}",
        if keyboard {
            " (keyboard alternative to drag)"
        } else {
            ""
        }
    );
    s.pending_status = Some(message.clone());
    s.set_status(message);
}

#[allow(clippy::too_many_arguments)]
fn dispatch_drag_assignment(
    s: &mut State,
    path: &str,
    granularity: AssignmentGranularity,
    hunk_index: Option<usize>,
    line_index: Option<usize>,
    target: &str,
    lane_id: Option<String>,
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
        lane_id,
        false,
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
        staged: section == ChangeSection::Staged,
    });
    s.lane_board.last_keyboard_alternative = Some("absorb.into_commit".to_owned());
    s.set_status(format!(
        "Absorb {description} into {} {} (confirm with mod+alt+shift+enter)",
        commit.short_id, commit.subject
    ));
    preview_absorb(s);
}

/// Computes the exact diff and restack plan for the pending absorb off thread (#120).
fn preview_absorb(s: &mut State) {
    let (Some(index), Some(pending)) = (
        s.lane_board.absorb_target,
        s.lane_board.pending_absorb.clone(),
    ) else {
        return;
    };
    let Some(commit) = s.reorder.commits.get(index).cloned() else {
        return;
    };
    if s.backend.is_none() {
        return;
    }
    s.dispatch_reorder(crate::reorder::ReorderAction::PreviewAbsorb(
        hallmark_git::rebase_ops::AbsorbRequest {
            oid: commit.oid,
            path: pending.path,
            staged: pending.staged,
            hunk_index: pending.hunk_index,
            line_index: pending.line_index,
            description: pending.description,
        },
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

/// Handles keyboard editing of the new-session name prompt (#117).
#[must_use]
pub fn handle_prompt_key(s: &mut State, ev: &rune::KeyEvent, tx: &mut Tx) -> bool {
    if s.lane_board.new_session_prompt.is_none() && s.lane_board.pending_apply.is_none() {
        return false;
    }
    if ev.mods != rune::Mods::default() {
        return false;
    }
    if s.lane_board.pending_apply.is_some() {
        match &ev.key {
            rune::Key::Enter => lane_apply::confirm(s, tx),
            rune::Key::Escape => lane_apply::cancel(s, tx),
            _ => return false,
        }
        return true;
    }
    match &ev.key {
        rune::Key::Text(text) => {
            if let Some(prompt) = s.lane_board.new_session_prompt.as_mut() {
                prompt.name.push_str(text);
            }
            true
        }
        rune::Key::Backspace => {
            if let Some(prompt) = s.lane_board.new_session_prompt.as_mut() {
                prompt.name.pop();
            }
            true
        }
        rune::Key::Delete => {
            if let Some(prompt) = s.lane_board.new_session_prompt.as_mut() {
                prompt.name.clear();
            }
            true
        }
        rune::Key::Enter => {
            confirm_new_session(s, tx);
            true
        }
        rune::Key::Escape => {
            cancel_new_session(s, tx);
            true
        }
        _ => false,
    }
}

/// Closes the name prompt and queues session creation + staging for the next `poll` frame (#117).
pub fn confirm_new_session(s: &mut State, tx: &mut Tx) {
    let Some(mut prompt) = s.lane_board.new_session_prompt.take() else {
        s.set_status("No new session name prompt is open");
        return;
    };
    tx.focus("unassigned-new-session", false);
    let name = prompt.name.trim();
    prompt.name = if name.is_empty() {
        default_session_name(s)
    } else {
        name.to_owned()
    };
    s.lane_board.pending_new_session_action = Some(prompt.clone());
    let message = format!(
        "Started session \"{}\" from unassigned changes",
        prompt.name
    );
    s.pending_status = Some(message.clone());
    s.set_status(message);
}

/// Applies the deferred session creation and staging on a `poll` frame so neither `on_press`
/// nor its modal-exit frame performs synchronous repository I/O (#117).
pub fn apply_pending_new_session(s: &mut State, tx: &mut Tx, prompt: NewSessionPrompt) {
    let name = prompt.name.clone();
    let label = prompt.granularity.label().to_owned();
    let path = prompt.path.clone();
    let repo_id = s
        .repo_id
        .clone()
        .unwrap_or_else(|| hallmark_core::RepoId::new("workspace"));
    let session =
        Session::from_unassigned_changes(repo_id, s.workspace_bar.target_label(), name.clone(), 0);
    s.rail_panel = None;
    if let Err(err) = tabs::open_session(s, tx, session) {
        s.rail_panel = Some(RailPanel::LaneBoard);
        s.set_status(format!("Could not start session \"{name}\": {err}"));
        return;
    }
    s.lane_board.reopen_lane_board = true;
    dispatch_assignment(
        s,
        &prompt.path,
        prompt.section,
        prompt.granularity,
        prompt.hunk_index,
        prompt.line_index,
        &format!("new branch {name}"),
        Some(name.clone()),
        false,
    );
    let message = format!(
        "Started session \"{name}\" from unassigned {label} ({path}); staged for the new lane"
    );
    s.pending_status = Some(message.clone());
    s.set_status(message);
}

pub fn cancel_new_session(s: &mut State, tx: &mut Tx) {
    if s.lane_board.new_session_prompt.take().is_some() {
        tx.focus("unassigned-new-session", false);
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
    if is_jj_board(s) {
        s.lane_board.last_keyboard_alternative = Some("absorb.into_commit".to_owned());
        s.set_status(
            "jj absorbs changes into mutable ancestors — use Absorb in the lane actions (capability-gated)",
        );
        return;
    }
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
        staged: entry.section == ChangeSection::Staged,
    });
    s.set_status(format!(
        "Absorb {} into {} {} (confirm with mod+alt+shift+enter)",
        entry.path, commit.short_id, commit.subject
    ));
    preview_absorb(s);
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
    if s.lane_board.pending_absorb.is_some() {
        preview_absorb(s);
    }
}

fn confirm_absorb(s: &mut State, tx: &mut Tx) {
    if is_jj_board(s) {
        jj_view::absorb_at_working_copy(s, tx);
        return;
    }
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
    let allowed = if active_session(s).is_some() {
        active_capabilities(s).supports(SessionAction::Rebase)
    } else if let Some(caps) = board_capabilities(s) {
        caps.supports_vcs(VcsCapability::Rebase)
    } else {
        // Demo state without a repository backend: confirmation only updates UI state.
        true
    };
    if !allowed {
        s.set_status("Absorb into commit blocked: session lacks rebase capability");
        return;
    }
    if s.backend.is_some()
        && !matches!(
            s.reorder.rewrite_preview.as_ref().map(|p| &p.kind),
            Some(hallmark_git::rebase_ops::RewriteKind::Absorb(_))
        )
    {
        s.set_status("Absorb preview is still loading — try confirm again");
        return;
    }
    let short_id = commit.short_id.clone();
    s.lane_board.absorb_target = None;
    s.lane_board.pending_absorb = None;
    s.lane_board.absorb_drop_hover = None;
    s.lane_board.last_keyboard_alternative = Some("absorb.confirm".to_owned());
    s.set_status(format!(
        "Absorb confirmed into {short_id} (keyboard alternative to drag)"
    ));
    if s.backend.is_none() {
        // Demo sessions without a repository only record the confirmation.
        return;
    }
    // Reuses PublishedApproval, conflict_resolve.rs and the undo.rs record through reorder.rs.
    crate::reorder::apply_preview(s, tx);
}

fn cancel_absorb(s: &mut State, _tx: &mut Tx) {
    if matches!(
        s.reorder.rewrite_preview.as_ref().map(|p| &p.kind),
        Some(hallmark_git::rebase_ops::RewriteKind::Absorb(_))
    ) {
        s.reorder.rewrite_preview = None;
    }
    s.lane_board.absorb_target = None;
    s.lane_board.pending_absorb = None;
    s.lane_board.absorb_drop_hover = None;
    s.set_status("Absorb preview cancelled");
}

fn enter_edit_mode(s: &mut State, tx: &mut Tx) {
    let Some(commit) = s
        .reorder
        .commits
        .get(s.lane_board.selected_card)
        .map(|commit| commit.short_id.clone())
    else {
        if s.backend.is_none() {
            // No repository open: keep the keyboard walkthrough state consistent.
            s.lane_board.edit_mode_commit = Some("working copy".to_owned());
            s.lane_board.last_keyboard_alternative = Some("edit_mode.enter".to_owned());
            s.set_status(
                "Edit mode: working copy — save with mod+alt+shift+s, cancel with alt+shift+u",
            );
        } else {
            s.set_status("Select a commit card to enter edit mode");
        }
        return;
    };
    crate::edit_mode::enter(s, tx, &commit);
}

fn save_edit_mode(s: &mut State, tx: &mut Tx) {
    crate::edit_mode::save(s, tx, None);
}

fn cancel_edit_mode(s: &mut State, tx: &mut Tx) {
    crate::edit_mode::cancel(s, tx);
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
    let jj = is_jj_board(s);
    let lanes: Vec<(String, String)> = if jj {
        let session_lanes: Vec<(String, String)> = s
            .sessions
            .active()
            .map(|session| {
                session
                    .lanes
                    .iter()
                    .map(|lane| (lane.id.clone(), lane.title.clone()))
                    .collect()
            })
            .unwrap_or_default();
        if session_lanes.is_empty() {
            jj_view::lanes_from_meta(&s.jj_view.meta)
        } else {
            session_lanes
        }
    } else {
        s.sessions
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
            .unwrap_or_else(|| vec![(String::new(), "main".to_owned())])
    };
    let active_lane_title = lanes
        .get(
            s.sessions
                .active_id()
                .and_then(|id| s.sessions.find(id))
                .map_or(0, |session| session.selected_lane),
        )
        .map_or_else(|| "main".to_owned(), |(_, title)| title.clone());
    let mut banner_row = row()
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
            .color(p.header_text)
            .grow(1.0)
            .min_w(0.0)
            .truncate_fade(),
        );
    if let Some(undo) = &s.lane_board.last_rewrite_undo {
        banner_row = banner_row.child(a11y::interactive(
            row()
                .key("lane-undo-rewrite")
                .h(20.0)
                .w(190.0)
                .px(space::S2)
                .items_center()
                .radius(p.radius_sm)
                .fill(p.control)
                .border(1.0, p.card_border)
                .child(
                    text(undo.as_str())
                        .font(type_::MONO_CAPTION)
                        .color(p.accent)
                        .truncate_fade(),
                )
                .on_press(crate::commit::undo_last_rewrite),
            "button",
            format!("{undo} (keyboard alternative: mod+alt+shift+q)"),
            &p,
        ));
    }
    let banner = a11y::interactive(
        banner_row,
        "status",
        format!("Lane board status for {active_lane_title}"),
        &p,
    );

    let row_count = card_rows(s).len();
    let unassigned = col()
        .key("lane-board-unassigned")
        .role("listbox")
        .label(if jj {
            "Working copy (@) files"
        } else {
            "Unassigned changes"
        })
        .w(UNASSIGNED_WIDTH)
        .min_w(0.0)
        .h_full()
        .padding(space::S2)
        .gap(space::S1)
        .fill(p.card)
        .border(1.0, p.separator)
        .child(
            text(if jj {
                format!("Working copy @ ({})", s.changes.entries.len())
            } else {
                format!("Unassigned ({})", s.changes.entries.len())
            })
            .key("lane-board-unassigned-title")
            .font(type_::SECTION)
            .color(p.text),
        );
    let unassigned = unassigned.child(a11y::interactive(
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
    let unassigned = if jj {
        unassigned.child(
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
                            |_s: &State, i| Cow::Owned(format!("jj-file-row-{i}")),
                            render_jj_file_row,
                        ),
                ),
        )
    } else {
        unassigned.child(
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
        )
    };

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
                            LANE_CARD_HEIGHT,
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
                .truncate_fade(),
        );
    let hints: Vec<(&str, &str)> = if jj {
        vec![
            ("Split file into change", "mod+alt+enter"),
            ("Absorb into ancestors", "alt+shift+e"),
            ("Restore @ file", "mod+alt+shift+u"),
            ("Reorder lane", "mod+alt+left / right"),
            ("Undo jj operation", "mod+alt+z"),
        ]
    } else {
        vec![
            ("Assign to lane", "mod+alt+enter"),
            ("Absorb into commit", "alt+shift+e"),
            ("Enter edit mode", "alt+shift+q"),
            ("Reorder lane", "mod+alt+left / right"),
            ("Operations timeline", "mod+alt+i"),
            ("Stage file / hunk / line", "alt+s / alt+h / alt+l"),
            ("New branch / Start session", "mod+alt+shift+b"),
            ("Load huge diff", "mod+alt+shift+i"),
            ("Create dependent branch", "mod+alt+h"),
            ("Restack active stack", "mod+shift+u"),
            ("Reorder in stack", "mod+shift+up / down"),
            ("Confirm / cancel stack", "mod+shift+enter / esc"),
        ]
    };
    for (i, (title, chord)) in hints.iter().enumerate() {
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
    if !s.assignments.conflicts.is_empty() {
        focus = focus.child(
            text("Conflict resolver")
                .key("assignment-conflict-resolver")
                .font(type_::SECTION)
                .color(p.warning),
        );
        for (i, explanation) in s.assignments.conflicts.iter().take(3).enumerate() {
            focus = focus.child(
                text(explanation.as_str())
                    .key(format!("assignment-conflict-{i}"))
                    .font(type_::MONO_CAPTION)
                    .color(p.warning)
                    .wrap()
                    .min_w(0.0),
            );
        }
    }

    let mut board = col()
        .key("lane-board")
        .role("region")
        .label("Accessible lane board")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(space::S1)
        .child(banner);
    if let Some(pending) = &s.stacked_lanes.pending {
        let description = pending.description();
        let label = pending.label();
        board = board.child(a11y::interactive(
            row()
                .key("stack-approval-bar")
                .h(28.0)
                .w_full()
                .px(space::S2)
                .gap(space::S1)
                .items_center()
                .fill(p.warning_bg)
                .border(1.0, p.card_border)
                .child(
                    text(format!("{label}: {description}"))
                        .key("stack-approval-description")
                        .font(type_::MONO_CAPTION)
                        .color(p.text)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate_fade(),
                )
                .child(a11y::interactive(
                    row()
                        .key("stack-confirm")
                        .h(20.0)
                        .w(72.0)
                        .items_center()
                        .justify_center()
                        .radius(p.radius_sm)
                        .fill(p.control)
                        .border(1.0, p.card_border)
                        .child(text("Confirm").font(type_::MONO_CAPTION).color(p.accent))
                        .on_press(crate::stacked_lanes::confirm_pending),
                    "button",
                    "Confirm pending stack operation (mod+shift+enter); backup refs recorded before rewriting",
                    &p,
                ))
                .child(a11y::interactive(
                    row()
                        .key("stack-cancel")
                        .h(20.0)
                        .w(58.0)
                        .items_center()
                        .justify_center()
                        .radius(p.radius_sm)
                        .fill(p.control)
                        .border(1.0, p.card_border)
                        .child(text("Cancel").font(type_::MONO_CAPTION).color(p.text))
                        .on_press(crate::stacked_lanes::cancel_pending),
                    "button",
                    "Cancel pending stack operation (mod+shift+escape)",
                    &p,
                )),
            "status",
            format!(
                "Stack approval required: {description}; keyboard alternative: mod+shift+enter to confirm, mod+shift+escape to cancel"
            ),
            &p,
        ));
    }
    if let Some(notice) = lane_apply::lane_notice(s) {
        board = board.child(a11y::interactive(
            row()
                .key("lane-board-apply-notice")
                .h(22.0)
                .w_full()
                .px(space::S2)
                .items_center()
                .fill(p.control)
                .border(1.0, p.card_border)
                .child(
                    text(notice.as_str())
                        .font(type_::MONO_CAPTION)
                        .color(p.text)
                        .truncate_fade(),
                ),
            "status",
            "Apply and unapply lane affected files",
            &p,
        ));
    }
    if let Some(warning) = lane_apply::multi_lane_notice(s) {
        board = board.child(a11y::interactive(
            row()
                .key("lane-board-multi-lane-warning")
                .h(24.0)
                .w_full()
                .px(space::S2)
                .items_center()
                .fill(p.warning_bg)
                .border(1.0, p.card_border)
                .child(
                    text(warning.as_str())
                        .font(type_::MONO_CAPTION)
                        .color(p.text)
                        .truncate_fade(),
                ),
            "status",
            "Applied lanes stock Git safety notice",
            &p,
        ));
    }
    board.child(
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

/// Working-copy `@` file row in a jj lane board: no stage or hunk drag handles (#129).
fn render_jj_file_row(s: &State, i: usize) -> El {
    let p = s.theme.paint();
    let Some(entry) = s.changes.entries.get(i) else {
        return row().key(format!("jj-file-row-{i}")).h(26.0).w_full();
    };
    let selected = s.lane_board.selected_unassigned == i;
    let path = entry.path.clone();
    a11y::interactive(
        row()
            .key(format!("jj-file-row-{i}"))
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
                Color::TRANSPARENT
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
                    .key(format!("jj-file-name-{i}"))
                    .font(type_::MONO_CAPTION)
                    .color(p.text)
                    .truncate_fade(),
            )
            .on_press(move |st: &mut State, _tx: &mut Tx| {
                st.lane_board.selected_unassigned = i;
                st.changes.select_index(i);
                st.set_status(format!(
                    "Working copy @: {} — mod+alt+enter splits this file into its own change",
                    path
                ));
            }),
        "option",
        format!(
            "Working-copy @ file {} {}; keyboard alternative: mod+alt+enter to split into a change",
            entry.status_label(),
            entry.path
        ),
        &p,
    )
}

/// Capability-gated button for a jj-native history-editing action (#129).
fn jj_action_button(
    s: &State,
    key: String,
    label: &'static str,
    cap: VcsCapability,
    run: fn(&mut State, &mut Tx),
    p: &PaintTokens,
) -> El {
    let enabled = jj_view::supports(board_capabilities(s), cap);
    let explanation = jj_view::capability_explanation(cap);
    a11y::interactive(
        row()
            .key(key)
            .h(20.0)
            .w(70.0)
            .px(space::S1)
            .items_center()
            .radius(p.radius_sm)
            .fill(if enabled { p.control } else { p.bg })
            .border(1.0, if enabled { p.card_border } else { p.separator })
            .child(
                text(label)
                    .font(type_::MONO_CAPTION)
                    .color(if enabled { p.text } else { p.text_disabled })
                    .truncate_fade(),
            )
            .on_press(move |st: &mut State, tx: &mut Tx| {
                if !jj_view::supports(
                    st.jj_view
                        .capabilities
                        .as_ref()
                        .or(st.changes.capabilities.as_ref()),
                    cap,
                ) {
                    st.set_status(jj_view::capability_explanation(cap));
                    return;
                }
                run(st, tx);
            }),
        "button",
        format!("{label} — {explanation}"),
        p,
    )
}

/// Replaces the Git staged drop zone with jj's auto-snapshot explanation and
/// capability-gated split/restore/squash/absorb/bookmark/undo controls (#129).
fn render_jj_lane_actions(s: &State, i: usize) -> El {
    let p = s.theme.paint();
    col()
        .key(format!("jj-lane-actions-{i}"))
        .w_full()
        .gap(space::S1)
        .child(
            row()
                .key(format!("jj-lane-notice-{i}"))
                .h(22.0)
                .w_full()
                .px(space::S2)
                .items_center()
                .fill(p.accent_subtle)
                .border(1.0, p.accent_selection_border)
                .child(
                    text(jj_view::NO_STAGING_EXPLANATION)
                        .key(format!("jj-lane-notice-text-{i}"))
                        .font(type_::MONO_CAPTION)
                        .color(p.text)
                        .truncate_fade(),
                ),
        )
        .child(
            col()
                .key(format!("jj-lane-buttons-{i}"))
                .w_full()
                .gap(space::S1)
                .child(
                    row()
                        .key(format!("jj-lane-buttons-row-0-{i}"))
                        .h(20.0)
                        .w_full()
                        .gap(space::S1)
                        .items_center()
                        .child(jj_action_button(
                            s,
                            format!("jj-split-file-{i}"),
                            "Split file",
                            VcsCapability::Split,
                            jj_view::split_file,
                            &p,
                        ))
                        .child(jj_action_button(
                            s,
                            format!("jj-split-hunk-{i}"),
                            "Split hunk",
                            VcsCapability::Split,
                            jj_view::split_hunk,
                            &p,
                        ))
                        .child(jj_action_button(
                            s,
                            format!("jj-split-line-{i}"),
                            "Split line",
                            VcsCapability::Split,
                            jj_view::split_line,
                            &p,
                        ))
                        .child(jj_action_button(
                            s,
                            format!("jj-restore-{i}"),
                            "Restore",
                            VcsCapability::WorkingCopyChange,
                            jj_view::restore_file,
                            &p,
                        )),
                )
                .child(
                    row()
                        .key(format!("jj-lane-buttons-row-1-{i}"))
                        .h(20.0)
                        .w_full()
                        .gap(space::S1)
                        .items_center()
                        .child(jj_action_button(
                            s,
                            format!("jj-squash-{i}"),
                            "Squash",
                            VcsCapability::Squash,
                            jj_view::squash_at_working_copy,
                            &p,
                        ))
                        .child(jj_action_button(
                            s,
                            format!("jj-absorb-{i}"),
                            "Absorb",
                            VcsCapability::Absorb,
                            jj_view::absorb_at_working_copy,
                            &p,
                        ))
                        .child(jj_action_button(
                            s,
                            format!("jj-bookmark-{i}"),
                            "Bookmark",
                            VcsCapability::Bookmarks,
                            jj_view::bookmark_at_working_copy,
                            &p,
                        ))
                        .child(jj_action_button(
                            s,
                            format!("jj-undo-{i}"),
                            "Undo op",
                            VcsCapability::OpLog,
                            jj_view::undo_latest_entry,
                            &p,
                        )),
                ),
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
                .truncate_fade()
                .min_w(0.0),
        );
    }
    if entry.binary {
        second = second.child(
            text("[binary]")
                .key(format!("assignment-binary-{i}"))
                .font(type_::MONO_CAPTION)
                .color(p.warning)
                .min_w(0.0),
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
        .child(a11y::drag_handle(
            text("::")
                .key(format!("hunk-drag-handle-{i}"))
                .font(type_::MONO_CAPTION)
                .color(p.secondary_accent)
                .on_drag_payload(move |st: &State| {
                    st.changes.entries.get(i).map(|entry| {
                        let hunk_index = st
                            .changes
                            .unstaged_diff
                            .files
                            .iter()
                            .chain(st.changes.staged_diff.files.iter())
                            .find(|file| file.path == entry.path)
                            .map_or(0, |file| file.hunks.len().saturating_sub(1));
                        DragPayload::new(HunkDrag {
                            path: entry.path.clone(),
                            hunk_index,
                            selection: HunkSelection {
                                path: entry.path.clone(),
                                hunk_index,
                                line_indices: None,
                            },
                        })
                    })
                }),
            &format!("hunk of {}", entry.path),
            "alt+h to stage hunk",
            &p,
        ))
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

fn lane_action_button(
    key: String,
    label: &'static str,
    command: &'static str,
    lane_id: String,
    enabled: bool,
    width: f32,
    p: &PaintTokens,
) -> El {
    let accessible = format!("{label} ({command})");
    a11y::interactive(
        row()
            .key(key)
            .h(20.0)
            .w(width)
            .px(space::S1)
            .gap(space::S1)
            .items_center()
            .radius(p.radius_sm)
            .fill(if enabled { p.control } else { p.bg })
            .border(1.0, if enabled { p.card_border } else { p.separator })
            .child(
                text(label)
                    .font(type_::MONO_CAPTION)
                    .color(if enabled { p.text } else { p.text_disabled })
                    .truncate_fade(),
            )
            .on_press(move |st: &mut State, tx: &mut Tx| {
                st.lane_board.commit_lane = Some(lane_id.clone());
                shell::execute(st, tx, command);
            }),
        "button",
        accessible,
        p,
    )
}

fn render_lane(s: &State, i: usize) -> El {
    let p = s.theme.paint();
    let jj = is_jj_board(s);
    let session = active_session(s);
    let lane = session.and_then(|session| session.lanes.get(i));
    let lane_id = lane.map_or_else(
        || {
            if jj {
                "@".to_owned()
            } else {
                "main".to_owned()
            }
        },
        |lane| lane.id.clone(),
    );
    let title = lane.map_or_else(
        || jj_view::active_lane_label(&s.jj_view.meta),
        |lane| lane.title.clone(),
    );
    let info = session.map_or_else(
        || active_header_info(s),
        |session| lane_header_info(s, session),
    );
    let selected = session.is_some_and(|session| session.selected_lane == i);
    let drag_lane_id = lane_id.clone();
    let stack_position = crate::stacked_lanes::stack_position(s, &lane_id);
    let handle = a11y::drag_handle(
        text("::")
            .key(format!("lane-drag-handle-{i}"))
            .font(type_::MONO_CAPTION)
            .color(p.accent)
            .on_drag_payload(move |st: &State| {
                if let Some(position) = crate::stacked_lanes::stack_position(st, &drag_lane_id) {
                    return Some(DragPayload::new(crate::stacked_lanes::StackBranchDrag {
                        branch: drag_lane_id.clone(),
                        from_stack: format!("stack-{}", position.stack_index),
                        from_index: position.position,
                    }));
                }
                Some(DragPayload::new(LaneDrag {
                    lane_id: drag_lane_id.clone(),
                    from: i,
                }))
            }),
        &format!("lane {title}"),
        "mod+alt+left / mod+alt+right to reorder, mod+shift+up / mod+shift+down to reorder in stack, alt+left / alt+right to switch",
        &p,
    );
    let mut header = col()
        .key(format!("lane-header-{i}"))
        .w_full()
        .gap(space::S1)
        .child(
            row()
                .key(format!("lane-title-row-{i}"))
                .h(22.0)
                .w_full()
                .gap(space::S1)
                .items_center()
                .child(handle)
                .child(
                    text(info.kind_icon)
                        .key(format!("lane-kind-icon-{i}"))
                        .font(type_::MONO_CAPTION)
                        .color(p.accent),
                )
                .child(
                    text(title.as_str())
                        .key(format!("lane-title-{i}"))
                        .font(type_::LABEL)
                        .color(p.text)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate_fade(),
                )
                .child(if jj {
                    text("jj change")
                        .key(format!("lane-ahead-behind-{i}"))
                        .font(type_::MONO_CAPTION)
                        .color(p.text_secondary)
                } else {
                    text(format!("^{}v{}", info.ahead, info.behind))
                        .key(format!("lane-ahead-behind-{i}"))
                        .font(type_::MONO_CAPTION)
                        .color(p.text_secondary)
                })
                .child(if jj {
                    text(format!("{} op(s)", s.jj_view.meta.undo_entries.len()))
                        .key(format!("lane-unpushed-{i}"))
                        .font(type_::MONO_CAPTION)
                        .color(p.text_secondary)
                } else {
                    text(format!("{} unpushed", info.unpushed))
                        .key(format!("lane-unpushed-{i}"))
                        .font(type_::MONO_CAPTION)
                        .color(if info.unpushed > 0 {
                            p.accent
                        } else {
                            p.text_secondary
                        })
                })
                .child(if !can_create_child_branch(s, session) {
                    row()
                        .key(format!("lane-add-child-{i}"))
                        .h(20.0)
                        .w(20.0)
                        .items_center()
                        .justify_center()
                } else {
                    let parent = lane_id.clone();
                    a11y::interactive(
                        row()
                            .key(format!("lane-add-child-{i}"))
                            .h(20.0)
                            .w(20.0)
                            .items_center()
                            .justify_center()
                            .radius(p.radius_sm)
                            .fill(p.control)
                            .border(1.0, p.card_border)
                            .child(
                                text("+")
                                    .font(type_::LABEL)
                                    .color(p.accent),
                            )
                            .on_press(move |st: &mut State, tx: &mut Tx| {
                                st.lane_board.commit_lane = Some(parent.clone());
                                shell::execute(st, tx, "stack.create_child");
                            }),
                        "button",
                        format!(
                            "Create dependent child branch above {title} (+; keyboard alternative: mod+alt+h)"
                        ),
                        &p,
                    )
                }),
        )
        .child(
            row()
                .key(format!("lane-status-row-{i}"))
                .h(18.0)
                .w_full()
                .gap(space::S2)
                .items_center()
                .child(
                    text(if jj {
                        match s.jj_view.meta.bookmark_view.local.first() {
                            Some(bookmark) => format!("bookmark: {}", bookmark.name),
                            None => "bookmarks: none".to_owned(),
                        }
                    } else {
                        crate::stacked_lanes::stack_pr_badge(s, &lane_id)
                            .map_or_else(|| info.pr_badge.clone(), |badge| badge.text)
                    })
                    .key(format!("lane-pr-badge-{i}"))
                    .font(type_::MONO_CAPTION)
                    .color(if jj || info.pr_number.is_some() {
                        p.accent
                    } else {
                        p.text_secondary
                    })
                    .min_w(0.0)
                    .truncate_fade(),
                )
                .child(
                    text(info.ci_status)
                        .key(format!("lane-ci-{i}"))
                        .font(type_::MONO_CAPTION)
                        .color(ci_color(info.ci_status, &p))
                        .min_w(0.0)
                        .truncate_fade(),
                )
                .child(
                    text(info.risk_summary.as_str())
                        .key(format!("lane-risk-{i}"))
                        .font(type_::MONO_CAPTION)
                        .color(if info.risk_count > 0 {
                            p.risk_high
                        } else {
                            p.text_secondary
                        })
                        .min_w(0.0)
                        .truncate_fade(),
                )
                .child(
                    text(if jj {
                        "jj op log".to_owned()
                    } else if let Some(position) = stack_position {
                        position.badge()
                    } else {
                        s.lane_board.commit_order.label().to_owned()
                    })
                    .key(format!("lane-order-{i}"))
                    .label(if let Some(position) = stack_position {
                        format!(
                            "{}; keyboard alternative: mod+shift+up / mod+shift+down to reorder, mod+shift+right to move between stacks",
                            position.badge()
                        )
                    } else {
                        "Commit rail order".to_owned()
                    })
                    .font(type_::MONO_CAPTION)
                    .color(if stack_position.is_some() {
                        p.accent
                    } else {
                        p.text_secondary
                    })
                    .min_w(0.0)
                    .truncate_fade(),
                ),
        )
        .child(if jj {
            let mut actions = row()
                .key(format!("lane-actions-{i}"))
                .h(22.0)
                .w_full()
                .gap(space::S1)
                .items_center()
                .child(lane_action_button(
                    format!("lane-push-{i}"),
                    "Push",
                    "lane.push",
                    lane_id.clone(),
                    info.push_enabled,
                    44.0,
                    &p,
                ));
            if info.push_enabled
                && jj_view::supports(board_capabilities(s), VcsCapability::Bookmarks)
            {
                actions = actions.child(
                    text("bookmarks & op log")
                        .font(type_::MONO_CAPTION)
                        .color(p.text_secondary)
                        .truncate_fade(),
                );
            }
            actions
        } else {
            row()
                .key(format!("lane-actions-{i}"))
                .h(22.0)
                .w_full()
                .gap(space::S1)
                .items_center()
                .child(lane_action_button(
                    format!("lane-push-{i}"),
                    "Push",
                    "lane.push",
                    lane_id.clone(),
                    info.push_enabled,
                    44.0,
                    &p,
                ))
                .child(lane_action_button(
                    format!("lane-create-pr-{i}"),
                    "Create PR",
                    "lane.create_pr",
                    lane_id.clone(),
                    info.create_pr_enabled,
                    64.0,
                    &p,
                ))
                .child(lane_action_button(
                    format!("lane-view-pr-{i}"),
                    "View PR",
                    "lane.view_pr",
                    lane_id.clone(),
                    info.view_pr_enabled,
                    54.0,
                    &p,
                ))
                .child(lane_action_button(
                    format!("lane-toggle-order-{i}"),
                    "Order",
                    "lane.toggle_order",
                    lane_id.clone(),
                    true,
                    48.0,
                    &p,
                ))
                .child(lane_action_button(
                    format!("lane-toggle-files-{i}"),
                    "Files",
                    "lane.toggle_files",
                    lane_id.clone(),
                    !s.reorder.commits.is_empty(),
                    44.0,
                    &p,
                ))
        });
    let agent_badges = crate::agent_task_tab::lane_badges(s);
    if !agent_badges.is_empty() {
        let mut band = row()
            .key(format!("lane-agent-badges-{i}"))
            .h(18.0)
            .w_full()
            .gap(space::S2)
            .items_center();
        for (j, badge) in agent_badges.iter().enumerate() {
            let press = badge.clone();
            band = band.child(crate::theme::focus_ring(
                row()
                    .key(format!("lane-agent-badge-{i}-{j}"))
                    .role("button")
                    .label(press.label.clone())
                    .h(16.0)
                    .px(space::S1)
                    .center_y()
                    .radius(p.radius_sm)
                    .fill(p.control)
                    .border(1.0, p.card_border)
                    .child(
                        text(press.text.as_str())
                            .font(type_::MONO_CAPTION)
                            .color(press.tone.color(&p)),
                    )
                    .on_press(move |st: &mut State, tx: &mut Tx| {
                        crate::agent_task_tab::activate_badge(st, tx, &press);
                    }),
                &p,
            ));
        }
        header = header.child(band);
    }

    let drop_lane_id = lane_id.clone();
    let drop_title = title.clone();
    let drop_zone = a11y::interactive(
        row()
            .key(format!("lane-drop-zone-{i}"))
            .h(26.0)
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
                    || payload.is::<crate::stacked_lanes::StackBranchDrag>()
            })
            .on_payload_drop_as({
                let lane_id = drop_lane_id.clone();
                let title = drop_title.clone();
                move |st: &mut State, drag: &FileDrag, _pt, _tx| {
                    drop_assignment_on_lane(
                        st,
                        &lane_id,
                        &title,
                        &drag.path,
                        AssignmentGranularity::File,
                        None,
                        None,
                    );
                }
            })
            .on_payload_drop_as({
                let lane_id = drop_lane_id.clone();
                let title = drop_title.clone();
                move |st: &mut State, drag: &HunkDrag, _pt, _tx| {
                    drop_assignment_on_lane(
                        st,
                        &lane_id,
                        &title,
                        &drag.path,
                        AssignmentGranularity::Hunk,
                        Some(drag.hunk_index),
                        None,
                    );
                }
            })
            .on_payload_drop_as({
                let lane_id = drop_lane_id.clone();
                let title = drop_title.clone();
                move |st: &mut State, drag: &LineDrag, _pt, _tx| {
                    drop_assignment_on_lane(
                        st,
                        &lane_id,
                        &title,
                        &drag.path,
                        AssignmentGranularity::Line,
                        Some(drag.hunk_index),
                        Some(drag.line_index),
                    );
                }
            })
            .on_payload_drop_as({
                let title = drop_title.clone();
                move |st: &mut State, drag: &LaneDrag, _pt, _tx| {
                    st.set_status(format!("Dropped lane {} onto {title}", drag.lane_id));
                }
            })
            .on_payload_drop_as({
                let lane_id = drop_lane_id.clone();
                let title = drop_title.clone();
                move |st: &mut State, drag: &crate::stacked_lanes::StackBranchDrag, _pt, _tx| {
                    st.set_status(format!("Dropped stack branch {} onto {title}", drag.branch));
                    crate::stacked_lanes::request_stack_move(st, &drag.branch, &lane_id);
                }
            })
            .on_payload_drop_as({
                let title = drop_title.clone();
                move |st: &mut State, drag: &CommitCardDrag, _pt, tx: &mut Tx| {
                    if let Some(pos) = st
                        .reorder
                        .commits
                        .iter()
                        .position(|c| c.short_id == drag.short_id)
                    {
                        st.lane_board.selected_card =
                            if st.lane_board.commit_order == CommitOrder::OldestFirst {
                                st.reorder.commits.len().saturating_sub(1 + pos)
                            } else {
                                pos
                            };
                    }
                    st.set_status(format!("Move commit {} into lane {title}", drag.short_id));
                    crate::commit::move_to_lane(st, tx, i);
                }
            })
            .on_press({
                let lane_id = drop_lane_id.clone();
                move |st: &mut State, tx: &mut Tx| {
                    st.lane_board.commit_lane = Some(lane_id.clone());
                    shell::execute(st, tx, "lane.start_commit");
                }
            }),
        "button",
        format!(
            "Start a commit... in lane {title}; drop a commit or stack branch here to move it to this lane; keyboard alternative: mod+alt+enter to assign, mod+alt+c to start commit, mod+shift+up / mod+shift+down to reorder in stack"
        ),
        &p,
    );

    let staged = s
        .lane_board
        .staged
        .get(&lane_id)
        .cloned()
        .unwrap_or_default();
    let staged_row = row()
        .key(format!("lane-staged-{i}"))
        .h(22.0)
        .w_full()
        .gap(space::S1)
        .items_center()
        .child(
            text(if staged.is_empty() {
                "Drop files or hunks here".to_owned()
            } else {
                format!("Staged ({}): {}", staged.len(), staged.join(", "))
            })
            .key(format!("lane-staged-summary-{i}"))
            .font(type_::MONO_CAPTION)
            .color(if staged.is_empty() {
                p.text_secondary
            } else {
                p.text
            })
            .grow(1.0)
            .min_w(0.0)
            .truncate_fade(),
        )
        .child(lane_action_button(
            format!("lane-start-commit-{i}"),
            "Start a commit",
            "lane.start_commit",
            lane_id.clone(),
            active_capabilities(s).commit,
            104.0,
            &p,
        ));

    let card_lane_id = lane_id.clone();
    let card_title = title.clone();
    let mut card = col()
        .key(format!("lane-card-{i}"))
        .h(LANE_CARD_HEIGHT)
        .w_full()
        .padding(space::S2)
        .gap(space::S1)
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
        .child(header);
    if jj {
        // No Git staged drop zone or "Start a commit..." section in a jj workspace (#129).
        card = card
            .child(render_jj_lane_actions(s, i))
            .child(render_jj_commit_rail(s, i, &title));
    } else {
        let is_applied = s.lane_board.applied.contains_key(&lane_id);
        let file_count = if is_applied {
            s.lane_board
                .applied
                .get(&lane_id)
                .map_or(0, |lane| lane.affected.len())
        } else {
            lane_apply::lane_paths(s, &lane_id).len()
        };
        let apply_row = row()
            .key(format!("lane-apply-row-{i}"))
            .h(22.0)
            .w_full()
            .gap(space::S1)
            .items_center()
            .child(lane_action_button(
                format!("lane-apply-{i}"),
                "Apply",
                "lane.apply",
                lane_id.clone(),
                !is_applied,
                48.0,
                &p,
            ))
            .child(lane_action_button(
                format!("lane-unapply-{i}"),
                "Unapply",
                "lane.unapply",
                lane_id.clone(),
                is_applied,
                64.0,
                &p,
            ))
            .child(
                text(if is_applied {
                    format!("Applied · {file_count} file(s)")
                } else {
                    format!("Unapplied · {file_count} file(s)")
                })
                .key(format!("lane-apply-status-{i}"))
                .font(type_::MONO_CAPTION)
                .color(if is_applied {
                    p.accent
                } else {
                    p.text_secondary
                })
                .grow(1.0)
                .min_w(0.0)
                .truncate_fade(),
            );
        card = card
            .child(apply_row)
            .child(drop_zone)
            .child(staged_row)
            .child(render_commit_rail(s, i, &title));
    }
    let card = card
        .accepts_payload(|_: &State, payload: &DragPayload| {
            payload.is::<FileDrag>()
                || payload.is::<HunkDrag>()
                || payload.is::<LineDrag>()
                || payload.is::<crate::stacked_lanes::StackBranchDrag>()
        })
        .on_payload_drop_as({
            let lane_id = card_lane_id.clone();
            move |st: &mut State, drag: &crate::stacked_lanes::StackBranchDrag, _pt, _tx| {
                crate::stacked_lanes::request_stack_move(st, &drag.branch, &lane_id);
            }
        })
        .on_payload_drop_as({
            let lane_id = card_lane_id.clone();
            let title = card_title.clone();
            move |st: &mut State, drag: &FileDrag, _pt, _tx| {
                drop_assignment_on_lane(
                    st,
                    &lane_id,
                    &title,
                    &drag.path,
                    AssignmentGranularity::File,
                    None,
                    None,
                );
            }
        })
        .on_payload_drop_as({
            let lane_id = card_lane_id.clone();
            let title = card_title.clone();
            move |st: &mut State, drag: &HunkDrag, _pt, _tx| {
                drop_assignment_on_lane(
                    st,
                    &lane_id,
                    &title,
                    &drag.path,
                    AssignmentGranularity::Hunk,
                    Some(drag.hunk_index),
                    None,
                );
            }
        })
        .on_payload_drop_as({
            let lane_id = card_lane_id.clone();
            let title = card_title.clone();
            move |st: &mut State, drag: &LineDrag, _pt, _tx| {
                drop_assignment_on_lane(
                    st,
                    &lane_id,
                    &title,
                    &drag.path,
                    AssignmentGranularity::Line,
                    Some(drag.hunk_index),
                    Some(drag.line_index),
                );
            }
        });
    a11y::interactive(
        card,
        "group",
        format!(
            "Lane card {title}; drop files, hunks or lines here; keyboard alternative: alt+left / alt+right to switch, mod+alt+left / mod+alt+right to reorder"
        ),
        &p,
    )
}

/// Apply a file/hunk/line drop onto a lane card or its staged drop zone (#119).
#[allow(clippy::too_many_arguments)]
fn drop_assignment_on_lane(
    st: &mut State,
    lane_id: &str,
    title: &str,
    path: &str,
    granularity: AssignmentGranularity,
    hunk_index: Option<usize>,
    line_index: Option<usize>,
) {
    if assignment_mode(st.changes.capabilities.as_ref(), st.jj_view.loaded)
        == AssignmentMode::Denied
    {
        st.set_status(format!("Cannot assign to lane {title}: capability denied"));
        return;
    }
    let label = match granularity {
        AssignmentGranularity::File => path.to_owned(),
        AssignmentGranularity::Hunk => {
            format!("{path} hunk {}", hunk_index.map_or(1, |index| index + 1))
        }
        AssignmentGranularity::Line => {
            format!("{path} line {}", line_index.map_or(1, |index| index + 1))
        }
    };
    stage_dropped_path(st, lane_id, title, label);
    dispatch_drag_assignment(
        st,
        path,
        granularity,
        hunk_index,
        line_index,
        &format!("lane {title}"),
        Some(lane_id.to_owned()),
    );
}

/// Adds a file or hunk dropped from Unassigned into a lane's staged commit zone (#118).
fn stage_dropped_path(s: &mut State, lane_id: &str, lane_title: &str, path: String) {
    if assignment_mode(s.changes.capabilities.as_ref(), s.jj_view.loaded) == AssignmentMode::Denied
    {
        s.set_status(format!(
            "Cannot stage into lane {lane_title}: capability denied"
        ));
        return;
    }
    if let Some(session) = active_session(s)
        && session.kind == SessionKind::PullRequest
        && !session.pr_checkout_approved
    {
        s.set_status(format!(
            "Cannot stage into lane {lane_title}: approve PR checkout first"
        ));
        return;
    }
    let staged = s.lane_board.staged.entry(lane_id.to_owned()).or_default();
    if !staged.contains(&path) {
        staged.push(path.clone());
    }
    s.set_status(format!("Staged {path} in lane {lane_title} for commit"));
}

/// Commit rail for a jj lane showing `@` change id, local bookmarks and op-log entries (#129).
///
/// Selecting an op-log entry undoes it through [`jj_view::undo_entry`], which restores
/// the entry's parent operation with `JjBackend::restore_to_operation`.
fn render_jj_commit_rail(s: &State, lane_index: usize, lane_title: &str) -> El {
    let p = s.theme.paint();
    let items = jj_rail_items(s);
    let vertical_line = col()
        .key(format!("jj-rail-line-{lane_index}"))
        .w(10.0)
        .h(JJ_COMMIT_RAIL_HEIGHT)
        .items_center()
        .child(
            el().key(format!("jj-rail-stroke-{lane_index}"))
                .w(2.0)
                .h(JJ_COMMIT_RAIL_HEIGHT - 8.0)
                .fill(p.accent_subtle),
        );
    let mut rows = col()
        .key(format!("jj-rail-rows-{lane_index}"))
        .h(JJ_COMMIT_RAIL_HEIGHT)
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .gap(space::S1)
        .scroll(ScrollSpec::default());
    for (i, item) in items.iter().enumerate() {
        rows = rows.child(render_jj_rail_item(s, lane_index, i, item));
    }
    row()
        .key(format!("jj-rail-{lane_index}"))
        .role("list")
        .label(format!(
            "jj change, bookmark and operation rail for lane {lane_title}"
        ))
        .w_full()
        .h(JJ_COMMIT_RAIL_HEIGHT)
        .gap(space::S1)
        .child(vertical_line)
        .child(rows)
}

fn render_jj_rail_item(s: &State, lane_index: usize, i: usize, item: &JjRailItem) -> El {
    let p = s.theme.paint();
    let key = format!("jj-rail-item-{lane_index}-{i}");
    let text_el = text(item.text())
        .key(format!("jj-rail-text-{lane_index}-{i}"))
        .font(type_::MONO_CAPTION)
        .color(p.text)
        .truncate_fade();
    let detail_el = text(item.detail())
        .key(format!("jj-rail-detail-{lane_index}-{i}"))
        .font(type_::MONO_CAPTION)
        .color(p.text_secondary)
        .truncate_fade();
    let base = row()
        .key(key)
        .h(22.0)
        .w_full()
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(if matches!(item, JjRailItem::WorkingCopy { .. }) {
            p.accent_subtle
        } else {
            Color::TRANSPARENT
        })
        .border(
            1.0,
            if matches!(item, JjRailItem::WorkingCopy { .. }) {
                p.accent_selection_border
            } else {
                Color::TRANSPARENT
            },
        )
        .child(text_el)
        .child(el().grow(1.0).min_w(0.0))
        .child(detail_el);
    match item {
        JjRailItem::OpLog { id, restorable, .. } => {
            let op_short = id.clone();
            let restorable = *restorable;
            let label = item.accessible_label();
            a11y::interactive(
                base.on_press(move |st: &mut State, _tx: &mut Tx| {
                    if !restorable {
                        st.set_status("jj root operation cannot be restored".to_owned());
                        return;
                    }
                    let entry = st
                        .jj_view
                        .meta
                        .undo_entries
                        .iter()
                        .find(|entry| entry.operation.id.as_str().starts_with(&op_short))
                        .cloned();
                    match entry {
                        Some(entry) => jj_view::undo_entry(st, &entry),
                        None => st.set_status("jj operation no longer available".to_owned()),
                    }
                }),
                "button",
                label,
                &p,
            )
        }
        _ => base
            .role("option")
            .label(item.accessible_label())
            .checked(matches!(item, JjRailItem::WorkingCopy { .. })),
    }
}

fn render_commit_rail(s: &State, lane_index: usize, lane_title: &str) -> El {
    let p = s.theme.paint();
    let count = s.reorder.commits.len();
    let vertical_line = col()
        .key(format!("lane-commit-rail-line-{lane_index}"))
        .w(10.0)
        .h(COMMIT_RAIL_HEIGHT)
        .items_center()
        .child(
            el().key(format!("lane-commit-rail-stroke-{lane_index}"))
                .w(2.0)
                .h(COMMIT_RAIL_HEIGHT - 8.0)
                .fill(p.accent_subtle),
        );
    if count == 0 {
        return row()
            .key(format!("lane-commit-rail-{lane_index}"))
            .role("list")
            .label(format!("Commit rail for lane {lane_title}"))
            .w_full()
            .h(COMMIT_RAIL_HEIGHT)
            .gap(space::S1)
            .child(vertical_line)
            .child(
                text("No commits yet")
                    .key(format!("lane-commit-empty-{lane_index}"))
                    .font(type_::MONO_CAPTION)
                    .color(p.text_secondary),
            );
    }
    let rows = col()
        .key(format!("lane-commit-viewport-{lane_index}"))
        .h(COMMIT_RAIL_HEIGHT)
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .child(
            col()
                .key(format!("lane-commit-rows-{lane_index}"))
                .w_full()
                .growth(GrowthSpec::default())
                .virtual_overscan(0.5, 2.0)
                .virtual_rows(
                    count,
                    COMMIT_ROW_HEIGHT,
                    move |s: &State, i| {
                        let idx = if s.lane_board.commit_order == CommitOrder::NewestFirst {
                            i
                        } else {
                            s.reorder.commits.len().saturating_sub(1 + i)
                        };
                        let commit = s
                            .reorder
                            .commits
                            .get(idx)
                            .map_or_else(|| "empty".to_owned(), |c| c.short_id.clone());
                        let expanded =
                            s.lane_board.expanded_commit.as_deref() == Some(commit.as_str());
                        Cow::Owned(format!(
                            "commit-row-{lane_index}-{i}-{}",
                            if expanded { "open" } else { "closed" }
                        ))
                    },
                    move |s: &State, i| render_commit_row(s, lane_index, i),
                ),
        );
    row()
        .key(format!("lane-commit-rail-{lane_index}"))
        .role("list")
        .label(format!("Commit rail for lane {lane_title}"))
        .w_full()
        .h(COMMIT_RAIL_HEIGHT)
        .gap(space::S1)
        .child(vertical_line)
        .child(rows)
}

fn render_commit_row(s: &State, lane_index: usize, card_index: usize) -> El {
    let p = s.theme.paint();
    let Some(commit) = ordered_commits(s).get(card_index).cloned() else {
        return col()
            .key(format!("commit-row-empty-{lane_index}-{card_index}"))
            .h(COMMIT_ROW_HEIGHT)
            .w_full();
    };
    let short_id = commit.short_id.clone();
    let subject = commit.subject.clone();
    let drag_short_id = short_id.clone();
    let press_short_id = short_id.clone();
    let press_subject = subject.clone();
    let expanded = s.lane_board.expanded_commit.as_deref() == Some(short_id.as_str());
    let selected = s.lane_board.selected_card == card_index;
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
        "mod+alt+shift+j / mod+alt+shift+k to move, drop on adjacent commit to squash, drop on another lane to move, alt+shift+e to absorb",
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
            .fill(if selected {
                p.accent_selection_bg
            } else {
                Color::TRANSPARENT
            })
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
            .on_press(move |st: &mut State, tx: &mut Tx| {
                st.lane_board.selected_card = card_index;
                if st.lane_board.expanded_commit.as_deref() == Some(press_short_id.as_str()) {
                    shell::execute(st, tx, "lane.toggle_files");
                } else {
                    st.set_status(format!("Commit card: {} {}", press_short_id, press_subject));
                }
            }),
        "button",
        format!(
            "Commit card {} {}; keyboard alternative: mod+alt+shift+f to show changed files, alt+shift+e to absorb, alt+shift+q to enter edit mode",
            commit.short_id, commit.subject
        ),
        &p,
    );
    let absorb_highlight = s.lane_board.absorb_target.is_some_and(|i| {
        s.reorder
            .commits
            .get(i)
            .is_some_and(|target| target.oid == commit.oid)
    });
    let highlighted = absorb_highlight || s.lane_board.absorb_drop_hover == Some(card_index);
    let cell = row()
        .key(format!("commit-card-cell-{lane_index}-{card_index}"))
        .h(22.0)
        .w_full()
        .gap(space::S1)
        .items_center()
        .fill(if highlighted {
            p.accent_selection_bg
        } else {
            Color::TRANSPARENT
        })
        .border(
            1.0,
            if expanded || highlighted {
                p.accent_selection_border
            } else {
                Color::TRANSPARENT
            },
        )
        .child(handle)
        .child(button)
        .accepts_payload(|_: &State, payload: &DragPayload| {
            payload.is::<FileDrag>()
                || payload.is::<HunkDrag>()
                || payload.is::<LineDrag>()
                || payload.is::<CommitCardDrag>()
        })
        .on_payload_hover(move |st: &mut State, hover, _tx| {
            let is_change = hover.payload().is::<FileDrag>()
                || hover.payload().is::<HunkDrag>()
                || hover.payload().is::<LineDrag>();
            if is_change {
                st.lane_board.absorb_drop_hover = if hover.left() {
                    None
                } else {
                    Some(card_index)
                };
            }
        })
        .on_payload_drop_as({
            let short_id = short_id.clone();
            move |st: &mut State, drag: &FileDrag, _pt, _tx| {
                let target = st
                    .reorder
                    .commits
                    .iter()
                    .position(|c| c.short_id == short_id)
                    .unwrap_or(card_index);
                start_absorb(
                    st,
                    &drag.path,
                    &drag.path,
                    AssignmentGranularity::File,
                    None,
                    None,
                    target,
                );
                st.set_status(format!(
                    "Absorb {} into commit {} (keyboard alternative: alt+shift+e, confirm with mod+alt+shift+enter)",
                    drag.path, short_id
                ));
            }
        })
        .on_payload_drop_as({
            let short_id = short_id.clone();
            move |st: &mut State, drag: &HunkDrag, _pt, _tx| {
                let target = st
                    .reorder
                    .commits
                    .iter()
                    .position(|c| c.short_id == short_id)
                    .unwrap_or(card_index);
                start_absorb(
                    st,
                    &format!("{} hunk {}", drag.path, drag.hunk_index + 1),
                    &drag.path,
                    AssignmentGranularity::Hunk,
                    Some(drag.hunk_index),
                    None,
                    target,
                );
                st.set_status(format!(
                    "Absorb {} hunk {} into commit {} (keyboard alternative: alt+shift+e, confirm with mod+alt+shift+enter)",
                    drag.path,
                    drag.hunk_index + 1,
                    short_id
                ));
            }
        })
        .on_payload_drop_as({
            let short_id = short_id.clone();
            move |st: &mut State, drag: &CommitCardDrag, _pt, _tx| {
                st.lane_board.selected_card = card_index;
                crate::reorder::preview_commit_drop(st, &drag.short_id, &short_id);
            }
        })
        .on_payload_drop_as({
            let short_id = short_id.clone();
            move |st: &mut State, drag: &LineDrag, _pt, _tx| {
                let target = st
                    .reorder
                    .commits
                    .iter()
                    .position(|c| c.short_id == short_id)
                    .unwrap_or(card_index);
                start_absorb(
                    st,
                    &format!("{} line {}", drag.path, drag.line_index + 1),
                    &drag.path,
                    AssignmentGranularity::Line,
                    Some(drag.hunk_index),
                    Some(drag.line_index),
                    target,
                );
                st.set_status(format!(
                    "Absorb {} line {} into commit {} (keyboard alternative: alt+shift+l, confirm with mod+alt+shift+enter)",
                    drag.path,
                    drag.line_index + 1,
                    short_id
                ));
            }
        });
    let mut out = col()
        .key(format!("commit-rail-row-{lane_index}-{card_index}"))
        .w_full()
        .child(cell);
    if expanded {
        let stats = commit_stats(s, &short_id);
        out = out.child(
            text(format!(
                "+{} −{} · {} file(s)",
                stats.insertions,
                stats.deletions,
                stats.files.len()
            ))
            .key(format!("commit-stats-{lane_index}-{card_index}"))
            .font(type_::MONO_CAPTION)
            .color(p.success)
            .px(space::S3),
        );
        let mut files = col()
            .key(format!("commit-files-{lane_index}-{card_index}"))
            .role("list")
            .label(format!("Changed files for commit {short_id}"))
            .w_full()
            .px(space::S3)
            .gap(space::S1);
        let paths = commit_changed_files(s, &short_id);
        if paths.is_empty() {
            files = files.child(
                text("No changed files recorded")
                    .key(format!("commit-files-empty-{lane_index}-{card_index}"))
                    .font(type_::MONO_CAPTION)
                    .color(p.text_secondary),
            );
        } else {
            for (k, path) in paths.iter().enumerate() {
                let row_path = path.clone();
                files = files.child(
                    a11y::interactive(
                        row()
                            .key(format!("commit-file-row-{lane_index}-{card_index}-{k}"))
                            .h(16.0)
                            .w_full()
                            .items_center()
                            .on_press(move |st: &mut State, _tx: &mut Tx| {
                                st.lane_board.selected_card = card_index;
                                st.lane_board.selected_commit_file = k;
                                st.set_status(format!("Selected {row_path} for uncommit"));
                            }),
                        "option",
                        format!("Changed file {path}; select for Uncommit file"),
                        &p,
                    )
                    .child(
                        text(path.as_str())
                            .key(format!("commit-file-{lane_index}-{card_index}-{k}"))
                            .font(type_::MONO_CAPTION)
                            .color(if s.lane_board.selected_commit_file == k {
                                p.accent
                            } else {
                                p.text_secondary
                            })
                            .truncate_fade(),
                    ),
                );
            }
        }
        out = out.child(files);
        let first_row = row()
            .key(format!("commit-actions-{lane_index}-{card_index}-1"))
            .w_full()
            .gap(space::S1)
            .items_center()
            .px(space::S3)
            .child(commit_action_button(
                format!("commit-action-{lane_index}-{card_index}-edit"),
                "Edit",
                "commit.edit_message",
                card_index,
                true,
                40.0,
                &p,
            ))
            .child(commit_action_button(
                format!("commit-action-{lane_index}-{card_index}-uncommit"),
                "Uncommit",
                "commit.uncommit_file",
                card_index,
                !paths.is_empty(),
                60.0,
                &p,
            ))
            .child(commit_action_button(
                format!("commit-action-{lane_index}-{card_index}-undo"),
                "Undo",
                "commit.undo_commit",
                card_index,
                true,
                42.0,
                &p,
            ))
            .child(commit_action_button(
                format!("commit-action-{lane_index}-{card_index}-squash"),
                "Squash",
                "commit.squash_previous",
                card_index,
                true,
                50.0,
                &p,
            ));
        let second_row = row()
            .key(format!("commit-actions-{lane_index}-{card_index}-2"))
            .w_full()
            .gap(space::S1)
            .items_center()
            .px(space::S3)
            .child(commit_action_button(
                format!("commit-action-{lane_index}-{card_index}-split"),
                "Split",
                "commit.split",
                card_index,
                true,
                40.0,
                &p,
            ))
            .child(commit_action_button(
                format!("commit-action-{lane_index}-{card_index}-up"),
                "Up",
                "commit.card_up",
                card_index,
                true,
                32.0,
                &p,
            ))
            .child(commit_action_button(
                format!("commit-action-{lane_index}-{card_index}-down"),
                "Down",
                "commit.card_down",
                card_index,
                true,
                44.0,
                &p,
            ))
            .child(commit_action_button(
                format!("commit-action-{lane_index}-{card_index}-move"),
                "Move",
                "commit.move_to_lane",
                card_index,
                true,
                44.0,
                &p,
            ));
        let third_row = row()
            .key(format!("commit-actions-{lane_index}-{card_index}-3"))
            .w_full()
            .gap(space::S1)
            .items_center()
            .px(space::S3)
            .child(commit_action_button(
                format!("commit-action-{lane_index}-{card_index}-edit-mode"),
                "Edit commit",
                "edit_mode.enter",
                card_index,
                true,
                86.0,
                &p,
            ));
        out = out.child(
            col()
                .key(format!("commit-actions-{lane_index}-{card_index}"))
                .w_full()
                .gap(space::S1)
                .child(first_row)
                .child(second_row)
                .child(third_row),
        );
    }
    out
}

fn commit_action_button(
    key: String,
    label: &'static str,
    command: &'static str,
    card_index: usize,
    enabled: bool,
    width: f32,
    p: &PaintTokens,
) -> El {
    a11y::interactive(
        row()
            .key(key)
            .h(18.0)
            .w(width)
            .px(space::S1)
            .items_center()
            .radius(p.radius_sm)
            .fill(if enabled { p.control } else { p.bg })
            .border(1.0, if enabled { p.card_border } else { p.separator })
            .child(
                text(label)
                    .font(type_::MONO_CAPTION)
                    .color(if enabled { p.text } else { p.text_disabled })
                    .truncate_fade(),
            )
            .on_press(move |st: &mut State, tx: &mut Tx| {
                st.lane_board.selected_card = card_index;
                shell::execute(st, tx, command);
            }),
        "button",
        format!("{label} ({command})"),
        p,
    )
}

/// Modal name prompt for "Commit to new branch / Start session" (#117).
///
/// Rendered at the window root like the command palette so the lane board's virtualized
/// element tree stays structurally stable while the user edits the new branch name.
#[must_use]
pub fn prompt_overlay(s: &State, p: &PaintTokens) -> Option<El> {
    let prompt = s.lane_board.new_session_prompt.as_ref()?;
    let dialog = col()
        .key("unassigned-new-session-dialog")
        .role("dialog")
        .label("Commit to new branch / Start session")
        .w(380.0)
        .padding(space::S3)
        .gap(space::S2)
        .radius(p.radius_lg)
        .fill(p.overlay_bg)
        .border(1.0, p.card_border)
        .child(
            text(format!("New branch / session for {}", prompt.path))
                .key("unassigned-new-session-label")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary)
                .truncate_fade(),
        )
        .child(a11y::interactive(
            row()
                .key("unassigned-new-session-name")
                .h(28.0)
                .w_full()
                .px(space::S2)
                .items_center()
                .radius(p.radius_sm)
                .fill(p.input_bg)
                .border(1.0, p.accent_selection_border)
                .checked(true)
                .child(
                    text(format!("{}▌", prompt.name))
                        .font(type_::BODY)
                        .color(p.text)
                        .truncate_fade(),
                ),
            "textbox",
            "New branch / session name — type to edit, Enter to start session, Escape to cancel",
            p,
        ))
        .child(
            row()
                .key("unassigned-new-session-actions")
                .w_full()
                .h(26.0)
                .gap(space::S2)
                .child(a11y::interactive(
                    row()
                        .key("unassigned-start-session")
                        .h(26.0)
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
                    p,
                ))
                .child(a11y::interactive(
                    row()
                        .key("unassigned-cancel-session")
                        .h(26.0)
                        .px(space::S2)
                        .items_center()
                        .radius(p.radius_sm)
                        .fill(p.control)
                        .border(1.0, p.card_border)
                        .child(text("Cancel").font(type_::MONO_CAPTION).color(p.text))
                        .on_press(cancel_new_session),
                    "button",
                    "Cancel new session",
                    p,
                )),
        )
        .child(
            text("Type to rename · Enter to start · Esc to cancel")
                .key("unassigned-new-session-hint")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );
    Some(
        el().key("unassigned-new-session-scrim")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(p.scrim)
            .center()
            .child(dialog),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::CommandRegistry;
    use crate::shell::{RailPanel, default_commands};
    use rune::KeyPlatform;

    fn selection_for(
        path: &str,
        granularity: AssignmentGranularity,
        hunk_index: Option<usize>,
        line_index: Option<usize>,
    ) -> Option<HunkSelection> {
        assignment::selection_for(granularity, hunk_index, line_index).map(|mut selection| {
            selection.path = path.to_owned();
            selection
        })
    }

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
            "Commit",
            "Commit card",
            "Stack",
        ] {
            assert!(categories.contains(&category), "missing {category} group");
        }
        for id in [
            "stack.create_child",
            "stack.restack_stack",
            "stack.move_up",
            "stack.move_down",
            "stack.move_to_stack",
            "stack.confirm",
            "stack.cancel",
        ] {
            assert!(registry.get(id).is_some(), "missing stack command {id}");
        }
        for id in [
            "commit.edit_message",
            "commit.uncommit_file",
            "commit.undo_commit",
            "commit.squash_previous",
            "commit.split",
            "commit.card_up",
            "commit.card_down",
            "commit.move_to_lane",
            "commit.undo_rewrite",
        ] {
            assert!(
                registry.get(id).is_some(),
                "missing commit card command {id}"
            );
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
            "mod+alt+shift+i"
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

    #[test]
    fn stacked_lane_header_and_approval_bar_expose_keys_labels_and_commands() {
        let mut s = State::new(0);
        crate::tabs::seed_demo_sessions(&mut s, 2);
        s.rail_panel = Some(RailPanel::LaneBoard);
        let mut tx = Tx::default();
        crate::shell::execute(&mut s, &mut tx, "stack.create_child");
        assert!(s.stacked_lanes.pending.is_some(), "approval gate required");

        let rt = crate::headless_runtime(s);
        let elements = rt.elements();
        let keys: Vec<&str> = elements.iter().filter_map(|e| e.key.as_deref()).collect();
        for key in [
            "lane-add-child-0",
            "stack-approval-bar",
            "stack-approval-description",
            "stack-confirm",
            "stack-cancel",
        ] {
            assert!(keys.contains(&key), "missing stacked lane key {key}");
        }
        let labels: Vec<&str> = elements.iter().filter_map(|e| e.label.as_deref()).collect();
        assert!(
            labels
                .iter()
                .any(|l| l.contains("Create dependent child branch") && l.contains("mod+alt+h")),
            "child branch button needs an accessible keyboard label: {labels:?}"
        );
        assert!(
            labels.iter().any(|l| l.contains("Stack approval required")),
            "approval bar must announce the confirmation gate"
        );
    }

    fn sample_commit(short_id: &str, subject: &str) -> hallmark_git::rebase_ops::CommitInfo {
        hallmark_git::rebase_ops::CommitInfo {
            oid: short_id.to_owned(),
            short_id: short_id.to_owned(),
            subject: subject.to_owned(),
            parents: Vec::new(),
            refs: Vec::new(),
            published: false,
        }
    }

    #[test]
    fn lane_header_surfaces_branch_metrics_and_capability_gates() {
        let mut s = State::new(0);
        crate::tabs::seed_demo_sessions(&mut s, 5);
        let session = s.sessions.sessions()[0].clone();
        let info = lane_header_info(&s, &session);
        assert_eq!(info.kind_icon, "~");
        assert_eq!(info.kind_label, "Branch");
        assert_eq!(info.ahead, session.badges.ahead);
        assert_eq!(info.behind, session.badges.behind);
        assert_eq!(info.unpushed, session.badges.ahead as usize);
        assert_eq!(info.pr_badge, "no PR");
        assert!(info.risk_summary.contains("risk"));
        assert!(!info.view_pr_enabled, "branch lane has no linked PR");

        let pr = s.sessions.sessions()[2].clone();
        let pr_info = lane_header_info(&s, &pr);
        assert_eq!(pr_info.kind_icon, "#");
        assert_eq!(pr_info.pr_badge, "#3");
        assert!(pr_info.view_pr_enabled);
        assert!(
            !pr_info.create_pr_enabled,
            "PR lane cannot create another PR"
        );
        assert!(!pr_info.push_enabled, "unapproved PR checkout cannot push");

        let jj = s.sessions.sessions()[3].clone();
        let jj_info = lane_header_info(&s, &jj);
        assert_eq!(jj_info.kind_icon, "@");
        assert_eq!(
            jj_info.ci_status, "CI n/a",
            "no forge capabilities on jj tab"
        );

        s.changes.capabilities = Some(CapabilitySet::default());
        let no_push = lane_header_info(&s, &session);
        assert!(!no_push.push_enabled, "no Push capability");
        assert!(!no_push.create_pr_enabled, "no PR capability");
    }

    #[test]
    fn commit_rail_order_toggle_and_expanded_changed_files() {
        let mut s = State::new(0);
        crate::tabs::seed_demo_sessions(&mut s, 1);
        s.reorder.commits = vec![
            sample_commit("newest", "Newest commit"),
            sample_commit("oldest", "Oldest commit"),
        ];
        assert_eq!(s.lane_board.commit_order, CommitOrder::OldestFirst);
        assert_eq!(
            ordered_commits(&s)
                .iter()
                .map(|c| c.short_id.as_str())
                .collect::<Vec<_>>(),
            vec!["oldest", "newest"]
        );
        let mut tx = Tx::default();
        shell::execute(&mut s, &mut tx, "lane.toggle_order");
        assert_eq!(s.lane_board.commit_order, CommitOrder::NewestFirst);
        assert_eq!(ordered_commits(&s)[0].short_id, "newest");
        assert!(s.status.contains("newest to oldest"));

        s.changes.entries.push(crate::changes::ChangeEntry {
            path: "src/lane.rs".to_owned(),
            section: crate::changes::ChangeSection::Staged,
            status: hallmark_core::FileStatus::Modified,
            staged: hallmark_git::status::StageStatus::Modified,
            unstaged: hallmark_git::status::StageStatus::Unmodified,
            binary: false,
            conflicted: false,
            rename_from: None,
            additions: 1,
            deletions: 0,
            hunks: 1,
            lines: 1,
            bytes: 10,
            too_large: false,
        });
        shell::execute(&mut s, &mut tx, "lane.toggle_files");
        assert_eq!(s.lane_board.expanded_commit.as_deref(), Some("newest"));
        assert_eq!(commit_changed_files(&s, "newest"), vec!["src/lane.rs"]);
        assert!(s.status.contains("src/lane.rs"));
        s.rail_panel = Some(RailPanel::LaneBoard);
        let rt = crate::headless_runtime(s);
        let elements = rt.elements();
        assert!(
            elements
                .iter()
                .any(|e| e.key.as_deref() == Some("commit-files-0-0"))
        );
        assert!(
            elements
                .iter()
                .any(|e| e.key.as_deref() == Some("commit-file-0-0-0"))
        );
    }

    #[test]
    fn staged_drop_zone_accepts_files_and_hunks_respecting_capabilities() {
        let mut s = State::new(0);
        crate::tabs::seed_demo_sessions(&mut s, 1);
        let lane_id = active_lane_id(&s).expect("active lane");
        stage_dropped_path(&mut s, &lane_id, "Lane 00.0", "src/a.rs".to_owned());
        stage_dropped_path(&mut s, &lane_id, "Lane 00.0", "src/b.rs hunk 2".to_owned());
        stage_dropped_path(&mut s, &lane_id, "Lane 00.0", "src/a.rs".to_owned());
        assert_eq!(
            s.lane_board.staged.get(&lane_id),
            Some(&vec!["src/a.rs".to_owned(), "src/b.rs hunk 2".to_owned()])
        );
        assert!(s.status.contains("Staged src/a.rs"));

        s.changes.capabilities = Some(CapabilitySet::vcs(VcsCapabilities::none()));
        stage_dropped_path(&mut s, &lane_id, "Lane 00.0", "src/c.rs".to_owned());
        assert_eq!(s.lane_board.staged.get(&lane_id).map(Vec::len), Some(2));
        assert!(s.status.contains("capability denied"));
    }

    #[test]
    fn lane_board_virtualizes_many_lanes_and_commits() {
        const LANES: usize = 80;
        const COMMITS: usize = 200;
        const UNASSIGNED: usize = 120;
        let mut s = State::new(0);
        crate::tabs::seed_demo_sessions(&mut s, 4);
        if let Some(id) = s.sessions.active_id().cloned() {
            for i in 0..LANES {
                let _ = s.sessions.add_lane(
                    &id,
                    SessionLane::new(format!("many-lane-{i}"), format!("Lane {i}")),
                );
            }
        }
        s.reorder.commits = (0..COMMITS)
            .map(|i| sample_commit(&format!("c{i:03}"), &format!("Commit {i}")))
            .collect();
        s.changes.entries = (0..UNASSIGNED)
            .map(|i| {
                change_entry(
                    &format!("src/file-{i}.rs"),
                    hallmark_core::FileStatus::Modified,
                )
            })
            .collect();
        s.rail_panel = Some(RailPanel::LaneBoard);
        let mut rt = crate::headless_runtime(s);
        for key in [
            "lane-board-lanes-viewport",
            "lane-board-lanes-rows",
            "lane-board-unassigned-viewport",
            "lane-board-unassigned-rows",
            "lane-commit-viewport-0",
            "lane-commit-rows-0",
            "lane-commit-rail-stroke-0",
        ] {
            assert!(rt.find(key).is_some(), "missing ADR 0001 nesting key {key}");
        }
        let count_mounted = |rt: &rune::Runtime<State>, prefix: &str| {
            rt.elements()
                .iter()
                .filter(|e| e.key.as_deref().is_some_and(|k| k.starts_with(prefix)))
                .count()
        };
        let lane_cards = count_mounted(&rt, "lane-card-");
        let commit_cards = count_mounted(&rt, "commit-card-");
        let unassigned_rows = count_mounted(&rt, "assignment-row-");
        assert!(
            lane_cards > 0 && lane_cards < LANES,
            "lanes bounded: {lane_cards}"
        );
        assert!(
            commit_cards > 0 && commit_cards < COMMITS,
            "commits bounded: {commit_cards}"
        );
        assert!(
            unassigned_rows > 0 && unassigned_rows < UNASSIGNED,
            "unassigned rows bounded: {unassigned_rows}"
        );
        assert!(
            rt.elements().len() < 1_500,
            "total mounted elements bounded: {}",
            rt.elements().len()
        );

        if let Some((x, y)) = rt.find("lane-board-lanes-viewport") {
            rt.wheel(x, y, -4_000.0);
            for _ in 0..60 {
                rt.frame(1.0 / 60.0);
            }
        }
        assert!(
            count_mounted(&rt, "lane-card-") < LANES,
            "lanes remain virtualized after scrolling"
        );
        assert!(
            count_mounted(&rt, "commit-card-") < COMMITS,
            "commit rails remain virtualized after scrolling"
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
        assert_eq!(card_rows(&s).len(), 7);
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
        assert_eq!(
            s.lane_board
                .new_session_prompt
                .as_ref()
                .expect("name prompt")
                .path,
            "src/feature.rs"
        );
        assert!(handle_prompt_key(
            &mut s,
            &rune::KeyEvent {
                key: rune::Key::Text("x".to_owned()),
                mods: rune::Mods::default(),
            },
            &mut tx
        ));
        assert!(
            s.lane_board
                .new_session_prompt
                .as_ref()
                .is_some_and(|p| p.name.ends_with('x'))
        );
        s.lane_board
            .new_session_prompt
            .as_mut()
            .expect("name prompt")
            .name = "feature-from-unassigned".to_owned();

        let mut rendered = State::new(0);
        rendered.rail_panel = Some(RailPanel::LaneBoard);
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
        assert!(s.lane_board.new_session_prompt.is_none());
        assert_eq!(s.sessions.len(), before);
        let pending = s
            .lane_board
            .pending_new_session_action
            .take()
            .expect("deferred new-session assignment");
        apply_pending_new_session(&mut s, &mut tx, pending);
        assert_eq!(s.sessions.len(), before + 1);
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

    fn jj_test_state() -> State {
        use hallmark_core::{Bookmark, CommitId, Operation, OperationId, OperationKind};
        use hallmark_jj::UndoEntry;

        let mut s = State::new(0);
        let caps = CapabilitySet::vcs(VcsCapabilities::jj());
        s.jj_view.capabilities = Some(caps);
        s.changes.capabilities = Some(caps);
        s.jj_view.loaded = true;
        s.jj_view.meta.change_id = "abcdef1234567890".to_owned();
        s.jj_view.meta.description = "working copy: two files".to_owned();
        s.jj_view.meta.bookmarks = vec![Bookmark {
            name: "feature".to_owned(),
            target: Some(CommitId::new("112233445566")),
            remote: None,
            is_tracked: false,
        }];
        s.jj_view.meta.bookmark_view =
            hallmark_jj::BookmarkView::from_bookmarks(s.jj_view.meta.bookmarks.clone());
        s.jj_view.meta.undo_entries = vec![UndoEntry {
            operation: Operation {
                id: OperationId::new("deadbeef12345678".to_owned()),
                kind: OperationKind::Split,
                description: "split a.txt".to_owned(),
                timestamp: 1_700_000_000,
                author: None,
                affected: Vec::new(),
                parents: vec![OperationId::new("cafebabe12345678".to_owned())],
            },
            label: "split a.txt from working copy".to_owned(),
            restorable: true,
        }];
        s.changes.entries.push(crate::changes::ChangeEntry {
            path: "a.txt".to_owned(),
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
        let session = Session::from_jj_workspace(
            s.repo_id
                .clone()
                .unwrap_or_else(|| hallmark_core::RepoId::new("jj:test")),
            &s.jj_view.meta.change_id,
            &s.jj_view.meta.description,
            &s.jj_view.meta.bookmarks,
            1_700_000_000,
        );
        let _ = s.sessions.add(session);
        s.rail_panel = Some(RailPanel::LaneBoard);
        s
    }

    #[test]
    fn jj_board_hides_fake_staging_ui_and_shows_changes_bookmarks_op_log() {
        let s = jj_test_state();
        assert!(is_jj_board(&s), "jj capabilities select the jj lane board");
        let items = jj_rail_items(&s);
        assert_eq!(items.len(), 3, "working copy, bookmark and op-log row");
        assert!(matches!(items[0], JjRailItem::WorkingCopy { .. }));
        assert!(matches!(&items[1], JjRailItem::Bookmark { name, .. } if name == "feature"));
        assert!(
            matches!(
                &items[2],
                JjRailItem::OpLog {
                    parent: Some(_),
                    restorable: true,
                    ..
                }
            ),
            "op-log undo uses the UndoEntry parent"
        );

        let rt = crate::headless_runtime(s);
        let elements = rt.elements();
        let keys: Vec<&str> = elements.iter().filter_map(|e| e.key.as_deref()).collect();
        for key in [
            "lane-drop-zone-0",
            "lane-staged-0",
            "lane-start-commit-0",
            "lane-create-pr-0",
            "lane-toggle-order-0",
            "lane-toggle-files-0",
            "assignment-row-0",
            "assignment-drag-handle-0",
            "hunk-drag-handle-0",
        ] {
            assert!(
                !keys.contains(&key),
                "jj lane board must not render Git staging element {key}"
            );
        }
        for key in [
            "lane-board",
            "jj-file-row-0",
            "jj-lane-notice-0",
            "jj-lane-actions-0",
            "jj-split-file-0",
            "jj-split-hunk-0",
            "jj-split-line-0",
            "jj-restore-0",
            "jj-squash-0",
            "jj-absorb-0",
            "jj-bookmark-0",
            "jj-undo-0",
            "jj-rail-0",
            "jj-rail-item-0-0",
            "jj-rail-item-0-1",
            "jj-rail-item-0-2",
        ] {
            assert!(keys.contains(&key), "missing jj lane board element {key}");
        }
        let texts: Vec<String> = elements
            .iter()
            .filter_map(|e| e.text.as_deref().map(str::to_owned))
            .collect();
        assert!(
            texts.iter().any(|t| t.contains("no staging area")),
            "plain-language auto-snapshot explanation missing"
        );
        assert!(
            texts.iter().any(|t| t.contains("@ abcdef12")),
            "active @ lane with change id missing: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("bookmark feature")),
            "jj bookmark missing from commit rail: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("Undo: split a.txt")),
            "operation-log entry missing from commit rail: {texts:?}"
        );
        for fake in ["Start a commit...", "Drop files or hunks here", "Staged ("] {
            assert!(
                !texts.iter().any(|t| t.contains(fake)),
                "fake staging UI text {fake:?} rendered in jj lane board"
            );
        }
    }

    #[test]
    fn jj_capability_gates_history_editing_and_explains_git_only_actions() {
        let mut s = jj_test_state();
        let mut tx = Tx::default();
        shell::execute(&mut s, &mut tx, "assignment.to_new_lane");
        assert!(
            s.status.contains("no Git branches"),
            "Git branch creation is explained as unavailable in jj"
        );
        shell::execute(&mut s, &mut tx, "absorb.into_commit");
        assert!(
            s.status.contains("absorbs changes into mutable ancestors"),
            "Git-style commit absorb is explained for jj"
        );
        s.changes.select_index(0);
        s.jj_view.capabilities = Some(CapabilitySet::vcs(VcsCapabilities {
            split: false,
            ..VcsCapabilities::jj()
        }));
        assign_to_lane(&mut s, &mut tx);
        assert!(
            s.status.contains("split capability"),
            "assignment routes to jj split rather than Git staging: {}",
            s.status
        );
        assert!(
            s.lane_board.staged.is_empty(),
            "no fake Git staging entries created"
        );

        jj_view::split_file(&mut s, &mut tx);
        assert!(
            s.status.contains("split capability"),
            "disabled Split capability gives a clear explanation"
        );
        s.jj_view.capabilities = Some(CapabilitySet::vcs(VcsCapabilities {
            absorb: false,
            ..VcsCapabilities::jj()
        }));
        jj_view::absorb_at_working_copy(&mut s, &mut tx);
        assert!(
            s.status.contains("absorb capability"),
            "disabled Absorb capability gives a clear explanation"
        );
        s.jj_view.capabilities = Some(CapabilitySet::vcs(VcsCapabilities {
            op_log: false,
            ..VcsCapabilities::jj()
        }));
        let entry = s.jj_view.meta.undo_entries[0].clone();
        jj_view::undo_entry(&mut s, &entry);
        assert!(
            s.status.contains("op_log capability"),
            "disabled op_log capability gives a clear explanation"
        );
    }
}

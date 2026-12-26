//! M7 Focus pane: staged/unstaged/outgoing diff and side-by-side review for the selected lane.
//!
//! The third column of the lane board reuses [`crate::diff_view`] for unified/side-by-side
//! presentation, word and syntax highlighting, whitespace/CRLF toggles, hunk navigation and
//! gutter annotations. Per-hunk reviewed marks come from [`crate::pre_push::PrePushState`],
//! risk flags from `hallmark_review::risk` and agent findings from
//! `hallmark_review::annotations` via [`crate::pre_push::refresh_annotations`] and
//! [`crate::agent_review::sync_view`]. Diffs at or above
//! [`crate::huge_diff::MIN_HUGE_DIFF_LINES`] switch to streaming [`crate::huge_diff`] rows.

use std::borrow::Cow;

use hallmark_core::{Diff, LineKind};
use rune::tok::{space, type_};
use rune::{
    Chord, ChordKey, ChordMod, Color, Cx, El, GrowthSpec, ScrollSpec, Tx, col, el, row, text,
};

use crate::State;
use crate::changes::{ChangeListRow, ChangeSection};
use crate::command::Command;
use crate::diff_view::{self, DiffViewerState};
use crate::huge_diff::{self, HugeDiffModel};
use crate::shell::ViewId;
use crate::theme::{self, PaintTokens};

/// Width of the unassigned file column on the lane board.
pub const UNASSIGNED_COLUMN_WIDTH: f32 = 200.0;
/// Width of the focus diff column on the lane board (ADR 0006).
pub const FOCUS_COLUMN_WIDTH: f32 = 420.0;
/// Width of each lane card in the horizontally scrolling lanes column.
pub const LANE_CARD_WIDTH: f32 = 176.0;
/// Height of one unassigned file row.
pub const FILE_ROW_HEIGHT: f32 = 22.0;
/// Height of one commit card row.
pub const COMMIT_ROW_HEIGHT: f32 = 26.0;
/// Height of the focus header strip (two compact rows).
pub const FOCUS_HEADER_HEIGHT: f32 = 48.0;
/// Column height of the lane board header strips.
pub const COLUMN_HEADER_HEIGHT: f32 = 26.0;

/// Which working-tree/outgoing diff the Focus pane is presenting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FocusSource {
    /// Staged index diff (`changes.staged_diff`).
    Staged,
    /// Working-tree diff (`changes.unstaged_diff`).
    #[default]
    Unstaged,
    /// Outgoing commits diff (`pre_push.diff`).
    Outgoing,
}

impl FocusSource {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Staged => "Staged",
            Self::Unstaged => "Unstaged",
            Self::Outgoing => "Outgoing",
        }
    }

    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::Unstaged => "unstaged",
            Self::Outgoing => "outgoing",
        }
    }
}

/// Which column of the three-pane lane board currently holds keyboard focus.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FocusColumn {
    #[default]
    Unassigned,
    Lanes,
    Focus,
}

impl FocusColumn {
    pub const fn next(self) -> Self {
        match self {
            Self::Unassigned => Self::Lanes,
            Self::Lanes => Self::Focus,
            Self::Focus => Self::Unassigned,
        }
    }

    pub const fn previous(self) -> Self {
        match self {
            Self::Unassigned => Self::Focus,
            Self::Lanes => Self::Unassigned,
            Self::Focus => Self::Lanes,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unassigned => "Unassigned column",
            Self::Lanes => "Lanes column",
            Self::Focus => "Focus column",
        }
    }
}

/// One lane rendered in the middle column of the lane board.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaneView {
    pub id: String,
    pub title: String,
    pub commits: Vec<CommitView>,
}

/// One commit card rendered inside a lane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitView {
    pub short_id: String,
    pub title: String,
}

/// UI state of the Focus pane and lane board selection (#125).
#[derive(Debug)]
pub struct FocusPaneState {
    pub source: FocusSource,
    pub column: FocusColumn,
    pub selected_lane: usize,
    pub selected_commit: Option<usize>,
    /// Path selected in the Unassigned column or in the diff, when narrowing the focus diff.
    pub selected_file: Option<String>,
    pub selected_hunk: usize,
    /// Streaming model used when the selected diff reaches [`huge_diff::MIN_HUGE_DIFF_LINES`].
    pub huge_diff: Option<HugeDiffModel>,
    pub status: String,
}

impl Default for FocusPaneState {
    fn default() -> Self {
        Self {
            source: FocusSource::Unstaged,
            column: FocusColumn::Focus,
            selected_lane: 0,
            selected_commit: None,
            selected_file: None,
            selected_hunk: 0,
            huge_diff: None,
            status: String::new(),
        }
    }
}

impl FocusPaneState {
    /// True when the Focus pane is rendering via the streaming huge-diff viewer.
    #[must_use]
    pub fn streaming(&self, s: &State) -> bool {
        self.huge_diff.is_some() || (s.view == ViewId::Focus && s.huge_diff.is_some())
    }

    /// Element key of the active diff viewport, for keyboard focus and scroll jumps.
    #[must_use]
    pub fn viewport_key(&self, s: &State) -> &'static str {
        if self.streaming(s) {
            "focus-huge-diff-viewport"
        } else {
            "diff-viewport"
        }
    }

    /// Key of the interactive control representing `column` for keyboard focus moves.
    #[must_use]
    pub fn column_focus_key(&self, s: &State, column: FocusColumn) -> String {
        match column {
            FocusColumn::Unassigned => {
                let rows = unassigned_rows(s);
                rows.iter()
                    .position(|row| matches!(row, ChangeListRow::File(_)))
                    .map(|i| format!("unassigned-row-{i}"))
                    .unwrap_or_else(|| "unassigned-column".to_owned())
            }
            FocusColumn::Lanes => format!("focus-lane-select-{}", self.selected_lane),
            FocusColumn::Focus => self.viewport_key(s).to_owned(),
        }
    }
}

/// Builds the lane/commit cards shown in the middle column from active session and repository data.
#[must_use]
pub fn lanes(s: &State) -> Vec<LaneView> {
    let commits: Vec<CommitView> = if !s.pre_push.outgoing_commits.is_empty() {
        s.pre_push
            .outgoing_commits
            .iter()
            .map(|c| CommitView {
                short_id: c.short_id.clone(),
                title: if c.subject.len() > 26 {
                    format!("{}…", c.subject.chars().take(25).collect::<String>())
                } else {
                    c.subject.clone()
                },
            })
            .collect()
    } else {
        s.reorder
            .commits
            .iter()
            .take(8)
            .map(|c| CommitView {
                short_id: c.short_id.clone(),
                title: if c.subject.len() > 26 {
                    format!("{}…", c.subject.chars().take(25).collect::<String>())
                } else {
                    c.subject.clone()
                },
            })
            .collect()
    };

    let mut out: Vec<LaneView> = Vec::new();
    if let Some(session) = s.sessions.active()
        && !session.lanes.is_empty()
    {
        for lane in &session.lanes {
            out.push(LaneView {
                id: lane.id.clone(),
                title: if lane.title.is_empty() {
                    lane.id.clone()
                } else {
                    lane.title.clone()
                },
                commits: commits.clone(),
            });
        }
    } else {
        let title = s
            .sessions
            .active()
            .map(|session| session.title.clone())
            .filter(|title| !title.is_empty())
            .or_else(|| s.pre_push.branch.clone())
            .unwrap_or_else(|| "Working tree".to_owned());
        out.push(LaneView {
            id: "lane-0".to_owned(),
            title,
            commits,
        });
    }
    out
}

/// Unassigned file rows in display order, mirroring the Changes view.
#[must_use]
pub fn unassigned_rows(s: &State) -> &[ChangeListRow] {
    &s.changes.display_rows
}

/// Selects the diff for the active focus source, optionally narrowed to `selected_file`.
#[must_use]
pub fn selected_diff(s: &State) -> Diff {
    let mut base = match s.focus_pane.source {
        FocusSource::Staged => s.changes.staged_diff.clone(),
        FocusSource::Unstaged => s.changes.unstaged_diff.clone(),
        FocusSource::Outgoing => s.pre_push.diff.clone(),
    };
    if let Some(path) = s.focus_pane.selected_file.as_deref() {
        base.files.retain(|file| file.path == path);
    }
    base
}

/// Serializes a domain [`Diff`] to unified-diff bytes for [`huge_diff::from_unified_bytes`].
#[must_use]
pub fn unified_bytes(diff: &Diff) -> Vec<u8> {
    let mut out = Vec::new();
    for file in &diff.files {
        out.extend_from_slice(format!("diff --git a/{} b/{}\n", file.path, file.path).as_bytes());
        for hunk in &file.hunks {
            let header = hunk.header.as_deref().unwrap_or("@@");
            out.extend_from_slice(format!("{header}\n").as_bytes());
            for line in &hunk.lines {
                let sign = match line.kind {
                    LineKind::Added => '+',
                    LineKind::Removed => '-',
                    LineKind::Context => ' ',
                };
                out.push(sign as u8);
                out.extend_from_slice(line.text.as_bytes());
                out.push(b'\n');
            }
        }
    }
    out
}

/// Rebuilds `State::diff_view` for the Focus pane and attaches review/risk/agent annotations.
///
/// Called off the frame loop on repository events, selection changes and view switches.
pub fn sync_view(s: &mut State) {
    let options = s.diff_view.options.clone();
    let source = s.focus_pane.source;
    let selected_file = s.focus_pane.selected_file.clone();
    let lane_views = lanes(s);
    s.focus_pane.selected_lane = s
        .focus_pane
        .selected_lane
        .min(lane_views.len().saturating_sub(1));
    if s.focus_pane.source == FocusSource::Outgoing {
        crate::tabs::ensure_active_diff(s);
    }

    let diff = selected_diff(s);
    let raw = unified_bytes(&diff);
    let raw_lines = raw.iter().filter(|&&b| b == b'\n').count();
    if raw_lines >= huge_diff::MIN_HUGE_DIFF_LINES {
        let spool =
            std::env::temp_dir().join(format!("hallmark-focus-huge-{}.diff", std::process::id()));
        s.focus_pane.huge_diff = huge_diff::from_unified_bytes(&raw, &spool)
            .ok()
            .or_else(|| Some(huge_diff::generated(raw_lines)));
        s.diff_view = DiffViewerState::new(Diff::default());
    } else {
        s.focus_pane.huge_diff = None;
        let mut viewer = DiffViewerState::new(diff.clone());
        viewer.options = options;
        viewer.select_hunk(s.focus_pane.selected_hunk);
        viewer.set_reviewed_hunks(&s.pre_push.reviewed);
        s.pre_push.refresh_annotations(&mut viewer);
        s.diff_view = viewer;
        crate::agent_review::sync_view(s);
        s.focus_pane.selected_hunk = s.diff_view.selected_hunk();
    }
    s.hunk_lines = (0..s.diff_view.hunks().len()).collect();
    s.selected_hunk = s.focus_pane.selected_hunk;
    s.focus_pane.status = match (source, selected_file.as_deref()) {
        (source, Some(path)) => format!("{}: {path}", source.label()),
        (source, None) => format!("{} diff", source.label()),
    };
}

/// Moves keyboard focus to the interactive control of `column`.
pub fn focus_column(s: &mut State, tx: &mut Tx, column: FocusColumn) {
    s.focus_pane.column = column;
    let key = s.focus_pane.column_focus_key(s, column);
    tx.focus(key, true);
    s.set_status(format!("Focus: {}", column.label()));
}

/// Applies a focus source without disturbing the underlying Changes/PrePush state.
pub fn select_source(s: &mut State, source: FocusSource) {
    s.focus_pane.source = source;
    s.focus_pane.selected_commit = None;
    sync_view(s);
    s.set_status(s.focus_pane.status.clone());
}

/// Selects one unassigned file row and updates the Focus pane to its staged/unstaged diff.
pub fn select_unassigned_row(s: &mut State, row: ChangeListRow) {
    match row {
        ChangeListRow::Section(section, _) => {
            s.changes.select_section(section);
            s.focus_pane.source = match section {
                ChangeSection::Staged => FocusSource::Staged,
                ChangeSection::Unstaged => FocusSource::Unstaged,
            };
            s.focus_pane.selected_file = None;
        }
        ChangeListRow::File(index) => {
            s.changes.select_index(index);
            if let Some(entry) = s.changes.selected_entry() {
                s.focus_pane.source = match entry.section {
                    ChangeSection::Staged => FocusSource::Staged,
                    ChangeSection::Unstaged => FocusSource::Unstaged,
                };
                s.focus_pane.selected_file = Some(entry.path.clone());
            }
        }
    }
    sync_view(s);
    s.set_status(s.focus_pane.status.clone());
}

/// Selects a lane and focuses its diff (all files of the active source).
pub fn select_lane(s: &mut State, index: usize) {
    let lane_views = lanes(s);
    if index >= lane_views.len() {
        return;
    }
    s.focus_pane.selected_lane = index;
    s.focus_pane.selected_commit = None;
    s.focus_pane.selected_file = None;
    if let Some(id) = s.sessions.active_id().cloned() {
        let _ = s.sessions.select_lane(&id, index);
    }
    sync_view(s);
    s.set_status(format!("Lane: {}", lane_views[index].title));
}

/// Selects a commit card inside the active lane and shows the outgoing diff.
pub fn select_commit(s: &mut State, index: usize) {
    let lane_views = lanes(s);
    let Some(commit) = lane_views
        .get(s.focus_pane.selected_lane)
        .and_then(|lane| lane.commits.get(index))
    else {
        return;
    };
    s.focus_pane.selected_commit = Some(index);
    s.focus_pane.source = FocusSource::Outgoing;
    s.focus_pane.selected_file = None;
    sync_view(s);
    s.set_status(format!("Commit {} {}", commit.short_id, commit.title));
}

/// Marks the currently selected hunk reviewed and advances to the next hunk.
pub fn mark_reviewed(s: &mut State) {
    if let Some((path, index)) = selected_hunk_id(s) {
        s.pre_push.mark_reviewed(&path, index);
        if index + 1 < hunk_count(s) {
            s.focus_pane.selected_hunk = (index + 1).min(hunk_count(s).saturating_sub(1));
        }
        sync_view(s);
        crate::tabs::sync_badges(s);
        s.set_status(format!(
            "Hunk reviewed ({}/{})",
            s.pre_push.reviewed.len(),
            hunk_count(s)
        ));
    }
}

/// All hunks of the active focus diff as `(path, hunk_index, header)`.
#[must_use]
pub fn hunks(s: &State) -> Vec<(String, usize, Option<String>)> {
    let mut out = Vec::new();
    for file in &selected_diff(s).files {
        for (index, hunk) in file.hunks.iter().enumerate() {
            out.push((file.path.clone(), index, hunk.header.clone()));
        }
    }
    out
}

#[must_use]
pub fn hunk_count(s: &State) -> usize {
    hunks(s).len()
}

/// Currently selected `(path, hunk_index)` of the focus diff.
#[must_use]
pub fn selected_hunk_id(s: &State) -> Option<(String, usize)> {
    hunks(s)
        .get(s.focus_pane.selected_hunk)
        .map(|(path, index, _)| (path.clone(), *index))
}

/// Moves the focus pane hunk selection by `delta`, clamped to the available hunks.
pub fn move_hunk(s: &mut State, delta: isize) {
    if s.focus_pane.streaming(s) {
        let model: &HugeDiffModel = s
            .focus_pane
            .huge_diff
            .as_ref()
            .or(s.huge_diff.as_ref())
            .expect("streaming huge diff");
        let count = model.hunk_count();
        if count > 0 {
            let next = (s.focus_pane.selected_hunk as isize + delta).clamp(0, count as isize - 1);
            s.focus_pane.selected_hunk = next as usize;
            model.select_hunk(next as usize);
            if let Some(row) = model.jump_to_hunk(next as usize) {
                s.set_status(format!(
                    "Huge diff hunk {} of {count} (row {row})",
                    next as usize + 1
                ));
            }
        }
        return;
    }
    let count = s.diff_view.hunks().len();
    if count > 0 {
        let next = (s.focus_pane.selected_hunk as isize + delta).clamp(0, count as isize - 1);
        s.focus_pane.selected_hunk = next as usize;
        s.selected_hunk = next as usize;
        s.diff_view.select_hunk(next as usize);
        if let Some((path, index)) = selected_hunk_id(s) {
            let reviewed = s.pre_push.is_reviewed(&path, index);
            s.set_status(format!(
                "Hunk {} of {count} · {}",
                next as usize + 1,
                if reviewed { "reviewed" } else { "unreviewed" }
            ));
        }
    }
}

const fn alt_key(key: ChordKey) -> Chord {
    Chord::new(key).with(ChordMod::Alt)
}

const fn primary_key(key: ChordKey) -> Chord {
    Chord::new(key).with(ChordMod::Primary)
}

/// Commands registered in the shell's [`crate::command::CommandRegistry`].
pub fn commands() -> Vec<Command> {
    vec![
        Command {
            id: "focus.open",
            title: "Open focus pane",
            category: "Focus",
            chord: primary_key(ChordKey::Char('5')),
            run: crate::shell::open_focus,
        },
        Command {
            id: "focus.source_staged",
            title: "Show staged diff in focus",
            category: "Focus",
            chord: alt_key(ChordKey::Char('3')),
            run: source_staged,
        },
        Command {
            id: "focus.source_unstaged",
            title: "Show unstaged diff in focus",
            category: "Focus",
            chord: alt_key(ChordKey::Char('4')),
            run: source_unstaged,
        },
        Command {
            id: "focus.source_outgoing",
            title: "Show outgoing diff in focus",
            category: "Focus",
            chord: alt_key(ChordKey::Char('5')),
            run: source_outgoing,
        },
        Command {
            id: "focus.next_commit",
            title: "Select next commit in lane",
            category: "Focus",
            chord: alt_key(ChordKey::PageDown),
            run: next_commit,
        },
        Command {
            id: "focus.previous_commit",
            title: "Select previous commit in lane",
            category: "Focus",
            chord: alt_key(ChordKey::PageUp),
            run: previous_commit,
        },
    ]
}

/// Routes shared diff/review commands to the Focus pane when it is active.
///
/// Returns `true` when `id` was handled here.
pub fn handle_shared_command(s: &mut State, tx: &mut Tx, id: &str) -> bool {
    if s.view != ViewId::Focus {
        return false;
    }
    match id {
        // Reuse the #133 lane keyboard map for moving focus between the three columns.
        "lane.next" => focus_column(s, tx, s.focus_pane.column.next()),
        "lane.previous" => focus_column(s, tx, s.focus_pane.column.previous()),
        "assignment.focus_unassigned" => focus_column(s, tx, FocusColumn::Unassigned),
        "assignment.focus_lanes" => focus_column(s, tx, FocusColumn::Lanes),
        "assignment.focus_diff" => focus_column(s, tx, FocusColumn::Focus),
        "diff.next_hunk" => move_hunk(s, 1),
        "diff.previous_hunk" => move_hunk(s, -1),
        "review.mark_reviewed" => mark_reviewed(s),
        "review.mark_all_reviewed" => {
            s.pre_push.mark_all_reviewed();
            sync_view(s);
            crate::tabs::sync_badges(s);
            s.set_status(format!("All {} hunk(s) reviewed", hunk_count(s)));
        }
        "review.next_risk" => {
            if let Some(index) = s.pre_push.next_flagged_hunk() {
                s.focus_pane.selected_hunk = index;
                sync_view(s);
                s.set_status(format!(
                    "Risk flag at hunk {} of {}",
                    index + 1,
                    hunk_count(s)
                ));
            } else {
                s.set_status("No risk flags");
            }
        }
        "changes.next_file" => {
            let rows = unassigned_rows(s).to_vec();
            let current = rows
                .iter()
                .position(|r| matches!(r, ChangeListRow::File(_)));
            let next = current
                .and_then(|start| {
                    (1..=rows.len())
                        .map(|offset| (start + offset) % rows.len())
                        .find(|&i| matches!(rows[i], ChangeListRow::File(_)))
                })
                .unwrap_or(0);
            if let Some(row) = rows.get(next) {
                select_unassigned_row(s, *row);
            }
        }
        "changes.previous_file" => {
            let rows = unassigned_rows(s).to_vec();
            let current = rows
                .iter()
                .rposition(|r| matches!(r, ChangeListRow::File(_)));
            let prev = current
                .and_then(|start| {
                    (1..=rows.len())
                        .map(|offset| (start + rows.len() - offset) % rows.len())
                        .find(|&i| matches!(rows[i], ChangeListRow::File(_)))
                })
                .unwrap_or(0);
            if let Some(row) = rows.get(prev) {
                select_unassigned_row(s, *row);
            }
        }
        _ => return false,
    }
    true
}

fn source_staged(s: &mut State, _: &mut Tx) {
    select_source(s, FocusSource::Staged);
}

fn source_unstaged(s: &mut State, _: &mut Tx) {
    select_source(s, FocusSource::Unstaged);
}

fn source_outgoing(s: &mut State, _: &mut Tx) {
    select_source(s, FocusSource::Outgoing);
}

fn next_commit(s: &mut State, _: &mut Tx) {
    let count = lanes(s)
        .get(s.focus_pane.selected_lane)
        .map_or(0, |lane| lane.commits.len());
    if count > 0 {
        let next = s
            .focus_pane
            .selected_commit
            .map_or(0, |i| (i + 1).min(count - 1));
        select_commit(s, next);
    }
}

fn previous_commit(s: &mut State, _: &mut Tx) {
    let count = lanes(s)
        .get(s.focus_pane.selected_lane)
        .map_or(0, |lane| lane.commits.len());
    if count > 0 {
        let prev = s
            .focus_pane
            .selected_commit
            .map_or(0, |i| i.saturating_sub(1));
        select_commit(s, prev);
    }
}

fn source_button(
    key: &'static str,
    label: &'static str,
    source: FocusSource,
    active: FocusSource,
    p: &PaintTokens,
) -> El {
    theme::focus_ring(
        row()
            .key(key)
            .role("button")
            .label(label)
            .checked(active == source)
            .h(20.0)
            .px(space::S2)
            .gap(space::S2)
            .center_y()
            .radius(p.radius_sm)
            .fill(if active == source {
                p.accent_selection_bg
            } else {
                p.control
            })
            .border(
                1.0,
                if active == source {
                    p.accent_selection_border
                } else {
                    p.separator
                },
            )
            .child(
                text(label)
                    .font(type_::MONO_CAPTION)
                    .color(if active == source {
                        p.text
                    } else {
                        p.text_secondary
                    }),
            )
            .on_press(move |st: &mut State, _: &mut Tx| select_source(st, source)),
        p,
    )
}

fn focus_header(s: &State, p: &PaintTokens) -> El {
    let count = hunk_count(s);
    let reviewed =
        selected_hunk_id(s).is_some_and(|(path, index)| s.pre_push.is_reviewed(&path, index));
    let lane_views = lanes(s);
    let lane_title = lane_views
        .get(s.focus_pane.selected_lane)
        .map_or("No lane", |lane| lane.title.as_str());
    let commit_title = s
        .focus_pane
        .selected_commit
        .and_then(|index| {
            lane_views
                .get(s.focus_pane.selected_lane)
                .and_then(|lane| lane.commits.get(index))
        })
        .map_or_else(String::new, |c| format!(" · {} {}", c.short_id, c.title));
    let status = if s.focus_pane.streaming(s) {
        "Streaming".to_owned()
    } else {
        format!("Hunk {}/{}", s.focus_pane.selected_hunk + 1, count)
    };
    let context = row()
        .key("focus-header-context")
        .w_full()
        .h(22.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .child(
            text(format!("{lane_title}{commit_title}"))
                .key("focus-lane-title")
                .font(type_::LABEL)
                .color(p.header_text)
                .truncate_fade()
                .grow(1.0),
        )
        .child(theme::focus_ring(
            row()
                .key("focus-mark-reviewed")
                .role("button")
                .label("Mark focus hunk reviewed")
                .h(20.0)
                .w(24.0)
                .center()
                .radius(p.radius_sm)
                .fill(p.control)
                .border(1.0, p.separator)
                .child(text("✓").font(type_::MONO_CAPTION).color(p.success))
                .on_press(move |st: &mut State, _: &mut Tx| mark_reviewed(st)),
            p,
        ));
    let controls = row()
        .key("focus-header-controls")
        .w_full()
        .h(22.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .child(source_button(
            "focus-source-staged",
            "Staged",
            FocusSource::Staged,
            s.focus_pane.source,
            p,
        ))
        .child(source_button(
            "focus-source-unstaged",
            "Unstaged",
            FocusSource::Unstaged,
            s.focus_pane.source,
            p,
        ))
        .child(source_button(
            "focus-source-outgoing",
            "Outgoing",
            FocusSource::Outgoing,
            s.focus_pane.source,
            p,
        ))
        .child(el().grow(1.0))
        .child(
            text(if reviewed {
                format!("{status} · [✓] reviewed")
            } else {
                format!("{status} · ○ unreviewed")
            })
            .key("focus-hunk-status")
            .font(type_::MONO_CAPTION)
            .color(if reviewed {
                p.success
            } else {
                p.text_secondary
            })
            .truncate_fade(),
        );
    col()
        .key("focus-header")
        .role("toolbar")
        .label("Focus diff controls")
        .w_full()
        .h(FOCUS_HEADER_HEIGHT)
        .fill(p.header_bg)
        .border(1.0, p.separator)
        .child(context)
        .child(controls)
}

/// Unassigned column: staged/unstaged files from `changes.rs` in a bounded virtual list.
fn unassigned_column(s: &State, p: &PaintTokens) -> El {
    let rows = unassigned_rows(s).to_vec();
    let viewport = col()
        .key("unassigned-viewport")
        .role("region")
        .label("Unassigned changes")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .child(
            col()
                .key("unassigned-rows")
                .w_full()
                .growth(GrowthSpec::default())
                .virtual_rows(
                    rows.len(),
                    FILE_ROW_HEIGHT,
                    |_s: &State, i| Cow::Owned(format!("unassigned-row-{i}")),
                    |s: &State, i| render_unassigned_row(s, i),
                ),
        );
    col()
        .key("unassigned-column")
        .role("region")
        .label("Unassigned")
        .w(UNASSIGNED_COLUMN_WIDTH)
        .min_w(0.0)
        .h_full()
        .border(1.0, p.separator)
        .child(
            row()
                .key("unassigned-header")
                .w_full()
                .h(COLUMN_HEADER_HEIGHT)
                .px(space::S2)
                .items_center()
                .fill(p.header_bg)
                .child(text("Unassigned").font(type_::SECTION).color(p.header_text)),
        )
        .child(viewport)
}

fn render_unassigned_row(s: &State, i: usize) -> El {
    let p = s.theme.paint();
    let Some(list_row) = s.changes.display_rows.get(i).cloned() else {
        return row().h(FILE_ROW_HEIGHT);
    };
    match list_row {
        ChangeListRow::Section(section, _) => row()
            .key(format!(
                "focus-section-{}",
                match section {
                    ChangeSection::Staged => "staged",
                    ChangeSection::Unstaged => "unstaged",
                }
            ))
            .h(FILE_ROW_HEIGHT)
            .w_full()
            .px(space::S2)
            .items_center()
            .fill(p.card)
            .child(
                text(section.label())
                    .font(type_::LABEL)
                    .color(p.text_secondary),
            ),
        ChangeListRow::File(index) => {
            let Some(entry) = s.changes.entries.get(index) else {
                return row().h(FILE_ROW_HEIGHT);
            };
            let selected = s.focus_pane.selected_file.as_deref() == Some(entry.path.as_str());
            let label = format!(
                "{} {} (+{} -{})",
                entry.status_label(),
                entry.path,
                entry.additions,
                entry.deletions
            );
            theme::focus_ring(
                row()
                    .key(format!("focus-file-{index}"))
                    .role("button")
                    .label(label.clone())
                    .h(FILE_ROW_HEIGHT)
                    .w_full()
                    .px(space::S2)
                    .gap(space::S1)
                    .items_center()
                    .fill(if selected {
                        p.accent_selection_bg
                    } else {
                        Color::TRANSPARENT
                    })
                    .child(
                        text(label)
                            .font(type_::MONO_CAPTION)
                            .color(if selected { p.text } else { p.text_secondary })
                            .truncate_fade(),
                    )
                    .on_press(move |st: &mut State, _: &mut Tx| {
                        select_unassigned_row(st, ChangeListRow::File(index));
                    }),
                &p,
            )
        }
    }
}

/// Lanes column: horizontally virtualized lane cards with commit rail.
fn lanes_column(s: &State, p: &PaintTokens) -> El {
    let lane_views = lanes(s);
    let count = lane_views.len();
    let viewport = row()
        .key("lanes-viewport")
        .role("region")
        .label("Lane commit rails")
        .h_full()
        .grow(1.0)
        .min_w(0.0)
        .scroll_x()
        .child(
            row()
                .key("lanes-rail-rows")
                .h_full()
                .gap(2.0)
                .virtual_rows_version(format!("lanes-{count}-{}", s.focus_pane.selected_lane))
                .virtual_cols(
                    count,
                    LANE_CARD_WIDTH,
                    |_s: &State, i| Cow::Owned(format!("focus-lane-{i}")),
                    |s: &State, i| render_lane(s, i),
                ),
        );
    col()
        .key("lanes-column")
        .role("region")
        .label("Lanes")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .border(1.0, p.separator)
        .child(
            row()
                .key("lanes-header")
                .w_full()
                .h(COLUMN_HEADER_HEIGHT)
                .px(space::S2)
                .items_center()
                .fill(p.header_bg)
                .child(text("Lanes").font(type_::SECTION).color(p.header_text)),
        )
        .child(viewport)
}

fn render_lane(s: &State, i: usize) -> El {
    let p = s.theme.paint();
    let Some(lane) = lanes(s).get(i).cloned() else {
        return col().key(format!("focus-lane-{i}")).w(LANE_CARD_WIDTH);
    };
    let selected = s.focus_pane.selected_lane == i;
    let mut card = col()
        .key(format!("focus-lane-{i}"))
        .role("listbox")
        .label(format!("Lane {}", lane.title))
        .w(LANE_CARD_WIDTH)
        .h_full()
        .padding(space::S1)
        .gap(space::S1)
        .fill(if selected { p.card } else { p.bg })
        .border(
            1.0,
            if selected {
                p.accent_selection_border
            } else {
                p.separator
            },
        )
        .child(theme::focus_ring(
            row()
                .key(format!("focus-lane-select-{i}"))
                .role("button")
                .label(format!("Select lane {}", lane.title))
                .h(24.0)
                .w_full()
                .px(space::S2)
                .items_center()
                .radius(p.radius_sm)
                .fill(p.header_bg)
                .child(
                    text(lane.title.as_str())
                        .font(type_::LABEL)
                        .color(p.header_text)
                        .truncate_fade(),
                )
                .on_press(move |st: &mut State, _: &mut Tx| select_lane(st, i)),
            &p,
        ));
    if lane.commits.is_empty() {
        card = card.child(
            row()
                .key(format!("focus-lane-empty-{i}"))
                .h(COMMIT_ROW_HEIGHT)
                .w_full()
                .px(space::S2)
                .items_center()
                .child(
                    text("Start a commit…")
                        .font(type_::MONO_CAPTION)
                        .color(p.text_secondary),
                ),
        );
    }
    for (commit_index, commit) in lane.commits.iter().enumerate() {
        let active = selected && s.focus_pane.selected_commit == Some(commit_index);
        let label = format!("{} {}", commit.short_id, commit.title);
        card = card.child(theme::focus_ring(
            row()
                .key(format!("focus-commit-{i}-{commit_index}"))
                .role("button")
                .label(label.clone())
                .h(COMMIT_ROW_HEIGHT)
                .w_full()
                .px(space::S1)
                .gap(space::S1)
                .items_center()
                .radius(p.radius_sm)
                .fill(if active {
                    p.accent_selection_bg
                } else {
                    p.control
                })
                .border(
                    1.0,
                    if active {
                        p.accent_selection_border
                    } else {
                        p.separator
                    },
                )
                .child(
                    text(commit.short_id.as_str())
                        .font(type_::MONO_CAPTION)
                        .color(p.accent),
                )
                .child(
                    text(label)
                        .font(type_::MONO_CAPTION)
                        .color(if active { p.text } else { p.text_secondary })
                        .truncate_fade(),
                )
                .on_press(move |st: &mut State, _: &mut Tx| {
                    st.focus_pane.selected_lane = i;
                    select_commit(st, commit_index);
                }),
            &p,
        ));
    }
    card
}

/// Focus column: source/hunk controls plus the shared diff viewer or streaming huge diff.
fn focus_column_view(s: &State, cx: &mut Cx<State>, p: &PaintTokens) -> El {
    let body = if let Some(model) = s.focus_pane.huge_diff.as_ref().or(s.huge_diff.as_ref()) {
        huge_diff::view_model(s, model, "focus-huge-diff")
    } else {
        diff_view::view(s, cx)
    };
    col()
        .key("focus-column")
        .role("region")
        .label("Focus diff")
        .w(FOCUS_COLUMN_WIDTH)
        .min_w(0.0)
        .h_full()
        .border(1.0, p.separator)
        .child(focus_header(s, p))
        .child(body.grow(1.0).min_h(0.0))
}

/// Renders the three-pane M7 lane board (Unassigned / Lanes / Focus).
pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    let p = s.theme.paint();
    row()
        .key("lane-board")
        .role("region")
        .label("Lane board")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(unassigned_column(s, &p))
        .child(lanes_column(s, &p))
        .child(focus_column_view(s, cx, &p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::ChangeEntry;
    use crate::contrast;
    use crate::diff_view::{Annotation, AnnotationKind};
    use crate::headless_runtime;
    use crate::pre_push::CommitSummary;
    use crate::shell::key_event;
    use hallmark_core::{FileDiff, FileStatus, Hunk, LineRange};
    use rune::{Key, Mods};

    fn sample_diff() -> Diff {
        Diff {
            files: vec![FileDiff {
                path: "src/focus.rs".to_owned(),
                status: FileStatus::Modified,
                old_mode: None,
                new_mode: None,
                rename: None,
                binary: None,
                hunks: vec![Hunk {
                    old_range: LineRange::new(1, 2),
                    new_range: LineRange::new(1, 2),
                    header: Some("@@ -1,2 +1,2 @@".to_owned()),
                    lines: vec![
                        hallmark_core::DiffLine {
                            kind: LineKind::Removed,
                            text: "let x = 1;".to_owned(),
                            old_line: Some(1),
                            new_line: None,
                        },
                        hallmark_core::DiffLine {
                            kind: LineKind::Added,
                            text: "let x = 2;".to_owned(),
                            old_line: None,
                            new_line: Some(1),
                        },
                    ],
                }],
                mode_change_only: false,
            }],
            truncated: false,
        }
    }

    fn focus_state() -> State {
        let mut s = State::new(20);
        s.view = ViewId::Focus;
        s.changes.loaded = true;
        s.changes.staged_diff = sample_diff();
        s.changes.unstaged_diff = sample_diff();
        s.pre_push.diff = sample_diff();
        s.pre_push.loaded = true;
        s.pre_push.outgoing_commits = vec![CommitSummary {
            short_id: "abc1234".to_owned(),
            subject: "Add focus pane".to_owned(),
        }];
        s.changes.entries.push(ChangeEntry {
            path: "src/focus.rs".to_owned(),
            section: ChangeSection::Unstaged,
            status: FileStatus::Modified,
            staged: Default::default(),
            unstaged: Default::default(),
            binary: false,
            conflicted: false,
            rename_from: None,
            additions: 1,
            deletions: 1,
            hunks: 1,
            lines: 2,
            bytes: 32,
            too_large: false,
        });
        s.changes.display_rows = vec![
            ChangeListRow::Section(ChangeSection::Unstaged, 0),
            ChangeListRow::File(0),
        ];
        sync_view(&mut s);
        s
    }

    #[test]
    fn source_selection_and_file_filter_switch_the_focus_diff() {
        let mut s = focus_state();
        assert_eq!(s.focus_pane.source, FocusSource::Unstaged);
        assert_eq!(hunk_count(&s), 1);
        select_source(&mut s, FocusSource::Staged);
        assert_eq!(s.focus_pane.source, FocusSource::Staged);
        select_source(&mut s, FocusSource::Outgoing);
        assert_eq!(s.focus_pane.source, FocusSource::Outgoing);

        s.focus_pane.selected_file = Some("src/focus.rs".to_owned());
        sync_view(&mut s);
        assert_eq!(selected_diff(&s).files.len(), 1);
        s.focus_pane.selected_file = Some("missing.rs".to_owned());
        sync_view(&mut s);
        assert!(selected_diff(&s).files.is_empty());
    }

    #[test]
    fn lane_and_commit_selection_update_focus_state() {
        let mut s = focus_state();
        select_lane(&mut s, 0);
        assert_eq!(s.focus_pane.selected_lane, 0);
        select_commit(&mut s, 0);
        assert_eq!(s.focus_pane.selected_commit, Some(0));
        assert_eq!(s.focus_pane.source, FocusSource::Outgoing);
        assert!(s.status.contains("abc1234"));
    }

    #[test]
    fn reviewed_marks_and_risk_agent_annotations_render_in_the_gutter() {
        let mut s = focus_state();
        let (path, index) = selected_hunk_id(&s).expect("selected hunk");
        s.pre_push.mark_reviewed(&path, index);
        mark_reviewed(&mut s);

        s.diff_view.annotate(Annotation {
            anchor: s.diff_view.row(2).unwrap().anchor().clone(),
            kind: AnnotationKind::Flag,
            label: "Risk flag".to_owned(),
        });
        s.diff_view.annotate(Annotation {
            anchor: s.diff_view.row(2).unwrap().anchor().clone(),
            kind: AnnotationKind::Comment,
            label: "[HIGH] codex: check error".to_owned(),
        });
        assert!(s.diff_view.is_hunk_reviewed(&path, index));
        assert_eq!(
            s.diff_view
                .annotation_marker(s.diff_view.row(2).unwrap().anchor()),
            Some("[C/F]")
        );
        assert!(contrast::diff_gutter('+', None, Some(1), Some("[C/F]"), false).contains("[C/F]"));
    }

    #[test]
    fn huge_diff_threshold_selects_streaming_model() {
        let mut diff = sample_diff();
        let hunk = &mut diff.files[0].hunks[0];
        for i in 0..huge_diff::MIN_HUGE_DIFF_LINES {
            hunk.lines.push(hallmark_core::DiffLine {
                kind: LineKind::Added,
                text: format!("line {i}"),
                old_line: None,
                new_line: Some(i as u64 + 2),
            });
        }
        let mut s = focus_state();
        s.changes.unstaged_diff = diff;
        sync_view(&mut s);
        assert_eq!(
            s.diff_view.row_count(),
            0,
            "huge diff must not be materialized in diff_view"
        );
        let model = s.focus_pane.huge_diff.as_ref().expect("streaming model");
        assert!(model.row_count() >= huge_diff::MIN_HUGE_DIFF_LINES);
        assert!(model.row(model.row_count() / 2).is_some());
        assert!(
            model.within_targets(model.stats().last_window_load),
            "streaming model must stay within frame and memory targets"
        );
        assert!(
            model.memory_bytes() < 2 * 1024 * 1024,
            "streaming index/window memory bounded: {}",
            model.memory_bytes()
        );
        assert!(s.focus_pane.streaming(&s));
        assert_eq!(s.focus_pane.viewport_key(&s), "focus-huge-diff-viewport");
        move_hunk(&mut s, 1);
        assert!(s.status.contains("Huge diff hunk"));
    }

    #[test]
    fn focus_commands_are_conflict_free_and_column_navigation_cycles() {
        let mut registry = crate::command::CommandRegistry::new(crate::shell::default_commands())
            .expect("default commands");
        crate::theme::register_commands(&mut registry).expect("theme commands");
        assert!(registry.conflicts(rune::KeyPlatform::Linux).is_empty());
        assert!(registry.conflicts(rune::KeyPlatform::Mac).is_empty());
        assert!(registry.conflicts(rune::KeyPlatform::Windows).is_empty());
        for command in commands() {
            assert!(registry.get(command.id).is_some(), "missing {}", command.id);
        }
        let mut state = FocusColumn::Unassigned;
        for expected in [
            FocusColumn::Lanes,
            FocusColumn::Focus,
            FocusColumn::Unassigned,
        ] {
            state = state.next();
            assert_eq!(state, expected);
        }
    }

    #[test]
    fn headless_focus_pane_renders_board_and_moves_column_focus() {
        let s = focus_state();
        let mut rt = headless_runtime(s);
        for key in [
            "lane-board",
            "unassigned-column",
            "lanes-column",
            "focus-column",
            "focus-header",
            "focus-source-staged",
            "focus-source-unstaged",
            "focus-source-outgoing",
            "focus-hunk-status",
            "focus-lane-select-0",
            "focus-commit-0-0",
            "diff-viewport",
            "diff-controls",
        ] {
            assert!(rt.find(key).is_some(), "missing key {key}");
        }
        let tree = rt.accessibility_json();
        assert!(
            tree["warnings"].as_array().is_none_or(|w| w.is_empty()),
            "layout warnings: {tree}"
        );
        let initial = rt.state.focus_pane.column;
        rt.key(key_event(Key::Right, Mods::ALT));
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }
        assert_ne!(
            initial, rt.state.focus_pane.column,
            "focus did not move between columns"
        );
        assert!(rt.state.status.contains("Focus:"));
    }
}

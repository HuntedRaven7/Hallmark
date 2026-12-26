//! Global and per-session Operations Timeline with plain-language undo (#128).
//!
//! The timeline merges the backend's `undo.rs` entry lists (Git reflog, byte-exact discard
//! snapshots and automatic stash backups; jj `op log` / `op restore`) with a session-scoped
//! journal of workspace actions such as hunk assignment and absorb. Selecting an entry builds a
//! snapshot preview of the affected files and diff, and reverting restores HEAD, index, working
//! tree and session metadata where safe while rejecting destructive states with an explicit
//! warning.

use std::fs;

use rune::Tx;
use serde::{Deserialize, Serialize};

use crate::State;
use crate::changes;
use crate::jj_view;
use crate::session::{self, Session, SessionId};
use crate::session_store::{AssignmentRecord, SessionStore};
use crate::tabs;
use hallmark_core::OperationId;
use hallmark_git::{UndoEntryKind, process::block_on};
use hallmark_jj::UndoEntry;

/// Backend that produced a timeline entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimelineBackend {
    Git,
    Jj,
    Session,
}

impl TimelineBackend {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Git => "Git",
            Self::Jj => "jj",
            Self::Session => "Session",
        }
    }
}

/// Source of a timeline entry, matching the `undo.rs` sources plus session actions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimelineSource {
    Reflog,
    DiscardSnapshot,
    StashBackup,
    OpLog,
    SessionAction,
}

/// Preview of the files and diff an undo will restore or discard.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TimelineSnapshot {
    pub files: Vec<String>,
    pub diff: String,
    pub summary: String,
}

/// Compact fingerprint used to detect concurrent session mutations before a revert.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionFingerprint {
    pub title: String,
    pub selected_lane: usize,
    pub lane_ids: Vec<String>,
    pub assignment_count: usize,
    pub target_branch: Option<String>,
}

impl SessionFingerprint {
    /// Captures the live metadata of one session without storing its assignments.
    #[must_use]
    pub fn capture(session: &Session, store: &SessionStore) -> Self {
        Self {
            title: session.title.clone(),
            selected_lane: session.selected_lane,
            lane_ids: session.lanes.iter().map(|lane| lane.id.clone()).collect(),
            assignment_count: store.assignments_for(&session.id, None).count(),
            target_branch: session.target_branch.clone(),
        }
    }
}

/// Session metadata captured so a revert can restore tab state where safe.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionMetadataSnapshot {
    pub session_id: SessionId,
    pub title: String,
    pub selected_lane: usize,
    pub lane_ids: Vec<String>,
    pub assignment_count: usize,
    pub assignments: Vec<AssignmentRecord>,
    pub target_branch: Option<String>,
    /// State expected immediately after the recorded operation; when present, a revert
    /// restores [`Self`] only if the live session still matches this fingerprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_operation: Option<SessionFingerprint>,
    /// Applied-lane ids captured before an apply/unapply operation (#124).
    #[serde(default)]
    pub applied_lanes: Vec<String>,
}

impl SessionMetadataSnapshot {
    /// Captures one session's metadata and its lane assignments from the active store.
    #[must_use]
    pub fn capture(session: &Session, store: &SessionStore) -> Self {
        let assignments: Vec<AssignmentRecord> =
            store.assignments_for(&session.id, None).cloned().collect();
        Self {
            session_id: session.id.clone(),
            title: session.title.clone(),
            selected_lane: session.selected_lane,
            lane_ids: session.lanes.iter().map(|lane| lane.id.clone()).collect(),
            assignment_count: assignments.len(),
            assignments,
            target_branch: session.target_branch.clone(),
            after_operation: None,
            applied_lanes: Vec::new(),
        }
    }

    /// True when the live session has not diverged from the captured metadata.
    #[must_use]
    pub fn is_safe_to_restore(&self, session: &Session, store: &SessionStore) -> bool {
        let expected = self
            .after_operation
            .clone()
            .unwrap_or_else(|| SessionFingerprint {
                title: self.title.clone(),
                selected_lane: self.selected_lane,
                lane_ids: self.lane_ids.clone(),
                assignment_count: self.assignment_count,
                target_branch: self.target_branch.clone(),
            });
        expected == SessionFingerprint::capture(session, store)
    }
}

/// One plain-language operation in the global or per-session timeline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineEntry {
    /// Stable backend or journal operation id.
    pub id: String,
    /// Plain-language action to undo, e.g. `"Undo: rebased 3 commits onto main"`.
    pub description: String,
    /// Extra context (paths, commit range, stash label).
    pub detail: String,
    /// Unix seconds.
    pub timestamp: i64,
    /// Affected session, or `None` for workspace-wide operations.
    pub session_id: Option<SessionId>,
    /// Display name of the affected session (`"Workspace"` for global operations).
    pub session_label: String,
    pub backend: TimelineBackend,
    pub source: TimelineSource,
    /// Whether an automatic revert is safe in the current repository state.
    pub safe: bool,
    /// Warning displayed in the preview and when a revert is refused or partial.
    pub warning: Option<String>,
    /// Plain-language steps for the revert (populated from `UndoPlan` when previewed).
    pub steps: Vec<String>,
    /// Optional saved snapshot preview for session actions.
    pub snapshot: Option<TimelineSnapshot>,
    /// Session metadata to restore on revert, when safe.
    pub session_metadata: Option<SessionMetadataSnapshot>,
    /// Affected paths from a discard snapshot or session action.
    pub files: Vec<String>,
    /// HEAD to restore for Git reflog entries.
    pub target_head: Option<String>,
    /// HEAD at the time the timeline was built.
    pub current_head: Option<String>,
    /// Git `UndoEntry.id` for `GitBackend::undo_operation` / `undo_plan`.
    pub git_op: Option<OperationId>,
    /// jj operation to restore to (the parent of the undone operation).
    pub jj_restore_op: Option<OperationId>,
    /// The jj operation being undone.
    pub jj_op: Option<OperationId>,
}

impl TimelineEntry {
    /// Formatted row text carrying timestamp, affected session and plain-language description.
    #[must_use]
    pub fn row_text(&self) -> String {
        format!(
            "{} · {} · {}",
            format_timestamp(self.timestamp),
            self.session_label,
            self.description
        )
    }

    /// Warnings to show before reverting this entry.
    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(warning) = &self.warning
            && !out.contains(warning)
        {
            out.push(warning.clone());
        }
        out
    }
}

/// UI state of the global/per-session Operations Timeline.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OperationsTimelineState {
    /// Backend entries plus session journal, newest first.
    pub entries: Vec<TimelineEntry>,
    /// Session-scoped operations recorded by UI actions (assignment, absorb, apply).
    pub journal: Vec<TimelineEntry>,
    /// Selected index into [`Self::entries`] / [`visible_entries`].
    pub selected: usize,
    /// `None` is the global timeline; `Some(session_id)` scopes it to one session.
    pub filter: Option<SessionId>,
    /// Whether the snapshot preview drawer is visible.
    pub preview_open: bool,
    /// Snapshot preview of the selected entry.
    pub preview: Option<TimelineSnapshot>,
    /// Last warning emitted by a revert attempt.
    pub last_warning: Option<String>,
    /// Last successful revert message.
    pub last_revert: Option<String>,
}

/// Outcome of a successful revert.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevertResult {
    pub message: String,
    pub warnings: Vec<String>,
}

/// Formats Unix seconds as UTC `YYYY-MM-DD HH:MM UTC` (or `"—"` when absent).
#[must_use]
pub fn format_timestamp(timestamp: i64) -> String {
    if timestamp <= 0 {
        return "—".to_owned();
    }
    let days = timestamp.div_euclid(86_400);
    let secs = timestamp.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs / 3_600;
    let minute = (secs % 3_600) / 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
}

/// Howard Hinnant's civil-from-days algorithm, valid for all Unix timestamps.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    (y, m as u32, d as u32)
}

/// Compact unified diff between two file versions for a snapshot preview.
#[must_use]
pub fn simple_diff(path: &str, before: &str, after: &str) -> String {
    if before == after {
        return String::new();
    }
    let before_lines: Vec<&str> = before.lines().collect();
    let after_lines: Vec<&str> = after.lines().collect();
    let prefix = before_lines
        .iter()
        .zip(after_lines.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = before_lines[prefix..]
        .iter()
        .rev()
        .zip(after_lines[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let mut out = format!(
        "--- a/{path}\n+++ b/{path}\n@@ -{},{} +{},{} @@\n",
        prefix + 1,
        before_lines.len().saturating_sub(prefix + suffix),
        prefix + 1,
        after_lines.len().saturating_sub(prefix + suffix)
    );
    for line in &before_lines[prefix..before_lines.len().saturating_sub(suffix)] {
        out.push('-');
        out.push_str(line);
        out.push('\n');
    }
    for line in &after_lines[prefix..after_lines.len().saturating_sub(suffix)] {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn truncate_lines(text: &str, max: usize) -> String {
    let mut out = String::new();
    for (i, line) in text.lines().enumerate() {
        if i >= max {
            out.push_str("… (preview truncated)\n");
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Captures the active session's metadata and lane assignments for a timeline entry.
#[must_use]
pub fn capture_active_session_metadata(s: &State) -> Option<SessionMetadataSnapshot> {
    let session = s.sessions.active()?;
    let mut metadata = SessionMetadataSnapshot::capture(session, &s.session_store);
    metadata.applied_lanes = s.lane_board.applied_lanes.iter().cloned().collect();
    Some(metadata)
}

/// Captures a fingerprint of the active session to detect later divergence before a revert.
#[must_use]
pub fn capture_active_session_fingerprint(s: &State) -> Option<SessionFingerprint> {
    let session = s.sessions.active()?;
    Some(SessionFingerprint::capture(session, &s.session_store))
}

/// Records a session-scoped plain-language operation before or after it is applied.
///
/// `before` carries the session metadata captured before the mutation so a revert can restore
/// the earlier tab/assignment state where safe.
pub fn record_session_operation(
    s: &mut State,
    description: impl Into<String>,
    detail: impl Into<String>,
    files: Vec<String>,
    before: Option<SessionMetadataSnapshot>,
) {
    let description = description.into();
    let detail = detail.into();
    let session_id = s.sessions.active_id().cloned();
    let session_label = s
        .sessions
        .active()
        .map_or_else(|| "Workspace".to_owned(), |session| session.title.clone());
    let id = format!(
        "session:{}:{}",
        session::unix_now(),
        s.timeline.journal.len() + 1
    );
    let snapshot = Some(TimelineSnapshot {
        files: files.clone(),
        diff: String::new(),
        summary: if files.is_empty() {
            "Session metadata".to_owned()
        } else {
            format!("{} affected", files.len())
        },
    });
    let after_operation = capture_active_session_fingerprint(s);
    let session_metadata = before.map(|mut metadata| {
        metadata.after_operation = after_operation.clone();
        metadata
    });
    s.timeline.journal.push(TimelineEntry {
        id,
        description,
        detail,
        timestamp: session::unix_now(),
        session_id,
        session_label,
        backend: TimelineBackend::Session,
        source: TimelineSource::SessionAction,
        safe: true,
        warning: None,
        steps: vec!["Restore the recorded session metadata".to_owned()],
        snapshot,
        session_metadata,
        files,
        target_head: None,
        current_head: None,
        git_op: None,
        jj_restore_op: None,
        jj_op: None,
    });
    refresh(s);
}

/// Records one lane apply/unapply for the Operations Timeline (#124).
///
/// When `git_op` is present the journal row carries the exact pre-operation session metadata
/// (including applied lanes) and shares the backend snapshot's id, so `refresh` keeps one
/// timeline entry whose undo restores both the exact working-tree bytes and the applied-lane set.
pub fn record_lane_operation(
    s: &mut State,
    description: impl Into<String>,
    detail: impl Into<String>,
    files: Vec<String>,
    before: Option<SessionMetadataSnapshot>,
    git_op: Option<OperationId>,
) {
    let description = description.into();
    let detail = detail.into();
    let session_id = s.sessions.active_id().cloned();
    let session_label = s
        .sessions
        .active()
        .map_or_else(|| "Workspace".to_owned(), |session| session.title.clone());
    let id = git_op.as_ref().map_or_else(
        || {
            format!(
                "session:{}:{}",
                session::unix_now(),
                s.timeline.journal.len() + 1
            )
        },
        |op| op.0.clone(),
    );
    let after_operation = capture_active_session_fingerprint(s);
    let session_metadata = before.map(|mut metadata| {
        metadata.after_operation = after_operation;
        metadata
    });
    let snapshot = Some(TimelineSnapshot {
        files: files.clone(),
        diff: String::new(),
        summary: if files.is_empty() {
            "Session metadata".to_owned()
        } else {
            format!("{} affected", files.len())
        },
    });
    s.timeline.journal.push(TimelineEntry {
        id,
        description,
        detail,
        timestamp: session::unix_now(),
        session_id,
        session_label,
        backend: TimelineBackend::Session,
        source: TimelineSource::SessionAction,
        safe: true,
        warning: None,
        steps: vec!["Restore the exact working-tree snapshot and applied lanes".to_owned()],
        snapshot,
        session_metadata,
        files,
        target_head: None,
        current_head: None,
        git_op,
        jj_restore_op: None,
        jj_op: None,
    });
    refresh(s);
}

/// Maps one jj [`UndoEntry`] onto a timeline entry whose undo restores the entry's
/// parent operation with `JjBackend::restore_to_operation` (#129).
#[must_use]
pub fn jj_timeline_entry(undo: &UndoEntry) -> TimelineEntry {
    let op_id = undo.operation.id.clone();
    let description = undo.menu_label();
    let warning = if undo.restorable {
        Some("restoring an earlier jj operation discards operations recorded after it".to_owned())
    } else {
        Some("jj root operation cannot be restored".to_owned())
    };
    TimelineEntry {
        id: op_id.0.clone(),
        description,
        detail: undo.label.clone(),
        timestamp: undo.operation.timestamp,
        session_id: None,
        session_label: "Workspace".to_owned(),
        backend: TimelineBackend::Jj,
        source: TimelineSource::OpLog,
        safe: undo.restorable,
        warning,
        steps: vec![
            "Restore the jj repository to the parent operation".to_owned(),
            "Update the working copy and bookmarks to that snapshot".to_owned(),
        ],
        snapshot: None,
        session_metadata: None,
        files: Vec::new(),
        target_head: None,
        current_head: None,
        git_op: None,
        jj_restore_op: undo.operation.parents.first().cloned(),
        jj_op: Some(op_id),
    }
}

/// Reloads backend `undo.rs` entries and merges them with the session journal.
pub fn refresh(s: &mut State) {
    let mut entries = Vec::new();
    if let (Some(backend), Some(repo)) = (&s.backend, &s.repo_id) {
        for undo in block_on(backend.undo_entries(repo, 40)).unwrap_or_default() {
            let (source, files) = match undo.kind {
                UndoEntryKind::Reflog => (TimelineSource::Reflog, Vec::new()),
                UndoEntryKind::DiscardSnapshot => (
                    TimelineSource::DiscardSnapshot,
                    undo.snapshot
                        .as_ref()
                        .map_or_else(Vec::new, |snap| snap.affected.clone()),
                ),
                UndoEntryKind::StashBackup => (TimelineSource::StashBackup, Vec::new()),
            };
            let (session_id, session_label) =
                attribute_session(s, &undo.description, &undo.detail, &files);
            entries.push(TimelineEntry {
                id: undo.id.0.clone(),
                description: undo.description.clone(),
                detail: undo.detail.clone(),
                timestamp: undo.timestamp,
                session_id: session_id.clone(),
                session_label,
                backend: TimelineBackend::Git,
                source,
                safe: undo.safe,
                warning: undo.warning.clone(),
                steps: Vec::new(),
                snapshot: None,
                session_metadata: s
                    .timeline
                    .journal
                    .iter()
                    .find(|j| j.git_op.as_ref() == Some(&undo.id))
                    .and_then(|j| j.session_metadata.clone())
                    .or_else(|| {
                        session_id.as_ref().and_then(|id| {
                            s.sessions.find(id).map(|session| {
                                SessionMetadataSnapshot::capture(session, &s.session_store)
                            })
                        })
                    }),
                files: files.clone(),
                target_head: undo.target_head.as_ref().map(|c| c.0.clone()),
                current_head: undo.current_head.as_ref().map(|c| c.0.clone()),
                git_op: Some(undo.id.clone()),
                jj_restore_op: None,
                jj_op: None,
            });
        }
    }
    if let (Some(jj), Some(repo)) = (&s.jj, &s.repo_id) {
        for undo in block_on(jj.undo_history(repo, 40)).unwrap_or_default() {
            let mut entry = jj_timeline_entry(&undo);
            let (session_id, session_label) =
                attribute_session(s, &entry.description, &entry.detail, &[]);
            entry.session_id = session_id;
            entry.session_label = session_label;
            entries.push(entry);
        }
    }
    entries.extend(s.timeline.journal.iter().cloned());
    sort_entries(&mut entries);
    s.timeline.entries = entries;
    let len = s.timeline.entries.len();
    if s.timeline.selected >= len {
        s.timeline.selected = len.saturating_sub(1);
    }
    s.lane_board.timeline_selected = s.timeline.selected;
}

fn sort_entries(entries: &mut Vec<TimelineEntry>) {
    // Stable sort preserves backend recency order (Git reflog / jj op-log) for same-second
    // operations, which is essential for choosing the correct jj parent operation to restore.
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.timestamp));
    let mut seen = std::collections::BTreeSet::new();
    entries.retain(|entry| seen.insert(entry.id.clone()));
}

/// Maps a backend operation to the session whose lane, branch or assignment it touched.
fn attribute_session(
    s: &State,
    description: &str,
    detail: &str,
    files: &[String],
) -> (Option<SessionId>, String) {
    let haystack = format!("{description} {detail}").to_ascii_lowercase();
    for session in s.sessions.sessions() {
        let branch = session
            .target_branch
            .as_deref()
            .or_else(|| {
                session
                    .lanes
                    .first()
                    .and_then(|lane| lane.ref_name.as_ref().map(|r| r.as_str()))
            })
            .unwrap_or("");
        if !branch.is_empty() && haystack.contains(&branch.to_ascii_lowercase()) {
            return (Some(session.id.clone()), session.title.clone());
        }
        if session.title.len() >= 3 && haystack.contains(&session.title.to_ascii_lowercase()) {
            return (Some(session.id.clone()), session.title.clone());
        }
        if !files.is_empty()
            && s.session_store
                .assignments_for(&session.id, None)
                .any(|a| files.iter().any(|f| f == &a.path))
        {
            return (Some(session.id.clone()), session.title.clone());
        }
    }
    (None, "Workspace".to_owned())
}

/// Fallback entries shown when no repository is open, keeping the timeline keyboard navigable.
fn fallback_entries(s: &State) -> Vec<TimelineEntry> {
    crate::lane_board::timeline_entries(s)
        .into_iter()
        .enumerate()
        .map(|(i, description)| TimelineEntry {
            id: format!("workspace:{i}"),
            description,
            detail: "Workspace status".to_owned(),
            timestamp: 0,
            session_id: None,
            session_label: "Workspace".to_owned(),
            backend: TimelineBackend::Session,
            source: TimelineSource::SessionAction,
            safe: true,
            warning: None,
            steps: Vec::new(),
            snapshot: None,
            session_metadata: None,
            files: Vec::new(),
            target_head: None,
            current_head: None,
            git_op: None,
            jj_restore_op: None,
            jj_op: None,
        })
        .collect()
}

/// Entries visible after applying the active session filter.
#[must_use]
pub fn visible_entries(s: &State) -> Vec<TimelineEntry> {
    let source = if s.timeline.entries.is_empty() {
        fallback_entries(s)
    } else {
        s.timeline.entries.clone()
    };
    match &s.timeline.filter {
        None => source,
        Some(id) => source
            .into_iter()
            .filter(|entry| {
                entry.session_id.as_ref() == Some(id)
                    || s.sessions
                        .find(id)
                        .is_some_and(|session| entry.session_label == session.title)
            })
            .collect(),
    }
}

/// Session labels available for the timeline filter bar.
#[must_use]
pub fn filter_options(s: &State) -> Vec<(Option<SessionId>, String)> {
    let mut out = vec![(None, "All sessions".to_owned())];
    for session in s.sessions.sessions() {
        out.push((Some(session.id.clone()), session.title.clone()));
    }
    out
}

/// Selects one visible entry, clamped to range, and refreshes its preview.
pub fn select(s: &mut State, index: usize) {
    let entries = visible_entries(s);
    if entries.is_empty() {
        s.timeline.selected = 0;
        s.lane_board.timeline_selected = 0;
        s.timeline.preview = None;
        return;
    }
    s.timeline.selected = index.min(entries.len() - 1);
    s.lane_board.timeline_selected = s.timeline.selected;
    preview_selected(s);
}

/// Moves the selection by `delta` with wrap-around.
pub fn move_selection(s: &mut State, delta: isize) {
    let entries = visible_entries(s);
    if entries.is_empty() {
        return;
    }
    let next = (s.timeline.selected as isize + delta).rem_euclid(entries.len() as isize) as usize;
    select(s, next);
    s.set_status(format!(
        "Timeline {}: {}",
        next + 1,
        entries[next].description
    ));
}

/// Cycles the timeline session filter (global → each session → global).
pub fn cycle_filter(s: &mut State) {
    let options = filter_options(s);
    let current = options
        .iter()
        .position(|(id, _)| id == &s.timeline.filter)
        .unwrap_or(0);
    let (next_id, label) = options[(current + 1) % options.len()].clone();
    s.timeline.filter = next_id;
    s.timeline.selected = 0;
    s.lane_board.timeline_selected = 0;
    preview_selected(s);
    s.set_status(format!("Timeline filter: {label}"));
}

/// Sets the timeline filter explicitly (used by tabs and tests).
pub fn set_filter(s: &mut State, filter: Option<SessionId>) {
    s.timeline.filter = filter;
    s.timeline.selected = 0;
    s.lane_board.timeline_selected = 0;
    preview_selected(s);
}

/// Keeps a per-session timeline scoped to the newly active session when switching tabs.
pub fn on_session_change(s: &mut State) {
    if s.timeline.filter.is_some() {
        s.timeline.filter = s.sessions.active_id().cloned();
        s.timeline.selected = 0;
        s.lane_board.timeline_selected = 0;
    }
    refresh(s);
    preview_selected(s);
}

/// Builds the snapshot preview (affected files + diff + steps) for `entry`.
#[must_use]
pub fn build_preview(s: &State, entry: &TimelineEntry) -> TimelineSnapshot {
    if let Some(snapshot) = &entry.snapshot
        && !snapshot.diff.is_empty()
    {
        return snapshot.clone();
    }
    if entry.backend == TimelineBackend::Git {
        let mut files = entry.files.clone();
        let mut diff = String::new();
        if let (Some(backend), Some(repo)) = (&s.backend, &s.repo_id) {
            if entry.source == TimelineSource::DiscardSnapshot
                && let Some(root) = &s.changes.repo_root
                && let Ok(entries) = block_on(backend.undo_entries(repo, 40))
                && let Some(undo) = entries.iter().find(|e| e.id.0 == entry.id)
                && let Some(snap) = &undo.snapshot
            {
                let git_dir = backend
                    .registry()
                    .managed(repo)
                    .and_then(|managed| managed.detection.git_dir.clone());
                if let Some(git_dir) = git_dir {
                    let saved_root = git_dir
                        .join("hallmark-undo")
                        .join(&snap.id)
                        .join("worktree");
                    for file in &snap.files {
                        let saved = saved_root.join(&file.path);
                        let current = root.join(&file.path);
                        let before = fs::read_to_string(&saved).unwrap_or_default();
                        let after = fs::read_to_string(&current).unwrap_or_default();
                        let piece = simple_diff(&file.path, &before, &after);
                        if !piece.is_empty() {
                            diff.push_str(&piece);
                        }
                    }
                }
                files = snap.affected.clone();
            } else if entry.source == TimelineSource::Reflog
                && let Some(root) = &s.changes.repo_root
                && let (Some(target), Some(current)) = (&entry.target_head, &entry.current_head)
                && let Ok(out) = block_on(backend.pool().git(
                    ["diff", "--unified=1", target.as_str(), current.as_str()],
                    root.as_path(),
                ))
            {
                let raw = out.stdout_utf8();
                diff = truncate_lines(&raw, 40);
                files = raw
                    .lines()
                    .filter_map(|line| line.strip_prefix("+++ b/"))
                    .map(str::to_owned)
                    .collect();
            }
        }
        let summary = if files.is_empty() {
            entry.detail.clone()
        } else {
            format!("{} file(s)", files.len())
        };
        return TimelineSnapshot {
            files,
            diff,
            summary,
        };
    }
    if entry.backend == TimelineBackend::Jj {
        if let (Some(jj), Some(root)) = (
            &s.jj,
            s.jj_view
                .repo_root
                .as_ref()
                .or(s.changes.repo_root.as_ref()),
        ) && let Some(op) = &entry.jj_op
            && let Ok(raw) = jj.cli().output(root, &["op", "show", op.as_str()])
        {
            let diff = truncate_lines(&raw, 40);
            let files: Vec<String> = raw
                .lines()
                .filter_map(|line| {
                    ["M ", "A ", "D ", "R "]
                        .iter()
                        .find_map(|prefix| line.strip_prefix(prefix))
                        .map(|rest| rest.trim().to_owned())
                })
                .collect();
            let summary = if files.is_empty() {
                entry.detail.clone()
            } else {
                format!("{} file(s)", files.len())
            };
            return TimelineSnapshot {
                files,
                diff,
                summary,
            };
        }
        return TimelineSnapshot {
            files: Vec::new(),
            diff: entry.detail.clone(),
            summary: entry.detail.clone(),
        };
    }
    entry.snapshot.clone().unwrap_or_else(|| TimelineSnapshot {
        files: entry.files.clone(),
        diff: entry.detail.clone(),
        summary: entry.detail.clone(),
    })
}

/// Opens the preview for the selected entry and reports its files/warnings in the status bar.
pub fn preview_selected(s: &mut State) {
    let entries = visible_entries(s);
    let Some(entry) = entries.get(s.timeline.selected.min(entries.len().saturating_sub(1))) else {
        s.timeline.preview_open = false;
        s.timeline.preview = None;
        return;
    };
    let entry = entry.clone();
    let snapshot = build_preview(s, &entry);
    let files = if snapshot.files.is_empty() {
        "no file changes".to_owned()
    } else {
        snapshot.files.join(", ")
    };
    let mut status = format!("Timeline preview: {} — {files}", entry.description);
    let warnings = entry.warnings();
    if !warnings.is_empty() {
        status.push_str(" · Warning: ");
        status.push_str(&warnings.join("; "));
    }
    s.timeline.preview_open = true;
    s.timeline.preview = Some(snapshot);
    s.timeline.last_warning = entry.warning.clone();
    s.set_status(status);
}

/// Reverts one entry, restoring backend state and session metadata where safe.
///
/// Returns an error with a plain-language warning without mutating anything when the current
/// repository state would lose uncommitted work.
pub fn revert_entry(s: &mut State, entry: &TimelineEntry) -> Result<RevertResult, String> {
    if !entry.safe {
        return Err(entry.warning.clone().unwrap_or_else(|| {
            "this operation is not safe to undo in the current state".to_owned()
        }));
    }
    let mut warnings = entry.warnings();
    let mut actions = Vec::new();
    let mut consumed_id = None;
    match entry.backend {
        TimelineBackend::Git => {
            let backend = s
                .backend
                .clone()
                .ok_or_else(|| "no Git repository open".to_owned())?;
            let repo = s
                .repo_id
                .clone()
                .ok_or_else(|| "no repository open".to_owned())?;
            let git_op = entry
                .git_op
                .as_ref()
                .ok_or_else(|| "this operation has no Git undo entry".to_owned())?;
            let plan = block_on(backend.undo_plan(&repo, git_op)).map_err(|e| e.to_string())?;
            for warning in plan.warnings {
                if entry.source == TimelineSource::Reflog && warning.contains("cannot undo safely")
                {
                    return Err(warning);
                }
                if !warnings.contains(&warning) {
                    warnings.push(warning);
                }
            }
            if entry.source == TimelineSource::Reflog {
                for warning in &warnings {
                    if warning.contains("uncommitted changes")
                        || warning.contains("in progress")
                        || warning.contains("no earlier HEAD")
                    {
                        return Err(format!("cannot undo safely: {warning}"));
                    }
                }
            }
            let outcome =
                block_on(backend.undo_operation(&repo, Some(git_op))).map_err(|e| e.to_string())?;
            actions.extend(outcome.actions);
            for warning in outcome.warnings {
                if !warnings.contains(&warning) {
                    warnings.push(warning);
                }
            }
            consumed_id = Some(entry.id.clone());
        }
        TimelineBackend::Jj => {
            let jj =
                s.jj.clone()
                    .ok_or_else(|| "no jj repository open".to_owned())?;
            let repo = s
                .repo_id
                .clone()
                .ok_or_else(|| "no repository open".to_owned())?;
            let op = if let Some(target) = &entry.jj_restore_op {
                block_on(jj.restore_to_operation(&repo, target))
            } else {
                block_on(jj.undo_last(&repo))
            }
            .map_err(|e| e.to_string())?;
            actions.push(format!(
                "Restored jj repository to operation {}",
                op.description
            ));
        }
        TimelineBackend::Session => {
            actions.push("Restored session metadata".to_owned());
            consumed_id = Some(entry.id.clone());
        }
    }
    if let Some(metadata) = &entry.session_metadata {
        let restore = match s.sessions.find_mut(&metadata.session_id) {
            Some(session) if metadata.is_safe_to_restore(session, &s.session_store) => {
                session.title = metadata.title.clone();
                session.selected_lane = metadata.selected_lane;
                session.target_branch = metadata.target_branch.clone();
                s.session_store
                    .assignments
                    .retain(|a| a.session_id != metadata.session_id);
                s.session_store
                    .assignments
                    .extend(metadata.assignments.iter().cloned());
                true
            }
            _ => false,
        };
        if !restore {
            warnings.push(
                "session metadata changed since this operation; kept the current session state"
                    .to_owned(),
            );
        }
        if metadata.after_operation.is_some() {
            let expected: std::collections::BTreeSet<String> =
                metadata.applied_lanes.iter().cloned().collect();
            s.lane_board.applied.retain(|id, _| expected.contains(id));
            s.lane_board.applied_lanes = expected;
        }
    }
    if let Some(id) = consumed_id {
        s.timeline.journal.retain(|j| j.id.as_str() != id.as_str());
        s.timeline.entries.retain(|e| e.id.as_str() != id.as_str());
    }
    let message = format!("Undo: {} — {}", entry.description, actions.join("; "));
    Ok(RevertResult { message, warnings })
}

/// One-click revert of the selected visible timeline entry.
pub fn revert_selected(s: &mut State, _tx: &mut Tx) {
    let entries = visible_entries(s);
    let Some(entry) = entries
        .get(s.timeline.selected.min(entries.len().saturating_sub(1)))
        .cloned()
    else {
        s.set_status("Undo: no operation selected");
        return;
    };
    match revert_entry(s, &entry) {
        Ok(result) => {
            let mut message = result.message;
            if !result.warnings.is_empty() {
                message.push_str(" · Warning: ");
                message.push_str(&result.warnings.join("; "));
            }
            s.timeline.last_revert = Some(message.clone());
            s.timeline.last_warning = None;
            refresh(s);
            preview_selected(s);
            s.timeline.preview = Some(build_preview(s, &entry));
            s.set_status(message.clone());
            s.pending_status = Some(message);
            if s.backend.is_some() {
                s.dispatch(changes::RepoAction::Refresh);
            }
            if let (Some(jj), Some(repo)) = (s.jj.clone(), s.repo_id.clone())
                && let Ok((_, meta)) = jj_view::load_jj(&jj, &repo)
            {
                // Best-effort metadata refresh: never overwrite the plain-language undo
                // status even if the restored operation has no working-copy commit.
                s.jj_view.meta = meta;
            }
            tabs::sync_badges(s);
        }
        Err(warning) => {
            s.timeline.last_warning = Some(warning.clone());
            s.set_status(format!("Undo blocked: {warning}"));
        }
    }
}

/// One-click plain-language undo of the most recent history rewrite (#122).
///
/// Uses the exact `hallmark-history-undo` record created by the rewrite (the same `undo.rs`
/// plain-language label is shown in the timeline banner), avoiding same-second reflog ties
/// picking an intermediate rebase step instead of the pre-rewrite HEAD.
pub fn undo_last_rewrite(s: &mut State, tx: &mut Tx) {
    crate::reorder::undo_rewrite(s, tx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionKind;

    #[test]
    fn timestamp_formats_utc_deterministically() {
        assert_eq!(format_timestamp(0), "—");
        assert_eq!(format_timestamp(1_700_000_000), "2023-11-14 22:13 UTC");
    }

    #[test]
    fn simple_diff_shows_replaced_lines() {
        let diff = simple_diff("a.txt", "one\ntwo\n", "one\nthree\n");
        assert!(diff.contains("-two\n"));
        assert!(diff.contains("+three\n"));
        assert_eq!(simple_diff("a.txt", "same\n", "same\n"), "");
    }

    #[test]
    fn same_second_entries_preserve_backend_recency_order() {
        let mut s = State::new(0);
        s.timeline.journal.push(TimelineEntry {
            id: "older-op".to_owned(),
            description: "Undo: older".to_owned(),
            detail: String::new(),
            timestamp: 1_700_000_000,
            session_id: None,
            session_label: "Workspace".to_owned(),
            backend: TimelineBackend::Jj,
            source: TimelineSource::OpLog,
            safe: true,
            warning: None,
            steps: Vec::new(),
            snapshot: None,
            session_metadata: None,
            files: Vec::new(),
            target_head: None,
            current_head: None,
            git_op: None,
            jj_restore_op: Some(OperationId::new("parent".to_owned())),
            jj_op: None,
        });
        s.timeline.journal.push(TimelineEntry {
            id: "newer-op".to_owned(),
            description: "Undo: newer".to_owned(),
            detail: String::new(),
            timestamp: 1_700_000_000,
            session_id: None,
            session_label: "Workspace".to_owned(),
            backend: TimelineBackend::Jj,
            source: TimelineSource::OpLog,
            safe: true,
            warning: None,
            steps: Vec::new(),
            snapshot: None,
            session_metadata: None,
            files: Vec::new(),
            target_head: None,
            current_head: None,
            git_op: None,
            jj_restore_op: None,
            jj_op: None,
        });
        refresh(&mut s);
        let ids: Vec<&str> = s
            .timeline
            .entries
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(ids, vec!["older-op", "newer-op"]);
    }

    #[test]
    fn session_metadata_restore_is_safe_only_when_unchanged() {
        let mut s = State::new(0);
        let session = Session::new(
            SessionKind::BranchLane,
            "my-feature".to_owned(),
            hallmark_core::RepoId::new("git:test"),
            1,
        );
        let id = s.sessions.add(session).expect("add session");
        let before = capture_active_session_metadata(&s);
        assert!(before.is_some(), "adding a session activates it");
        s.sessions.switch(&id).expect("activate");
        let metadata = capture_active_session_metadata(&s).expect("active metadata");
        let active = s.sessions.active().expect("active");
        assert!(metadata.is_safe_to_restore(active, &s.session_store));
        s.sessions.find_mut(&id).expect("session").title = "renamed".to_owned();
        assert!(
            !metadata.is_safe_to_restore(s.sessions.find(&id).expect("session"), &s.session_store)
        );
    }

    #[test]
    fn filter_and_selection_are_keyboard_navigable() {
        let mut s = State::new(0);
        let entries = fallback_entries(&s);
        let count = entries.len();
        assert!(count > 1);
        assert_eq!(visible_entries(&s).len(), count);
        move_selection(&mut s, 1);
        assert_eq!(s.timeline.selected, 1);
        assert!(s.status.contains("Timeline 2:"));
        preview_selected(&mut s);
        assert!(s.status.contains("Timeline preview:"));
        cycle_filter(&mut s);
        assert_eq!(s.timeline.filter, None);
    }

    #[test]
    fn session_operations_appear_in_filtered_timeline() {
        let mut s = State::new(0);
        let session = Session::new(
            SessionKind::BranchLane,
            "my-feature".to_owned(),
            hallmark_core::RepoId::new("git:test"),
            1,
        );
        let id = s.sessions.add(session).expect("add session");
        s.sessions.switch(&id).expect("activate");
        let before = capture_active_session_metadata(&s);
        record_session_operation(
            &mut s,
            "Assigned 2 hunks to my-feature".to_owned(),
            "src/a.rs, src/b.rs".to_owned(),
            vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()],
            before,
        );
        assert!(
            visible_entries(&s)
                .iter()
                .any(|e| e.description == "Assigned 2 hunks to my-feature")
        );
        set_filter(&mut s, Some(id.clone()));
        assert!(
            visible_entries(&s)
                .iter()
                .all(|e| e.session_id.as_ref() == Some(&id))
        );
        set_filter(&mut s, None);
        assert_eq!(s.timeline.filter, None);
    }

    #[test]
    fn jj_undo_entry_maps_to_parent_operation_restore() {
        use hallmark_core::{Operation, OperationId, OperationKind};

        let undo = UndoEntry {
            operation: Operation {
                id: OperationId::new("op-new".to_owned()),
                kind: OperationKind::Split,
                description: "split a.txt".to_owned(),
                timestamp: 1_700_000_000,
                author: None,
                affected: Vec::new(),
                parents: vec![OperationId::new("op-parent".to_owned())],
            },
            label: "split a.txt from working copy".to_owned(),
            restorable: true,
        };
        let entry = jj_timeline_entry(&undo);
        assert_eq!(entry.backend, TimelineBackend::Jj);
        assert_eq!(entry.source, TimelineSource::OpLog);
        assert_eq!(entry.description, "Undo: split a.txt from working copy");
        assert_eq!(
            entry.jj_restore_op.as_ref().map(OperationId::as_str),
            Some("op-parent"),
            "undo restores the UndoEntry parent via restore_to_operation"
        );
        assert!(entry.safe);
        assert!(
            entry
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("discards"))
        );

        let root_undo = UndoEntry {
            operation: Operation {
                id: OperationId::new("op-root".to_owned()),
                kind: OperationKind::Checkout,
                description: "initialize repo".to_owned(),
                timestamp: 1_699_999_999,
                author: None,
                affected: Vec::new(),
                parents: Vec::new(),
            },
            label: "initialize repo".to_owned(),
            restorable: false,
        };
        let root = jj_timeline_entry(&root_undo);
        assert!(!root.safe);
        assert_eq!(root.jj_restore_op, None);
        assert!(
            root.warning
                .as_deref()
                .is_some_and(|w| w.contains("root operation"))
        );
    }
}

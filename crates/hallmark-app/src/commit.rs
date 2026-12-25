//! Commit message editor for lane staged drop zones (issue #118).
//!
//! Pressing "Start a commit" on a lane card opens a modal editor where the user types a commit
//! message for the files/hunks dropped into that lane's staged drop zone. Submitting dispatches
//! [`crate::changes::RepoAction::Commit`] so the Git write happens on the off-thread task pool
//! (synchronously in headless E2E), reusing `hallmark-git`'s commit path and hooks.

use hallmark_core::VcsCapability;
use rune::tok::{space, type_};
use rune::{Cx, El, Tx, col, el, row, text, text_input};

use crate::State;
use crate::changes::RepoAction;
use crate::lane_board;
use crate::operations_timeline;
use crate::reorder::{self, CommitCardAction};
use crate::session::{SessionAction, SessionCapabilities};
use crate::theme;

/// Which commit message flow the modal editor is serving (#122).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CommitEditorMode {
    #[default]
    NewCommit,
    EditMessage,
}

/// UI state of the lane commit message editor.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CommitEditorState {
    pub open: bool,
    pub lane_id: String,
    pub lane_title: String,
    pub message: rune::TextEdit,
    /// Paths dropped into the lane's staged zone, in insertion order.
    pub staged_paths: Vec<String>,
    pub last_error: Option<String>,
    pub mode: CommitEditorMode,
    /// Commit card being reworded in [`CommitEditorMode::EditMessage`].
    pub target_short_id: Option<String>,
    pub original_message: String,
}

impl CommitEditorState {
    /// Opens the editor for `lane_id`, carrying over any staged paths from the lane board.
    pub fn open(
        &mut self,
        lane_id: impl Into<String>,
        lane_title: impl Into<String>,
        staged_paths: Vec<String>,
    ) {
        self.open = true;
        self.mode = CommitEditorMode::NewCommit;
        self.lane_id = lane_id.into();
        self.lane_title = lane_title.into();
        self.message = rune::TextEdit::new("");
        self.staged_paths = staged_paths;
        self.last_error = None;
        self.target_short_id = None;
        self.original_message.clear();
    }

    /// Opens the editor to reword an existing commit card (#122).
    pub fn open_edit_message(&mut self, short_id: impl Into<String>, original: impl Into<String>) {
        let original = original.into();
        self.open = true;
        self.mode = CommitEditorMode::EditMessage;
        self.target_short_id = Some(short_id.into());
        self.original_message = original.clone();
        self.message = rune::TextEdit::new(&original);
        self.staged_paths.clear();
        self.last_error = None;
    }

    /// Closes the editor without committing.
    pub fn close(&mut self) {
        self.open = false;
        self.last_error = None;
    }

    /// Trimmed commit message entered by the user.
    #[must_use]
    pub fn trimmed_message(&self) -> &str {
        self.message.text.trim()
    }
}

/// Opens the commit editor for the active/focused lane, gated on the session's commit capability.
pub fn open_for_lane(s: &mut State, lane_id: &str, lane_title: &str) {
    let caps = lane_board::active_capabilities(s);
    if !caps.commit {
        s.set_status(format!(
            "Commit in lane {lane_title} requires StagingIndex or a jj working copy"
        ));
        return;
    }
    let staged = s
        .lane_board
        .staged
        .get(lane_id)
        .cloned()
        .unwrap_or_default();
    s.commit_editor.open(lane_id, lane_title, staged);
    s.set_status(format!(
        "Commit message editor open for lane {lane_title} ({} staged file(s))",
        s.commit_editor.staged_paths.len()
    ));
}

/// Submits the editor message as a commit of the staged lane changes.
///
/// The backend write is dispatched via [`crate::State::dispatch`]; an empty message or missing
/// repository/backend leaves the editor open with an actionable status message.
pub fn submit(s: &mut State, _tx: &mut Tx) {
    if !s.commit_editor.open {
        s.set_status("No commit editor open");
        return;
    }
    if s.commit_editor.mode == CommitEditorMode::EditMessage {
        submit_edit_message(s);
        return;
    }
    let caps = lane_board::active_capabilities(s);
    if !caps.supports(SessionAction::Commit) {
        let message = "Commit blocked: session does not allow commit".to_owned();
        s.commit_editor.last_error = Some(message.clone());
        s.set_status(message);
        return;
    }
    let message = s.commit_editor.trimmed_message().to_owned();
    if message.is_empty() {
        let err = "Commit message cannot be empty".to_owned();
        s.commit_editor.last_error = Some(err.clone());
        s.set_status(err);
        return;
    }
    if s.backend.is_none() {
        let err = "No repository open — stage changes in a repository before committing".to_owned();
        s.commit_editor.last_error = Some(err.clone());
        s.set_status(err);
        return;
    }
    let lane_title = s.commit_editor.lane_title.clone();
    let staged_count = s.commit_editor.staged_paths.len();
    let lane_id = s.commit_editor.lane_id.clone();
    s.lane_board.staged.remove(&lane_id);
    s.commit_editor.close();
    s.pending_status = Some(format!(
        "Committed {staged_count} staged file(s) in lane {lane_title}"
    ));
    s.dispatch(RepoAction::Commit { message });
}

/// Applies the edited message as a `reword` preview for the selected commit card (#122).
fn submit_edit_message(s: &mut State) {
    let message = s.commit_editor.trimmed_message().to_owned();
    let short_id = s.commit_editor
        .target_short_id
        .clone()
        .unwrap_or_default();
    if message.is_empty() {
        let err = "Commit message cannot be empty".to_owned();
        s.commit_editor.last_error = Some(err.clone());
        s.set_status(err);
        return;
    }
    if !gate(s, SessionAction::Rebase, "Edit message") {
        s.commit_editor.last_error = Some(s.status.clone());
        return;
    }
    s.commit_editor.close();
    reorder::preview_card_action(
        s,
        CommitCardAction::EditMessage {
            short_id,
            message,
        },
    );
}

/// Cancels the commit editor, preserving staged lane paths for another attempt.
pub fn cancel(s: &mut State, _tx: &mut Tx) {
    if !s.commit_editor.open {
        s.set_status("No commit editor open");
        return;
    }
    if s.commit_editor.mode == CommitEditorMode::EditMessage {
        let short_id = s.commit_editor.target_short_id.clone().unwrap_or_default();
        s.commit_editor.close();
        s.set_status(format!("Cancelled message edit for {short_id}"));
        return;
    }
    let title = s.commit_editor.lane_title.clone();
    s.commit_editor.close();
    s.set_status(format!("Cancelled commit in lane {title}"));
}

/// Renders the commit message editor as a modal overlay.
#[must_use]
pub fn view(s: &State, _cx: &mut Cx<State>) -> El {
    let p = s.theme.paint();
    let editor = &s.commit_editor;
    let editing = editor.mode == CommitEditorMode::EditMessage;
    let title = if editing {
        format!(
            "Edit commit message — {}",
            editor.target_short_id.as_deref().unwrap_or("")
        )
    } else {
        format!("Start a commit — {}", editor.lane_title)
    };
    let staged = if editing {
        format!(
            "Original: {}",
            editor.original_message.lines().next().unwrap_or("")
        )
    } else if editor.staged_paths.is_empty() {
        "No lane-staged files — commit staged index changes".to_owned()
    } else {
        format!("Staged for commit: {}", editor.staged_paths.join(", "))
    };

    let mut dialog = col()
        .key("commit-editor")
        .role("dialog")
        .label(format!(
            "Commit message editor for lane {}",
            editor.lane_title
        ))
        .modal(true, |st: &mut State| st.commit_editor.close())
        .active_descendant("commit-editor-message")
        .w(520.0)
        .padding(space::S3)
        .gap(space::S2)
        .radius(p.radius_lg)
        .fill(p.overlay_bg)
        .border(1.0, p.card_border)
        .child(
            text(title.as_str())
                .key("commit-editor-title")
                .font(type_::TITLE)
                .color(p.header_text),
        )
        .child(
            text(staged)
                .key("commit-editor-staged")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary)
                .wrap(),
        )
        .child(
            text_input(&editor.message, type_::BODY.lh(22.0))
                .key("commit-editor-message")
                .label("Commit message")
                .placeholder("Describe this commit…", p.text_secondary)
                .indent_with_tab(false)
                .h(76.0)
                .w_full()
                .px(space::S2)
                .radius(p.radius_sm)
                .fill(p.input_bg)
                .border(1.0, p.card_border)
                .color(p.text)
                .on_edit(|st: &mut State| &mut st.commit_editor.message),
        );
    if let Some(err) = &editor.last_error {
        dialog = dialog.child(
            text(err.as_str())
                .key("commit-editor-error")
                .font(type_::MONO_CAPTION)
                .color(p.danger)
                .wrap(),
        );
    }
    dialog = dialog.child(
        row()
            .key("commit-editor-actions")
            .w_full()
            .gap(space::S2)
            .items_center()
            .child(theme::focus_ring(
                row()
                    .key("commit-editor-submit")
                    .role("button")
                    .label(if editing {
                        "Apply edited commit message"
                    } else {
                        "Commit staged changes"
                    })
                    .h(28.0)
                    .px(space::S3)
                    .items_center()
                    .radius(p.radius_sm)
                    .fill(p.accent)
                    .child(
                        text(if editing { "Apply" } else { "Commit" })
                            .font(type_::LABEL)
                            .color(p.text_on_accent),
                    )
                    .on_press(|st: &mut State, tx: &mut Tx| submit(st, tx)),
                &p,
            ))
            .child(theme::focus_ring(
                row()
                    .key("commit-editor-cancel")
                    .role("button")
                    .label("Cancel commit")
                    .h(28.0)
                    .px(space::S3)
                    .items_center()
                    .radius(p.radius_sm)
                    .fill(p.control)
                    .border(1.0, p.card_border)
                    .child(text("Cancel").font(type_::LABEL).color(p.text))
                    .on_press(|st: &mut State, tx: &mut Tx| cancel(st, tx)),
                &p,
            ))
            .child(
                text("mod+alt+shift+t commit · mod+alt+shift+esc cancel")
                    .key("commit-editor-hint")
                    .font(type_::MONO_CAPTION)
                    .color(p.text_secondary)
                    .truncate_fade(),
            ),
    );

    el().key("commit-editor-scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(p.scrim)
        .center()
        .child(dialog)
}

/// Capability gate for the staged commit action.
#[must_use]
pub fn can_commit(caps: SessionCapabilities) -> bool {
    caps.supports(SessionAction::Commit)
}

/// `(short_id, index_in_reorder_commits)` of the selected commit card on the lane board.
#[must_use]
pub fn selected_commit(s: &State) -> Option<(String, usize)> {
    let short_id = lane_board::ordered_commits(s)
        .get(s.lane_board.selected_card)
        .map(|c| c.short_id.clone())?;
    let index = s
        .reorder
        .commits
        .iter()
        .position(|c| c.short_id == short_id)?;
    Some((short_id, index))
}

fn gate(s: &mut State, action: SessionAction, label: &str) -> bool {
    let allowed = if s.sessions.active().is_some() {
        lane_board::active_capabilities(s).supports(action)
    } else {
        let vcs = match action {
            SessionAction::Rebase => VcsCapability::Rebase,
            SessionAction::Squash => VcsCapability::Squash,
            SessionAction::Undo => VcsCapability::Undo,
            _ => VcsCapability::Rebase,
        };
        s.changes
            .capabilities
            .is_some_and(|caps| caps.supports_vcs(vcs))
    };
    if allowed {
        true
    } else {
        s.set_status(format!("{label} blocked: session lacks capability"));
        false
    }
}

/// Opens the message editor to reword the selected commit (#122).
pub fn open_edit_message(s: &mut State, _tx: &mut Tx) {
    if !gate(s, SessionAction::Rebase, "Edit message") {
        return;
    }
    let Some((short_id, idx)) = selected_commit(s) else {
        s.set_status("Edit message: no commit selected");
        return;
    };
    let original = s.reorder.commits[idx].subject.clone();
    s.commit_editor.open_edit_message(short_id, original);
    s.set_status(format!("Edit message for {short_id}"));
}

/// Removes one changed file from the selected commit, leaving its changes uncommitted (#122).
pub fn uncommit_file(s: &mut State, _tx: &mut Tx) {
    if !gate(s, SessionAction::Rebase, "Uncommit file") {
        return;
    }
    let Some((short_id, _)) = selected_commit(s) else {
        s.set_status("Uncommit file: no commit selected");
        return;
    };
    let files = lane_board::commit_changed_files(s, &short_id);
    let Some(path) = files
        .get(s.lane_board.selected_commit_file.min(files.len().saturating_sub(1)))
        .cloned()
    else {
        s.set_status(format!("Uncommit file: no changed files recorded for {short_id}"));
        return;
    };
    reorder::preview_card_action(
        s,
        CommitCardAction::UncommitFile {
            short_id,
            path,
        },
    );
}

/// Drops the selected commit from history, leaving its changes uncommitted (#122).
pub fn undo_commit(s: &mut State, _tx: &mut Tx) {
    if !gate(s, SessionAction::Rebase, "Undo commit") {
        return;
    }
    let Some((short_id, _)) = selected_commit(s) else {
        s.set_status("Undo commit: no commit selected");
        return;
    };
    reorder::preview_card_action(s, CommitCardAction::UndoCommit { short_id });
}

/// Splits the selected commit into an empty commit + uncommitted changes for dragging (#122).
pub fn split_commit(s: &mut State, _tx: &mut Tx) {
    if !gate(s, SessionAction::Rebase, "Split commit") {
        return;
    }
    let Some((short_id, _)) = selected_commit(s) else {
        s.set_status("Split commit: no commit selected");
        return;
    };
    reorder::preview_card_action(s, CommitCardAction::Split { short_id });
}

/// Squashes the selected commit into its older neighbour (#122).
pub fn squash_with_previous(s: &mut State, _tx: &mut Tx) {
    if !gate(s, SessionAction::Squash, "Squash with previous") {
        return;
    }
    let Some((short_id, _)) = selected_commit(s) else {
        s.set_status("Squash with previous: no commit selected");
        return;
    };
    reorder::preview_card_action(s, CommitCardAction::SquashWithPrevious { short_id });
}

/// Moves the selected commit card up (`-1`) or down (`+1`) in display order (#122).
pub fn move_card(s: &mut State, _tx: &mut Tx, delta: isize) {
    if !gate(s, SessionAction::Rebase, "Move commit") {
        return;
    }
    let len = lane_board::ordered_commits(s).len();
    if len == 0 {
        s.set_status("Move commit: no commit selected");
        return;
    }
    let display_idx = s.lane_board.selected_card.min(len - 1) as isize;
    let next_display = display_idx + delta;
    if next_display < 0 || next_display >= len as isize {
        s.set_status("Cannot move commit past the end of the rail");
        return;
    }
    let to_commits_idx = |display: isize| -> isize {
        if s.lane_board.commit_order == lane_board::CommitOrder::OldestFirst {
            (len as isize - 1) - display
        } else {
            display
        }
    };
    let reorder_delta = to_commits_idx(next_display) - to_commits_idx(display_idx);
    let Some((short_id, _)) = selected_commit(s) else {
        return;
    };
    s.lane_board.selected_card = next_display as usize;
    reorder::preview_card_action(
        s,
        CommitCardAction::Move {
            short_id,
            delta: reorder_delta,
        },
    );
}

/// Moves the selected commit card onto another lane (keyboard equivalent of a lane drop).
pub fn move_to_lane(s: &mut State, _tx: &mut Tx, lane_index: usize) {
    if !gate(s, SessionAction::Rebase, "Move commit to lane") {
        return;
    }
    let Some((short_id, _)) = selected_commit(s) else {
        s.set_status("Move commit to lane: no commit selected");
        return;
    };
    reorder::preview_move_to_lane(s, &short_id, lane_index);
}

/// One-click plain-language undo of the last rewrite (#122).
pub fn undo_last_rewrite(s: &mut State, tx: &mut Tx) {
    if !gate(s, SessionAction::Undo, "Undo rewrite") {
        return;
    }
    operations_timeline::undo_last_rewrite(s, tx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::RailPanel;
    use rune::Tx;

    #[test]
    fn editor_opens_with_staged_paths_and_cancels_without_losing_them() {
        let mut s = State::new(0);
        crate::tabs::seed_demo_sessions(&mut s, 1);
        let lane_id = s
            .sessions
            .active()
            .and_then(|session| session.lanes.first())
            .expect("lane")
            .id
            .clone();
        s.lane_board
            .staged
            .insert(lane_id.clone(), vec!["src/a.rs".to_owned()]);
        let mut tx = Tx::default();
        crate::shell::execute(&mut s, &mut tx, "lane.start_commit");
        assert!(s.commit_editor.open);
        assert_eq!(s.commit_editor.lane_id, lane_id);
        assert_eq!(s.commit_editor.staged_paths, vec!["src/a.rs"]);
        s.rail_panel = Some(RailPanel::LaneBoard);
        let rt = crate::headless_runtime(s);
        let elements = rt.elements();
        assert!(
            elements
                .iter()
                .any(|e| e.key.as_deref() == Some("commit-editor"))
        );
        assert!(
            elements
                .iter()
                .any(|e| e.key.as_deref() == Some("commit-editor-message"))
        );
        assert!(
            elements
                .iter()
                .any(|e| e.key.as_deref() == Some("commit-editor-submit"))
        );
        assert!(
            elements
                .iter()
                .any(|e| e.key.as_deref() == Some("commit-editor-cancel"))
        );
    }

    #[test]
    fn submit_requires_message_and_dispatches_commit() {
        let mut s = State::new(0);
        crate::tabs::seed_demo_sessions(&mut s, 1);
        let mut tx = Tx::default();
        s.lane_board
            .staged
            .insert("lane-0".to_owned(), vec!["src/a.rs".to_owned()]);
        open_for_lane(&mut s, "lane-0", "Lane 0");
        submit(&mut s, &mut tx);
        assert!(s.commit_editor.open, "empty message keeps editor open");
        assert_eq!(
            s.commit_editor.last_error.as_deref(),
            Some("Commit message cannot be empty")
        );

        s.commit_editor.message = rune::TextEdit::new("feat: add lane rails");
        submit(&mut s, &mut tx);
        assert!(
            s.commit_editor
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("No repository"))
        );
        assert!(s.commit_editor.open, "no backend keeps editor open");
        cancel(&mut s, &mut tx);
        assert!(!s.commit_editor.open);
    }

    #[test]
    fn editor_respects_capability_gates() {
        let mut s = State::new(0);
        crate::tabs::seed_demo_sessions(&mut s, 3);
        // Unapproved PR session cannot commit.
        let pr_id = s.sessions.sessions()[2].id.clone();
        s.sessions.switch(&pr_id).expect("activate PR session");
        open_for_lane(&mut s, "pr/3", "#3 PR");
        assert!(!s.commit_editor.open);
        assert!(s.status.contains("requires StagingIndex"));
    }

    #[test]
    fn edit_message_mode_previews_reword_and_cancels_cleanly() {
        let mut s = State::new(0);
        crate::tabs::seed_demo_sessions(&mut s, 1);
        s.reorder.commits = vec![hallmark_git::rebase_ops::CommitInfo {
            oid: "aaaaaaa".to_owned(),
            short_id: "aaa".to_owned(),
            subject: "original subject".to_owned(),
            parents: Vec::new(),
            refs: Vec::new(),
            published: false,
        }];
        s.lane_board.selected_card = 0;
        let mut tx = Tx::default();
        assert_eq!(
            selected_commit(&s).map(|(short_id, _)| short_id),
            Some("aaa".to_owned())
        );

        open_edit_message(&mut s, &mut tx);
        assert!(s.commit_editor.open);
        assert_eq!(s.commit_editor.mode, CommitEditorMode::EditMessage);
        assert_eq!(s.commit_editor.message.text, "original subject");
        s.commit_editor.message = rune::TextEdit::new("feat: reworded");
        submit(&mut s, &mut tx);
        assert!(!s.commit_editor.open, "preview takes over from the modal");
        assert!(
            s.status.contains("open repository"),
            "no backend keeps the reword as a preview only: {}",
            s.status
        );
        open_edit_message(&mut s, &mut tx);
        cancel(&mut s, &mut tx);
        assert!(!s.commit_editor.open);
        assert!(s.status.contains("Cancelled message edit for aaa"));
    }

    #[test]
    fn commit_card_actions_are_registered_without_a_backend() {
        let registry = crate::command::CommandRegistry::new(crate::shell::default_commands())
            .expect("commands");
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
            assert!(registry.get(id).is_some(), "missing {id}");
        }
        let mut s = State::new(0);
        crate::tabs::seed_demo_sessions(&mut s, 1);
        let mut tx = Tx::default();
        for command in [
            "commit.undo_commit",
            "commit.split",
            "commit.squash_previous",
            "commit.uncommit_file",
            "commit.card_up",
            "commit.move_to_lane",
        ] {
            crate::shell::execute(&mut s, &mut tx, command);
            assert!(
                s.status.contains("No commits") || s.status.contains("no commit"),
                "{command}: unexpected status {}",
                s.status
            );
        }
    }
}

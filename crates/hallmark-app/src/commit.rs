//! Commit message editor for lane staged drop zones (issue #118).
//!
//! Pressing "Start a commit" on a lane card opens a modal editor where the user types a commit
//! message for the files/hunks dropped into that lane's staged drop zone. Submitting dispatches
//! [`crate::changes::RepoAction::Commit`] so the Git write happens on the off-thread task pool
//! (synchronously in headless E2E), reusing `hallmark-git`'s commit path and hooks.

use rune::tok::{space, type_};
use rune::{Cx, El, Tx, col, el, row, text, text_input};

use crate::State;
use crate::changes::RepoAction;
use crate::lane_board;
use crate::session::{SessionAction, SessionCapabilities};
use crate::theme;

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
        self.lane_id = lane_id.into();
        self.lane_title = lane_title.into();
        self.message = rune::TextEdit::new("");
        self.staged_paths = staged_paths;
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

/// Cancels the commit editor, preserving staged lane paths for another attempt.
pub fn cancel(s: &mut State, _tx: &mut Tx) {
    if !s.commit_editor.open {
        s.set_status("No commit editor open");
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
    let staged = if editor.staged_paths.is_empty() {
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
            text(format!("Start a commit — {}", editor.lane_title))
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
                    .label("Commit staged changes")
                    .h(28.0)
                    .px(space::S3)
                    .items_center()
                    .radius(p.radius_sm)
                    .fill(p.accent)
                    .child(text("Commit").font(type_::LABEL).color(p.text_on_accent))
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
}

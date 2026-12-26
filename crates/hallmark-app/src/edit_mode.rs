//! Edit mode UI state and off-thread dispatch (#123).
//!
//! Entering edit mode calls [`hallmark_git::edit_mode::enter_edit_mode`] on the task pool,
//! which auto-stashes other work and checks out the target commit alone. Frames only read
//! state; the prominent banner and the Unassigned column render from ordinary repository
//! snapshots, so diff, review, risk flags and keyboard alternatives work unchanged.

use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hallmark_core::{Conflict, ConflictResolution, RepoId, VcsCapability};
use hallmark_git::edit_mode::{EditModeOutcome, stash_notice};
use hallmark_git::process::block_on;
use hallmark_git::{GitBackend, PublishedApproval, StashAction};
use rune::tok::{space, type_};
use rune::{El, Tx, row, text};

use crate::State;
use crate::a11y;
use crate::changes;
use crate::operations_timeline;
use crate::reorder::{self, ReorderEvent};
use crate::session::SessionAction;
use crate::theme::PaintTokens;

/// Off-thread edit-mode request.
#[derive(Clone, Debug)]
pub enum EditModeAction {
    Enter {
        target: String,
        approval: PublishedApproval,
    },
    Save {
        message: Option<String>,
    },
    Cancel,
    ResolveConflict {
        path: String,
        resolution: ConflictResolution,
    },
}

/// Result of an off-thread edit-mode request, drained on the UI thread.
#[derive(Clone, Debug)]
pub enum EditModeEvent {
    Entered {
        short_id: String,
        action: StashAction,
        status: String,
    },
    Saved {
        short_id: String,
        action: StashAction,
        status: String,
        undo_label: String,
    },
    Conflict {
        description: String,
        conflicts: Vec<Conflict>,
        status: String,
    },
    Cancelled {
        short_id: String,
        action: StashAction,
        status: String,
    },
    Error(String),
}

/// Whether the UI is currently in edit mode (including demo states with no repository).
#[must_use]
pub fn is_active(s: &State) -> bool {
    s.lane_board.edit_mode_commit.is_some()
}

fn gate(s: &mut State, action: SessionAction, label: &str) -> bool {
    let allowed = if s.sessions.active().is_some() {
        crate::lane_board::active_capabilities(s).supports(action)
    } else {
        s.changes
            .capabilities
            .is_some_and(|caps| caps.supports_vcs(VcsCapability::Rebase))
    };
    if allowed {
        true
    } else {
        s.set_status(format!("{label} blocked: session lacks capability"));
        false
    }
}

/// Enter edit mode for the commit identified by `target` (short id or OID).
pub fn enter(s: &mut State, _tx: &mut Tx, target: &str) {
    if is_active(s) {
        s.set_status("Already in edit mode — Save & exit or Cancel first");
        return;
    }
    if s.backend.is_none() || s.repo_id.is_none() {
        // No repository open: keep the keyboard walkthrough state consistent.
        s.lane_board.edit_mode_commit = Some(target.to_owned());
        s.lane_board.last_keyboard_alternative = Some("edit_mode.enter".to_owned());
        s.set_status(format!(
            "Edit mode: {target} — save with mod+alt+shift+s, cancel with alt+shift+u"
        ));
        return;
    }
    if !gate(s, SessionAction::Rebase, "Edit mode") {
        return;
    }
    s.dispatch_edit_mode(EditModeAction::Enter {
        target: target.to_owned(),
        approval: PublishedApproval::Refuse,
    });
}

/// Save edits to the isolated commit and exit edit mode.
pub fn save(s: &mut State, _tx: &mut Tx, message: Option<String>) {
    let Some(commit) = s.lane_board.edit_mode_commit.clone() else {
        s.set_status("Not in edit mode");
        return;
    };
    if s.backend.is_none() || s.repo_id.is_none() {
        s.lane_board.edit_mode_commit = None;
        s.lane_board.last_keyboard_alternative = Some("edit_mode.save".to_owned());
        s.set_status(format!("Saved and exited edit mode for {commit}"));
        return;
    }
    s.dispatch_edit_mode(EditModeAction::Save { message });
}

/// Cancel edit mode and restore the exact prior working tree.
pub fn cancel(s: &mut State, _tx: &mut Tx) {
    let Some(commit) = s.lane_board.edit_mode_commit.clone() else {
        s.set_status("Not in edit mode");
        return;
    };
    if s.backend.is_none() || s.repo_id.is_none() {
        s.lane_board.edit_mode_commit = None;
        s.lane_board.last_keyboard_alternative = Some("edit_mode.cancel".to_owned());
        s.set_status(format!("Cancelled edit mode for {commit}"));
        return;
    }
    s.dispatch_edit_mode(EditModeAction::Cancel);
}

/// Render the prominent edit-mode banner with Save & exit / Cancel actions.
#[must_use]
pub fn banner(s: &State) -> Option<El> {
    let target = s.lane_board.edit_mode_commit.as_ref()?;
    let p = s.theme.paint();
    let headline = s
        .reorder
        .commits
        .iter()
        .find(|c| &c.short_id == target)
        .map_or_else(
            || format!("Edit mode: {target}"),
            |c| format!("Edit mode: {} {}", c.short_id, c.subject),
        );
    let band = row()
        .key("edit-mode-banner")
        .role("banner")
        .label(format!("Edit mode banner for {target}"))
        .help(
            "Edit mode isolates one commit; Save & exit amends it and rebases dependent commits, Cancel restores the prior working tree",
        )
        .w_full()
        .h(36.0)
        .px(space::S3)
        .gap(space::S2)
        .items_center()
        .fill(p.warning_bg)
        .border(1.0, p.warning)
        .child(
            text(headline.as_str())
                .key("edit-mode-banner-title")
                .font(type_::TITLE)
                .color(p.header_text)
                .grow(1.0)
                .min_w(0.0)
                .truncate_fade(),
        )
        .child(banner_button(
            "edit-mode-save",
            "Save & exit",
            "Save & exit edit mode (mod+alt+shift+s)",
            112.0,
            save_and_exit,
            &p,
        ))
        .child(banner_button(
            "edit-mode-cancel",
            "Cancel",
            "Cancel edit mode and restore prior work (alt+shift+u)",
            80.0,
            cancel_and_exit,
            &p,
        ));
    Some(band)
}

fn banner_button(
    key: &'static str,
    label: &'static str,
    help: &'static str,
    width: f32,
    run: fn(&mut State, &mut Tx),
    p: &PaintTokens,
) -> El {
    a11y::interactive(
        row()
            .key(key)
            .h(24.0)
            .w(width)
            .px(space::S2)
            .items_center()
            .radius(p.radius_sm)
            .fill(p.control)
            .border(1.0, p.card_border)
            .child(text(label).font(type_::LABEL).color(p.text).truncate_fade())
            .on_press(run),
        "button",
        help.to_owned(),
        p,
    )
}

fn save_and_exit(s: &mut State, tx: &mut Tx) {
    save(s, tx, None);
}

fn cancel_and_exit(s: &mut State, tx: &mut Tx) {
    cancel(s, tx);
}

fn event_err(e: impl Display) -> EditModeEvent {
    EditModeEvent::Error(e.to_string())
}

fn git_dir_for(backend: &GitBackend, repo: &RepoId) -> Option<PathBuf> {
    let managed = backend.registry().managed(repo)?;
    Some(
        managed
            .detection
            .git_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from(&managed.repo.root).join(".git")),
    )
}

/// Execute one edit-mode action on a task thread and return a single UI event.
#[must_use]
pub fn perform(
    backend: Option<&Arc<GitBackend>>,
    repo: Option<&RepoId>,
    git_dir: Option<&Path>,
    action: EditModeAction,
) -> EditModeEvent {
    let (Some(backend), Some(repo), Some(_git_dir)) = (backend, repo, git_dir) else {
        return EditModeEvent::Error("No repository open for edit mode".to_owned());
    };
    match action {
        EditModeAction::Enter { target, approval } => {
            match block_on(backend.enter_edit_mode(repo, &target, approval)) {
                Ok(EditModeOutcome::Entered { session, action }) => {
                    let mut status = format!(
                        "Edit mode: {} {} — save with mod+alt+shift+s, cancel with alt+shift+u",
                        session.target_short_id, session.target_subject
                    );
                    if let Some(notice) = stash_notice(&action) {
                        status.push_str(&format!(" · {notice}"));
                    }
                    EditModeEvent::Entered {
                        short_id: session.target_short_id,
                        action,
                        status,
                    }
                }
                Ok(other) => event_err(format!("Unexpected edit-mode enter state: {other:?}")),
                Err(err) => event_err(err),
            }
        }
        EditModeAction::Save { message } => {
            match block_on(backend.save_edit_mode(repo, message.as_deref())) {
                Ok(EditModeOutcome::Saved {
                    session, action, ..
                }) => {
                    let mut status =
                        format!("Saved and exited edit mode for {}", session.target_short_id);
                    if let Some(notice) = stash_notice(&action) {
                        status.push_str(&format!(" · {notice}"));
                    }
                    EditModeEvent::Saved {
                        short_id: session.target_short_id.clone(),
                        action,
                        status,
                        undo_label: session.undo_description(),
                    }
                }
                Ok(EditModeOutcome::Conflict {
                    description,
                    conflicts,
                    ..
                }) => EditModeEvent::Conflict {
                    status: format!(
                        "{description} — {} conflict(s) need the resolver",
                        conflicts.len()
                    ),
                    description,
                    conflicts,
                },
                Ok(other) => event_err(format!("Unexpected edit-mode save state: {other:?}")),
                Err(err) => event_err(err),
            }
        }
        EditModeAction::Cancel => match block_on(backend.cancel_edit_mode(repo)) {
            Ok(EditModeOutcome::Cancelled { session, action }) => {
                let mut status = format!("Cancelled edit mode for {}", session.target_short_id);
                if let Some(notice) = stash_notice(&action) {
                    status.push_str(&format!(" · {notice}"));
                }
                EditModeEvent::Cancelled {
                    short_id: session.target_short_id,
                    action,
                    status,
                }
            }
            Ok(other) => event_err(format!("Unexpected edit-mode cancel state: {other:?}")),
            Err(err) => event_err(err),
        },
        EditModeAction::ResolveConflict { path, resolution } => {
            match block_on(backend.resolve_edit_mode_conflicts(repo, &[(path, resolution)])) {
                Ok(EditModeOutcome::Saved {
                    session, action, ..
                }) => {
                    let mut status =
                        format!("Saved and exited edit mode for {}", session.target_short_id);
                    if let Some(notice) = stash_notice(&action) {
                        status.push_str(&format!(" · {notice}"));
                    }
                    EditModeEvent::Saved {
                        short_id: session.target_short_id.clone(),
                        action,
                        status,
                        undo_label: session.undo_description(),
                    }
                }
                Ok(EditModeOutcome::Conflict {
                    description,
                    conflicts,
                    ..
                }) => EditModeEvent::Conflict {
                    status: format!(
                        "{description} — {} conflict(s) need the resolver",
                        conflicts.len()
                    ),
                    description,
                    conflicts,
                },
                Ok(other) => event_err(format!("Unexpected edit-mode resolve state: {other:?}")),
                Err(err) => event_err(err),
            }
        }
    }
}

impl State {
    /// Queues an edit-mode action on Rune's task pool, or runs it synchronously in headless mode.
    pub fn dispatch_edit_mode(&mut self, action: EditModeAction) {
        if self.headless {
            let git_dir = self
                .backend
                .as_ref()
                .zip(self.repo_id.as_ref())
                .and_then(|(b, r)| git_dir_for(b, r));
            let event = perform(
                self.backend.as_ref(),
                self.repo_id.as_ref(),
                git_dir.as_deref(),
                action,
            );
            self.handle_edit_mode_event(event);
            return;
        }
        let Some(backend) = self.backend.clone() else {
            self.handle_edit_mode_event(EditModeEvent::Error(
                "No repository open for edit mode".to_owned(),
            ));
            return;
        };
        let repo = self.repo_id.clone();
        let git_dir = repo.as_ref().and_then(|r| git_dir_for(&backend, r));
        let sink = Arc::clone(&self.reorder_events);
        let waker = self.waker.clone();
        let spawned = rune::task::spawn("hallmark-edit-mode", move || {
            let event = perform(Some(&backend), repo.as_ref(), git_dir.as_deref(), action);
            sink.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(event.into());
            if let Some(waker) = &waker {
                waker();
            }
        });
        if spawned.is_err() {
            self.handle_edit_mode_event(EditModeEvent::Error(
                "Could not start background edit-mode task".to_owned(),
            ));
        }
    }

    /// Applies one edit-mode event without performing any Git I/O in a frame.
    pub fn handle_edit_mode_event(&mut self, event: EditModeEvent) {
        match event {
            EditModeEvent::Entered {
                short_id, status, ..
            } => {
                self.lane_board.edit_mode_commit = Some(short_id.clone());
                self.lane_board.last_keyboard_alternative = Some("edit_mode.enter".to_owned());
                operations_timeline::record_session_operation(
                    self,
                    format!("Entered edit mode for {short_id}"),
                    format!("Isolated commit {short_id}; other work auto-stashed"),
                    Vec::new(),
                    None,
                );
                self.set_status(status.clone());
                self.pending_status = Some(status);
                refresh_views(self);
            }
            EditModeEvent::Saved {
                short_id,
                status,
                undo_label,
                ..
            } => {
                self.lane_board.edit_mode_commit = None;
                self.lane_board.last_keyboard_alternative = Some("edit_mode.save".to_owned());
                operations_timeline::record_session_operation(
                    self,
                    format!("Amended {short_id} in edit mode"),
                    undo_label.clone(),
                    Vec::new(),
                    None,
                );
                self.lane_board.last_rewrite_undo = Some(undo_label.clone());
                if self.backend.is_some() && self.repo_id.is_some() {
                    self.handle_reorder_event(ReorderEvent::Applied(status));
                } else {
                    self.set_status(format!("{status} · one-click undo: {undo_label}"));
                }
            }
            EditModeEvent::Cancelled {
                short_id, status, ..
            } => {
                self.lane_board.edit_mode_commit = None;
                self.lane_board.last_keyboard_alternative = Some("edit_mode.cancel".to_owned());
                operations_timeline::record_session_operation(
                    self,
                    format!("Cancelled edit mode for {short_id}"),
                    "Restored the exact prior working tree".to_owned(),
                    Vec::new(),
                    None,
                );
                self.set_status(status.clone());
                self.pending_status = Some(status);
                refresh_views(self);
            }
            EditModeEvent::Conflict {
                description,
                conflicts,
                status,
            } => {
                self.reorder.conflicts = conflicts.clone();
                self.reorder.in_progress = Some(description);
                self.reorder.rewrite_preview = None;
                self.reorder.cherry_preview = None;
                self.set_status(status.clone());
                self.pending_status = Some(status);
                self.dispatch(changes::RepoAction::Refresh);
            }
            EditModeEvent::Error(err) => {
                self.reorder.last_error = Some(err.clone());
                self.set_status(err);
            }
        }
    }
}

fn refresh_views(s: &mut State) {
    s.dispatch(changes::RepoAction::Refresh);
    s.dispatch_reorder(reorder::ReorderAction::RefreshHistory);
}

/// Keeps the edit-mode banner's command count stable in unit tests.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::ViewId;

    #[test]
    fn edit_mode_lifecycle_without_a_repository() {
        let mut s = State::new(0);
        let mut tx = Tx::default();
        assert!(!is_active(&s));
        enter(&mut s, &mut tx, "abc1234");
        assert!(is_active(&s));
        assert_eq!(s.lane_board.edit_mode_commit.as_deref(), Some("abc1234"));
        let band = banner(&s).expect("banner");
        assert!(band.key.as_deref() == Some("edit-mode-banner"));
        save(&mut s, &mut tx, None);
        assert!(!is_active(&s));
        assert!(s.status.contains("Saved and exited edit mode"));
        enter(&mut s, &mut tx, "def5678");
        cancel(&mut s, &mut tx);
        assert!(!is_active(&s));
        assert!(s.status.contains("Cancelled edit mode"));
        assert_eq!(s.view, ViewId::Changes);
    }

    #[test]
    fn event_transitions_clear_edit_mode_and_show_undo() {
        let mut s = State::new(0);
        let mut tx = Tx::default();
        enter(&mut s, &mut tx, "abc1234");
        s.headless = true;
        s.handle_edit_mode_event(EditModeEvent::Saved {
            short_id: "abc1234".to_owned(),
            action: StashAction::None,
            status: "Saved and exited edit mode for abc1234".to_owned(),
            undo_label: "Amended abc1234 in edit mode and rebased 1 commit(s)".to_owned(),
        });
        assert!(!is_active(&s));
        assert!(
            s.lane_board
                .last_rewrite_undo
                .as_deref()
                .is_some_and(|l| l.contains("edit mode"))
        );
        assert!(
            s.status.contains("Saved and exited edit mode"),
            "{}",
            s.status
        );
    }
}

//! Worktree dashboard (#62): list, create, open/switch and safely remove linked worktrees.
//!
//! Each row shows the worktree's repository, checked-out branch, `HEAD`, dirty status, and any
//! linked PR or task (from the branch name or an explicit link). Removal refuses unsaved work
//! unless the user explicitly confirms force removal. All Git writes run off the UI frame loop
//! through [`crate::State::dispatch_worktrees`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hallmark_git::process::block_on;
use hallmark_git::{WorktreeRemovalApproval, WorktreeRow};
use rune::tok::{space, type_};
use rune::{
    Chord, ChordKey, ChordMod, Color, Cx, El, ScrollSpec, Tx, col, el, row, text, text_input,
};

use crate::State;
use crate::command::Command;
use crate::theme::{self, PaintTokens};

/// Off-thread worktree dashboard request.
#[derive(Clone, Debug)]
pub enum WorktreeAction {
    Refresh,
    Create {
        path: PathBuf,
        branch: String,
        create_branch: bool,
    },
    Remove {
        path: PathBuf,
        approval: WorktreeRemovalApproval,
    },
    Switch {
        path: PathBuf,
    },
}

/// Result of an off-thread worktree dashboard request.
#[derive(Clone, Debug)]
pub enum WorktreeEvent {
    Loaded(Vec<WorktreeRow>),
    Action(String),
    SwitchTo(PathBuf),
    UnsavedWork { path: String, count: usize },
    Error(String),
}

/// UI state of the worktree dashboard.
#[derive(Clone, Debug)]
pub struct WorktreeDashboardState {
    pub rows: Vec<WorktreeRow>,
    pub selected: usize,
    /// Parent directory of the primary repository, used for relative new-worktree paths.
    pub base_path: Option<PathBuf>,
    /// Name of the branch to create for a new worktree.
    pub new_branch: rune::TextEdit,
    /// Directory name (or absolute path) for a new worktree.
    pub new_path: rune::TextEdit,
    /// Worktree path awaiting explicit force-removal confirmation.
    pub pending_removal: Option<String>,
    pub last_error: Option<String>,
}

impl Default for WorktreeDashboardState {
    fn default() -> Self {
        Self::new()
    }
}

impl WorktreeDashboardState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            rows: Vec::new(),
            selected: 0,
            base_path: None,
            new_branch: rune::TextEdit::new(""),
            new_path: rune::TextEdit::new(""),
            pending_removal: None,
            last_error: None,
        }
    }

    pub fn select_next(&mut self) {
        if !self.rows.is_empty() {
            self.selected = (self.selected + 1).min(self.rows.len() - 1);
        }
    }

    pub fn select_previous(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    #[must_use]
    pub fn selected_row(&self) -> Option<&WorktreeRow> {
        self.rows.get(self.selected)
    }

    /// Resolve the new-worktree path relative to [`Self::base_path`].
    #[must_use]
    pub fn create_path(&self) -> PathBuf {
        let raw = self.new_path.text.trim();
        if raw.is_empty() {
            return PathBuf::new();
        }
        let path = PathBuf::from(raw);
        if path.is_absolute() {
            path
        } else {
            self.base_path
                .as_deref()
                .unwrap_or_else(|| Path::new("."))
                .join(path)
        }
    }
}

fn event_err(e: impl std::fmt::Display) -> WorktreeEvent {
    WorktreeEvent::Error(e.to_string())
}

/// Execute a worktree request on a task thread and return one UI event.
#[must_use]
pub fn perform(
    backend: Option<&Arc<hallmark_git::GitBackend>>,
    repo: Option<&hallmark_core::RepoId>,
    action: WorktreeAction,
) -> WorktreeEvent {
    let err = event_err;
    let (Some(backend), Some(repo)) = (backend, repo) else {
        return WorktreeEvent::Error("No repository open".to_owned());
    };
    match action {
        WorktreeAction::Refresh => match block_on(backend.worktree_rows(repo)) {
            Ok((rows, _)) => WorktreeEvent::Loaded(rows),
            Err(e) => err(e),
        },
        WorktreeAction::Create {
            path,
            branch,
            create_branch,
        } => {
            if path.as_os_str().is_empty() || branch.trim().is_empty() {
                return WorktreeEvent::Error(
                    "Enter both a worktree folder name and a branch name".to_owned(),
                );
            }
            match block_on(backend.add_worktree(repo, &path, branch.trim(), None, create_branch)) {
                Ok(row) => WorktreeEvent::Action(format!(
                    "Created worktree {} on {}",
                    row.repo, row.branch
                )),
                Err(hallmark_git::WorktreeError::UnsavedWork { count, .. }) => {
                    WorktreeEvent::UnsavedWork {
                        path: path.display().to_string(),
                        count,
                    }
                }
                Err(e) => err(e),
            }
        }
        WorktreeAction::Remove { path, approval } => {
            match block_on(backend.remove_dashboard_worktree(repo, &path, approval)) {
                Ok(message) => WorktreeEvent::Action(message),
                Err(hallmark_git::WorktreeError::UnsavedWork { path, count, .. }) => {
                    WorktreeEvent::UnsavedWork { path, count }
                }
                Err(e) => err(e),
            }
        }
        WorktreeAction::Switch { path } => {
            if !path.is_dir() {
                return WorktreeEvent::Error(format!(
                    "Worktree folder {} does not exist",
                    path.display()
                ));
            }
            WorktreeEvent::SwitchTo(path)
        }
    }
}

impl State {
    /// Queues a worktree request off thread (or runs it synchronously in headless E2E mode).
    pub fn dispatch_worktrees(&mut self, action: WorktreeAction) {
        if self.headless {
            let event = perform(self.backend.as_ref(), self.repo_id.as_ref(), action);
            self.handle_worktree_event(event);
            return;
        }
        let Some(backend) = self.backend.clone() else {
            self.handle_worktree_event(WorktreeEvent::Error("No repository open".to_owned()));
            return;
        };
        let repo = self.repo_id.clone();
        let sink = Arc::clone(&self.worktree_events);
        let waker = self.waker.clone();
        let spawned = rune::task::spawn("hallmark-worktrees", move || {
            let event = perform(Some(&backend), repo.as_ref(), action);
            sink.lock().unwrap_or_else(|e| e.into_inner()).push(event);
            if let Some(waker) = &waker {
                waker();
            }
        });
        if spawned.is_err() {
            self.handle_worktree_event(WorktreeEvent::Error(
                "Could not start background worktree task".to_owned(),
            ));
        }
    }

    /// Drains events emitted by off-thread worktree tasks.
    pub fn take_worktree_events(&mut self) -> Vec<WorktreeEvent> {
        let mut events = self
            .worktree_events
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *events)
    }

    /// Applies one worktree event to the dashboard and (for switches) the active repository.
    pub fn handle_worktree_event(&mut self, event: WorktreeEvent) {
        match event {
            WorktreeEvent::Loaded(rows) => {
                self.worktrees.rows = rows;
                self.worktrees.selected = self
                    .worktrees
                    .selected
                    .min(self.worktrees.rows.len().saturating_sub(1));
                self.worktrees.last_error = None;
            }
            WorktreeEvent::Action(message) => {
                self.worktrees.pending_removal = None;
                self.set_status(message);
                self.dispatch_worktrees(WorktreeAction::Refresh);
            }
            WorktreeEvent::SwitchTo(path) => {
                let was_headless = self.headless;
                match Self::open_repo(&path) {
                    Ok(mut next) => {
                        next.headless = was_headless;
                        next.view = crate::shell::ViewId::Worktrees;
                        next.reorder_events = Arc::clone(&self.reorder_events);
                        next.worktree_events = Arc::clone(&self.worktree_events);
                        *self = next;
                        self.set_status(format!("Switched to worktree {}", path.display()));
                        self.dispatch_worktrees(WorktreeAction::Refresh);
                        self.dispatch_reorder(crate::reorder::ReorderAction::RefreshHistory);
                    }
                    Err(err) => {
                        self.set_status(format!("Could not open worktree: {err}"));
                    }
                }
            }
            WorktreeEvent::UnsavedWork { path, count } => {
                self.worktrees.pending_removal = Some(path.clone());
                self.set_status(format!(
                    "Worktree has {count} unsaved change(s) — confirm force removal (alt+shift+y) or cancel (alt+shift+n)"
                ));
            }
            WorktreeEvent::Error(err) => {
                self.worktrees.last_error = Some(err.clone());
                self.set_status(err);
            }
        }
    }
}

const fn alt_shift_key(key: ChordKey) -> Chord {
    Chord::new(key).with(ChordMod::Alt).with(ChordMod::Shift)
}

/// Dashboard commands registered in the shell's command registry.
pub fn commands() -> Vec<Command> {
    vec![
        Command {
            id: "worktree.refresh",
            title: "Refresh worktree dashboard",
            category: "Worktrees",
            chord: alt_shift_key(ChordKey::Char('f')),
            run: refresh,
        },
        Command {
            id: "worktree.next",
            title: "Next worktree",
            category: "Worktrees",
            chord: alt_shift_key(ChordKey::Char('j')),
            run: next,
        },
        Command {
            id: "worktree.previous",
            title: "Previous worktree",
            category: "Worktrees",
            chord: alt_shift_key(ChordKey::Char('k')),
            run: previous,
        },
        Command {
            id: "worktree.switch",
            title: "Open / switch to selected worktree",
            category: "Worktrees",
            chord: alt_shift_key(ChordKey::Char('o')),
            run: switch,
        },
        Command {
            id: "worktree.create",
            title: "Create worktree from dashboard inputs",
            category: "Worktrees",
            chord: alt_shift_key(ChordKey::Char('w')),
            run: create,
        },
        Command {
            id: "worktree.remove",
            title: "Remove selected worktree",
            category: "Worktrees",
            chord: alt_shift_key(ChordKey::Char('d')),
            run: remove,
        },
        Command {
            id: "worktree.confirm_remove",
            title: "Confirm force removal of dirty worktree",
            category: "Worktrees",
            chord: alt_shift_key(ChordKey::Char('y')),
            run: confirm_remove,
        },
        Command {
            id: "worktree.cancel_remove",
            title: "Cancel pending worktree removal",
            category: "Worktrees",
            chord: alt_shift_key(ChordKey::Char('n')),
            run: cancel_remove,
        },
    ]
}

pub fn refresh(s: &mut State, _: &mut Tx) {
    s.dispatch_worktrees(WorktreeAction::Refresh);
}

pub fn next(s: &mut State, _: &mut Tx) {
    s.worktrees.select_next();
    if let Some(row) = s.worktrees.selected_row() {
        s.set_status(format!("Selected worktree {} ({})", row.repo, row.branch));
    }
}

pub fn previous(s: &mut State, _: &mut Tx) {
    s.worktrees.select_previous();
    if let Some(row) = s.worktrees.selected_row() {
        s.set_status(format!("Selected worktree {} ({})", row.repo, row.branch));
    }
}

pub fn switch(s: &mut State, _: &mut Tx) {
    if let Some(row) = s.worktrees.selected_row() {
        let path = PathBuf::from(&row.worktree.path);
        s.dispatch_worktrees(WorktreeAction::Switch { path });
    }
}

pub fn create(s: &mut State, _: &mut Tx) {
    let path = s.worktrees.create_path();
    let branch = s.worktrees.new_branch.text.trim().to_owned();
    let create_branch = !s.worktrees.rows.iter().any(|row| row.branch == branch);
    s.dispatch_worktrees(WorktreeAction::Create {
        path,
        branch,
        create_branch,
    });
}

pub fn remove(s: &mut State, _: &mut Tx) {
    if let Some(row) = s.worktrees.selected_row() {
        let path = PathBuf::from(&row.worktree.path);
        s.dispatch_worktrees(WorktreeAction::Remove {
            path,
            approval: WorktreeRemovalApproval::Refuse,
        });
    }
}

pub fn confirm_remove(s: &mut State, _: &mut Tx) {
    let Some(path) = s.worktrees.pending_removal.take() else {
        return;
    };
    s.dispatch_worktrees(WorktreeAction::Remove {
        path: PathBuf::from(path),
        approval: WorktreeRemovalApproval::Confirmed,
    });
}

pub fn cancel_remove(s: &mut State, _: &mut Tx) {
    if s.worktrees.pending_removal.take().is_some() {
        s.set_status("Worktree removal cancelled".to_owned());
    }
}

// ---- Rendering ------------------------------------------------------------------------

/// Renders the worktree dashboard into the shell's main pane.
#[must_use]
pub fn view(s: &State, _: &mut Cx<State>) -> El {
    let p = s.theme.paint();
    let dash = &s.worktrees;

    let branch_input = text_input(&dash.new_branch, type_::MONO_CAPTION.lh(24.0))
        .key("worktree-new-branch")
        .label("New worktree branch")
        .placeholder("branch name…", p.text_secondary)
        .single_line()
        .w(180.0)
        .px(space::S2)
        .radius(p.radius_sm)
        .fill(p.input_bg)
        .border(1.0, p.card_border)
        .color(p.text)
        .on_edit(|st: &mut State| &mut st.worktrees.new_branch);
    let path_input = text_input(&dash.new_path, type_::MONO_CAPTION.lh(24.0))
        .key("worktree-new-path")
        .label("New worktree folder")
        .placeholder("folder name…", p.text_secondary)
        .single_line()
        .w(180.0)
        .px(space::S2)
        .radius(p.radius_sm)
        .fill(p.input_bg)
        .border(1.0, p.card_border)
        .color(p.text)
        .on_edit(|st: &mut State| &mut st.worktrees.new_path);

    let controls = row()
        .key("worktree-controls")
        .role("toolbar")
        .label("Create and refresh worktrees")
        .w_full()
        .h(34.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.separator)
        .child(branch_input)
        .child(path_input)
        .child(action_button(
            "worktree-create-button",
            "Create",
            create,
            &p,
        ))
        .child(action_button(
            "worktree-refresh-button",
            "Refresh",
            refresh,
            &p,
        ))
        .child(el().grow(1.0))
        .child(
            text(format!("{} worktree(s)", dash.rows.len()))
                .key("worktree-count")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );

    let mut list = col()
        .key("worktree-rows")
        .role("listbox")
        .label("Linked worktrees")
        .w_full()
        .gap(2.0);
    if dash.rows.is_empty() {
        list = list.child(
            text("No worktrees loaded — open a repository and refresh")
                .key("worktree-empty")
                .font(type_::BODY)
                .color(p.text_secondary),
        );
    }
    for (i, row_data) in dash.rows.iter().enumerate() {
        let selected = i == dash.selected;
        let path = row_data.worktree.path.clone();
        let pending = dash.pending_removal.as_deref() == Some(path.as_str());
        let mut label = format!(
            "{} {} {} {}",
            row_data.repo, row_data.branch, row_data.head, row_data.status
        );
        if let Some(pr) = row_data.linked_pr {
            label.push_str(&format!(" PR #{pr}"));
        }
        if let Some(task) = &row_data.task {
            label.push_str(&format!(" task {task}"));
        }
        let path_for_switch = path.clone();
        let path_for_remove = path.clone();
        let path_for_force = path.clone();
        list = list.child(
            row()
                .key(format!("worktree-row-{i}"))
                .role("option")
                .label(label)
                .checked(selected)
                .h(36.0)
                .w_full()
                .px(space::S2)
                .gap(space::S2)
                .items_center()
                .fill(if selected {
                    p.accent_selection_bg
                } else {
                    p.card
                })
                .border(
                    1.0,
                    if pending {
                        p.danger
                    } else if selected {
                        p.accent_selection_border
                    } else {
                        p.card_border
                    },
                )
                .child(text(row_data.repo.as_str()).font(type_::BODY).color(p.text))
                .child(
                    text(row_data.branch.as_str())
                        .key(format!("worktree-branch-{i}"))
                        .font(type_::MONO_CAPTION)
                        .color(p.accent),
                )
                .child(
                    text(row_data.head.as_str())
                        .font(type_::MONO_CAPTION)
                        .color(p.text_secondary),
                )
                .child(
                    text(row_data.status.as_str())
                        .key(format!("worktree-status-{i}"))
                        .font(type_::MONO_CAPTION)
                        .color(if row_data.dirty {
                            p.danger
                        } else {
                            p.text_secondary
                        }),
                )
                .child(
                    text(
                        row_data
                            .linked_pr
                            .map(|pr| format!("PR #{pr}"))
                            .or_else(|| row_data.task.clone())
                            .unwrap_or_default(),
                    )
                    .key(format!("worktree-link-{i}"))
                    .font(type_::MONO_CAPTION)
                    .color(p.secondary_accent),
                )
                .child(el().grow(1.0))
                .child(small_button(
                    &format!("worktree-switch-{i}"),
                    "Open",
                    move |st: &mut State, _: &mut Tx| {
                        st.worktrees.selected = i;
                        st.dispatch_worktrees(WorktreeAction::Switch {
                            path: PathBuf::from(&path_for_switch),
                        });
                    },
                    &p,
                    p.accent_selection_border,
                ))
                .child(small_button(
                    &format!("worktree-remove-{i}"),
                    if row_data.worktree.is_main {
                        "Main"
                    } else {
                        "Remove"
                    },
                    move |st: &mut State, _: &mut Tx| {
                        st.worktrees.selected = i;
                        st.dispatch_worktrees(WorktreeAction::Remove {
                            path: PathBuf::from(&path_for_remove),
                            approval: WorktreeRemovalApproval::Refuse,
                        });
                    },
                    &p,
                    p.card_border,
                ))
                .child(if pending {
                    small_button(
                        &format!("worktree-force-remove-{i}"),
                        "Discard & remove",
                        move |st: &mut State, _: &mut Tx| {
                            st.worktrees.pending_removal = None;
                            st.dispatch_worktrees(WorktreeAction::Remove {
                                path: PathBuf::from(&path_for_force),
                                approval: WorktreeRemovalApproval::Confirmed,
                            });
                        },
                        &p,
                        p.danger,
                    )
                } else {
                    el()
                }),
        );
    }

    col()
        .key("worktree-dashboard")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(controls)
        .child(
            col()
                .key("worktree-viewport")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(list),
        )
}

fn action_button(
    key: &'static str,
    label: &'static str,
    run: fn(&mut State, &mut Tx),
    p: &PaintTokens,
) -> El {
    theme::focus_ring(
        row()
            .key(key)
            .role("button")
            .label(label)
            .h(24.0)
            .px(space::S3)
            .center_y()
            .radius(p.radius_sm)
            .fill(p.control)
            .border(1.0, p.card_border)
            .child(text(label).font(type_::MONO_CAPTION).color(p.text))
            .on_press(run),
        p,
    )
}

fn small_button(
    key: &str,
    label: &'static str,
    run: impl Fn(&mut State, &mut Tx) + 'static,
    p: &PaintTokens,
    border: Color,
) -> El {
    theme::focus_ring(
        row()
            .key(key)
            .role("button")
            .label(label)
            .h(22.0)
            .px(space::S2)
            .center_y()
            .radius(p.radius_sm)
            .fill(p.control)
            .border(1.0, border)
            .child(text(label).font(type_::MONO_CAPTION).color(p.text))
            .on_press(run),
        p,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_path_resolves_relative_to_base() {
        let mut state = WorktreeDashboardState::new();
        state.base_path = Some(PathBuf::from("/repos/app"));
        state.new_path = rune::TextEdit::new("feature");
        assert_eq!(state.create_path(), PathBuf::from("/repos/app/feature"));
        state.new_path = rune::TextEdit::new("/tmp/other");
        assert_eq!(state.create_path(), PathBuf::from("/tmp/other"));
    }

    #[test]
    fn dashboard_commands_are_registered() {
        use crate::command::CommandRegistry;
        use crate::shell::default_commands;
        let registry = CommandRegistry::new(default_commands()).expect("commands");
        for id in [
            "worktree.refresh",
            "worktree.next",
            "worktree.previous",
            "worktree.switch",
            "worktree.create",
            "worktree.remove",
            "worktree.confirm_remove",
            "worktree.cancel_remove",
        ] {
            assert!(registry.get(id).is_some(), "missing command {id}");
        }
    }
}

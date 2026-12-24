//! Window layout, command palette, and the built-in keybinding model.

use std::path::Path;

use rune::tok::{space, type_};
use rune::{
    App, AppSpec, Chord, ChordKey, ChordMod, Cx, El, Env, Key, KeyEvent, KeyPlatform, Mods,
    ScrollSpec, Tx, col, el, row, text, text_input,
};

use crate::State;
use crate::agent_review;
use crate::changes;
use crate::command::{Command, CommandId, CommandRegistry, SearchHit};
use crate::theme::{self, PaintTokens};
use crate::{diff_view, history, huge_diff, jj_view, pre_push, reorder, tabs, worktree_dashboard};

/// The active view in the main pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewId {
    Changes,
    Review,
    History,
    Worktrees,
    Keymap,
}

impl ViewId {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Changes => "Changes",
            Self::Review => "Review",
            Self::History => "History",
            Self::Worktrees => "Worktrees",
            Self::Keymap => "Keybindings",
        }
    }
}

/// Live state of the command palette.
#[derive(Debug)]
pub struct PaletteState {
    pub query: rune::TextEdit,
    pub selected: usize,
}

impl Default for PaletteState {
    fn default() -> Self {
        Self {
            query: rune::TextEdit::new(""),
            selected: 0,
        }
    }
}

const fn mod_key(key: ChordKey) -> Chord {
    Chord::new(key).with(ChordMod::Primary)
}

/// Built-in commands. Feature modules add commands here or call [`CommandRegistry::register`].
pub fn default_commands() -> Vec<Command> {
    let mut commands = vec![
        Command {
            id: "palette.open",
            title: "Open command palette",
            category: "Shell",
            chord: mod_key(ChordKey::Char('p')),
            run: command_palette,
        },
        Command {
            id: "palette.close",
            title: "Close command palette",
            category: "Palette",
            chord: Chord::new(ChordKey::Escape),
            run: close_palette,
        },
        Command {
            id: "palette.next",
            title: "Next palette result",
            category: "Palette",
            chord: Chord::new(ChordKey::Down),
            run: palette_next,
        },
        Command {
            id: "palette.previous",
            title: "Previous palette result",
            category: "Palette",
            chord: Chord::new(ChordKey::Up),
            run: palette_previous,
        },
        Command {
            id: "palette.execute",
            title: "Run selected command",
            category: "Palette",
            chord: Chord::new(ChordKey::Enter),
            run: palette_execute,
        },
        Command {
            id: "shell.focus_next",
            title: "Focus next control",
            category: "Shell",
            chord: Chord::new(ChordKey::Tab),
            run: focus_next,
        },
        Command {
            id: "shell.focus_previous",
            title: "Focus previous control",
            category: "Shell",
            chord: Chord::new(ChordKey::Tab).with(ChordMod::Shift),
            run: focus_previous,
        },
        Command {
            id: "shell.toggle_sidebar",
            title: "Toggle sidebar",
            category: "Shell",
            chord: mod_key(ChordKey::Char('b')),
            run: toggle_sidebar,
        },
        Command {
            id: "view.changes",
            title: "Go to Changes",
            category: "View",
            chord: mod_key(ChordKey::Char('1')),
            run: open_changes,
        },
        Command {
            id: "view.review",
            title: "Go to Review",
            category: "View",
            chord: mod_key(ChordKey::Char('2')),
            run: open_review,
        },
        Command {
            id: "view.history",
            title: "Go to History",
            category: "View",
            chord: mod_key(ChordKey::Char('3')),
            run: open_history,
        },
        Command {
            id: "view.worktrees",
            title: "Go to Worktrees",
            category: "View",
            chord: mod_key(ChordKey::Char('4')),
            run: open_worktrees,
        },
        Command {
            id: "view.keymap",
            title: "Show keybindings",
            category: "View",
            chord: mod_key(ChordKey::Char('k')),
            run: open_keymap,
        },
        Command {
            id: "diff.next_hunk",
            title: "Next hunk",
            category: "Diff",
            chord: mod_key(ChordKey::Down),
            run: next_hunk,
        },
        Command {
            id: "diff.previous_hunk",
            title: "Previous hunk",
            category: "Diff",
            chord: mod_key(ChordKey::Up),
            run: previous_hunk,
        },
    ];
    commands.extend(diff_view::commands());
    commands.extend(history::commands());
    commands.extend(changes::commands());
    commands.extend(pre_push::commands());
    commands.extend(reorder::commands());
    commands.extend(worktree_dashboard::commands());
    commands.extend(agent_review::commands());
    commands.extend(tabs::commands());
    commands
}

/// Sets the main view.
pub fn set_view(s: &mut State, tx: &mut Tx, view: ViewId) {
    if s.palette.is_some() {
        close_palette(s, tx);
    }
    s.view = view;
    if view == ViewId::Review {
        s.pre_push.drawer_open = false;
    }
    match view {
        ViewId::Changes => changes::sync_view(s),
        ViewId::Review => pre_push::sync_view(s),
        ViewId::History => {
            s.history.sync_filters();
        }
        ViewId::Worktrees => {
            if s.backend.is_some() {
                s.dispatch_worktrees(worktree_dashboard::WorktreeAction::Refresh);
            }
        }
        ViewId::Keymap => {}
    }
    agent_review::sync_view(s);
    s.status = format!("View: {}", view.label());
}

pub fn open_changes(s: &mut State, tx: &mut Tx) {
    set_view(s, tx, ViewId::Changes);
}

pub fn open_review(s: &mut State, tx: &mut Tx) {
    set_view(s, tx, ViewId::Review);
}

pub fn open_history(s: &mut State, tx: &mut Tx) {
    set_view(s, tx, ViewId::History);
}

pub fn open_worktrees(s: &mut State, tx: &mut Tx) {
    set_view(s, tx, ViewId::Worktrees);
}

pub fn open_keymap(s: &mut State, tx: &mut Tx) {
    set_view(s, tx, ViewId::Keymap);
}

/// Opens or closes the command palette.
pub fn command_palette(s: &mut State, tx: &mut Tx) {
    if s.palette.is_some() {
        close_palette(s, tx);
        return;
    }
    s.palette = Some(PaletteState::default());
    tx.focus("palette-search", true);
    s.status = "Command palette".to_owned();
}

pub fn close_palette(s: &mut State, tx: &mut Tx) {
    if s.palette.take().is_some() {
        tx.return_focus("header-palette-button", true);
        s.status = format!("View: {}", s.view.label());
    }
}

/// Fuzzy-filtered command ids for the current palette query.
///
/// Derived on demand from `State` (not cached), so Rune's `text_input` edits immediately update
/// the results without an extra edit-change callback.
pub fn palette_hits(s: &State) -> Vec<CommandId> {
    let Some(p) = &s.palette else {
        return Vec::new();
    };
    s.registry
        .search(p.query.text.as_str(), KeyPlatform::current())
        .into_iter()
        .map(|hit| hit.command.id)
        .collect()
}

pub fn palette_next(s: &mut State, _: &mut Tx) {
    let hits = palette_hits(s);
    if let Some(p) = &mut s.palette
        && !hits.is_empty()
    {
        p.selected = (p.selected + 1) % hits.len();
    }
}

pub fn palette_previous(s: &mut State, _: &mut Tx) {
    let hits = palette_hits(s);
    if let Some(p) = &mut s.palette
        && !hits.is_empty()
    {
        p.selected = (p.selected + hits.len() - 1) % hits.len();
    }
}

pub fn palette_execute(s: &mut State, tx: &mut Tx) {
    let hits = palette_hits(s);
    let id = s.palette.as_ref().and_then(|p| {
        hits.get(p.selected.min(hits.len().saturating_sub(1)))
            .copied()
    });
    if let Some(id) = id {
        close_palette(s, tx);
        execute(s, tx, id);
    }
}

pub fn focus_next(s: &mut State, tx: &mut Tx) {
    let scope = if s.palette.is_some() {
        "command-palette"
    } else {
        "hallmark-window"
    };
    tx.focus_next_in(scope, true);
}

pub fn focus_previous(s: &mut State, tx: &mut Tx) {
    let scope = if s.palette.is_some() {
        "command-palette"
    } else {
        "hallmark-window"
    };
    tx.focus_previous_in(scope, true);
}

pub fn toggle_sidebar(s: &mut State, _: &mut Tx) {
    s.sidebar_open = !s.sidebar_open;
    s.status = format!(
        "Sidebar {}",
        if s.sidebar_open { "shown" } else { "hidden" }
    );
}

pub fn next_hunk(s: &mut State, _: &mut Tx) {
    let count = s.diff_view.hunks().len();
    if count == 0 {
        return;
    }
    s.selected_hunk = (s.selected_hunk + 1).min(count - 1);
    s.diff_view.select_hunk(s.selected_hunk);
    sync_hunk_selection(s);
    s.status = format!("Hunk {} of {}", s.selected_hunk + 1, count);
}

pub fn previous_hunk(s: &mut State, _: &mut Tx) {
    let count = s.diff_view.hunks().len();
    if count == 0 {
        return;
    }
    s.selected_hunk = s.selected_hunk.saturating_sub(1);
    s.diff_view.select_hunk(s.selected_hunk);
    sync_hunk_selection(s);
    s.status = format!("Hunk {} of {}", s.selected_hunk + 1, count);
}

fn sync_hunk_selection(s: &mut State) {
    match s.view {
        ViewId::Changes => s.changes.selected_line = s.diff_view.selected_anchor().cloned(),
        ViewId::Review => s.pre_push.selected_hunk = s.selected_hunk,
        _ => {}
    }
}

/// Runs a command by id, recording a human-readable status for accessibility and tests.
pub fn execute(s: &mut State, tx: &mut Tx, id: CommandId) {
    let Some(command) = s.registry.get(id).copied() else {
        return;
    };
    s.status_pinned = false;
    if s.jj_view.loaded && command.id.starts_with("changes.") {
        jj_view::handle_changes_command(s, tx, command.id);
    } else {
        (command.run)(s, tx);
    }
    if !s.status_pinned && !s.status.starts_with("Focus: ") {
        s.status = format!("Command: {}", command.title);
    }
    s.status_pinned = false;
    s.last_command = Some(id);
}

/// Window-wide key capture installed on [`App::on_key_capture`].
///
/// Runs before Rune's focus navigation and text inputs, so keybindings work wherever focus is.
/// While the palette is open, text editing keys pass through to its focused `text_input` and
/// [`palette_hits`] derives results from the edited query text.
pub fn on_key_capture(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    // History filter inputs mutate `TextEdit` directly; recompute only when their text changed.
    s.history.sync_filters();
    if s.palette.is_some() && tx.text_focused() && is_text_editing_key(ev) {
        return false;
    }
    if s.tabs.menu_open() && ev.key == Key::Escape {
        tabs::close_menus(s, tx);
        return true;
    }
    if s.palette.is_none() && s.pre_push.drawer_open && ev.key == Key::Escape {
        pre_push::close_drawer(s);
        return true;
    }
    // M7 direct tab activation: `mod+1..9` when multiple session tabs are open.
    // Registered numeric chords use `mod+alt+1..9` so CommandRegistry stays conflict-free
    // with `view.*` (`mod+1..4`) on every platform.
    if s.sessions.len() > 1 && ev.mods.cmd && !ev.mods.alt && !ev.mods.shift {
        let digit = match &ev.key {
            Key::Command(d @ '1'..='9') => Some(*d),
            Key::Text(text) if text.len() == 1 => {
                text.chars().next().filter(|c| ('1'..='9').contains(c))
            }
            _ => None,
        };
        if let Some(digit) = digit {
            tabs::activate_index(s, tx, (digit as u32 - '1' as u32) as usize);
            return true;
        }
    }
    let Some(command) = s.registry.lookup_tx(ev, tx).copied() else {
        return false;
    };
    if s.palette.is_some() && !command.id.starts_with("palette.") {
        // Executing a non-palette command from the palette dismisses it first.
        close_palette(s, tx);
    }
    if command.id == "palette.execute" {
        // Delegates to the selected command, which records its own status.
        palette_execute(s, tx);
    } else {
        execute(s, tx, command.id);
    }
    true
}

fn is_text_editing_key(ev: &KeyEvent) -> bool {
    matches!(
        ev.key,
        Key::Text(_)
            | Key::Backspace
            | Key::Delete
            | Key::Left
            | Key::Right
            | Key::Home
            | Key::End
            | Key::Command('a' | 'c' | 'v' | 'x' | 'z' | 'y')
    )
}

/// The Rune app spec used by both the windowed binary and headless tooling.
pub fn app_spec() -> AppSpec<State> {
    AppSpec {
        setup: Some(|s, waker| s.set_waker(waker)),
        poll: Some(poll),
        families: (theme::FONT_SANS_CSS, theme::FONT_MONO_CSS),
        ..AppSpec::new("Hallmark", (900.0, 640.0), State::default, view)
    }
}

/// Per-frame callback draining off-thread repository events without performing any I/O.
fn poll(s: &mut State, _dt: f64, _tx: &mut Tx) -> bool {
    let events = s.take_events();
    let reorder_events = s.take_reorder_events();
    let worktree_events = s.take_worktree_events();
    let any = !events.is_empty() || !reorder_events.is_empty() || !worktree_events.is_empty();
    for event in events {
        s.handle_event(event);
    }
    for event in reorder_events {
        s.handle_reorder_event(event);
    }
    for event in worktree_events {
        s.handle_worktree_event(event);
    }
    any
}

/// Builds the Hallmark app with the global command key handler.
pub fn app() -> App<State> {
    App::new(app_spec()).on_key_capture(on_key_capture)
}

/// Builds the initial state from `--hallmark-repo` / `HALLMARK_REPO` and optional
/// `--hallmark-view` / `HALLMARK_VIEW` startup overrides.
///
/// Unknown Rune flags (including these) are ignored by Rune's headless tooling parser and passed
/// through as extra app arguments, so headless E2E captures can open real fixture repositories.
pub fn state_from_args() -> State {
    let args: Vec<String> = std::env::args().collect();
    let mut repo = std::env::var("HALLMARK_REPO").ok();
    let mut view = std::env::var("HALLMARK_VIEW").ok();
    let mut huge_diff_lines = std::env::var("HALLMARK_HUGE_DIFF")
        .ok()
        .and_then(|value| value.parse::<usize>().ok());
    let mut tab_count = std::env::var("HALLMARK_TABS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok());
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--hallmark-repo" => {
                if let Some(value) = args.get(i + 1) {
                    repo = Some(value.clone());
                    i += 1;
                }
            }
            "--hallmark-view" => {
                if let Some(value) = args.get(i + 1) {
                    view = Some(value.clone());
                    i += 1;
                }
            }
            "--hallmark-huge-diff" => {
                if let Some(value) = args.get(i + 1) {
                    huge_diff_lines = value.parse::<usize>().ok();
                    i += 1;
                }
            }
            "--hallmark-tabs" => {
                if let Some(value) = args.get(i + 1) {
                    tab_count = value.parse::<usize>().ok();
                    i += 1;
                }
            }
            other if other.starts_with("--hallmark-repo=") => {
                repo = Some(other.trim_start_matches("--hallmark-repo=").to_owned());
            }
            other if other.starts_with("--hallmark-view=") => {
                view = Some(other.trim_start_matches("--hallmark-view=").to_owned());
            }
            other if other.starts_with("--hallmark-huge-diff=") => {
                huge_diff_lines = other
                    .trim_start_matches("--hallmark-huge-diff=")
                    .parse::<usize>()
                    .ok();
            }
            other if other.starts_with("--hallmark-tabs=") => {
                tab_count = other
                    .trim_start_matches("--hallmark-tabs=")
                    .parse::<usize>()
                    .ok();
            }
            _ => {}
        }
        i += 1;
    }
    let mut state = match repo {
        Some(path) => State::open_repo(Path::new(&path)).unwrap_or_else(|err| State {
            status: format!("Could not open repository: {err}"),
            ..State::default()
        }),
        None => State::default(),
    };
    if let Some(lines) = huge_diff_lines {
        state.huge_diff = Some(huge_diff::generated(lines));
        state.title = format!("Hallmark — Huge diff ({lines} rows)");
    }
    if let Some(count) = tab_count {
        tabs::seed_demo_sessions(&mut state, count);
    }
    tabs::sync_badges(&mut state);
    if let Some(view_name) = view.as_deref() {
        state.view = match view_name {
            "review" => ViewId::Review,
            "history" => ViewId::History,
            "worktrees" => ViewId::Worktrees,
            "keymap" => ViewId::Keymap,
            "agent" => {
                state.agent_review.panel_open = true;
                ViewId::Changes
            }
            _ => ViewId::Changes,
        };
    }
    state.headless = args.iter().any(|arg| {
        arg == "--snap"
            || arg == "--tree"
            || arg == "--script"
            || arg.starts_with("--snap=")
            || arg.starts_with("--tree=")
            || arg.starts_with("--script=")
    });
    if state.view == ViewId::Review {
        pre_push::sync_view(&mut state);
    } else {
        changes::sync_view(&mut state);
    }
    agent_review::sync_view(&mut state);
    state
}

/// Launches the Rune app (or processes headless CLI flags such as `--snap`, `--tree`, `--script`).
pub fn run() {
    app().with_state(state_from_args()).run();
}

/// Builds a headless runtime with the same key handler as the windowed app.
pub fn headless_runtime(state: State) -> rune::Runtime<State> {
    let env = Env {
        system_dark: true,
        scale: 1.0,
    };
    let mut rt = app().headless_runtime((900.0, 640.0), env);
    rt.state = state;
    rt.frame(0.0);
    rt
}

fn nav_button(
    key: &'static str,
    label: &'static str,
    active: bool,
    run: fn(&mut State, &mut Tx),
    p: &PaintTokens,
) -> El {
    let button = row()
        .key(key)
        .role("button")
        .label(label)
        .checked(active)
        .h(30.0)
        .w_full()
        .px(space::S2)
        .gap(space::S2)
        .center_y()
        .radius(p.radius_sm)
        .fill(if active {
            p.accent_selection_bg
        } else {
            rune::Color::TRANSPARENT
        })
        .hover_fill(p.control_hover)
        .press_fill(p.control_press)
        .border(
            1.0,
            if active {
                p.accent_selection_border
            } else {
                p.separator
            },
        )
        .child(text(label).font(type_::LABEL).color(if active {
            p.header_text
        } else {
            p.header_text_secondary
        }))
        .on_press(run);
    theme::focus_ring(button, p).on_focus_change(move |s: &mut State, on: bool, _: &mut Tx| {
        if on {
            s.status = format!("Focus: {label}");
        }
    })
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    let p = s.theme.paint();
    let count = s.lines.len();

    let palette_button = theme::focus_ring(
        row()
            .key("header-palette-button")
            .role("button")
            .label("Open command palette")
            .h(28.0)
            .px(space::S3)
            .gap(space::S2)
            .center_y()
            .radius(p.radius_sm)
            .fill(p.control)
            .hover_fill(p.control_hover)
            .press_fill(p.control_press)
            .border(1.0, p.card_border)
            .child(text("Commands").font(type_::LABEL).color(p.header_text))
            .child(
                text("⌘P")
                    .font(type_::MONO_CAPTION)
                    .color(p.header_text_secondary),
            )
            .on_press(command_palette),
        &p,
    )
    .on_focus_change(|st: &mut State, on: bool, _: &mut Tx| {
        if on {
            st.status = "Focus: Open command palette".to_owned();
        }
    });

    let header = row()
        .key("diff-header")
        .role("banner")
        .label("Hallmark toolbar")
        .w_full()
        .h(44.0)
        .px(space::S3)
        .gap(space::S3)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.card_border)
        .child(
            text(s.title.as_str())
                .key("diff-title")
                .font(type_::TITLE)
                .color(p.header_text),
        )
        .child(
            text(format!("{count} lines"))
                .key("diff-line-count")
                .font(type_::LABEL)
                .color(p.header_text_secondary),
        )
        .child(el().grow(1.0))
        .child(palette_button);

    let mut body = row().key("shell-body").w_full().grow(1.0).min_h(0.0);

    if s.sidebar_open {
        let mut sidebar = col()
            .key("shell-sidebar")
            .role("navigation")
            .label("Main navigation")
            .w(192.0)
            .h_full()
            .padding(space::S2)
            .gap(space::S1)
            .fill(p.sidebar_bg)
            .border(1.0, p.border)
            .child(
                text("Hallmark")
                    .font(type_::SECTION)
                    .color(p.header_text_secondary),
            );
        for (key, label, view_id, run) in [
            (
                "nav-changes",
                "Changes",
                ViewId::Changes,
                open_changes as fn(&mut State, &mut Tx),
            ),
            ("nav-review", "Review", ViewId::Review, open_review),
            ("nav-history", "History", ViewId::History, open_history),
            (
                "nav-worktrees",
                "Worktrees",
                ViewId::Worktrees,
                open_worktrees,
            ),
            ("nav-keymap", "Keybindings", ViewId::Keymap, open_keymap),
        ] {
            sidebar = sidebar.child(nav_button(key, label, s.view == view_id, run, &p));
        }
        body = body.child(sidebar);
    }

    let main_header = row()
        .key("view-header")
        .w_full()
        .h(32.0)
        .px(space::S3)
        .gap(space::S2)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.separator)
        .child(
            text(s.view.label())
                .key("view-title")
                .font(type_::TITLE)
                .color(p.header_text),
        )
        .child(el().grow(1.0))
        .child(
            text(s.status.as_str())
                .key("view-status")
                .font(type_::LABEL)
                .color(p.header_text_secondary),
        );

    let main_body = match s.view {
        ViewId::Keymap => keymap_view(s, &p),
        ViewId::History => history::view(s, cx),
        ViewId::Changes if s.jj_view.loaded => jj_view::view(s, cx),
        ViewId::Changes if s.huge_diff.is_some() => huge_diff::view(s, cx),
        ViewId::Changes => {
            if s.agent_review.panel_open {
                row()
                    .w_full()
                    .grow(1.0)
                    .min_h(0.0)
                    .child(changes::view(s, cx).grow(1.0).min_w(0.0))
                    .child(agent_review::view(s, cx))
            } else {
                changes::view(s, cx)
            }
        }
        ViewId::Review => pre_push::view(s, cx),
        ViewId::Worktrees => worktree_dashboard::view(s, cx),
    };

    let main = col()
        .key("shell-main")
        .role("main")
        .label("Main pane")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .fill(p.bg)
        .child(main_header)
        .child(main_body);
    body = body.child(main);

    let status = row()
        .key("shell-status")
        .role("status")
        .label("Status bar")
        .w_full()
        .h(26.0)
        .px(space::S3)
        .gap(space::S3)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.card_border)
        .child(
            text(format!("{} commands", s.registry.commands().len()))
                .key("status-command-count")
                .font(type_::MONO_CAPTION)
                .color(p.header_text_secondary),
        )
        .child(el().grow(1.0))
        .child(
            text(s.status.as_str())
                .key("status-message")
                .font(type_::MONO_CAPTION)
                .color(p.header_text),
        );

    let mut root = col()
        .key("hallmark-window")
        .role("application")
        .label("Hallmark")
        .w_full()
        .h_full()
        .fill(p.bg)
        .child(tabs::view(s, cx))
        .child(header)
        .child(body)
        .child(status);

    if let Some(palette) = &s.palette {
        root = root.child(palette_overlay(s, palette, &p));
    } else if s.pre_push.drawer_open && s.view != ViewId::Review {
        root = root.child(pre_push_drawer(s, cx, &p));
    } else if let Some(overlay) = tabs::overlay(s, &p) {
        root = root.child(overlay);
    } else if let Some(overlay) = reorder::overlay(s, &p) {
        root = root.child(overlay);
    }
    root
}

/// Per-session pre-push review drawer over the workspace pane (M7, issue #126).
///
/// Reuses [`pre_push::view`] so the active tab gets the same outgoing commit summary, combined
/// diff, risk annotations, verification strip and guarded push button as the Review view.
fn pre_push_drawer(s: &State, cx: &mut Cx<State>, p: &PaintTokens) -> El {
    let title = s.sessions.active().map_or_else(
        || "Pre-push review".to_owned(),
        |session| format!("Pre-push review — {}", session.title),
    );
    let header = row()
        .key("pre-push-drawer-header")
        .role("banner")
        .label(title.clone())
        .w_full()
        .h(30.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.separator)
        .child(text(title.as_str()).font(type_::LABEL).color(p.header_text))
        .child(el().grow(1.0))
        .child(theme::focus_ring(
            row()
                .key("pre-push-drawer-close")
                .role("button")
                .label("Close pre-push review drawer")
                .h(22.0)
                .w(28.0)
                .center()
                .radius(p.radius_sm)
                .fill(p.control)
                .border(1.0, p.card_border)
                .child(text("x").font(type_::MONO_CAPTION).color(p.text))
                .on_press(|st: &mut State, _: &mut Tx| pre_push::close_drawer(st)),
            p,
        ));

    let drawer = col()
        .key("pre-push-drawer")
        .role("dialog")
        .label("Pre-push review drawer")
        .modal(true, pre_push::close_drawer)
        .w(840.0)
        .h(520.0)
        .padding(space::S2)
        .gap(2.0)
        .radius(p.radius_lg)
        .fill(p.bg)
        .border(1.0, p.card_border)
        .child(header)
        .child(pre_push::view(s, cx).grow(1.0).min_h(0.0));

    el().key("pre-push-drawer-scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(p.scrim)
        .center()
        .child(drawer)
}

fn keymap_view(s: &State, p: &PaintTokens) -> El {
    let platform = KeyPlatform::current();
    let conflicts = s.registry.conflicts(platform);
    let mut view = col()
        .key("keymap-viewport")
        .role("region")
        .label("Keybindings and conflicts")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(space::S2)
        .gap(space::S1)
        .child(
            text(if conflicts.is_empty() {
                "No key conflicts".to_owned()
            } else {
                format!("{} key conflict(s)", conflicts.len())
            })
            .key("keymap-conflicts")
            .font(type_::SECTION)
            .color(if conflicts.is_empty() {
                p.text_secondary
            } else {
                p.danger
            }),
        );
    for conflict in &conflicts {
        view = view.child(
            text(format!(
                "{}: {} / {}",
                conflict.chord, conflict.first, conflict.second
            ))
            .key("keymap-conflict-row")
            .font(type_::MONO_CAPTION)
            .color(p.danger),
        );
    }
    for command in s.registry.commands() {
        let chord = s
            .registry
            .keymap()
            .label(command.id, platform)
            .unwrap_or_default();
        view = view.child(
            row()
                .key(format!("keymap-row-{}", command.id))
                .h(24.0)
                .px(space::S2)
                .gap(space::S2)
                .items_center()
                .fill(p.card)
                .border(1.0, p.separator)
                .child(text(command.title).font(type_::BODY).color(p.text))
                .child(el().grow(1.0))
                .child(text(chord).font(type_::MONO_CAPTION).color(p.accent)),
        );
    }
    view
}

fn palette_overlay(s: &State, palette: &PaletteState, p: &PaintTokens) -> El {
    let hits = palette_hits(s);
    let selected = palette.selected.min(hits.len().saturating_sub(1));
    let mut results = col()
        .key("palette-results")
        .role("listbox")
        .label("Matching commands")
        .w_full()
        .h(240.0)
        .gap(2.0)
        .scroll(ScrollSpec::default());
    if let Some(id) = hits.get(selected) {
        results = results.active_descendant(format!("palette-result-{id}"));
    }
    let mut list = col().key("palette-result-rows").w_full().gap(2.0);
    if hits.is_empty() {
        list = list.child(
            text("No matching commands")
                .key("palette-empty")
                .font(type_::BODY)
                .color(p.text_secondary),
        );
    }
    for (i, &id) in hits.iter().enumerate() {
        let Some(command) = s.registry.get(id) else {
            continue;
        };
        let chord = s
            .registry
            .keymap()
            .label(id, KeyPlatform::current())
            .unwrap_or_default();
        let is_selected = i == selected;
        let option = row()
            .key(format!("palette-result-{id}"))
            .role("option")
            .label(format!("{} ({})", command.title, chord))
            .checked(is_selected)
            .h(30.0)
            .w_full()
            .px(space::S2)
            .gap(space::S2)
            .items_center()
            .radius(p.radius_sm)
            .fill(if is_selected {
                p.accent_selection_bg
            } else {
                rune::Color::TRANSPARENT
            })
            .border(
                1.0,
                if is_selected {
                    p.accent_selection_border
                } else {
                    p.separator
                },
            )
            .child(text(command.title).font(type_::BODY).color(p.text))
            .child(el().grow(1.0))
            .child(
                text(chord)
                    .font(type_::MONO_CAPTION)
                    .color(p.text_secondary),
            )
            .on_press(move |st: &mut State, tx: &mut Tx| {
                close_palette(st, tx);
                execute(st, tx, id);
            });
        list = list.child(theme::focus_ring(option, p));
    }
    results = results.child(list);

    let search = text_input(&palette.query, type_::BODY.lh(28.0))
        .key("palette-search")
        .label("Search commands")
        .placeholder("Search commands…", p.text_secondary)
        .single_line()
        .w_full()
        .px(space::S2)
        .radius(p.radius_sm)
        .fill(p.input_bg)
        .border(1.0, p.card_border)
        .color(p.text)
        .on_edit(|s: &mut State| &mut s.palette.as_mut().expect("palette").query);

    let dialog = col()
        .key("command-palette")
        .role("dialog")
        .label("Command palette")
        .modal(true, |s: &mut State| s.palette = None)
        .w(520.0)
        .padding(space::S3)
        .gap(space::S2)
        .radius(p.radius_lg)
        .fill(p.overlay_bg)
        .border(1.0, p.card_border)
        .child(search)
        .child(results)
        .child(
            text("↑↓ select · Enter run · Tab focus · Esc close")
                .key("palette-hint")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );

    el().key("palette-scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(p.scrim)
        .center()
        .child(dialog)
}

/// Helper used by palette tests to inspect ranked hits.
pub fn score_commands<'a>(registry: &'a CommandRegistry, query: &str) -> Vec<SearchHit<'a>> {
    registry.search(query, KeyPlatform::current())
}

/// Convenience constructor for a key event used in headless tests.
pub fn key_event(key: Key, mods: Mods) -> KeyEvent {
    KeyEvent { key, mods }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drawer_mounts_review_view_and_closes_on_escape() {
        let mut s = State::new(0);
        s.pre_push.loaded = true;
        s.pre_push.drawer_open = true;
        let mut rt = headless_runtime(s);
        let tree: serde_json::Value =
            serde_json::from_str(&rt.accessibility_json().to_string()).expect("tree json");
        let text = tree.to_string();
        for key in [
            "pre-push-drawer",
            "pre-push-drawer-header",
            "pre-push-drawer-close",
            "pre-push-view",
            "review-summary",
            "review-controls",
        ] {
            assert!(text.contains(key), "missing {key} in {text}");
        }
        assert!(
            tree["warnings"]
                .as_array()
                .is_none_or(|warnings| warnings.is_empty()),
            "drawer layout warnings: {}",
            tree["warnings"]
        );
        rt.key(key_event(Key::Escape, Mods::NONE));
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.pre_push.drawer_open);
    }
}

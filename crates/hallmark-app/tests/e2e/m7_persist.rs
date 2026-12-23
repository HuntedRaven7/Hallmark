//! M7 session persistence and restart restore (#116).
//!
//! Seeds a real Git fixture with a versioned `.hallmark/sessions.json`, then launches the
//! headless `hallmark-app` binary repeatedly to verify:
//! - headless/E2E captures disable persistence and stay byte-for-byte deterministic even when
//!   a store file is present;
//! - launch-time restore picks up tabs, active tab, target branch, per-tab selected lane/hunk,
//!   reviewed marks, lane assignments and layout state;
//! - corrupt stores recover to a clean default without breaking the next restart.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use hallmark_app::State;
use hallmark_app::session::{Session, SessionId, SessionKind, SessionLane, SessionRegistry};
use hallmark_app::session_store::{
    self, AssignmentGranularity, AssignmentRecord, FocusPane, LayoutState, LineAnchorRecord,
    LoadStatus, STORE_FILE, STORE_VERSION, SessionStore, TabState,
};
use hallmark_app::shell::ViewId;
use hallmark_core::RepoId;
use hallmark_test::git::{GitFixture, GitRepo};
use hallmark_test::headless::assert_png_eq;

use crate::common::{assert_snapshot, capture, repo_app, tree_text};

const NOW: i64 = 1_700_000_000;

fn seeded_store(repo_id: &RepoId) -> SessionStore {
    let mut first = Session::new(
        SessionKind::BranchLane,
        "feature/persist",
        repo_id.clone(),
        NOW,
    );
    first.id = SessionId::new("persist-a");
    first.target_branch = Some("main".to_owned());
    first
        .lanes
        .push(SessionLane::new("feature/persist", "Persist lane"));
    let mut second = Session::new(SessionKind::Stack, "stack/base", repo_id.clone(), NOW);
    second.id = SessionId::new("persist-b");
    second.target_branch = Some("main".to_owned());
    second
        .lanes
        .push(SessionLane::new("stack/base", "Base lane"));
    let mut third = Session::new(SessionKind::PullRequest, "#7 Review", repo_id.clone(), NOW);
    third.id = SessionId::new("persist-c");
    third.target_branch = Some("main".to_owned());
    third.pr_number = Some(7);
    third.lanes.push(SessionLane::new("pr/7", "PR 7"));

    let mut registry = SessionRegistry::new();
    registry.add(first).expect("add first");
    registry.add(second).expect("add second");
    registry.add(third).expect("add third");
    registry
        .switch(&SessionId::new("persist-a"))
        .expect("switch");

    let mut tabs = BTreeMap::new();
    tabs.insert(
        SessionId::new("persist-a"),
        TabState {
            session_id: SessionId::new("persist-a"),
            selected_lane: Some(0),
            selected_hunk: Some(2),
            selected_anchor: Some(LineAnchorRecord {
                path: "src/lib.rs".to_owned(),
                side: "new".to_owned(),
                old_line: Some(1),
                new_line: Some(1),
                hunk_index: 2,
                line_index: 0,
            }),
            focus_scroll: 64.0,
            lane_scroll: 18.0,
            filter: "persist".to_owned(),
            review_marks: BTreeSet::from([("src/lib.rs".to_owned(), 1)]),
            target_branch: Some("main".to_owned()),
            order: 0,
        },
    );
    for (i, id) in ["persist-b", "persist-c"].iter().enumerate() {
        tabs.insert(
            SessionId::new(*id),
            TabState {
                session_id: SessionId::new(*id),
                selected_lane: Some(0),
                target_branch: Some("main".to_owned()),
                order: i + 1,
                ..TabState::default()
            },
        );
    }

    SessionStore {
        version: STORE_VERSION,
        registry,
        tabs,
        assignments: vec![AssignmentRecord {
            id: "assign-persist".to_owned(),
            session_id: SessionId::new("persist-a"),
            lane_id: "feature/persist".to_owned(),
            path: "src/lib.rs".to_owned(),
            granularity: AssignmentGranularity::Hunk,
            hunk_index: Some(1),
            order: 0,
            ..AssignmentRecord::default()
        }],
        layout: LayoutState {
            view: "changes".to_owned(),
            sidebar_open: false,
            active_session_id: Some(SessionId::new("persist-a")),
            focus_width: 420.0,
            lane_width: 320.0,
            nav_rail_width: 56.0,
            focus_pane: FocusPane::Diff,
            filter: "persist".to_owned(),
            ..LayoutState::default()
        },
        ..SessionStore::current()
    }
}

fn init_restart_repo(name: &str) -> (GitFixture, GitRepo) {
    let fixture = GitFixture::new().expect("git fixture");
    let repo = fixture.init(name).expect("init repo");
    repo.write_text("src/lib.rs", "pub fn base() -> u32 { 1 }\n")
        .expect("write base");
    repo.commit_all("base").expect("commit base");
    repo.write_text("src/lib.rs", "pub fn base() -> u32 { 2 }\n")
        .expect("dirty working tree for deterministic diff");
    (fixture, repo)
}

#[test]
fn m7_headless_captures_disable_persistence() {
    let (_fixture, repo) = init_restart_repo("headless-disabled");
    let store = seeded_store(&RepoId::new("headless-disabled"));
    session_store::save(repo.path(), &store).expect("seed store");
    let store_path = session_store::store_path(repo.path());
    let bytes = fs::read(&store_path).expect("read seed");

    // common::app() sets HALLMARK_E2E=1 and passes --snap/--tree, both disabling persistence.
    let builder = repo_app(repo.path(), Some("changes"));
    let first = capture(&builder, "m7-persist", "headless-disabled-first");
    let repeat = capture(&builder, "m7-persist", "headless-disabled-repeat");
    assert_snapshot(&first, "m7-persist", "headless-disabled-first");
    assert_png_eq(&first.snap_path, &repeat.snap_path).expect("headless captures deterministic");
    assert_eq!(
        first.tree().expect("tree").elements,
        repeat.tree().expect("repeat tree").elements,
        "headless element tree should be identical across launches"
    );
    assert!(
        !tree_text(&first).contains("Restored 3 session(s)"),
        "headless capture must not restore the on-disk store"
    );
    assert_eq!(fs::read(&store_path).expect("read after"), bytes);
}

#[test]
fn m7_restart_restores_workspace_and_recovers_from_corruption() {
    let (_fixture, repo) = init_restart_repo("restart-repo");
    let state = State::open_repo(repo.path()).expect("open state");
    let repo_id = state.repo_id.clone().expect("live repo id");
    let mut store = seeded_store(&repo_id);
    store.repo = hallmark_app::session_store::RepoRecord {
        name: "restart-repo".to_owned(),
        root: "restart-repo".to_owned(),
        repo_id: Some("restart-repo".to_owned()),
        worktrees: Vec::new(),
        updated_at: NOW,
    };
    session_store::save(repo.path(), &store).expect("save seeded store");

    let path = session_store::store_path(repo.path());
    let text = fs::read_to_string(&path).expect("read store");
    let root_str = repo.path().to_string_lossy();
    assert!(text.contains(&format!("\"version\": {STORE_VERSION}")));
    assert!(
        !text.contains(root_str.as_ref()),
        "absolute path leaked: {text}"
    );
    let (loaded, status) = session_store::load(repo.path());
    assert_eq!(status, LoadStatus::Loaded);
    assert_eq!(loaded, store);

    // Explicitly enable persistence in the headless binary to exercise launch-time restore.
    let persistent = repo_app(repo.path(), Some("changes")).env("HALLMARK_SESSION_STORE", "1");
    let restored = capture(&persistent, "m7-persist", "restart-restored");
    assert_snapshot(&restored, "m7-persist", "restart-restored");
    let restored_tree = restored.tree().expect("restored tree");
    restored_tree
        .assert_no_warnings()
        .expect("no layout warnings");
    assert!(
        tree_text(&restored).contains("Restored 3 session(s)"),
        "launch did not report restored sessions: {}",
        tree_text(&restored)
    );

    // A corrupt store recovers to defaults: the app still launches and renders.
    fs::write(&path, "{\"version\": 1, \"registry\": {not-json").expect("corrupt store");
    let corrupt = capture(&persistent, "m7-persist", "restart-corrupt");
    assert_snapshot(&corrupt, "m7-persist", "restart-corrupt");
    assert!(
        !tree_text(&corrupt).contains("Restored 3 session(s)"),
        "corrupt store should not restore sessions"
    );

    // Writing the valid store again reproduces the exact restored capture on the next launch.
    session_store::save(repo.path(), &store).expect("resave valid store");
    let repeat = capture(&persistent, "m7-persist", "restart-repeat");
    assert_png_eq(&restored.snap_path, &repeat.snap_path)
        .expect("restarted workspace capture is reproducible");
    assert_eq!(
        restored_tree.elements,
        repeat.tree().expect("repeat tree").elements
    );
    assert_eq!(
        path.file_name().expect("file name"),
        std::ffi::OsStr::new(STORE_FILE)
    );
}

#[test]
fn m7_library_restore_rebuilds_per_tab_ui_state() {
    let (_fixture, repo) = init_restart_repo("restore-state");
    let state = State::open_repo(repo.path()).expect("open state");
    let repo_id = state.repo_id.clone().expect("live repo id");
    let mut store = seeded_store(&repo_id);
    store.layout.view = "history".to_owned();
    store.layout.sidebar_open = true;
    store.layout.focus_width = 360.0;
    session_store::save(repo.path(), &store).expect("save");

    let (loaded, status) = session_store::load(repo.path());
    assert_eq!(status, LoadStatus::Loaded);
    let mut restored = State::new(0);
    restored.repo_id = Some(repo_id.clone());
    loaded.apply_to_state(&mut restored, repo.path());

    assert_eq!(restored.sessions.len(), 3);
    assert_eq!(
        restored.sessions.active_id(),
        Some(&SessionId::new("persist-a"))
    );
    assert_eq!(
        restored
            .sessions
            .active()
            .expect("active")
            .target_branch
            .as_deref(),
        Some("main")
    );
    assert_eq!(restored.sessions.active().expect("active").selected_lane, 0);
    assert_eq!(restored.view, ViewId::History);
    assert!(restored.sidebar_open);
    assert_eq!(restored.session_store.layout.focus_width, 360.0);
    assert_eq!(restored.selected_hunk, 2);
    let tab = restored
        .session_store
        .tab(&SessionId::new("persist-a"))
        .expect("active tab state");
    assert_eq!(tab.selected_hunk, Some(2));
    assert_eq!(tab.focus_scroll, 64.0);
    assert_eq!(tab.filter, "persist");
    assert!(tab.review_marks.contains(&("src/lib.rs".to_owned(), 1)));
    assert_eq!(restored.session_store.assignments.len(), 1);
    assert_eq!(
        restored.session_store.assignments[0].lane_id,
        "feature/persist"
    );
}

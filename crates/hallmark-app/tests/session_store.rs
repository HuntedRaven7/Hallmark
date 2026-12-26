//! Unit and property-based tests for the versioned `.hallmark/sessions.json` store (#116).

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use hallmark_app::session::{Session, SessionBadges, SessionId, SessionKind, SessionLane};
use hallmark_app::session_store::{
    self, AssignmentGranularity, AssignmentRecord, FocusPane, LayoutState, LineAnchorRecord,
    LoadStatus, RepoRecord, STORE_FILE, STORE_VERSION, SessionStore, StoreError, TabState,
};
use hallmark_app::shell::ViewId;
use hallmark_app::{State, headless_runtime};
use hallmark_core::RepoId;
use hallmark_test::git::GitFixture;
use proptest::prelude::*;

const NOW: i64 = 1_700_000_000;

fn sample_store() -> SessionStore {
    let mut a = Session::new(
        SessionKind::BranchLane,
        "feature/a",
        RepoId::new("repo"),
        NOW,
    );
    a.id = SessionId::new("sess-a");
    a.target_branch = Some("main".to_owned());
    a.lanes.push(SessionLane::new("feature/a", "Feature A"));
    a.lanes[0].worktree_path = Some("feature-a-worktree".to_owned());

    let mut b = Session::new(
        SessionKind::PullRequest,
        "#42 Fix parser",
        RepoId::new("repo"),
        NOW,
    );
    b.id = SessionId::new("sess-b");
    b.target_branch = Some("main".to_owned());
    b.pr_number = Some(42);
    b.lanes.push(SessionLane::new("pr/42", "PR 42"));

    let mut registry = hallmark_app::session::SessionRegistry::new();
    registry.add(a).expect("add a");
    registry.add(b).expect("add b");
    registry
        .select_lane(&SessionId::new("sess-a"), 0)
        .expect("lane");
    registry.switch(&SessionId::new("sess-a")).expect("switch");

    let mut marks = BTreeSet::new();
    marks.insert(("src/parser.rs".to_owned(), 3));
    marks.insert(("src/lib.rs".to_owned(), 0));
    let mut tabs = BTreeMap::new();
    tabs.insert(
        SessionId::new("sess-a"),
        TabState {
            session_id: SessionId::new("sess-a"),
            selected_lane: Some(0),
            selected_hunk: Some(2),
            selected_anchor: Some(LineAnchorRecord {
                path: "src/parser.rs".to_owned(),
                side: "new".to_owned(),
                old_line: Some(10),
                new_line: Some(12),
                hunk_index: 2,
                line_index: 4,
            }),
            focus_scroll: 128.0,
            lane_scroll: 42.0,
            filter: "parser".to_owned(),
            review_marks: marks,
            target_branch: Some("main".to_owned()),
            order: 0,
        },
    );
    tabs.insert(
        SessionId::new("sess-b"),
        TabState {
            session_id: SessionId::new("sess-b"),
            selected_lane: Some(0),
            selected_hunk: Some(0),
            filter: String::new(),
            target_branch: Some("main".to_owned()),
            order: 1,
            ..TabState::default()
        },
    );

    let assignments = vec![AssignmentRecord {
        id: "assign-1".to_owned(),
        session_id: SessionId::new("sess-a"),
        lane_id: "feature/a".to_owned(),
        card_id: Some("card-1".to_owned()),
        path: "src/parser.rs".to_owned(),
        granularity: AssignmentGranularity::Hunk,
        anchor: Some(LineAnchorRecord {
            path: "src/parser.rs".to_owned(),
            side: "new".to_owned(),
            old_line: None,
            new_line: Some(12),
            hunk_index: 2,
            line_index: 0,
        }),
        hunk_index: Some(2),
        line_indices: vec![12, 13],
        order: 0,
    }];

    SessionStore {
        version: STORE_VERSION,
        repo: RepoRecord {
            name: "repo".to_owned(),
            root: "repo".to_owned(),
            repo_id: Some("repo".to_owned()),
            worktrees: vec!["feature-a-worktree".to_owned()],
            updated_at: NOW,
        },
        registry,
        tabs,
        assignments,
        layout: LayoutState {
            view: "history".to_owned(),
            sidebar_open: false,
            active_session_id: Some(SessionId::new("sess-a")),
            tab_scroll: 12.0,
            unassigned_scroll: 64.0,
            lane_scroll: 24.0,
            focus_scroll: 128.0,
            focus_width: 420.0,
            lane_width: 320.0,
            nav_rail_width: 56.0,
            focus_pane: FocusPane::Diff,
            filter: "parser".to_owned(),
            ..LayoutState::default()
        },
    }
}

#[test]
fn versioned_round_trip_preserves_every_workspace_field() {
    let store = sample_store();
    let json = serde_json::to_string(&store).expect("serialize store");
    let (decoded, status) = session_store::load_str(&json);
    assert_eq!(status, LoadStatus::Loaded);
    assert_eq!(decoded, store);
    assert_eq!(decoded.version, STORE_VERSION);
    assert_eq!(decoded.registry.len(), 2);
    assert_eq!(
        decoded.registry.active_id(),
        Some(&SessionId::new("sess-a"))
    );
    assert_eq!(
        decoded.target_branch(&SessionId::new("sess-a")),
        Some("main")
    );
    assert_eq!(
        decoded
            .reviewed_marks(&SessionId::new("sess-a"))
            .expect("marks")
            .len(),
        2
    );
    assert_eq!(
        decoded
            .assignments_for(&SessionId::new("sess-a"), None)
            .count(),
        1
    );
    assert_eq!(decoded.layout.view, "history");
    assert!(!decoded.layout.sidebar_open);
}

#[test]
fn save_and_load_use_gitignored_hallmark_directory_without_absolute_paths() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("repo").expect("init");
    let store = sample_store();
    session_store::save(repo.path(), &store).expect("save");

    let path = repo.path().join(".hallmark").join(STORE_FILE);
    assert!(path.is_file(), "expected {}", path.display());
    assert_eq!(session_store::store_path(repo.path()), path);
    let text = fs::read_to_string(&path).expect("read store");
    let root_str = repo.path().to_string_lossy();
    assert!(
        !text.contains(root_str.as_ref()),
        "absolute root leaked: {text}"
    );
    assert!(!text.contains("/home/"), "home path leaked: {text}");
    assert!(text.contains("\"version\": 1"), "missing version: {text}");

    let (loaded, status) = session_store::load(repo.path());
    assert_eq!(status, LoadStatus::Loaded);
    assert_eq!(loaded, store);

    // Idempotent overwrite produces the same content.
    session_store::save(repo.path(), &store).expect("save again");
    assert_eq!(fs::read_to_string(&path).expect("read again"), text);
}

#[test]
fn missing_corrupt_and_future_stores_recover_gracefully() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("repo").expect("init");
    let (missing, status) = session_store::load(repo.path());
    assert_eq!(status, LoadStatus::Missing);
    assert_eq!(missing, SessionStore::current());
    assert!(missing.is_empty());

    let path = session_store::store_path(repo.path());
    fs::create_dir_all(path.parent().expect("hallmark dir")).expect("mkdir .hallmark");
    for corrupt in [
        "",
        "{",
        "not json at all",
        "[]",
        "null",
        "{\"version\": 999, \"registry\": {}}",
        "{\"version\": 1, \"registry\": \"wrong type\"}",
        "{\"version\": 1, \"layout\": {\"focus_scroll\": \"NaN\"}}",
        "{\"version\": 1, \"tabs\": {\"x\": {\"review_marks\": [[123, {}]]}}}",
    ] {
        fs::write(&path, corrupt).expect("write corrupt store");
        let (recovered, status) = session_store::load(repo.path());
        assert!(
            matches!(status, LoadStatus::Recovered { .. }),
            "expected recovery for {corrupt:?}, got {status:?}"
        );
        assert_eq!(recovered.version, STORE_VERSION);
        assert!(recovered.is_empty());
    }

    // Invalid UTF-8 bytes are also recovered.
    fs::write(&path, [0xff, 0xfe, 0x00, 0x80]).expect("write binary garbage");
    let (recovered, status) = session_store::load(repo.path());
    assert!(matches!(status, LoadStatus::Recovered { .. }));
    assert!(recovered.is_empty());

    // An unreadable store directory (a directory where the file should be) must not panic.
    fs::remove_file(&path).expect("remove file");
    fs::create_dir_all(&path).expect("create dir at store path");
    let (recovered, status) = session_store::load(repo.path());
    assert!(matches!(status, LoadStatus::Recovered { .. }));
    assert!(recovered.is_empty());

    // Never downgrade a future-version store on save.
    fs::remove_dir_all(&path).expect("remove dir");
    fs::write(&path, "{\"version\": 99}").expect("future store");
    assert_eq!(
        session_store::save(repo.path(), &sample_store()),
        Err(StoreError::UnsupportedVersion(99))
    );
    assert_eq!(
        fs::read_to_string(&path).expect("still future"),
        "{\"version\": 99}"
    );
}

#[test]
fn legacy_and_partial_stores_migrate_with_defaults_and_repairs() {
    let (migrated, status) = session_store::load_str("{\"registry\": {\"sessions\": []}}");
    assert_eq!(status, LoadStatus::Migrated { from: 0 });
    assert_eq!(migrated.version, STORE_VERSION);

    let partial = r#"{
        "version": 1,
        "registry": {
            "sessions": [
                {"id": "one", "title": "One", "repo_id": "repo", "selected_lane": 9},
                {"id": "one", "title": "Duplicate", "repo_id": "repo"}
            ],
            "active": "missing"
        },
        "tabs": {
            "one": {"session_id": "one", "review_marks": [["/home/alice/secret.rs", 2]]},
            "orphan": {"session_id": "orphan"}
        }
    }"#;
    let (repaired, status) = session_store::load_str(partial);
    assert!(matches!(status, LoadStatus::Recovered { .. }));
    assert_eq!(repaired.registry.len(), 1);
    assert_eq!(repaired.registry.active_id().unwrap().as_str(), "one");
    assert_eq!(repaired.registry.sessions()[0].selected_lane, 0);
    assert!(repaired.tabs.contains_key(&SessionId::new("one")));
    assert!(!repaired.tabs.contains_key(&SessionId::new("orphan")));
    let marks = repaired
        .reviewed_marks(&SessionId::new("one"))
        .expect("marks");
    assert!(
        marks.contains(&("secret.rs".to_owned(), 2)),
        "absolute path leaked: {marks:?}"
    );
}

#[test]
fn no_credentials_or_tokens_are_written_to_the_store() {
    let mut store = sample_store();
    store.registry.sessions_mut()[0].title = "ghp_supersecrettoken123".to_owned();
    store.registry.sessions_mut()[0].target_branch =
        Some("https://alice:hunter2@github.com/example/repo.git".to_owned());
    store
        .tabs
        .get_mut(&SessionId::new("sess-a"))
        .unwrap()
        .filter = "Bearer abc123def456 token=xyz789".to_owned();
    store.repo.repo_id = Some("/home/alice/Hallmark/repo".to_owned());

    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("no-secrets").expect("init");
    session_store::save(repo.path(), &store).expect("save sanitized store");
    let json = fs::read_to_string(session_store::store_path(repo.path())).expect("read store");
    for secret in [
        "ghp_supersecrettoken123",
        "hunter2",
        "abc123def456",
        "xyz789",
        "/home/alice",
    ] {
        assert!(
            !json.contains(secret),
            "secret {secret} leaked into store: {json}"
        );
    }
    let (loaded, _) = session_store::load_str(&json);
    assert!(loaded.registry.sessions()[0].title.contains("[redacted]"));
    assert!(
        !loaded.registry.sessions()[0]
            .target_branch
            .as_deref()
            .unwrap()
            .contains("hunter2")
    );
}

#[test]
fn state_persist_and_launch_restore_round_trip() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("repo").expect("init");
    repo.write_text("src/lib.rs", "pub fn base() {}\n")
        .expect("write");
    repo.commit_all("base").expect("commit");

    let mut state = State::open_repo(repo.path()).expect("open repo");
    state.headless = false;
    let mut first = Session::new(
        SessionKind::BranchLane,
        "feature/store",
        state.repo_id.clone().expect("repo id"),
        NOW,
    );
    first.id = SessionId::new("store-a");
    first.target_branch = Some("main".to_owned());
    first.badges = SessionBadges {
        dirty_worktree: true,
        ..SessionBadges::default()
    };
    first
        .lanes
        .push(SessionLane::new("feature/store", "Store lane"));
    let mut second = Session::new(
        SessionKind::Stack,
        "stack/one",
        state.repo_id.clone().expect("repo id"),
        NOW,
    );
    second.id = SessionId::new("store-b");
    second.target_branch = Some("main".to_owned());
    second
        .lanes
        .push(SessionLane::new("stack/one", "Stack lane"));
    state.sessions.add(first).expect("add first");
    state.sessions.add(second).expect("add second");
    state
        .sessions
        .switch(&SessionId::new("store-a"))
        .expect("switch");
    state
        .sessions
        .select_lane(&SessionId::new("store-a"), 0)
        .expect("select lane");
    state.view = ViewId::History;
    state.sidebar_open = false;
    state.selected_hunk = 3;
    state.session_store.layout.focus_width = 380.0;
    state.session_store.layout.focus_pane = FocusPane::HugeDiff;
    state.session_store.tabs.insert(
        SessionId::new("store-a"),
        TabState {
            session_id: SessionId::new("store-a"),
            selected_lane: Some(0),
            selected_hunk: Some(3),
            focus_scroll: 48.0,
            lane_scroll: 16.0,
            filter: "store".to_owned(),
            review_marks: BTreeSet::from([("src/lib.rs".to_owned(), 1)]),
            target_branch: Some("main".to_owned()),
            order: 0,
            ..TabState::default()
        },
    );
    state.session_store.assignments.push(AssignmentRecord {
        id: "assignment-store".to_owned(),
        session_id: SessionId::new("store-a"),
        lane_id: "feature/store".to_owned(),
        path: "src/lib.rs".to_owned(),
        granularity: AssignmentGranularity::File,
        hunk_index: Some(0),
        order: 0,
        ..AssignmentRecord::default()
    });

    let snapshot = SessionStore::from_state(&state, repo.path());
    session_store::save(repo.path(), &snapshot).expect("save");

    // Launch a fresh State against the same repository: open_repo restores automatically.
    let restored = State::open_repo(repo.path()).expect("reopen repo");
    if session_store::persistence_enabled() {
        assert_eq!(restored.session_store_status, LoadStatus::Loaded);
        assert_eq!(restored.sessions.len(), 2);
        assert_eq!(
            restored.sessions.active_id(),
            Some(&SessionId::new("store-a"))
        );
        assert_eq!(
            restored
                .sessions
                .find(&SessionId::new("store-a"))
                .unwrap()
                .selected_lane,
            0
        );
        assert_eq!(
            restored
                .sessions
                .find(&SessionId::new("store-a"))
                .unwrap()
                .target_branch
                .as_deref(),
            Some("main")
        );
        assert_eq!(restored.view, ViewId::History);
        assert!(!restored.sidebar_open);
        assert_eq!(restored.selected_hunk, 3);
        assert_eq!(restored.session_store.layout.focus_width, 380.0);
        assert_eq!(
            restored.session_store.layout.focus_pane,
            FocusPane::HugeDiff
        );
        let tab = restored
            .session_store
            .tab(&SessionId::new("store-a"))
            .expect("tab");
        assert_eq!(tab.selected_hunk, Some(3));
        assert_eq!(tab.focus_scroll, 48.0);
        assert_eq!(tab.filter, "store");
        assert!(tab.review_marks.contains(&("src/lib.rs".to_owned(), 1)));
        assert_eq!(restored.session_store.assignments.len(), 1);
        assert_eq!(
            restored.session_store.assignments[0].lane_id,
            "feature/store"
        );
        assert!(restored.status.contains("Restored 2 session(s)"));
        assert!(
            headless_runtime(restored).find("hallmark-window").is_some(),
            "restored workspace renders cleanly"
        );
    } else {
        assert_eq!(restored.session_store_status, LoadStatus::Disabled);
    }
}

#[test]
fn headless_state_never_reads_or_writes_the_store() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("repo").expect("init");
    let path = session_store::store_path(repo.path());
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(&path, "{\"version\": 1}").expect("seed store");
    let before = fs::read(&path).expect("read seed");

    let mut state = State::open_repo(repo.path()).expect("open repo");
    state.headless = true;
    assert!(!state.schedule_session_persistence());
    assert_eq!(state.persist_sessions(), Ok(()));
    assert_eq!(state.restore_sessions(), LoadStatus::Disabled);
    assert_eq!(fs::read(&path).expect("read after"), before);
}

fn arb_clean_path() -> impl Strategy<Value = String> {
    prop::collection::vec("[a-z][a-z0-9_]{0,6}", 1..4).prop_map(|parts| parts.join("/"))
}

fn arb_anchor() -> impl Strategy<Value = LineAnchorRecord> {
    (
        arb_clean_path(),
        prop_oneof![Just("old"), Just("new")],
        prop::option::of(0u64..1_000),
        prop::option::of(0u64..1_000),
        0usize..16,
        0usize..16,
    )
        .prop_map(|(path, side, old_line, new_line, hunk_index, line_index)| {
            LineAnchorRecord {
                path,
                side: side.to_owned(),
                old_line,
                new_line,
                hunk_index,
                line_index,
            }
        })
}

fn arb_tab_state(id: SessionId) -> impl Strategy<Value = TabState> {
    (
        prop::option::of(0usize..4),
        prop::option::of(0usize..16),
        prop::option::of(arb_anchor()),
        0u16..1_000,
        0u16..1_000,
        "[a-z]{0,12}",
        prop::collection::btree_set((arb_clean_path(), 0usize..16), 0..5),
        prop::option::of(Just("main".to_owned())),
    )
        .prop_map(
            move |(
                selected_lane,
                selected_hunk,
                selected_anchor,
                focus_scroll,
                lane_scroll,
                filter,
                review_marks,
                target_branch,
            )| TabState {
                session_id: id.clone(),
                selected_lane,
                selected_hunk,
                selected_anchor,
                focus_scroll: f32::from(focus_scroll),
                lane_scroll: f32::from(lane_scroll),
                filter,
                review_marks,
                target_branch,
                order: 0,
            },
        )
}

fn arb_session(id: &'static str) -> impl Strategy<Value = Session> {
    (
        prop_oneof![
            Just(SessionKind::BranchLane),
            Just(SessionKind::Stack),
            Just(SessionKind::PullRequest),
            Just(SessionKind::JjChange),
            Just(SessionKind::WorktreeTask),
        ],
        "[a-z][a-z0-9_]{0,12}",
        any::<bool>(),
        0usize..3,
    )
        .prop_map(move |(kind, title, pinned, lane_count)| {
            let mut session = Session::new(kind, title, RepoId::new("repo"), NOW);
            session.id = SessionId::new(id);
            session.pinned = pinned;
            session.target_branch = Some("main".to_owned());
            session.lanes = (0..lane_count)
                .map(|i| SessionLane::new(format!("lane-{i}"), format!("Lane {i}")))
                .collect();
            session.selected_lane = lane_count.saturating_sub(1);
            session
        })
}

fn arb_store() -> impl Strategy<Value = SessionStore> {
    (
        arb_session("s0"),
        arb_session("s1"),
        arb_tab_state(SessionId::new("s0")),
        arb_tab_state(SessionId::new("s1")),
        arb_clean_path(),
        prop::option::of(arb_anchor()),
        any::<bool>(),
        0u16..1_000,
    )
        .prop_map(
            |(s0, s1, tab0, mut tab1, path, anchor, sidebar_open, scroll)| {
                let mut registry = hallmark_app::session::SessionRegistry::new();
                registry.add(s0).expect("add s0");
                registry.add(s1).expect("add s1");
                registry.switch(&SessionId::new("s0")).expect("switch s0");
                tab1.order = 1;
                let assignments = vec![AssignmentRecord {
                    id: "assign-0".to_owned(),
                    session_id: SessionId::new("s0"),
                    lane_id: "lane-0".to_owned(),
                    path: path.clone(),
                    granularity: AssignmentGranularity::Hunk,
                    anchor,
                    hunk_index: Some(1),
                    order: 0,
                    ..AssignmentRecord::default()
                }];
                SessionStore {
                    version: STORE_VERSION,
                    repo: RepoRecord {
                        name: "repo".to_owned(),
                        root: "repo".to_owned(),
                        repo_id: Some("repo".to_owned()),
                        worktrees: vec!["wt-a".to_owned()],
                        updated_at: NOW,
                    },
                    registry,
                    tabs: BTreeMap::from([
                        (SessionId::new("s0"), tab0),
                        (SessionId::new("s1"), tab1),
                    ]),
                    assignments,
                    layout: LayoutState {
                        view: "changes".to_owned(),
                        sidebar_open,
                        active_session_id: Some(SessionId::new("s0")),
                        tab_scroll: f32::from(scroll),
                        focus_width: 420.0,
                        lane_width: 300.0,
                        nav_rail_width: 56.0,
                        ..LayoutState::default()
                    },
                }
            },
        )
}

#[test]
fn split_and_tab_group_layout_round_trips_and_sanitizes() {
    let root = Path::new("/repos/hallmark");
    let mut state = State::new(20);
    hallmark_app::tabs::seed_demo_groups(&mut state, 3, 2);
    state.lane_board.split = Some(hallmark_app::lane_board::SplitAxis::Horizontal);
    state.lane_board.split_focus = 1;
    state.lane_board.split_sync = true;
    state.split_view.ratio = 0.64;
    state.split_view.panes[0].session_id = Some(SessionId::new("group-0-0"));
    state.split_view.panes[1].session_id = Some(SessionId::new("group-1-0"));
    hallmark_app::tabs::sync_groups(&mut state);

    let store = SessionStore::from_state(&state, root);
    assert_eq!(store.layout.split_axis.as_deref(), Some("horizontal"));
    assert!((store.layout.split_ratio - 0.64).abs() < 0.001);
    assert_eq!(store.layout.split_focus, 1);
    assert!(store.layout.split_sync);
    assert_eq!(
        store.layout.split_pane_sessions,
        vec![
            Some(SessionId::new("group-0-0")),
            Some(SessionId::new("group-1-0")),
        ]
    );
    assert_eq!(store.layout.active_tab_group.as_deref(), Some("alpha"));
    assert_eq!(
        store
            .layout
            .tab_group_targets
            .get("beta")
            .map(String::as_str),
        Some("origin/develop")
    );

    let json = serde_json::to_string(&store).expect("serialize layout");
    let (decoded, status) = session_store::load_str(&json);
    assert_eq!(status, LoadStatus::Loaded);
    assert_eq!(decoded.layout, store.layout);

    let mut restored = State::new(20);
    decoded.apply_to_state(&mut restored, root);
    assert_eq!(
        restored.lane_board.split,
        Some(hallmark_app::lane_board::SplitAxis::Horizontal)
    );
    assert_eq!(restored.lane_board.split_focus, 1);
    assert!(restored.lane_board.split_sync);
    assert!((restored.split_view.ratio - 0.64).abs() < 0.001);
    assert_eq!(
        restored.split_view.panes[1].session_id,
        Some(SessionId::new("group-1-0"))
    );
    assert_eq!(
        restored
            .tabs
            .groups
            .groups
            .get("beta")
            .and_then(|g| g.target_branch.as_deref()),
        Some("origin/develop")
    );
    assert_eq!(restored.tabs.groups.order.len(), 3);

    // Invalid values are repaired without failing startup.
    let mut corrupt = decoded.clone();
    corrupt.layout.split_axis = Some("diagonal".to_owned());
    corrupt.layout.split_ratio = 99.0;
    corrupt.layout.split_focus = 7;
    corrupt.layout.split_pane_sessions = vec![Some(SessionId::new("missing")), None, None];
    let repairs = corrupt.sanitize();
    assert!(!repairs.is_empty());
    assert_eq!(corrupt.layout.split_axis, None);
    assert!((corrupt.layout.split_ratio - 0.8).abs() < 0.001);
    assert_eq!(corrupt.layout.split_focus, 0);
    assert_eq!(corrupt.layout.split_pane_sessions, vec![None]);
}

proptest! {
    #[test]
    fn store_json_round_trip_is_exact(store in arb_store()) {
        let json = serde_json::to_string(&store).expect("serialize");
        let (decoded, status) = session_store::load_str(&json);
        prop_assert_eq!(status, LoadStatus::Loaded);
        prop_assert_eq!(&decoded, &store);
        prop_assert_eq!(serde_json::to_string(&decoded).expect("reserialize"), json);
    }

    #[test]
    fn corrupted_text_always_recovers_to_a_clean_store(garbage in ".{0,200}") {
        let mutated = format!("{{\"version\": 1, {garbage}");
        let (store, status) = session_store::load_str(&mutated);
        prop_assert_eq!(store.version, STORE_VERSION);
        prop_assert!(
            matches!(status, LoadStatus::Loaded | LoadStatus::Recovered { .. }),
            "unexpected status {status:?}"
        );
        // Every path in a recovered store is relative and free of secret patterns.
        for session in store.registry.sessions() {
            prop_assert!(!session.title.contains("ghp_"));
            for lane in &session.lanes {
                if let Some(path) = &lane.worktree_path {
                    prop_assert!(!Path::new(path).is_absolute());
                }
            }
        }
    }

    #[test]
    fn relative_paths_round_trip_inside_base(parts in prop::collection::vec("[a-z][a-z0-9]{1,8}", 1..4)) {
        let base = std::env::temp_dir().join("hallmark-store-proptest-base");
        let relative = parts.join("/");
        let absolute = base.join(&relative);
        let absolute_str = absolute.to_string_lossy().into_owned();
        prop_assert_eq!(session_store::relativize_path(&base, &absolute_str), relative.clone());
        let resolved = session_store::resolve_path(&base, &relative);
        prop_assert!(resolved.ends_with(&relative));
        prop_assert!(!resolved.contains('\\'));
        prop_assert_eq!(session_store::relativize_path(&base, &resolved), relative);
    }

    #[test]
    fn secret_redaction_removes_embedded_tokens(prefix in "[a-zA-Z0-9 ]{0,10}", suffix in "[a-zA-Z0-9 ]{0,10}") {
        let token = "ghp_1234567890abcdef";
        let input = format!("{prefix}{token}{suffix}");
        let cleaned = session_store::redact_secrets(&input);
        prop_assert!(!cleaned.contains(token));
        prop_assert!(cleaned.contains("[redacted]"));
    }
}

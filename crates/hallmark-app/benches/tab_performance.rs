//! Benchmark and regression gate for M7 lane-board construction, 30+ tab switching and
//! tab-bound memory eviction (#135).
//!
//! Run with `cargo bench -p hallmark-app --bench tab_performance`. The benchmark builds a state
//! with 36 session tabs, 80 lanes, 150 commits and a large per-tab outgoing diff, renders a
//! headless Rune frame, then cycles through every tab twice while asserting that inactive tabs
//! evict their expensive diff models and mounted elements stay bounded.

#![forbid(unsafe_code)]

use std::time::Instant;

use hallmark_app::State;
use hallmark_app::changes::{ChangeEntry, ChangeSection};
use hallmark_app::huge_diff;
use hallmark_app::lane_board::{CommitOrder, ordered_commits};
use hallmark_app::session::SessionLane;
use hallmark_app::shell::RailPanel;
use hallmark_app::{headless_runtime, tabs};
use hallmark_core::{Diff, DiffLine, FileDiff, FileStatus, Hunk, LineKind, LineRange};

const TABS: usize = 36;
const LANES: usize = 80;
const COMMITS: usize = 150;
const UNASSIGNED: usize = 80;
const SWITCHES: usize = 72;

fn large_outgoing_diff() -> Diff {
    let lines = (0..5_000)
        .map(|i| DiffLine::new(LineKind::Added, format!("+ added line {i}")))
        .collect();
    Diff {
        files: vec![FileDiff {
            path: "src/outgoing.rs".to_owned(),
            status: FileStatus::Modified,
            old_mode: None,
            new_mode: None,
            rename: None,
            binary: None,
            hunks: vec![Hunk {
                old_range: LineRange::new(1, 0),
                new_range: LineRange::new(1, 5_000),
                header: Some("@@ -0,0 +1,5000 @@".to_owned()),
                lines,
            }],
            mode_change_only: false,
        }],
        truncated: false,
    }
}

fn main() {
    let build_start = Instant::now();
    let mut s = State::new(0);
    tabs::seed_demo_sessions(&mut s, TABS);
    if let Some(id) = s.sessions.active_id().cloned() {
        for i in 0..LANES {
            let _ = s.sessions.add_lane(
                &id,
                SessionLane::new(format!("bench-lane-{i}"), format!("Lane {i}")),
            );
        }
    }
    s.reorder.commits = (0..COMMITS)
        .map(|i| hallmark_git::rebase_ops::CommitInfo {
            oid: format!("{i:07x}"),
            short_id: format!("{i:07x}"),
            subject: format!("Bench commit {i}"),
            parents: Vec::new(),
            refs: Vec::new(),
            published: i > COMMITS - 12,
        })
        .collect();
    s.changes.entries = (0..UNASSIGNED)
        .map(|i| ChangeEntry {
            path: format!("src/file-{i}.rs"),
            section: ChangeSection::Unstaged,
            status: FileStatus::Modified,
            staged: hallmark_git::status::StageStatus::Unmodified,
            unstaged: hallmark_git::status::StageStatus::Modified,
            binary: false,
            conflicted: false,
            rename_from: None,
            additions: 4,
            deletions: 1,
            hunks: 1,
            lines: 5,
            bytes: 96,
            too_large: false,
        })
        .collect();
    s.lane_board.commit_order = CommitOrder::OldestFirst;
    s.rail_panel = Some(RailPanel::LaneBoard);
    let build = build_start.elapsed();

    assert_eq!(ordered_commits(&s).len(), COMMITS);
    assert_eq!(s.sessions.len(), TABS);

    let frame_start = Instant::now();
    let mut rt = headless_runtime(s);
    let frame = frame_start.elapsed();
    let elements = rt.elements();
    let lane_cards = elements
        .iter()
        .filter(|e| {
            e.key
                .as_deref()
                .is_some_and(|k| k.starts_with("lane-card-"))
        })
        .count();
    let commit_cards = elements
        .iter()
        .filter(|e| {
            e.key
                .as_deref()
                .is_some_and(|k| k.starts_with("commit-card-"))
        })
        .count();
    assert!(
        lane_cards > 0 && lane_cards < LANES,
        "lane cards: {lane_cards}"
    );
    assert!(
        commit_cards > 0 && commit_cards < COMMITS,
        "commit cards: {commit_cards}"
    );
    assert!(
        elements.len() < 1_200,
        "total mounted elements must stay bounded: {}",
        elements.len()
    );

    // Give the active tab a genuinely expensive diff model, then cycle through all tabs twice.
    rt.state.pre_push.diff = large_outgoing_diff();
    rt.state.pre_push.loaded = true;
    assert!(
        rt.state.pre_push.cached_diff_bytes() > 100_000,
        "bench diff must be expensive enough to exercise eviction"
    );
    let ids: Vec<_> = rt
        .state
        .sessions
        .sessions()
        .iter()
        .map(|session| session.id.clone())
        .collect();

    let switch_start = Instant::now();
    for id in ids.iter().cycle().take(SWITCHES) {
        let id = id.clone();
        rt.update(|st, tx| tabs::activate(st, tx, &id));
        assert_eq!(
            tabs::inactive_diff_cache_bytes(&rt.state),
            0,
            "inactive tabs must evict expensive diff models"
        );
    }
    let switches = switch_start.elapsed();
    assert_eq!(
        rt.state.tabs.states.len(),
        TABS,
        "lightweight state preserved"
    );
    assert_eq!(rt.state.sessions.len(), TABS);

    let settled = Instant::now();
    rt.frame(1.0 / 60.0);
    let settled_frame = settled.elapsed();
    assert!(
        rt.elements().len() < 1_200,
        "tab switching must keep mounted elements bounded"
    );
    assert!(
        frame.as_secs_f64() < 10.0,
        "lane board frame regressed: {frame:?}"
    );
    assert!(
        switches.as_secs_f64() < 10.0,
        "tab switching regressed: {switches:?}"
    );

    // Focus-pane huge-diff streaming: bounded window loads at arbitrary offsets.
    let model = huge_diff::generated(100_000);
    let stream_start = Instant::now();
    for row in [0, 25_000, 50_000, 75_000, 99_999] {
        assert!(model.row(row).is_some());
    }
    let streaming = stream_start.elapsed();
    assert!(
        model.within_targets(model.stats().last_window_load),
        "huge diff streaming model exceeded frame or memory targets"
    );

    println!(
        "lane board ({TABS} tabs, {LANES} lanes, {COMMITS} commits, {UNASSIGNED} unassigned):"
    );
    println!("  state + header projection: {build:?}");
    println!("  headless frame + layout: {frame:?}");
    println!(
        "  mounted lane cards: {lane_cards}, commit cards: {commit_cards}, elements: {}",
        elements.len()
    );
    println!("  {SWITCHES} tab switches: {switches:?} (settled frame: {settled_frame:?})");
    println!(
        "  100k-row huge diff streaming (5 window loads): {streaming:?}, memory: {} KiB",
        model.memory_bytes() / 1024
    );
}

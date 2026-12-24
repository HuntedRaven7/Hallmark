//! Benchmark and regression gate for M7 lane cards and virtualized commit rails (#118).
//!
//! Run with `cargo bench -p hallmark-app --bench lane_board`. The benchmark builds a state with
//! 80 lanes and 150 commits, renders a headless Rune frame and asserts that mounted lane cards,
//! commit cards and total elements stay bounded by the virtualized viewports rather than scaling
//! with the number of lanes or commits.

#![forbid(unsafe_code)]

use std::time::Instant;

use hallmark_app::State;
use hallmark_app::lane_board::{
    CommitOrder, LANE_CARD_HEIGHT, commit_changed_files, lane_header_info, ordered_commits,
};
use hallmark_app::session::SessionLane;
use hallmark_app::shell::RailPanel;
use hallmark_app::{headless_runtime, tabs};

const LANES: usize = 80;
const COMMITS: usize = 150;

fn main() {
    let build_start = Instant::now();
    let mut s = State::new(0);
    tabs::seed_demo_sessions(&mut s, 4);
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
    s.changes.entries.push(hallmark_app::changes::ChangeEntry {
        path: "src/lane.rs".to_owned(),
        section: hallmark_app::changes::ChangeSection::Staged,
        status: hallmark_core::FileStatus::Modified,
        staged: hallmark_git::status::StageStatus::Modified,
        unstaged: hallmark_git::status::StageStatus::Unmodified,
        binary: false,
        conflicted: false,
        rename_from: None,
        additions: 4,
        deletions: 1,
        lines: 5,
        bytes: 96,
        too_large: false,
    });
    s.lane_board.commit_order = CommitOrder::OldestFirst;
    s.lane_board.expanded_commit = Some(s.reorder.commits[0].short_id.clone());
    s.rail_panel = Some(RailPanel::LaneBoard);
    let build = build_start.elapsed();

    let info = s
        .sessions
        .active()
        .map(|session| lane_header_info(&s, session))
        .expect("active session");
    assert_eq!(ordered_commits(&s).len(), COMMITS);
    assert_eq!(
        commit_changed_files(&s, &s.reorder.commits[0].short_id),
        vec!["src/lane.rs"]
    );

    let frame_start = Instant::now();
    let rt = headless_runtime(s);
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

    println!("lane board ({LANES} lanes, {COMMITS} commits):");
    println!("  state + header projection: {build:?}");
    println!("  headless frame + layout: {frame:?}");
    println!(
        "  mounted lane cards: {lane_cards}, commit cards: {commit_cards}, elements: {}",
        elements.len()
    );
    println!(
        "  header: {} / {} / {} / {}",
        info.kind_icon, info.pr_badge, info.ci_status, info.risk_summary
    );

    assert!(
        lane_cards > 0 && lane_cards < LANES,
        "lane cards must be virtualized: {lane_cards}"
    );
    assert!(
        commit_cards > 0 && commit_cards < COMMITS,
        "commit cards must be virtualized: {commit_cards}"
    );
    assert!(
        elements.len() < 1_200,
        "total mounted elements must stay bounded: {}",
        elements.len()
    );
    assert!(LANE_CARD_HEIGHT > 0.0, "lane card height must be positive");
    assert!(
        frame.as_secs_f64() < 10.0,
        "lane board frame regressed: {frame:?}"
    );
}

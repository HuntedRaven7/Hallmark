//! Commit card rubbing actions (#122): property-based content/undo invariants and
//! headless Rune tests against real Git fixtures.
//!
//! No host-generated PNG baselines are committed; assertions target on-disk Git state,
//! element-tree keys/text and plain-language undo labels.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use hallmark_app::shell::{self, RailPanel};
use hallmark_app::{State, commit, lane_board, reorder};
use hallmark_test::git::{GitFixture, GitRepo};
use proptest::prelude::*;
use rune::{Key, KeyEvent, Mods, Runtime, Tx};

const DT: f64 = 1.0 / 60.0;

fn runtime(repo: &GitRepo) -> Runtime<State> {
    let mut state = State::open_repo(repo.path()).expect("open repo");
    state.headless = true;
    state.rail_panel = Some(RailPanel::LaneBoard);
    shell::headless_runtime(state)
}

fn history_runtime(repo: &GitRepo) -> Runtime<State> {
    let mut state = State::open_repo(repo.path()).expect("open repo");
    state.headless = true;
    state.view = shell::ViewId::History;
    state.history.sync_filters();
    shell::headless_runtime(state)
}

fn settle(rt: &mut Runtime<State>) {
    for _ in 0..4 {
        rt.frame(DT);
    }
}

fn exec(rt: &mut Runtime<State>, command: &'static str) {
    let mut tx = Tx::default();
    shell::execute(&mut rt.state, &mut tx, command);
    settle(rt);
}

fn key(rt: &mut Runtime<State>, k: Key, mods: Mods) {
    rt.key(KeyEvent { key: k, mods });
    settle(rt);
}

fn shift_alt() -> Mods {
    Mods {
        alt: true,
        shift: true,
        ..Mods::NONE
    }
}

fn subjects(repo: &GitRepo) -> Vec<String> {
    repo.git(["log", "--format=%s"])
        .expect("log")
        .stdout
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn commit_tree(repo: &GitRepo) -> String {
    repo.git(["ls-tree", "-r", "HEAD"]).expect("ls-tree").stdout
}

/// Snapshot of every tracked/working-tree file, regardless of committed vs uncommitted status.
fn content(repo: &GitRepo) -> BTreeMap<String, String> {
    let listed = repo.git(["ls-files"]).expect("ls-files").stdout;
    let mut out = BTreeMap::new();
    for path in listed.lines().map(str::trim).filter(|s| !s.is_empty()) {
        let bytes = std::fs::read(repo.path().join(path)).unwrap_or_default();
        out.insert(
            path.to_owned(),
            String::from_utf8_lossy(&bytes).into_owned(),
        );
    }
    out
}

fn select_subject(rt: &mut Runtime<State>, subject: &str) {
    let idx = lane_board::ordered_commits(&rt.state)
        .iter()
        .position(|c| c.subject == subject)
        .expect("commit card present");
    rt.state.lane_board.selected_card = idx;
}

fn short_id_of(rt: &Runtime<State>, subject: &str) -> String {
    rt.state
        .reorder
        .commits
        .iter()
        .find(|c| c.subject == subject)
        .expect("commit")
        .short_id
        .clone()
}

fn three_commit_fixture(name: &str) -> (GitFixture, GitRepo) {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init(name).expect("init");
    repo.write_text("a.txt", "a1\n").expect("write a");
    repo.commit_all("first").expect("first");
    repo.write_text("a.txt", "a2\n").expect("write a2");
    repo.commit_all("second").expect("second");
    repo.write_text("b.txt", "b1\n").expect("write b");
    repo.commit_all("third").expect("third");
    (fixture, repo)
}

proptest! {
    #[test]
    fn numstat_totals_match_generated_diff_lines(
        lines in prop::collection::vec(
            (0u64..500, 0u64..500, "[a-z0-9_./-]{1,30}"),
            0..12
        )
    ) {
        let raw = lines
            .iter()
            .map(|(ins, del, path)| format!("{ins}\t{del}\t{path}\n"))
            .collect::<String>();
        let stat = reorder::parse_numstat(&raw);
        prop_assert_eq!(stat.insertions, lines.iter().map(|l| l.0).sum::<u64>());
        prop_assert_eq!(stat.deletions, lines.iter().map(|l| l.1).sum::<u64>());
        let unique: std::collections::BTreeSet<&str> =
            lines.iter().map(|l| l.2.as_str()).collect();
        prop_assert_eq!(stat.files.len(), unique.len());
    }

    #[test]
    fn card_action_published_guard_matches_target_commit(
        published in any::<bool>(),
        action_kind in 0usize..4,
    ) {
        use hallmark_git::rebase_ops::CommitInfo;
        let commits = vec![
            CommitInfo {
                oid: "2222222".to_owned(),
                short_id: "222".to_owned(),
                subject: "newer".to_owned(),
                parents: vec!["1111111".to_owned()],
                refs: Vec::new(),
                published,
            },
            CommitInfo {
                oid: "1111111".to_owned(),
                short_id: "111".to_owned(),
                subject: "older".to_owned(),
                parents: Vec::new(),
                refs: Vec::new(),
                published: false,
            },
        ];
        let action = match action_kind {
            0 => reorder::CommitCardAction::EditMessage {
                short_id: "222".to_owned(),
                message: "reworded".to_owned(),
            },
            1 => reorder::CommitCardAction::UncommitFile {
                short_id: "222".to_owned(),
                path: "a.txt".to_owned(),
            },
            2 => reorder::CommitCardAction::UndoCommit {
                short_id: "222".to_owned(),
            },
            _ => reorder::CommitCardAction::Split {
                short_id: "222".to_owned(),
            },
        };
        let (preview, _) = reorder::plan_card_action(&commits, &action).expect("plan");
        prop_assert_eq!(preview.requires_confirmation, published);
        prop_assert_eq!(preview.published.is_empty(), !published);
        prop_assert!(!preview.todo.is_empty());
    }
}

#[test]
fn edit_message_preserves_tree_and_one_click_undo_restores_head() {
    let (_fixture, repo) = three_commit_fixture("card-edit-message");
    let before_head = repo.head().expect("head");
    let before_tree = commit_tree(&repo);
    let before_content = content(&repo);
    let mut rt = runtime(&repo);
    rt.state.lane_board.commit_order = lane_board::CommitOrder::NewestFirst;

    // Expanded commit shows actual +/- stats and changed files from the off-thread numstat.
    exec(&mut rt, "lane.toggle_files");
    assert!(rt.find("commit-stats-0-0").is_some(), "stats visible");
    assert!(
        rt.find("commit-action-0-0-edit").is_some(),
        "edit action visible"
    );
    assert!(
        rt.state
            .reorder
            .commit_stats
            .get(&short_id_of(&rt, "third"))
            .is_some_and(|s| s.files == vec!["b.txt"] && s.insertions == 1)
    );

    select_subject(&mut rt, "third");
    exec(&mut rt, "commit.edit_message");
    assert!(rt.state.commit_editor.open);
    assert_eq!(
        rt.state.commit_editor.mode,
        commit::CommitEditorMode::EditMessage
    );
    rt.state.commit_editor.message = rune::TextEdit::new("feat: reworded third");
    exec(&mut rt, "commit.submit");
    let preview = rt
        .state
        .reorder
        .rewrite_preview
        .as_ref()
        .expect("reword preview");
    assert!(preview.description.contains("Edit message of"));
    assert!(preview.todo.iter().any(|line| line.starts_with("reword ")));

    exec(&mut rt, "reorder.apply");
    assert_eq!(subjects(&repo)[0], "feat: reworded third");
    assert_eq!(commit_tree(&repo), before_tree);
    assert_eq!(content(&repo), before_content);
    assert!(
        rt.state
            .lane_board
            .last_rewrite_undo
            .as_deref()
            .is_some_and(|label| label.contains("Undo:"))
    );
    assert!(
        rt.state
            .timeline
            .entries
            .first()
            .is_some_and(|entry| entry.description.contains("Undo:")),
        "plain-language undo.rs entry shown after rewrite"
    );

    exec(&mut rt, "commit.undo_rewrite");
    assert_eq!(repo.head().expect("restored head"), before_head);
    assert_eq!(subjects(&repo)[0], "third");
    assert_eq!(content(&repo), before_content);
}

#[test]
fn squash_with_previous_and_card_move_preserve_content_and_undo() {
    let (_fixture, repo) = three_commit_fixture("card-squash-move");
    let before_head = repo.head().expect("head");
    let before_tree = commit_tree(&repo);
    let before_content = content(&repo);
    let mut rt = runtime(&repo);

    select_subject(&mut rt, "third");
    exec(&mut rt, "commit.squash_previous");
    assert!(
        rt.state
            .reorder
            .rewrite_preview
            .as_ref()
            .is_some_and(|p| p.description.contains("Squash"))
    );
    exec(&mut rt, "reorder.apply");
    assert_eq!(subjects(&repo).len(), 2);
    assert_eq!(commit_tree(&repo), before_tree);
    assert_eq!(content(&repo), before_content);
    exec(&mut rt, "commit.undo_rewrite");
    assert_eq!(repo.head().expect("restored head"), before_head);

    select_subject(&mut rt, "third");
    exec(&mut rt, "commit.card_up");
    assert!(
        rt.state
            .reorder
            .rewrite_preview
            .as_ref()
            .is_some_and(|p| p.description.contains("Move"))
    );
    exec(&mut rt, "reorder.apply");
    assert_eq!(subjects(&repo)[0], "second");
    assert_eq!(commit_tree(&repo), before_tree);
    assert_eq!(content(&repo), before_content);
    exec(&mut rt, "commit.undo_rewrite");
    assert_eq!(repo.head().expect("restored head"), before_head);
    assert_eq!(content(&repo), before_content);
}

fn detach_repo(fixture: &GitFixture, name: &str) -> GitRepo {
    let repo = fixture.init(name).expect("init");
    repo.write_text("a.txt", "a1\n").expect("write");
    repo.commit_all("first").expect("commit");
    repo.write_text("a.txt", "a2\n").expect("write");
    repo.write_text("b.txt", "b1\n").expect("write");
    repo.commit_all("second").expect("commit");
    repo
}

#[test]
fn uncommit_file_undo_commit_and_split_preserve_content() {
    // Uncommit `b.txt`: HEAD loses b.txt, working tree keeps its content uncommitted.
    let fixture = GitFixture::new().expect("fixture");
    let repo = detach_repo(&fixture, "card-uncommit-file");
    let before_content = content(&repo);
    let mut rt = runtime(&repo);
    select_subject(&mut rt, "second");
    rt.state.lane_board.selected_commit_file = rt
        .state
        .reorder
        .commit_stats
        .get(&short_id_of(&rt, "second"))
        .expect("stats")
        .files
        .iter()
        .position(|p| p == "b.txt")
        .expect("b.txt in stats");
    exec(&mut rt, "commit.uncommit_file");
    let preview = rt
        .state
        .reorder
        .rewrite_preview
        .clone()
        .expect("uncommit preview");
    assert!(preview.description.contains("Uncommit b.txt"));
    exec(&mut rt, "reorder.apply");
    assert_eq!(content(&repo), before_content);
    assert_eq!(
        repo.git(["show", "HEAD:a.txt"])
            .expect("show committed a.txt")
            .stdout
            .trim(),
        "a2",
        "other file changes stay committed"
    );
    assert!(
        !repo
            .git(["status", "--porcelain", "--", "b.txt"])
            .expect("status")
            .stdout
            .trim()
            .is_empty(),
        "uncommitted b.txt remains in working tree"
    );
    assert_eq!(subjects(&repo).len(), 2);

    // Undo commit drops the commit while leaving all of its file bytes uncommitted.
    let undo_fixture = GitFixture::new().expect("undo fixture");
    let undo_repo = detach_repo(&undo_fixture, "card-undo-commit");
    let undo_before = content(&undo_repo);
    let mut rt = runtime(&undo_repo);
    select_subject(&mut rt, "second");
    exec(&mut rt, "commit.undo_commit");
    assert!(
        rt.state
            .reorder
            .rewrite_preview
            .as_ref()
            .is_some_and(|p| p.description.contains("Undo commit"))
    );
    exec(&mut rt, "reorder.apply");
    assert_eq!(
        content(&undo_repo),
        undo_before,
        "undo commit status={} error={:?} git_status={:?}",
        rt.state.status,
        rt.state.reorder.last_error,
        undo_repo
            .git(["status", "--porcelain"])
            .expect("status")
            .stdout
    );
    assert_eq!(subjects(&undo_repo).len(), 1);

    // Split leaves an empty commit and uncommitted changes for dragging.
    let split_fixture = GitFixture::new().expect("split fixture");
    let split_repo = detach_repo(&split_fixture, "card-split");
    let split_before = content(&split_repo);
    let mut rt = runtime(&split_repo);
    select_subject(&mut rt, "second");
    exec(&mut rt, "commit.split");
    assert!(
        rt.state
            .reorder
            .rewrite_preview
            .as_ref()
            .is_some_and(|p| p.description.contains("Split"))
    );
    exec(&mut rt, "reorder.apply");
    assert_eq!(
        content(&split_repo),
        split_before,
        "split status={} error={:?}",
        rt.state.status,
        rt.state.reorder.last_error
    );
    assert_eq!(subjects(&split_repo)[0], "second");
    assert!(rt.state.lane_board.last_rewrite_undo.is_some());
}

#[test]
fn published_commit_requires_explicit_confirmation() {
    let fixture = GitFixture::new().expect("fixture");
    let remote = fixture.bare_remote("published-card.git").expect("remote");
    let repo = fixture
        .clone_remote(&remote, "published-card")
        .expect("clone");
    repo.write_text("a.txt", "one\n").expect("write");
    repo.commit_all("first").expect("commit");
    repo.push("origin", "main").expect("push");
    repo.fetch("origin").expect("fetch");
    repo.set_upstream("main", "origin").expect("upstream");
    repo.write_text("b.txt", "two\n").expect("write");
    repo.commit_all("second").expect("commit");
    let before_head = repo.head().expect("head");
    let mut rt = runtime(&repo);

    select_subject(&mut rt, "first");
    exec(&mut rt, "commit.edit_message");
    rt.state.commit_editor.message = rune::TextEdit::new("base: reworded");
    exec(&mut rt, "commit.submit");
    assert!(
        rt.state
            .reorder
            .rewrite_preview
            .as_ref()
            .is_some_and(|p| p.requires_confirmation)
    );
    exec(&mut rt, "reorder.apply");
    assert_eq!(repo.head().expect("head"), before_head, "guard refuses");

    exec(&mut rt, "reorder.confirm_published");
    exec(&mut rt, "reorder.apply");
    assert_eq!(subjects(&repo)[1], "base: reworded");
    exec(&mut rt, "commit.undo_rewrite");
    assert_eq!(repo.head().expect("restored"), before_head);
}

#[test]
fn rebase_conflicts_open_guided_resolver() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("card-conflicts").expect("init");
    repo.write_text("shared.txt", "a\nb\n").expect("write");
    repo.commit_all("base").expect("commit");
    repo.write_text("shared.txt", "A\nb\n").expect("write");
    repo.commit_all("first edit").expect("commit");
    repo.write_text("shared.txt", "AA\nb\n").expect("write");
    repo.commit_all("second edit").expect("commit");
    let mut rt = history_runtime(&repo);

    select_subject(&mut rt, "second edit");
    exec(&mut rt, "commit.card_up");
    key(&mut rt, Key::Enter, shift_alt());
    assert!(
        !rt.state.reorder.conflicts.is_empty(),
        "conflicts surfaced: {}",
        rt.state.status
    );
    assert!(
        rt.find("reorder-conflicts-title").is_some(),
        "resolver keys in tree: {:?}",
        rt.elements()
            .iter()
            .filter_map(|e| e.key.as_deref())
            .filter(|k| k.starts_with("reorder-"))
            .collect::<Vec<_>>()
    );
    assert!(rt.find("reorder-conflict-theirs-0").is_some());
    // Resolver can continue through each conflict without losing work.
    for _ in 0..4 {
        if rt.state.reorder.conflicts.is_empty() {
            break;
        }
        rt.click("reorder-conflict-theirs-0");
        settle(&mut rt);
    }
    assert!(
        rt.state.reorder.conflicts.is_empty(),
        "resolver did not finish: {} (error {:?})",
        rt.state.status,
        rt.state.reorder.last_error
    );
}

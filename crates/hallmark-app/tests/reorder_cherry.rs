//! Headless E2E tests for drag-and-drop reorder/squash (#59) and cherry-pick (#60).
//!
//! These drive Rune's `Runtime` pointer and key APIs (plus `--script` drag gestures) against
//! real `GitFixture` repositories and assert on-disk Git state after applying previews.

#![forbid(unsafe_code)]

use hallmark_app::State;
use hallmark_app::shell::{self, ViewId};
use hallmark_test::git::GitFixture;
use hallmark_test::headless::{HeadlessApp, InputScript};
use rune::{Key, KeyEvent, Mods, Runtime};
use serde_json::json;

const DT: f64 = 1.0 / 60.0;

fn runtime(repo: &hallmark_test::git::GitRepo, view: ViewId) -> Runtime<State> {
    let mut state = State::open_repo(repo.path()).expect("open repo");
    state.headless = true;
    state.view = view;
    state.history.sync_filters();
    shell::headless_runtime(state)
}

fn settle(rt: &mut Runtime<State>) {
    for _ in 0..4 {
        rt.frame(DT);
    }
}

fn key(rt: &mut Runtime<State>, k: Key, mods: Mods) {
    rt.key(KeyEvent { key: k, mods });
    settle(rt);
}

fn chord_key(c: char) -> Key {
    Key::Text(c.to_string())
}

fn tap(rt: &mut Runtime<State>, element_key: &str) {
    let (x, y) = rt
        .find(element_key)
        .unwrap_or_else(|| panic!("missing element {element_key}"));
    assert!(
        (0.0..900.0).contains(&x) && (0.0..640.0).contains(&y),
        "element {element_key} at ({x}, {y}) is outside the viewport"
    );
    rt.pointer_move(x, y);
    rt.frame(DT);
    rt.pointer_down(x, y);
    rt.frame(DT);
    rt.pointer_up(x, y);
    settle(rt);
}

fn shift_alt() -> Mods {
    Mods {
        alt: true,
        shift: true,
        ..Mods::NONE
    }
}

fn subjects(repo: &hallmark_test::git::GitRepo) -> Vec<String> {
    repo.git(["log", "--format=%s"])
        .expect("log")
        .stdout
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn tree(repo: &hallmark_test::git::GitRepo) -> String {
    repo.git(["ls-tree", "-r", "HEAD"]).expect("ls-tree").stdout
}

fn three_commit_fixture(name: &str) -> (GitFixture, hallmark_test::git::GitRepo) {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init(name).expect("init");
    repo.write_text("a.txt", "a1\n").expect("write");
    repo.commit_all("first").expect("commit");
    repo.write_text("a.txt", "a2\n").expect("write");
    repo.commit_all("second").expect("commit");
    repo.write_text("b.txt", "b1\n").expect("write");
    repo.commit_all("third").expect("commit");
    (fixture, repo)
}

#[test]
fn drag_commit_row_previews_reorder_and_keyboard_apply_is_undoable() {
    let (_fixture, repo) = three_commit_fixture("drag-reorder");
    let before_tree = tree(&repo);
    let before_head = repo.head().expect("head");
    let mut rt = runtime(&repo, ViewId::History);

    assert_eq!(rt.state.reorder.commits.len(), 3);
    let (x0, y0) = rt.find("history-row-0").expect("row 0");
    let (x1, y1) = rt.find("history-row-1").expect("row 1");
    rt.pointer_down(x0, y0);
    rt.pointer_move(x0 + 12.0, y0);
    rt.frame(DT);
    rt.pointer_move(x1, y1);
    rt.frame(DT);
    rt.pointer_up(x1, y1);
    settle(&mut rt);

    let preview = rt
        .state
        .reorder
        .rewrite_preview
        .as_ref()
        .expect("drag produced a reorder preview");
    assert!(preview.description.contains("Move"));
    assert!(rt.find("reorder-overlay").is_some());
    assert!(rt.find("reorder-preview-todo").is_some());
    assert!(!preview.requires_confirmation);

    // Nothing was written before confirmation.
    assert_eq!(repo.head().expect("head"), before_head);

    key(&mut rt, Key::Enter, shift_alt());
    assert!(rt.state.reorder.rewrite_preview.is_none());
    assert_eq!(subjects(&repo)[0], "second");
    assert_eq!(tree(&repo), before_tree);

    key(&mut rt, chord_key('z'), shift_alt());
    assert_eq!(repo.head().expect("head"), before_head);
    assert_eq!(subjects(&repo)[0], "third");
}

#[test]
fn headless_script_drag_renders_preview_overlay_in_element_tree() {
    let (_fixture, repo) = three_commit_fixture("script-drag");
    let root = std::env::temp_dir().join(format!("hallmark-script-drag-{}", std::process::id()));
    let mut script = InputScript::new();
    script.step(json!({
        "t": 0.15,
        "type": "drag",
        "key": "history-row-0",
        "to": "history-row-1",
        "dur": 0.3
    }));
    let run = HeadlessApp::discover()
        .expect("binary")
        .env("HALLMARK_REPO", repo.path())
        .env("HALLMARK_VIEW", "history")
        .run_script(&script, &root)
        .expect("script capture");
    let parsed = run.tree().expect("tree");
    parsed.assert_no_warnings().expect("no warnings");
    parsed
        .assert_key("reorder-overlay")
        .expect("preview overlay");
    parsed
        .assert_key("reorder-preview-title")
        .expect("preview description");
    parsed.assert_any_text("Move").expect("reorder text");
}

#[test]
fn keyboard_only_reorder_and_squash_preview_apply_and_undo() {
    let (_fixture, repo) = three_commit_fixture("keyboard-rewrite");
    let before_tree = tree(&repo);
    let before_head = repo.head().expect("head");
    let mut rt = runtime(&repo, ViewId::History);

    // Selected row 0 is "third"; move it down (to position 1).
    key(&mut rt, Key::Down, shift_alt());
    assert!(rt.state.reorder.rewrite_preview.is_some());
    assert!(
        rt.state
            .reorder
            .rewrite_preview
            .as_ref()
            .unwrap()
            .description
            .contains("Move")
    );
    key(&mut rt, Key::Enter, shift_alt());
    assert_eq!(subjects(&repo)[0], "second");
    assert_eq!(tree(&repo), before_tree);

    // Undo restores the pre-rewrite HEAD.
    key(&mut rt, chord_key('z'), shift_alt());
    assert_eq!(repo.head().expect("head"), before_head);

    // Squash "third" into its neighbour "second".
    key(&mut rt, chord_key('s'), shift_alt());
    assert!(rt.state.reorder.rewrite_preview.is_some());
    assert!(
        rt.state
            .reorder
            .rewrite_preview
            .as_ref()
            .unwrap()
            .description
            .contains("Squash")
    );
    key(&mut rt, Key::Enter, shift_alt());
    assert_eq!(subjects(&repo).len(), 2);
    assert_eq!(tree(&repo), before_tree);
    key(&mut rt, chord_key('z'), shift_alt());
    assert_eq!(repo.head().expect("head"), before_head);
    assert_eq!(subjects(&repo).len(), 3);
}

#[test]
fn published_history_requires_confirmation_in_preview() {
    let fixture = GitFixture::new().expect("fixture");
    let remote = fixture.bare_remote("origin.git").expect("bare remote");
    let repo = fixture.init("published-ui").expect("init");
    repo.add_remote("origin", &remote).expect("remote");
    repo.write_text("a.txt", "one\n").expect("write");
    repo.commit_all("first").expect("commit");
    repo.write_text("b.txt", "two\n").expect("write");
    repo.commit_all("second").expect("commit");
    repo.push("origin", "main").expect("push");
    let before_head = repo.head().expect("head");
    let mut rt = runtime(&repo, ViewId::History);

    key(&mut rt, Key::Down, shift_alt());
    let preview = rt.state.reorder.rewrite_preview.as_ref().expect("preview");
    assert!(preview.requires_confirmation);
    assert!(rt.find("reorder-preview-explanation").is_some());

    // Apply without confirmation is refused by the backend.
    key(&mut rt, Key::Enter, shift_alt());
    assert_eq!(repo.head().expect("head"), before_head);
    assert!(rt.state.reorder.last_error.is_some());

    // Explicit confirmation unlocks the rewrite.
    key(&mut rt, chord_key('c'), shift_alt());
    assert!(rt.state.reorder.published_confirmed);
    key(&mut rt, Key::Enter, shift_alt());
    assert!(
        rt.state.reorder.last_error.is_none(),
        "confirmed rewrite failed: {}",
        rt.state.status
    );
    assert_eq!(subjects(&repo)[0], "first");
    assert!(rt.state.reorder.last_error.is_none());
}

#[test]
fn keyboard_multi_commit_cherry_pick_applies_in_selected_order() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("ui-cherry").expect("init");
    repo.write_text("base.txt", "base\n").expect("write");
    repo.commit_all("base").expect("commit");
    repo.create_branch("target").expect("branch");
    repo.checkout("target").expect("checkout");
    repo.write_text("target.txt", "target\n").expect("write");
    repo.commit_all("target setup").expect("commit");
    repo.checkout("main").expect("main");
    repo.write_text("one.txt", "1\n").expect("write");
    repo.commit_all("pick one").expect("commit");
    repo.write_text("two.txt", "2\n").expect("write");
    repo.commit_all("pick two").expect("commit");
    let main_before = repo.head().expect("head");

    let mut rt = runtime(&repo, ViewId::History);
    assert_eq!(rt.state.reorder.branches, vec!["main", "target"]);
    assert!(rt.find("cherry-targets").is_some());
    assert!(rt.find("cherry-target-1").is_some());

    // Select "pick two" (row 0) then "pick one" (row 1) in that order.
    key(&mut rt, chord_key('t'), shift_alt());
    key(&mut rt, Key::Down, Mods::ALT);
    key(&mut rt, chord_key('t'), shift_alt());
    assert_eq!(rt.state.reorder.selected_commits.len(), 2);

    // Cycle branch target from main to target, then preview and apply.
    key(&mut rt, chord_key('b'), shift_alt());
    assert_eq!(rt.state.reorder.current_target(), Some("target"));
    key(&mut rt, chord_key('p'), shift_alt());
    let preview = rt
        .state
        .reorder
        .cherry_preview
        .as_ref()
        .expect("cherry preview");
    assert_eq!(preview.subjects, vec!["pick two", "pick one"]);
    assert!(rt.find("cherry-preview-order").is_some());

    key(&mut rt, Key::Enter, shift_alt());
    assert_eq!(repo.branch().expect("branch"), "target");
    assert_eq!(subjects(&repo)[0], "pick one");
    assert_eq!(subjects(&repo)[1], "pick two");

    // Undo restores the original branch and HEAD.
    key(&mut rt, chord_key('z'), shift_alt());
    assert_eq!(repo.branch().expect("branch"), "main");
    assert_eq!(repo.head().expect("head"), main_before);
}

#[test]
fn conflict_resolution_buttons_continue_the_rewrite() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("ui-conflict").expect("init");
    repo.write_text("shared.txt", "a\nb\n").expect("write");
    repo.commit_all("base").expect("commit");
    repo.write_text("shared.txt", "A\nb\n").expect("write");
    repo.commit_all("first edit").expect("commit");
    repo.write_text("shared.txt", "AA\nb\n").expect("write");
    repo.commit_all("second edit").expect("commit");
    let mut rt = runtime(&repo, ViewId::History);

    key(&mut rt, Key::Down, shift_alt());
    key(&mut rt, Key::Enter, shift_alt());

    assert_eq!(rt.state.reorder.conflicts.len(), 1);
    assert!(rt.find("reorder-conflicts-title").is_some());
    assert!(rt.find("reorder-conflict-theirs-0").is_some());
    assert!(rt.state.reorder.rewrite_preview.is_none());

    // Choosing "theirs" resolves the conflict and continues the rebase.
    tap(&mut rt, "reorder-conflict-theirs-0");
    assert!(
        rt.state.reorder.conflicts.is_empty(),
        "resolution failed: {} (error {:?})",
        rt.state.status,
        rt.state.reorder.last_error
    );
    assert!(rt.state.reorder.in_progress.is_none());
}

#[test]
fn dragging_commit_onto_branch_target_previews_cherry_pick() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("drag-cherry").expect("init");
    repo.write_text("base.txt", "base\n").expect("write");
    repo.commit_all("base").expect("commit");
    repo.create_branch("target").expect("branch");
    repo.checkout("target").expect("checkout");
    repo.write_text("target.txt", "target\n").expect("write");
    repo.commit_all("target setup").expect("commit");
    repo.checkout("main").expect("main");
    repo.write_text("feature.txt", "feature\n").expect("write");
    repo.commit_all("feature work").expect("commit");

    let mut rt = runtime(&repo, ViewId::History);
    let (x0, y0) = rt.find("history-row-0").expect("commit row");
    let (x1, y1) = rt.find("cherry-target-1").expect("target branch chip");
    rt.pointer_down(x0, y0);
    rt.pointer_move(x0 + 12.0, y0);
    rt.frame(DT);
    rt.pointer_move(x1, y1);
    rt.frame(DT);
    rt.pointer_up(x1, y1);
    settle(&mut rt);

    let preview = rt
        .state
        .reorder
        .cherry_preview
        .as_ref()
        .expect("cherry-pick preview from drag");
    assert_eq!(preview.onto, "target");
    assert_eq!(preview.subjects, vec!["feature work"]);
    assert!(rt.find("cherry-preview-title").is_some());

    key(&mut rt, Key::Enter, shift_alt());
    assert_eq!(repo.branch().expect("branch"), "target");
    assert_eq!(
        std::fs::read_to_string(repo.path().join("feature.txt")).expect("cherry-picked file"),
        "feature\n"
    );
}

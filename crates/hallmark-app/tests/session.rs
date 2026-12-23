//! E2E session lifecycle assertions against real Git and jj fixtures (#115).
//!
//! Sessions are plain serde-safe state, so the headless runtime assertions verify that seeding
//! the registry with sessions from real repositories (branches, PR checkout worktrees, jj changes
//! and dirty agent worktrees) does not disturb rendering, while disk assertions prove that
//! closing any session tab never discards work.

#![forbid(unsafe_code)]

use std::path::Path;

use hallmark_app::session::{Session, SessionAction, SessionKind, SessionRegistry};
use hallmark_app::{State, headless_runtime};
use hallmark_core::{
    Author, CapabilitySet, CheckRun, Comment, Diff, PullRequest, RepoId, ReviewState, VcsBackend,
    VcsCapabilities,
};
use hallmark_forge::github::PrDetail;
use hallmark_git::process::block_on;
use hallmark_git::{GitBackend, PrCheckoutManager, PrCheckoutSpec, PrHeadSource};
use hallmark_test::git::GitFixture;
use hallmark_test::jj::{JjFixture, is_available};

const NOW: i64 = 1_700_000_000;

fn pr_detail(number: u64, source_branch: &str, head: &str) -> PrDetail {
    let author = Author {
        name: "Hallmark Test".to_owned(),
        email: "test@hallmark.invalid".to_owned(),
    };
    PrDetail {
        pr: PullRequest {
            id: format!("PR_{number}"),
            number,
            title: format!("Review {source_branch}"),
            body: String::new(),
            state: ReviewState::Open,
            author: author.clone(),
            source_branch: source_branch.to_owned(),
            target_branch: "main".to_owned(),
            source_repo: None,
            base_commit: hallmark_core::CommitId::new("0000"),
            head_commit: hallmark_core::CommitId::new(head),
            url: format!("https://example.invalid/pull/{number}"),
            draft: false,
            mergeable: Some(true),
            reviewers: Vec::new(),
            comments: vec![Comment {
                id: "c1".to_owned(),
                author,
                body: "please check".to_owned(),
                created_at: NOW,
                thread_id: None,
                path: Some("src/lib.rs".to_owned()),
                line: Some(1),
                side: None,
                suggestion: None,
                resolved: None,
            }],
            checks: vec![CheckRun {
                id: "ci".to_owned(),
                name: "ci".to_owned(),
                status: hallmark_core::CheckStatus::Success,
                conclusion: None,
                url: None,
                started_at: None,
                completed_at: None,
            }],
            updated_at: Some(NOW),
            diff: Diff::default(),
        },
        labels: Vec::new(),
        changed_files: Vec::new(),
        commits: Vec::new(),
        timeline: Vec::new(),
        anchors: Vec::new(),
    }
}

fn assert_no_lost_work(outcome: &hallmark_app::session::CloseOutcome) {
    assert!(
        outcome
            .preserved_worktrees
            .iter()
            .all(|w| Path::new(&w.path).is_dir()),
        "every isolated worktree named in a close outcome must still exist on disk"
    );
    assert_eq!(
        outcome.needs_confirmation(),
        !outcome.needs_confirmation.is_empty(),
        "confirmation must be requested exactly when a closed session has dirty isolated work"
    );
}

#[test]
fn git_sessions_from_branches_pr_checkout_and_worktrees_never_discard_work() {
    let fixture = GitFixture::new().expect("git fixture");
    let bare = fixture.bare_remote("origin.git").expect("bare remote");
    let repo = fixture.init("repo").expect("init repo");
    repo.write_text("src/lib.rs", "pub fn base() {}\n")
        .expect("write base");
    repo.commit_all("base").expect("commit base");
    repo.git(["remote", "add", "origin", bare.to_str().expect("utf8")])
        .expect("add origin");
    repo.git(["push", "-q", "-u", "origin", "main"])
        .expect("push main");

    // A second branch pushed to origin becomes the PR head.
    repo.create_branch("feature-pr").expect("create branch");
    repo.checkout("feature-pr").expect("checkout branch");
    repo.write_text("src/lib.rs", "pub fn feature() {}\n")
        .expect("write feature");
    repo.commit_all("feature").expect("commit feature");
    repo.git(["push", "-q", "-u", "origin", "feature-pr"])
        .expect("push feature");
    repo.checkout("main").expect("back to main");

    // Real PR checkout via PrCheckoutManager, leaving main working tree untouched.
    let backend = GitBackend::new();
    let repo_id = block_on(backend.open(repo.path())).expect("open repo").id;
    let manager = PrCheckoutManager::new(backend.pool().clone());
    let pr_worktree = fixture.root().join("pr-worktree");
    let spec = PrCheckoutSpec::new(7, pr_worktree.as_path())
        .head(PrHeadSource::remote_branch("feature-pr"))
        .editable(false);
    let checkout = block_on(manager.checkout(repo.path(), &spec)).expect("PR checkout");
    let detail = pr_detail(7, "feature-pr", checkout.head.as_str());

    // Dirty isolated worktree for an agent task, and unassigned changes in the main tree.
    let agent_worktree = fixture.root().join("agent-worktree");
    repo.git([
        "worktree",
        "add",
        "-q",
        "-b",
        "agent/fix",
        agent_worktree.to_str().expect("utf8"),
    ])
    .expect("add agent worktree");
    std::fs::write(
        agent_worktree.join("agent-note.txt"),
        "unsaved agent work\n",
    )
    .expect("dirty agent worktree");
    std::fs::write(pr_worktree.join("pr-note.txt"), "unsaved PR review note\n")
        .expect("dirty PR worktree");
    std::fs::write(repo.path().join("unassigned.txt"), "unassigned changes\n")
        .expect("dirty main tree");

    let branches: Vec<hallmark_core::Branch> = block_on(backend.list_branches(&repo_id, true))
        .expect("branches")
        .iter()
        .map(hallmark_git::BranchInfo::to_domain)
        .collect();
    let worktrees = block_on(backend.worktrees(&repo_id)).expect("worktrees");

    let mut state = State::open_repo(repo.path()).expect("open app state");
    let mut registry = SessionRegistry::new();
    let unassigned = registry
        .add(Session::from_unassigned_changes(
            repo_id.clone(),
            "main",
            "feature/new",
            NOW,
        ))
        .expect("add unassigned");
    let branch = registry
        .add(Session::from_branch(
            repo_id.clone(),
            branches
                .iter()
                .find(|b| b.name == "feature-pr")
                .expect("feature branch"),
            NOW,
        ))
        .expect("add branch");
    let pr = registry
        .add(Session::from_pr_checkout(
            repo_id.clone(),
            &detail,
            &checkout,
            NOW,
        ))
        .expect("add PR session");
    let agent_wt = worktrees
        .iter()
        .find(|w| {
            w.head
                .as_ref()
                .is_some_and(|head| head.short_name() == "agent/fix")
        })
        .expect("agent worktree row");
    let agent = registry
        .add(Session::from_agent_task(
            repo_id.clone(),
            "fix flaky test",
            "claude",
            Some(agent_wt),
            NOW,
        ))
        .expect("add agent session");
    registry
        .set_lane_dirty(&pr, "pr/7", true)
        .expect("mark PR worktree dirty");
    registry
        .set_lane_dirty(&agent, "claude:fix flaky test", true)
        .expect("mark agent worktree dirty");
    state.sessions = registry;

    // Capability gating on a checked-out PR session is unlocked by explicit approval.
    let caps = CapabilitySet {
        vcs: VcsCapabilities::git(),
        forge: hallmark_core::ForgeCapabilities::github(),
    };
    assert!(
        state
            .sessions
            .supports(&pr, caps, SessionAction::Commit)
            .unwrap()
    );
    assert!(
        state
            .sessions
            .supports(&pr, caps, SessionAction::StageHunks)
            .unwrap()
    );
    assert_eq!(state.sessions.active_id(), Some(&agent));

    // Headless runtime builds normally with the populated session registry.
    let mut rt = headless_runtime(state);
    assert!(rt.find("hallmark-window").is_some(), "app window mounted");
    assert!(rt.find("view-status").is_some(), "status element mounted");

    // Close every tab; work on disk and isolated worktrees all survive.
    let mut closes = Vec::new();
    for id in [
        unassigned.clone(),
        branch.clone(),
        pr.clone(),
        agent.clone(),
    ] {
        let outcome = rt.state.sessions.close(&id).expect("close session");
        assert_eq!(outcome.session_id, id);
        assert_no_lost_work(&outcome);
        closes.push((id.clone(), outcome));
    }
    assert!(rt.state.sessions.is_empty(), "all tabs closed");
    let pr_close = &closes.iter().find(|(id, _)| id == &pr).unwrap().1;
    assert!(pr_close.needs_confirmation());
    assert_eq!(pr_close.preserved_worktrees.len(), 1);
    assert_eq!(pr_close.needs_confirmation[0].path, checkout.worktree.path);
    assert!(
        pr_worktree.join("pr-note.txt").is_file(),
        "PR worktree unsaved note was discarded"
    );

    let worktree_list = repo
        .git(["worktree", "list", "--porcelain"])
        .expect("worktree list")
        .stdout;
    assert!(
        worktree_list.contains(&checkout.branch),
        "PR checkout worktree lost"
    );
    assert!(worktree_list.contains("agent/fix"), "agent worktree lost");
    assert_eq!(
        repo.git(["rev-parse", "--verify", "refs/heads/feature-pr"])
            .expect("branch ref")
            .stdout_trimmed(),
        checkout.head.as_str()
    );
    assert!(
        repo.path().join("unassigned.txt").is_file(),
        "unassigned main-tree changes were discarded"
    );
}

#[test]
fn jj_fixture_sessions_gate_out_staging_and_keep_headless_runtime_healthy() {
    if !is_available() {
        eprintln!("SKIP [jj session E2E]: jj is not on PATH");
        return;
    }
    let Some(fixture) = JjFixture::new().expect("jj fixture") else {
        eprintln!("SKIP [jj session E2E]: jj is not on PATH");
        return;
    };
    fixture
        .write_text("src/main.rs", "fn main() {}\n")
        .expect("write");
    let backend = hallmark_jj::JjBackend::new().expect("jj backend");
    let repo_id = RepoId::new(fixture.repo().to_string_lossy());
    let working_copy =
        block_on(backend.describe(&repo_id, "jj: working copy")).expect("describe working copy");
    let bookmark =
        block_on(backend.create_bookmark(&repo_id, "jj-feature", None)).expect("create bookmark");

    let mut state = State::open_repo(fixture.repo()).expect("open jj app state");
    let mut registry = SessionRegistry::new();
    let change = registry
        .add(Session::from_jj_change(repo_id.clone(), &working_copy, NOW))
        .expect("add jj change session");
    let bookmark_session = registry
        .add(Session::from_jj_bookmark(
            repo_id.clone(),
            &bookmark,
            Some("jj: working copy"),
            NOW,
        ))
        .expect("add jj bookmark session");
    let stack = registry
        .add(Session::from_jj_change_stack(
            repo_id.clone(),
            std::slice::from_ref(&working_copy),
            "jj stack",
            NOW,
        ))
        .expect("add jj stack session");
    assert_eq!(registry.len(), 3);
    assert_eq!(registry.find(&change).unwrap().kind, SessionKind::JjChange);
    assert_eq!(
        registry.find(&bookmark_session).unwrap().lanes[0]
            .ref_name
            .as_ref()
            .map(hallmark_core::RefName::as_str),
        Some("refs/bookmarks/jj-feature")
    );
    assert_eq!(registry.find(&stack).unwrap().lanes.len(), 1);

    let jj_caps = CapabilitySet::vcs(VcsCapabilities::jj());
    let git_caps = CapabilitySet::vcs(VcsCapabilities::git());
    for id in [&change, &bookmark_session, &stack] {
        for caps in [jj_caps, git_caps] {
            let gate = registry.capabilities(id, caps).unwrap();
            assert!(!gate.stage_files, "jj must never expose staging");
            assert!(!gate.stage_hunks, "jj must never expose partial staging");
            assert!(!gate.actions().contains(&SessionAction::StageHunks));
            assert!(gate.actions().contains(&SessionAction::ViewDiff));
        }
    }
    state.sessions = registry;
    let rt = headless_runtime(state);
    assert!(rt.find("hallmark-window").is_some(), "app window mounted");
}

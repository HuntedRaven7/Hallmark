//! M7 Workspace UI — agent task session tab (#131).
//!
//! Drives headless Rune against a real Git fixture with structured agent provenance, inline
//! `LineAnchor` findings, intent groups, per-repo permissions, single-use approvals and two
//! isolated agent worktrees with checkpoints on the same task. Asserts PNG dimensions,
//! zero layout warnings, element-tree keys/text and dynamic behaviour; no host PNG baselines
//! are committed.

use std::path::Path;

use hallmark_agent::checkpoints::AgentWorktree;
use hallmark_agent::permissions::{PermissionConfig, RepoRules};
use hallmark_agent::schema::Permission;
use hallmark_core::RepoId;
use hallmark_review::annotations::{
    AgentReviewMetadata, ExecutedCommand, Finding, FindingLocation, FindingStore, IntentRecord,
    Provenance, SuggestedPatch,
};
use hallmark_review::risk::Severity;
use hallmark_review::verify::{VerificationStatus, VerifyConfig, VerifyCommand};
use hallmark_test::git::{GitFixture, GitRepo};
use serde_json::json;

use crate::common::{app, assert_snapshot, capture, capture_script, tree_text};

fn write_json(path: &Path, value: &serde_json::Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create .hallmark");
    }
    std::fs::write(path, serde_json::to_string_pretty(value).expect("serialize"))
        .expect("write fixture");
}

fn setup(repo: &GitRepo) -> String {
    repo.write_text("src/lib.rs", "pub fn parse() {}\n")
        .expect("write base");
    repo.commit_all("base").expect("commit base");
    // The agent's uncommitted edit is the active diff the findings attach to.
    repo.write_text(
        "src/lib.rs",
        "pub fn parse(input: &str) -> bool { !input.is_empty() }\n",
    )
    .expect("edit source");

    let repo_key = hallmark_git::paths::repo_key(repo.path());

    // Real VerifyRunner configuration (git CLI is available on Linux, macOS and Windows).
    write_json(
        &repo.path().join(".hallmark/verify.json"),
        &serde_json::to_value(VerifyConfig {
            commands: vec![VerifyCommand::new(
                "tests",
                "git",
                ["--version"],
            )],
            stop_on_failure: true,
        })
        .expect("verify config json"),
    );

    let metadata = AgentReviewMetadata {
        findings: FindingStore {
            findings: vec![
                Finding::new(
                    "finding-131",
                    "claude",
                    Severity::High,
                    FindingLocation::new("src/lib.rs", hallmark_review::annotations::DiffSide::New, 1),
                    "check whitespace-only input",
                    "*",
                )
                .with_intent("intent-131")
                .with_suggestion(SuggestedPatch::new(
                    "src/lib.rs",
                    "pub fn parse(input: &str) -> bool { !input.trim().is_empty() }\n",
                )),
            ],
        },
        provenance: vec![Provenance {
            agent: "claude".to_owned(),
            task_id: Some("task-131".to_owned()),
            prompt: Some("Harden input parsing".to_owned()),
            plan: vec!["inspect parser".to_owned(), "add empty guard".to_owned()],
            commands: vec![ExecutedCommand {
                program: "git".to_owned(),
                args: vec!["diff".to_owned()],
                exit_code: Some(0),
                summary: None,
            }],
            ..Provenance::default()
        }],
        intents: vec![
            IntentRecord::new("intent-131", "Harden input parsing", "claude", ["src/lib.rs"])
                .with_verification(hallmark_review::annotations::FindingVerification {
                    status: VerificationStatus::Failed,
                    exit_code: Some(1),
                    output: "agent claimed failed\n".to_owned(),
                    verification_id: "agent-claim".to_owned(),
                    stale: false,
                }),
        ],
    };
    write_json(
        &repo.path().join(".hallmark/agent-review.json"),
        &serde_json::to_value(&metadata).expect("metadata json"),
    );
    write_json(
        &repo.path().join(".hallmark/agent-approvals.json"),
        &json!([{
            "approval_id": "approval-131",
            "tool": "hallmark.comment",
            "repo": repo_key,
            "permission": "comment",
            "request_digest": "deadbeefcafebabe",
            "status": "pending"
        }]),
    );
    let mut rules = RepoRules::read_only();
    rules.grants.insert(Permission::Comment);
    let permissions = PermissionConfig {
        repos: [(RepoId(repo_key.clone()), rules)].into_iter().collect(),
    };
    write_json(
        &repo.path().join(".hallmark/permissions.json"),
        &serde_json::to_value(&permissions).expect("permissions json"),
    );
    // Commit fixture metadata so the sole unstaged diff is `src/lib.rs`.
    repo.git(["add", ".hallmark"]).expect("stage fixtures");
    repo.git(["commit", "-m", "agent task fixtures"])
        .expect("commit fixtures");

    // Two isolated worktrees for the same task, each with its own checkpoint ledger.
    let mut claude = AgentWorktree::create(repo.path(), "task-131", "claude", None)
        .expect("claude isolated worktree");
    claude.checkpoint("claude step 1").expect("claude checkpoint");
    let mut codex = AgentWorktree::create(repo.path(), "task-131", "codex", None)
        .expect("codex isolated worktree");
    codex.checkpoint("codex step 1").expect("codex checkpoint");

    repo_key
}

fn task_app(repo: &GitRepo, view: &str) -> hallmark_test::headless::HeadlessApp {
    app().env("HALLMARK_REPO", repo.path())
        .env("HALLMARK_VIEW", view)
        .arg("--hallmark-agent-task")
        .arg("task-131")
}

#[test]
fn m7_agent_task_tab_provenance_annotations_checkpoints_and_compare() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("agent-task-tab-e2e").expect("repo");
    setup(&repo);
    let main_head = repo.head().expect("main head");

    let builder = task_app(&repo, "agent_task");
    let initial = capture(&builder, "m7-agent-task", "tab");
    assert_snapshot(&initial, "m7-agent-task", "tab");
    let tree = initial.tree().expect("agent task tree");
    for key in [
        "agent-task-tab",
        "agent-task-header",
        "agent-task-title",
        "agent-task-worktree",
        "agent-task-permissions",
        "agent-task-permissions-text",
        "agent-task-permission-button",
        "agent-task-approval-button",
        "agent-task-no-push",
        "agent-task-compare-task-131",
        "agent-task-compare-task-131-left",
        "agent-task-compare-task-131-right",
        "agent-task-body",
        "diff-viewport",
        "agent-review-panel",
        "agent-provenance",
        "agent-groups",
        "agent-findings",
        "agent-checkpoints",
        "agent-approvals",
        "agent-approval-grant-0",
        "agent-rollback-0",
    ] {
        tree.assert_key(key).expect("agent task tab key");
    }
    assert!(
        tree.keys()
            .into_iter()
            .any(|key| key.ends_with("-agent_permissions")),
        "actionable tab permission badge missing"
    );
    assert!(
        tree.keys()
            .into_iter()
            .any(|key| key.ends_with("-agent_approvals")),
        "actionable tab approval badge missing"
    );
    let text = tree_text(&initial);
    for expected in [
        "Prompt: Harden input parsing",
        "Plan 1: inspect parser",
        "$ git diff (exit 0)",
        "Intent groups",
        "[C]",
        "[HIGH] claude",
        "Checkpoints & rollback",
        "Side-by-side compare",
        "claude",
        "codex",
        "Single-use approvals",
        "[A]1",
        "no auto push or merge",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in agent task tab");
    }
    assert!(
        !tree.elements.iter().any(|element| {
            element.role.as_deref() == Some("textbox")
                || element
                    .key
                    .as_deref()
                    .is_some_and(|key| key.contains("chat") || key.contains("prompt-input"))
        }),
        "agent task tab must not contain a chat or prompt console"
    );

    // Real VerifyRunner results (never an agent-supplied pass claim).
    let verified = capture_script(
        &builder,
        "m7-agent-task",
        "verify",
        "m7_agent_task_verify.json",
        60,
        5,
    );
    assert_snapshot(&verified, "m7-agent-task", "verify");
    let verified_text = tree_text(&verified);
    assert!(
        verified_text.contains("Verify: verify passed (exit 0)"),
        "real VerifyRunner result missing: {verified_text}"
    );
    assert!(
        verified_text.contains("git version"),
        "real verify command output missing"
    );

    // Single-use approval granted via actionable badge, leaving main repo untouched.
    let approved = capture_script(
        &builder,
        "m7-agent-task",
        "approve",
        "m7_agent_task_approve.json",
        60,
        5,
    );
    assert_snapshot(&approved, "m7-agent-task", "approve");
    let approved_text = tree_text(&approved);
    assert!(
        approved_text.contains("Granted single-use approval approval-131"),
        "single-use approval grant missing: {approved_text}"
    );
    assert!(
        approved_text.contains("0 pending"),
        "granted approval should clear pending count"
    );
    assert_eq!(repo.head().expect("main head after approval"), main_head);
    assert!(
        std::fs::read_to_string(repo.path().join("src/lib.rs"))
            .expect("main source")
            .contains("!input.is_empty()"),
        "agent tab must not modify the main working tree"
    );

    // One-click rollback runs only in the isolated agent worktree.
    let rolled = capture_script(
        &builder,
        "m7-agent-task",
        "rollback",
        "m7_agent_task_rollback.json",
        60,
        5,
    );
    assert_snapshot(&rolled, "m7-agent-task", "rollback");
    let rolled_text = tree_text(&rolled);
    assert!(
        rolled_text.contains("Rolled back"),
        "checkpoint rollback status missing: {rolled_text}"
    );
    assert_eq!(repo.head().expect("main head after rollback"), main_head);
}

#[test]
fn m7_agent_task_lane_and_tab_badges_are_actionable() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("agent-task-badges-e2e").expect("repo");
    setup(&repo);
    let builder = task_app(&repo, "lane-board");

    let lane = capture(&builder, "m7-agent-task", "lane-badges");
    assert_snapshot(&lane, "m7-agent-task", "lane-badges");
    let tree = lane.tree().expect("lane badge tree");
    for key in [
        "lane-agent-badges-0",
        "lane-agent-badge-0-0",
        "lane-agent-badge-0-1",
    ] {
        tree.assert_key(key).expect("lane agent badge key");
    }

    let jumped = capture_script(
        &builder,
        "m7-agent-task",
        "lane-badge-jump",
        "m7_agent_task_lane_badge.json",
        60,
        5,
    );
    assert_snapshot(&jumped, "m7-agent-task", "lane-badge-jump");
    let jumped_text = tree_text(&jumped);
    assert!(
        jumped_text.contains("Single-use approval approval-131"),
        "lane approval badge should jump to actionable approval: {jumped_text}"
    );
    assert!(
        jumped
            .tree()
            .expect("jumped tree")
            .assert_key("agent-task-tab")
            .is_ok(),
        "lane badge should open the agent task tab"
    );

    let tab_approval = capture_script(
        &builder,
        "m7-agent-task",
        "tab-badge-jump",
        "m7_agent_task_tab_badge.json",
        60,
        5,
    );
    assert_snapshot(&tab_approval, "m7-agent-task", "tab-badge-jump");
    assert!(
        tree_text(&tab_approval).contains("Single-use approval approval-131"),
        "tab approval badge should jump to actionable approval"
    );
}

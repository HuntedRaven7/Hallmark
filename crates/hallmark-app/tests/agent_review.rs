//! Headless Rune E2E tests for agent review integration (#67-#70) against real Git repos.
//!
//! Exercises structured findings as inline annotations, Hallmark's own VerifyRunner result,
//! two-step confirmation for applying suggestions, persistent dismissals, read-only provenance,
//! intent grouping and the approval surface.

#![forbid(unsafe_code)]

use std::path::Path;

use hallmark_review::annotations::{
    AgentReviewMetadata, Finding, FindingLocation, FindingStatus, FindingVerification,
    IntentRecord, Provenance, SuggestedPatch, TaskUsage,
};
use hallmark_review::verify::VerificationStatus;
use hallmark_test::git::GitFixture;
use hallmark_test::headless::{HeadlessApp, InputScript, assert_png_size};
use serde_json::json;

fn app() -> HeadlessApp {
    HeadlessApp::discover().expect("built hallmark-app binary")
}

fn agent_app(repo: &hallmark_test::git::GitRepo) -> HeadlessApp {
    app()
        .size(1280, 720)
        .env("HALLMARK_REPO", repo.path())
        .env("HALLMARK_VIEW", "agent")
}

fn write_json(path: &Path, value: &serde_json::Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create .hallmark");
    }
    std::fs::write(
        path,
        serde_json::to_string_pretty(value).expect("serialize"),
    )
    .expect("write fixture");
}

fn setup(repo: &hallmark_test::git::GitRepo, suggestion: bool) {
    let base: String = (0..12).map(|i| format!("line {i}\n")).collect();
    repo.write_text("src/lib.rs", &base).expect("write base");
    repo.commit_all("base").expect("commit base");
    repo.write_text("src/lib.rs", &base.replace("line 5\n", "line 5 edited\n"))
        .expect("edit");
    // A failing verify command available on Linux, macOS and Windows (git CLI only).
    write_json(
        &repo.path().join(".hallmark/verify.json"),
        &json!({
            "commands": [{ "name": "check", "program": "git", "args": ["not-a-git-command"] }],
            "stop_on_failure": true
        }),
    );

    // Write every .hallmark fixture file before probing the diff digest: untracked fixture
    // files participate in the active diff selection, so the set of files must be stable.
    write_json(
        &repo.path().join(".hallmark/agent-approvals.json"),
        &json!([{
            "approval_id": "approval-1",
            "tool": "hallmark.comment",
            "repo": "repo-1",
            "permission": "comment",
            "request_digest": "deadbeefcafebabe",
            "status": "pending"
        }]),
    );

    let mut finding = Finding::new(
        "f-1",
        "codex",
        hallmark_review::risk::Severity::High,
        FindingLocation::new("src/lib.rs", hallmark_review::annotations::DiffSide::New, 6),
        "avoid unsafe edit",
        "*",
    )
    .with_intent("intent-1")
    // A claim supplied by the agent; Hallmark must replace it with its own real result.
    .with_verification(FindingVerification {
        status: VerificationStatus::Passed,
        exit_code: Some(0),
        output: "agent claimed pass\n".to_owned(),
        verification_id: "agent-claim".to_owned(),
        stale: false,
    });
    if suggestion {
        finding = finding.with_suggestion(SuggestedPatch::new(
            "src/lib.rs",
            base.replace("line 5\n", "line 5 suggested\n"),
        ));
    }
    let metadata = AgentReviewMetadata {
        findings: hallmark_review::annotations::FindingStore {
            findings: vec![finding],
        },
        provenance: vec![Provenance {
            agent: "codex".to_owned(),
            task_id: Some("task-42".to_owned()),
            prompt: Some("review line 5".to_owned()),
            plan: vec!["inspect diff".to_owned(), "suggest fix".to_owned()],
            commands: vec![hallmark_review::annotations::ExecutedCommand {
                program: "git".to_owned(),
                args: vec!["diff".to_owned()],
                exit_code: Some(0),
                summary: None,
            }],
            usage: Some(TaskUsage {
                input_tokens: Some(120),
                output_tokens: Some(30),
                cost_usd: Some(0.0012),
            }),
            ..Provenance::default()
        }],
        intents: vec![
            IntentRecord::new("intent-1", "fix line 5", "codex", ["src/lib.rs"])
                .with_summary("isolated line edit")
                .with_verification(FindingVerification {
                    status: VerificationStatus::Failed,
                    exit_code: Some(1),
                    output: "intent verify failed\n".to_owned(),
                    verification_id: "verify-intent".to_owned(),
                    stale: false,
                }),
        ],
    };
    write_json(
        &repo.path().join(".hallmark/agent-review.json"),
        &serde_json::to_value(&metadata).expect("metadata json"),
    );
    // Track only the fixture metadata so the sole unstaged change is `src/lib.rs`,
    // where the structured finding is anchored.
    repo.git(["add", ".hallmark"]).expect("stage fixtures");
    repo.git(["commit", "-m", "agent review fixtures"])
        .expect("commit fixtures");
}

#[test]
fn findings_annotations_provenance_intents_and_real_verification() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("agent-review-e2e").expect("repo");
    setup(&repo, false);

    let root = std::env::temp_dir().join(format!("hallmark-agent-review-{}", std::process::id()));
    let run = agent_app(&repo)
        .capture(&root)
        .expect("agent review capture");
    assert_png_size(&run.png().expect("PNG").path, 2560, 1440).expect("scale 2");
    let tree = run.tree().expect("element tree");
    tree.assert_no_warnings().expect("no layout warnings");
    for key in [
        "agent-review-panel",
        "agent-review-controls",
        "agent-verification",
        "agent-verification-status",
        "agent-provenance",
        "agent-provenance-title",
        "agent-groups",
        "agent-groups-title",
        "agent-findings",
        "agent-finding-0",
        "agent-checkpoints",
        "agent-approvals",
        "agent-approval-0",
    ] {
        tree.assert_key(key).expect("panel key present");
    }
    tree.assert_any_text("[C]").expect("inline comment marker");
    tree.assert_any_text("review line 5")
        .expect("provenance prompt");
    tree.assert_any_text("150 tokens")
        .expect("optional token usage");
    tree.assert_text_contains("agent-groups-title", "Intent groups")
        .expect("grouped by intent");
    tree.assert_text_contains("agent-finding-0", "[HIGH] codex")
        .expect("severity and source agent");

    // Hallmark independently runs VerifyRunner and replaces the agent's pass claim.
    let mut verify = InputScript::new();
    verify.step(json!({"t": 0.1, "type": "key", "name": "t", "alt": true}));
    let verified = agent_app(&repo)
        .run_script(&verify, &root.join("verify"))
        .expect("verify capture");
    let verified_tree = verified.tree().expect("verified tree");
    verified_tree
        .assert_text_contains("agent-verification-status", "failed")
        .expect("real failed status");
    verified_tree
        .assert_text_contains("agent-finding-verify-0", "exit 1")
        .expect("real exit code next to finding");

    // Grouping toggles from intent to file.
    let mut grouping = InputScript::new();
    grouping.step(json!({"t": 0.1, "type": "key", "name": "g", "alt": true}));
    let grouped = agent_app(&repo)
        .run_script(&grouping, &root.join("grouped"))
        .expect("grouping capture");
    grouped
        .tree()
        .expect("grouping tree")
        .assert_text_contains("agent-groups-title", "File groups")
        .expect("switched grouping");

    // Selecting and dismissing a finding removes its annotation and persists per diff.
    let mut dismiss = InputScript::new();
    dismiss
        .tap(0.1, "agent-finding-0")
        .step(json!({"t": 0.2, "type": "key", "name": "e", "alt": true}));
    let dismissed = agent_app(&repo)
        .run_script(&dismiss, &root.join("dismiss"))
        .expect("dismiss capture");
    assert!(
        !dismissed
            .tree()
            .expect("dismiss tree")
            .assert_any_text("[C]")
            .is_ok(),
        "dismissed finding should no longer be anchored"
    );
    let saved: AgentReviewMetadata = serde_json::from_str(
        &std::fs::read_to_string(repo.path().join(".hallmark/agent-review.json"))
            .expect("read persisted findings"),
    )
    .expect("parse persisted findings");
    assert_eq!(saved.findings.findings[0].status, FindingStatus::Dismissed);
    assert_eq!(saved.findings.findings[0].diff_key, "*");
}

#[test]
fn suggestion_application_requires_explicit_confirmation_in_changes_view() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("agent-suggestion-e2e").expect("repo");
    setup(&repo, true);
    let root = std::env::temp_dir().join(format!("hallmark-agent-suggest-{}", std::process::id()));

    let mut request = InputScript::new();
    request.tap(0.1, "agent-apply-0");
    let confirm = agent_app(&repo)
        .run_script(&request, &root.join("confirm"))
        .expect("confirm capture");
    confirm
        .tree()
        .expect("confirm tree")
        .assert_key("agent-confirmation")
        .expect("confirmation requested");
    assert!(
        std::fs::read_to_string(repo.path().join("src/lib.rs"))
            .expect("read src")
            .contains("line 5 edited"),
        "file must not change before confirmation"
    );

    let mut apply = InputScript::new();
    apply
        .tap(0.1, "agent-apply-0")
        .tap(0.2, "agent-confirm-apply");
    let applied = agent_app(&repo)
        .run_script(&apply, &root.join("applied"))
        .expect("apply capture");
    applied
        .tree()
        .expect("apply tree")
        .assert_any_text("Applied suggested change to src/lib.rs")
        .expect("applied status");
    assert!(
        std::fs::read_to_string(repo.path().join("src/lib.rs"))
            .expect("read src")
            .contains("line 5 suggested"),
        "confirmed suggestion should modify the working tree"
    );
    let saved: AgentReviewMetadata = serde_json::from_str(
        &std::fs::read_to_string(repo.path().join(".hallmark/agent-review.json"))
            .expect("read persisted findings"),
    )
    .expect("parse persisted findings");
    assert_eq!(saved.findings.findings[0].status, FindingStatus::Applied);
}

#[test]
fn approval_grant_updates_the_ui_and_persists() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("agent-approval-e2e").expect("repo");
    setup(&repo, false);
    let root = std::env::temp_dir().join(format!("hallmark-agent-approval-{}", std::process::id()));

    let mut grant = InputScript::new();
    grant.tap(0.1, "agent-approval-grant-0");
    let run = agent_app(&repo)
        .run_script(&grant, &root.join("grant"))
        .expect("approval capture");
    run.tree()
        .expect("approval tree")
        .assert_text_contains("agent-approvals-title", "0 pending")
        .expect("approval granted in UI");
    let saved: Vec<serde_json::Value> = serde_json::from_str(
        &std::fs::read_to_string(repo.path().join(".hallmark/agent-approvals.json"))
            .expect("read approvals"),
    )
    .expect("parse approvals");
    assert_eq!(saved[0]["status"], "granted");
}

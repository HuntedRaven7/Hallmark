//! Security and E2E tests for per-repo permissions and approval gates (#70).
//!
//! Drives the actual MCP JSON-RPC dispatcher with a [`PermissionManager`] installed,
//! verifying permission denial, single-use approvals bound to canonical request bytes,
//! audit records, protected-action gates (push/merge/force-push) and the CLI approval surface.

#![forbid(unsafe_code)]

use std::process::Command;

use hallmark_agent::approval::PermissionStore;
use hallmark_agent::permissions::{
    AuditEvent, PermissionManager, ProtectedAction, protected_action_digest,
};
use hallmark_agent::schema::{Permission, catalog};
use hallmark_agent::{AgentServer, InMemoryReviewContext, ReviewSnapshot};
use hallmark_core::{CapabilitySet, ForgeCapabilities, Repo, RepoId, VcsCapabilities};
use serde_json::{Value, json};

fn fixture_snapshot() -> ReviewSnapshot {
    let caps = CapabilitySet {
        vcs: VcsCapabilities {
            worktrees: true,
            ..VcsCapabilities::default()
        },
        forge: ForgeCapabilities::none(),
    };
    ReviewSnapshot {
        repos: vec![Repo {
            id: RepoId("repo-1".into()),
            name: "demo".into(),
            root: "/tmp/demo".into(),
            kind: hallmark_core::VcsKind::Git,
            remotes: Vec::new(),
            head: None,
            colocated: false,
            worktree: None,
        }],
        capabilities: [("repo-1".to_owned(), caps)].into_iter().collect(),
        ..ReviewSnapshot::default()
    }
}

async fn call(server: &AgentServer, id: u64, name: &str, arguments: Value) -> Value {
    let mut authenticated = true;
    let request = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    });
    let response = server
        .handle_raw(&request.to_string(), &mut authenticated)
        .await
        .expect("response");
    serde_json::from_str(&response).expect("parse JSON-RPC response")
}

fn payload(response: &Value) -> Value {
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("tool result text");
    serde_json::from_str(text).expect("tool result JSON")
}

#[tokio::test]
async fn mcp_mutation_approval_flow_is_per_repo_single_use_and_audited() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("permissions.json");
    let audit_path = dir.path().join("audit.json");
    let manager = PermissionManager::with_files(&config, &audit_path).unwrap();
    let server = manager.install_on(AgentServer::new(InMemoryReviewContext::new(
        fixture_snapshot(),
    )));
    let args = json!({ "repo": "repo-1", "body": "inline finding" });

    // Least privilege by default: no permission granted in any repo.
    let denied = call(&server, 1, "hallmark.comment", args.clone()).await;
    assert_eq!(payload(&denied)["status"], "permission_denied");
    assert_eq!(denied["result"]["isError"], true);
    assert!(manager.audit().entries().is_empty());

    // Grant only comment on repo-1.
    manager
        .grant(
            RepoId("repo-1".into()),
            Permission::Comment,
            "quinn",
            Some("ok"),
        )
        .unwrap();
    let required = call(&server, 2, "hallmark.comment", args.clone()).await;
    let required_payload = payload(&required);
    assert_eq!(required_payload["status"], "approval_required");
    let approval_id = required_payload["approval_id"].as_str().unwrap().to_owned();
    let digest = required_payload["request_digest"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(approval_id.len(), 64);
    assert_eq!(manager.gate().pending_tickets().len(), 1);
    assert_eq!(manager.gate().pending_tickets()[0].request_digest, digest);

    // A human grants this exact digest.
    manager.approve(&approval_id, &digest, "quinn").unwrap();
    assert!(manager.approve(&approval_id, &digest, "quinn").is_err());

    // Tampered arguments with the same approval id are rejected.
    let mut tampered = args.clone();
    tampered["body"] = json!("different finding");
    tampered["approval_id"] = json!(approval_id);
    let rejected = call(&server, 3, "hallmark.comment", tampered).await;
    assert_eq!(rejected["error"]["code"], -32602);

    // Exact retry succeeds once and is single-use.
    let mut approved_args = args.clone();
    approved_args["approval_id"] = json!(approval_id);
    let ok = call(&server, 4, "hallmark.comment", approved_args.clone()).await;
    assert_eq!(ok["result"]["_meta"]["hallmark"]["status"], "ok");
    assert_eq!(payload(&ok)["body"], "inline finding");
    let replay = call(&server, 5, "hallmark.comment", approved_args).await;
    assert_eq!(replay["error"]["code"], -32602);

    let entries = manager.audit().entries();
    assert!(
        entries
            .iter()
            .any(|e| e.event == AuditEvent::PermissionGranted)
    );
    assert!(
        entries
            .iter()
            .any(|e| e.event == AuditEvent::ApprovalRequested)
    );
    assert!(
        entries
            .iter()
            .any(|e| e.event == AuditEvent::ApprovalGranted)
    );
    assert!(manager.render_ui().contains("Audit:"));
    assert!(audit_path.exists(), "audit log persisted");
    assert!(config.exists(), "permission config persisted");
}

#[tokio::test]
async fn protected_actions_have_no_unapproved_mcp_tool_and_require_explicit_approval() {
    assert!(
        !catalog().iter().any(|tool| tool.name.contains("push")
            || tool.name.contains("merge")
            || tool.name.contains("force_push")),
        "MCP catalog must not expose push/merge/force-push tools"
    );
    let manager = PermissionManager::new();
    let server = manager.install_on(AgentServer::new(InMemoryReviewContext::new(
        fixture_snapshot(),
    )));
    manager
        .grant(
            RepoId("repo-1".into()),
            Permission::SuggestChange,
            "quinn",
            None,
        )
        .unwrap();
    let args = json!({
        "repo": "repo-1",
        "body": "fix",
        "path": "src/lib.rs",
        "line": 1,
        "suggestion": "ok"
    });
    let required = call(&server, 1, "hallmark.suggest_change", args).await;
    assert_eq!(payload(&required)["status"], "approval_required");

    // Even with all MCP permissions granted, push/merge/force-push remain blocked.
    let repo = RepoId("repo-1".into());
    for action in [
        ProtectedAction::Push,
        ProtectedAction::Merge,
        ProtectedAction::ForcePush,
    ] {
        let id = manager.request_protected_action(&repo, action);
        assert!(
            manager
                .authorize_protected_action(&repo, action, &id)
                .is_err()
        );
        manager
            .approve_protected_action(&id, &protected_action_digest(&repo, action), "quinn")
            .unwrap();
        manager
            .authorize_protected_action(&repo, action, &id)
            .expect("explicit approval permits once");
        assert!(
            manager
                .authorize_protected_action(&repo, action, &id)
                .is_err()
        );
    }
    assert!(
        manager
            .audit()
            .entries()
            .iter()
            .any(|e| e.event == AuditEvent::ProtectedActionBlocked)
    );
}

#[test]
fn cli_surface_reviews_and_grants_approvals() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("permissions.json");
    let audit = dir.path().join("audit.json");
    let binary = env!("CARGO_BIN_EXE_hallmark-agent-permissions");

    let status = Command::new(binary)
        .args(["--config"])
        .arg(&config)
        .args(["--audit"])
        .arg(&audit)
        .arg("--status")
        .output()
        .expect("run approval CLI status");
    assert!(status.status.success());
    assert!(String::from_utf8_lossy(&status.stdout).contains("read-only by default"));

    let grant = Command::new(binary)
        .args(["--config"])
        .arg(&config)
        .args(["--audit"])
        .arg(&audit)
        .args(["--grant", "repo-1", "comment", "--actor", "quinn"])
        .output()
        .expect("run approval CLI grant");
    assert!(
        grant.status.success(),
        "{}",
        String::from_utf8_lossy(&grant.stderr)
    );

    let reloaded = PermissionManager::with_files(&config, &audit).unwrap();
    assert!(
        reloaded
            .policy()
            .allows(&RepoId("repo-1".into()), Permission::Comment)
    );
    assert!(
        reloaded
            .audit()
            .entries()
            .iter()
            .any(|e| e.event == AuditEvent::PermissionGranted && e.actor == "quinn")
    );
}

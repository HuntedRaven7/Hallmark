//! Contract tests for the JSON-RPC 2.0 / MCP dispatcher over NDJSON streams.

#![forbid(unsafe_code)]

#[path = "common/mod.rs"]
mod common;

use std::sync::Arc;

use hallmark_agent::approval::{ApprovalStore, InMemoryPermissionStore};
use hallmark_agent::schema::{MCP_PROTOCOL_VERSION, Permission, SCHEMA_VERSION};
use hallmark_agent::{AgentServer, InMemoryReviewContext, mcp};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

async fn exchange(server: AgentServer, messages: &[Value]) -> Vec<Value> {
    let lines = messages.iter().map(ToString::to_string).collect::<Vec<_>>();
    exchange_raw(server, &lines).await
}

async fn exchange_raw(server: AgentServer, lines: &[String]) -> Vec<Value> {
    let (client_end, host_end) = tokio::io::duplex(1024 * 1024);
    let (host_read, host_write) = tokio::io::split(host_end);
    let task = tokio::spawn(async move {
        server
            .serve_connection(BufReader::new(host_read), host_write)
            .await
    });
    let (client_read, mut client_write) = tokio::io::split(client_end);
    for line in lines {
        let mut bytes = line.as_bytes().to_vec();
        bytes.push(b'\n');
        client_write.write_all(&bytes).await.unwrap();
    }
    client_write.shutdown().await.unwrap();
    let mut reader = BufReader::new(client_read);
    let mut responses = Vec::new();
    let mut response_line = String::new();
    while tokio::time::timeout(
        std::time::Duration::from_secs(10),
        reader.read_line(&mut response_line),
    )
    .await
    .expect("contract response read exceeded 10s")
    .unwrap()
        > 0
    {
        responses.push(serde_json::from_str(response_line.trim()).unwrap());
        response_line.clear();
    }
    tokio::time::timeout(std::time::Duration::from_secs(10), task)
        .await
        .expect("contract server task exceeded 10s")
        .unwrap()
        .unwrap();
    responses
}

fn initialize(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0", "id": id, "method": "initialize",
        "params": { "protocolVersion": MCP_PROTOCOL_VERSION, "clientInfo": { "name": "contract" } }
    })
}

fn call(id: u64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    })
}

fn payload(response: &Value) -> Value {
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("tool result text");
    serde_json::from_str(text).expect("tool result JSON")
}

#[tokio::test]
async fn initialize_and_read_tools_conform_to_versioned_schema() {
    let server = AgentServer::new(InMemoryReviewContext::new(common::fixture()));
    let responses = exchange(
        server,
        &[
            initialize(1),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }),
            json!({ "jsonrpc": "2.0", "id": 4, "method": "resources/list" }),
            json!({ "jsonrpc": "2.0", "id": 5, "method": "prompts/list" }),
            call(6, "hallmark.schema", json!({})),
            call(7, "hallmark.list_repos", json!({})),
            call(8, "hallmark.list_changes", json!({ "repo": "repo-1" })),
            call(9, "hallmark.diff", json!({ "repo": "repo-1" })),
            call(10, "hallmark.risk_flags", json!({ "repo": "repo-1" })),
            call(
                11,
                "hallmark.review_flags",
                json!({ "repo": "repo-1", "pr": 7 }),
            ),
            call(
                12,
                "hallmark.verify_status",
                json!({ "repo": "repo-1", "fresh_only": true }),
            ),
            call(
                13,
                "hallmark.ci_status",
                json!({ "repo": "repo-1", "pr": 7 }),
            ),
            call(
                14,
                "hallmark.what_changed_since_review",
                json!({ "repo": "repo-1" }),
            ),
        ],
    )
    .await;
    assert_eq!(responses.len(), 14, "notifications produce no response");
    assert_eq!(
        responses[0]["result"]["capabilities"]["experimental"]["hallmark"]["schemaVersion"],
        SCHEMA_VERSION
    );
    assert_eq!(
        responses[0]["result"]["serverInfo"]["name"],
        "hallmark-agent"
    );
    let tools = responses[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), hallmark_agent::schema::catalog().len());
    assert!(tools.iter().any(|t| t["name"] == "hallmark.suggest_change"
        && t["_meta"]["hallmark"]["permission"] == "suggest_change"
        && t["annotations"]["readOnlyHint"] == false));
    assert_eq!(responses[2]["result"], json!({}));
    assert_eq!(responses[3]["result"], json!({ "resources": [] }));
    assert_eq!(responses[4]["result"], json!({ "prompts": [] }));
    assert_eq!(payload(&responses[5])["schemaVersion"], SCHEMA_VERSION);
    assert_eq!(payload(&responses[6])[0]["id"], "repo-1");
    assert_eq!(payload(&responses[7]).as_array().unwrap().len(), 1);
    assert_eq!(payload(&responses[8])["files"].as_array().unwrap().len(), 2);
    assert!(
        !payload(&responses[9])["flags"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !payload(&responses[10])["flags"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(payload(&responses[11])["status"], "passed");
    assert_eq!(payload(&responses[12])[0]["name"], "tests");
    assert_eq!(payload(&responses[13])["repo"], "repo-1");
}

#[tokio::test]
async fn batch_parse_errors_and_shutdown() {
    let server = AgentServer::new(InMemoryReviewContext::new(common::fixture()));
    let lines = [
        "not-json".to_owned(),
        json!({ "jsonrpc": "1.0", "id": 1, "method": "ping" }).to_string(),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "does.not.exist" }).to_string(),
        json!([
            { "jsonrpc": "2.0", "id": 3, "method": "ping" },
            { "jsonrpc": "2.0", "method": "notifications/initialized" },
            { "jsonrpc": "2.0", "id": 4, "method": "tools/call",
              "params": { "name": "hallmark.diff", "arguments": {} } }
        ])
        .to_string(),
        json!({ "jsonrpc": "2.0", "id": 5, "method": "shutdown" }).to_string(),
    ];
    let responses = exchange_raw(server.clone(), &lines).await;
    assert_eq!(responses[0]["error"]["code"], mcp::PARSE_ERROR);
    assert_eq!(responses[1]["error"]["code"], mcp::INVALID_REQUEST);
    assert_eq!(responses[2]["error"]["code"], mcp::METHOD_NOT_FOUND);
    let batch = responses[3].as_array().unwrap();
    assert_eq!(batch.len(), 2);
    assert_eq!(batch[0]["id"], 3);
    assert_eq!(batch[1]["id"], 4);
    assert_eq!(batch[1]["result"]["isError"], true);
    assert_eq!(responses[4]["result"], json!({}));
    assert!(server.is_shutting_down());
}

#[tokio::test]
async fn mutations_require_permission_and_exact_human_approval() {
    let permissions = Arc::new(InMemoryPermissionStore::new());
    let approvals = Arc::new(ApprovalStore::new());
    let server = AgentServer::new(InMemoryReviewContext::new(common::fixture()))
        .with_permissions(permissions.clone())
        .with_approvals(approvals.clone());

    let args = json!({
        "repo": "repo-1", "body": "please check this",
        "path": "src/lib.rs", "line": 2, "side": "new"
    });
    // No per-repo permission -> denied.
    let denied = exchange(server.clone(), &[call(1, "hallmark.comment", args.clone())]).await;
    assert_eq!(denied[0]["result"]["isError"], true);
    assert_eq!(
        denied[0]["result"]["_meta"]["hallmark"]["status"],
        "permission_denied"
    );

    permissions.grant(hallmark_core::RepoId("repo-1".into()), Permission::Comment);
    let preview = exchange(server.clone(), &[call(2, "hallmark.comment", args.clone())]).await;
    assert_eq!(preview[0]["result"]["isError"], false);
    assert_eq!(
        preview[0]["result"]["_meta"]["hallmark"]["status"],
        "approval_required"
    );
    let approval = &preview[0]["result"]["_meta"]["hallmark"]["approval"];
    let approval_id = approval["approval_id"].as_str().unwrap().to_owned();
    let digest = approval["request_digest"].as_str().unwrap().to_owned();
    assert_eq!(approval["permission"], "comment");
    assert_eq!(approvals.pending_len(), 1);

    // Retry without approval still requires approval.
    let again = exchange(server.clone(), &[call(3, "hallmark.comment", args.clone())]).await;
    assert_eq!(
        again[0]["result"]["_meta"]["hallmark"]["status"],
        "approval_required"
    );

    // Wrong approval_id or tampered arguments cannot execute.
    let mut tampered = args.clone();
    tampered["approval_id"] = json!(approval_id);
    tampered["body"] = json!("tampered");
    let bad = exchange(server.clone(), &[call(4, "hallmark.comment", tampered)]).await;
    assert_eq!(bad[0]["error"]["code"], mcp::INVALID_PARAMS);

    // Human approves exact request -> retry succeeds once.
    approvals.approve(&approval_id, &digest).unwrap();
    let mut approved = args.clone();
    approved["approval_id"] = json!(approval_id);
    let ok = exchange(
        server.clone(),
        &[
            call(5, "hallmark.comment", approved.clone()),
            call(6, "hallmark.comment", approved),
        ],
    )
    .await;
    assert_eq!(ok[0]["result"]["isError"], false);
    assert_eq!(payload(&ok[0])["body"], "please check this");
    assert_eq!(payload(&ok[0])["suggestion"], Value::Null);
    assert_eq!(ok[1]["error"]["code"], mcp::INVALID_PARAMS);
}

#[tokio::test]
async fn suggest_change_and_worktree_checkout_follow_same_gate() {
    let permissions = Arc::new(InMemoryPermissionStore::new());
    let approvals = Arc::new(ApprovalStore::new());
    let server = AgentServer::new(InMemoryReviewContext::new(common::fixture()))
        .with_permissions(permissions.clone())
        .with_approvals(approvals.clone());
    let repo = hallmark_core::RepoId("repo-1".into());
    permissions.grant(repo.clone(), Permission::SuggestChange);
    permissions.grant(repo, Permission::WorktreeCheckout);

    let suggest = json!({
        "repo": "repo-1", "body": "use const", "path": "src/lib.rs", "line": 3,
        "suggestion": "const TOKEN: &str = \"\";"
    });
    let wt = json!({ "repo": "repo-1", "pr": 7 });
    let preview = exchange(
        server.clone(),
        &[
            call(1, "hallmark.suggest_change", suggest.clone()),
            call(2, "hallmark.checkout_pr_in_worktree", wt.clone()),
        ],
    )
    .await;
    let first_id = preview[0]["result"]["_meta"]["hallmark"]["approval"]["approval_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let first_digest = preview[0]["result"]["_meta"]["hallmark"]["approval"]["request_digest"]
        .as_str()
        .unwrap()
        .to_owned();
    let second_id = preview[1]["result"]["_meta"]["hallmark"]["approval"]["approval_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let second_digest = preview[1]["result"]["_meta"]["hallmark"]["approval"]["request_digest"]
        .as_str()
        .unwrap()
        .to_owned();
    approvals.approve(&first_id, &first_digest).unwrap();
    approvals.approve(&second_id, &second_digest).unwrap();

    let mut approved_suggest = suggest;
    approved_suggest["approval_id"] = json!(first_id);
    let mut approved_wt = wt;
    approved_wt["approval_id"] = json!(second_id);
    let done = exchange(
        server,
        &[
            call(3, "hallmark.suggest_change", approved_suggest),
            call(4, "hallmark.worktree_checkout", approved_wt),
        ],
    )
    .await;
    assert!(
        payload(&done[0])["suggestion"]
            .as_str()
            .unwrap()
            .contains("const TOKEN")
    );
    assert!(payload(&done[1])["head"].as_str().unwrap().contains("pr-7"));
}

#[tokio::test]
async fn capability_scoping_filters_tools() {
    let mut snapshot = common::fixture();
    snapshot.capabilities.clear();
    let server = AgentServer::new(InMemoryReviewContext::new(snapshot));
    let responses = exchange(
        server,
        &[
            initialize(1),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        ],
    )
    .await;
    let names: Vec<&str> = responses[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(!names.contains(&"hallmark.ci_status"));
    assert!(!names.contains(&"hallmark.worktree_checkout"));
    assert!(names.contains(&"hallmark.diff"));
}

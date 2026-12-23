//! E2E test driving the MCP stdio server child process over real stdin/stdout pipes.

#![forbid(unsafe_code)]

#[path = "common/mod.rs"]
mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

fn spawn_server(fixture_path: &std::path::Path, allow: Option<&str>) -> std::process::Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hallmark-agent-mcp"));
    cmd.arg("--fixture")
        .arg(fixture_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(allow) = allow {
        cmd.arg("--allow").arg(allow);
    }
    cmd.spawn().expect("spawn hallmark-agent-mcp")
}

fn request(id: u64, method: &str, params: Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string()
}

fn payload(response: &Value) -> Value {
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("result text");
    serde_json::from_str(text).unwrap()
}

#[test]
fn stdio_mcp_e2e_over_real_pipes() {
    let dir = tempfile::tempdir().unwrap();
    let fixture_path = dir.path().join("snapshot.json");
    std::fs::write(&fixture_path, common::fixture().to_json().unwrap()).unwrap();

    let mut child = spawn_server(&fixture_path, Some("comment"));
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    let lines = [
        request(
            1,
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "clientInfo": { "name": "scripted-client" } }),
        ),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string(),
        request(2, "tools/list", json!({})),
        request(
            3,
            "tools/call",
            json!({ "name": "hallmark.list_repos", "arguments": {} }),
        ),
        request(
            4,
            "tools/call",
            json!({ "name": "hallmark.risk_flags", "arguments": { "repo": "repo-1" } }),
        ),
        request(
            5,
            "tools/call",
            json!({ "name": "hallmark.verify_status", "arguments": { "repo": "repo-1" } }),
        ),
        request(
            6,
            "tools/call",
            json!({ "name": "hallmark.comment", "arguments": { "repo": "repo-1", "body": "agent finding" } }),
        ),
        request(7, "shutdown", json!({})),
    ];
    for line in &lines {
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
    }
    // shutdown triggers graceful exit; drop stdin to also cover EOF shutdown.
    drop(stdin);

    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut responses = Vec::new();
        let mut buf = String::new();
        while reader.read_line(&mut buf).unwrap() > 0 {
            responses.push(serde_json::from_str::<Value>(buf.trim()).unwrap());
            buf.clear();
        }
        let _ = tx.send(responses);
    });
    let responses = match rx.recv_timeout(Duration::from_secs(15)) {
        Ok(responses) => responses,
        Err(_) => {
            let _ = child.kill();
            panic!("stdio MCP server did not finish within 15s");
        }
    };
    let status = child.wait().unwrap();
    assert!(status.success(), "MCP server exited with {status}");

    assert_eq!(responses.len(), 7);
    assert_eq!(responses[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(
        responses[1]["result"]["tools"].as_array().unwrap().len(),
        13
    );
    assert_eq!(payload(&responses[2])[0]["name"], "demo");
    assert!(
        !payload(&responses[3])["flags"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(payload(&responses[4])["status"], "passed");
    assert_eq!(
        responses[5]["result"]["_meta"]["hallmark"]["status"],
        "approval_required"
    );
    assert_eq!(responses[6]["result"], json!({}));
}

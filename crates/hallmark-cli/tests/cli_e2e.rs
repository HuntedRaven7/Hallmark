//! E2E tests driving the real `hallmark` binary over stdio and loopback sockets.

#![forbid(unsafe_code)]

#[path = "common/mod.rs"]
mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hallmark_agent::approval::{ApprovalStore, InMemoryPermissionStore};
use hallmark_agent::schema::Permission;
use hallmark_agent::token::TokenStore;
use hallmark_agent::{AgentServer, InMemoryReviewContext, LoopbackConfig, LoopbackServer};
use hallmark_forge::credentials::MemoryCredentialStore;
use serde_json::{Value, json};

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_hallmark"))
}

/// Spawn a `serve` child with an in-memory Rune credential store so headless CI
/// never depends on an interactive OS keyring unlock. stderr is inherited so any
/// startup failure is visible in CI logs.
fn serve_cmd() -> Command {
    let mut cmd = cli();
    cmd.env("RUNE_CREDENTIALS", "memory")
        .stderr(Stdio::inherit());
    cmd
}

/// Run a CLI command with a bounded timeout so a broken socket cannot hang CI.
fn run_cli(cmd: &mut Command) -> std::process::Output {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout_pipe = child.stdout.take().unwrap();
    let mut stderr_pipe = child.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut stdout);
        let _ = stderr_pipe.read_to_end(&mut stderr);
        let _ = tx.send((stdout, stderr));
    });
    match rx.recv_timeout(Duration::from_secs(20)) {
        Ok((stdout, stderr)) => std::process::Output {
            status: child.wait().unwrap(),
            stdout,
            stderr,
        },
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("CLI command timed out after 20s: {cmd:?}");
        }
    }
}

fn write_fixture(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("snapshot.json");
    std::fs::write(&path, common::fixture().to_json().unwrap()).unwrap();
    path
}

/// Read the single endpoint line printed by `hallmark serve`, with a bound so a
/// stuck startup cannot hang CI.
fn read_endpoint_line(child: &mut std::process::Child) -> String {
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
        let _ = tx.send(line);
    });
    match rx.recv_timeout(Duration::from_secs(20)) {
        Ok(line) => line.trim().to_owned(),
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("serve did not print an endpoint within 20s");
        }
    }
}

fn wait_for_file(path: &std::path::Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(path)
            && text.trim().len() == 64
        {
            return text.trim().to_owned();
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    panic!("token file was not written: {}", path.display());
}

#[test]
fn mcp_subcommand_serves_json_rpc_over_stdin_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(dir.path());
    let mut child = cli()
        .args(["mcp", "--fixture"])
        .arg(&fixture)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let messages = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": { "protocolVersion": "2025-06-18" } })
        .to_string(),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }).to_string(),
        json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": { "name": "hallmark.risk_flags", "arguments": { "repo": "repo-1" } } })
        .to_string(),
        json!({ "jsonrpc": "2.0", "id": 4, "method": "shutdown" }).to_string(),
    ];
    for message in &messages {
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }
    drop(stdin);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut responses = Vec::new();
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap() > 0 {
            responses.push(serde_json::from_str::<Value>(line.trim()).unwrap());
            line.clear();
        }
        let _ = tx.send(responses);
    });
    let responses = match rx.recv_timeout(Duration::from_secs(15)) {
        Ok(responses) => responses,
        Err(_) => {
            let _ = child.kill();
            panic!("hallmark mcp did not finish within 15s");
        }
    };
    assert!(child.wait().unwrap().success());
    assert_eq!(responses.len(), 4);
    assert_eq!(responses[0]["result"]["protocolVersion"], "2025-06-18");
    assert!(
        !responses[1]["result"]["tools"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let text = responses[2]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    let flags: Value = serde_json::from_str(text).unwrap();
    assert!(!flags["flags"].as_array().unwrap().is_empty());
}

#[test]
fn serve_and_cli_cover_all_read_and_review_operations() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(dir.path());
    let token_file = dir.path().join("agent.token");
    let mut child = serve_cmd()
        .args([
            "serve",
            "--tcp",
            "127.0.0.1:0",
            "--allow",
            "comment,suggest_change,worktree_checkout",
            "--token-file",
        ])
        .arg(&token_file)
        .arg("--fixture")
        .arg(&fixture)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let endpoint = read_endpoint_line(&mut child);
    assert!(
        endpoint.starts_with("127.0.0.1:"),
        "unexpected endpoint {endpoint}"
    );
    let token = wait_for_file(&token_file);

    let run = |args: &[&str]| -> Value {
        let output = run_cli(
            cli()
                .arg("--endpoint")
                .arg(&endpoint)
                .arg("--token-file")
                .arg(&token_file)
                .arg("--json")
                .args(args),
        );
        assert!(
            output.status.success(),
            "command {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
            panic!(
                "invalid JSON from {args:?}: {e}; stdout={}",
                String::from_utf8_lossy(&output.stdout)
            )
        })
    };

    assert_eq!(run(&["status"])["repos"][0]["active_risk_flags"], 1);
    assert_eq!(
        run(&["changes", "--repo", "repo-1"])
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        run(&["diff", "--repo", "repo-1"])["files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        !run(&["risk-flags", "--repo", "repo-1"])["flags"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        run(&["verify-status", "--repo", "repo-1"])["status"],
        "passed"
    );
    assert_eq!(
        run(&["ci-status", "--repo", "repo-1", "--pr", "7"])[0]["name"],
        "tests"
    );
    assert_eq!(run(&["since-review", "--repo", "repo-1"])["repo"], "repo-1");

    let comment = run(&[
        "comment",
        "--repo",
        "repo-1",
        "--body",
        "agent finding",
        "--path",
        "src/lib.rs",
        "--line",
        "1",
    ]);
    assert_eq!(comment["status"], "approval_required");
    assert_eq!(comment["permission"], "comment");
    assert_eq!(comment["approval_id"].as_str().unwrap().len(), 64);

    let suggestion = run(&[
        "suggest-change",
        "--repo",
        "repo-1",
        "--body",
        "remove secret",
        "--path",
        "src/lib.rs",
        "--line",
        "1",
        "--suggestion",
        "const TOKEN: &str = \"\";",
    ]);
    assert_eq!(suggestion["status"], "approval_required");
    assert_eq!(suggestion["permission"], "suggest_change");

    let worktree = run(&["worktree-checkout", "--repo", "repo-1", "--pr", "7"]);
    assert_eq!(worktree["status"], "approval_required");
    assert_eq!(worktree["permission"], "worktree_checkout");

    // Bad token is rejected by the listener.
    let bad = run_cli(
        cli()
            .arg("--endpoint")
            .arg(&endpoint)
            .arg("--token")
            .arg("0".repeat(64))
            .args(["status"]),
    );
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("-32001"));
    assert!(!String::from_utf8_lossy(&bad.stderr).contains(&token));

    child.kill().unwrap();
    child.wait().unwrap();
}

#[cfg(unix)]
#[test]
fn serve_and_cli_over_unix_domain_socket() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(dir.path());
    let path = dir.path().join("agent.sock");
    let token_file = dir.path().join("agent.token");
    let mut child = serve_cmd()
        .arg("serve")
        .arg("--unix")
        .arg(&path)
        .arg("--token-file")
        .arg(&token_file)
        .arg("--fixture")
        .arg(&fixture)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let endpoint = read_endpoint_line(&mut child);
    assert_eq!(endpoint, path.to_string_lossy());
    wait_for_file(&token_file);

    let output = run_cli(
        cli()
            .arg("--endpoint")
            .arg(&path)
            .arg("--token-file")
            .arg(&token_file)
            .args(["status"]),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 active risk flags"));
    child.kill().unwrap();
    child.wait().unwrap();
}

#[cfg(windows)]
#[test]
fn serve_and_cli_over_windows_named_pipe() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(dir.path());
    let name = format!(
        r"\\.\pipe\hallmark-cli-test-{}",
        &hallmark_agent::approval::random_hex()[..12]
    );
    let token_file = dir.path().join("agent.token");
    let mut child = serve_cmd()
        .arg("serve")
        .arg("--pipe")
        .arg(&name)
        .arg("--token-file")
        .arg(&token_file)
        .arg("--fixture")
        .arg(&fixture)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let endpoint = read_endpoint_line(&mut child);
    assert_eq!(endpoint, name);
    wait_for_file(&token_file);

    let output = run_cli(
        cli()
            .arg("--endpoint")
            .arg(&name)
            .arg("--token-file")
            .arg(&token_file)
            .args(["status"]),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn approved_mutation_completes_through_cli_and_is_single_use() {
    // A multi-thread runtime lets the listener serve concurrent CLI subprocesses
    // while the test thread blocks on `Command::output`.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let token_file = dir.path().join("agent.token");
    let token_store = Arc::new(TokenStore::from_store(Arc::new(
        MemoryCredentialStore::new(),
    )));
    let permissions = Arc::new(InMemoryPermissionStore::new());
    permissions.grant(hallmark_core::RepoId("repo-1".into()), Permission::Comment);
    let approvals = Arc::new(ApprovalStore::new());
    let server = AgentServer::new(InMemoryReviewContext::new(common::fixture()))
        .with_permissions(permissions)
        .with_approvals(Arc::clone(&approvals))
        .with_auth(Arc::clone(&token_store));
    let listener = LoopbackServer::start(
        LoopbackConfig::LoopbackTcp {
            addr: "127.0.0.1:0".parse().unwrap(),
        },
        server,
        (*token_store).clone(),
    );
    let listener = runtime.block_on(listener).unwrap();
    let endpoint = listener.endpoint().as_string();
    let token = listener.token().expose();
    std::fs::write(&token_file, format!("{token}\n")).unwrap();

    let run = |args: &[&str]| -> (bool, Value, String) {
        let output = run_cli(
            cli()
                .arg("--endpoint")
                .arg(&endpoint)
                .arg("--token-file")
                .arg(&token_file)
                .arg("--json")
                .args(args),
        );
        let value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
        (
            output.status.success(),
            value,
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };

    let (ok, preview, err) = run(&["comment", "--repo", "repo-1", "--body", "approved finding"]);
    assert!(ok, "{err}");
    assert_eq!(preview["status"], "approval_required");
    let id = preview["approval_id"].as_str().unwrap();
    let digest = preview["request_digest"].as_str().unwrap();
    approvals.approve(id, digest).unwrap();

    let (ok, comment, err) = run(&[
        "comment",
        "--repo",
        "repo-1",
        "--body",
        "approved finding",
        "--approval-id",
        id,
    ]);
    assert!(ok, "{err}");
    assert_eq!(comment["body"], "approved finding");
    assert_eq!(comment["author"]["name"], "hallmark-agent");

    let (ok, _, _) = run(&[
        "comment",
        "--repo",
        "repo-1",
        "--body",
        "approved finding",
        "--approval-id",
        id,
    ]);
    assert!(!ok, "approval id must be single-use");
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), listener.shutdown())
            .await
            .expect("listener shutdown exceeded 10s")
            .unwrap();
    });
}

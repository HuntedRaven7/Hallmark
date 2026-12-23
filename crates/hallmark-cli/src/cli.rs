//! Argument parsing and command dispatch for the `hallmark` CLI.

use std::sync::Arc;

use hallmark_agent::approval::{ApprovalStore, InMemoryPermissionStore};
use hallmark_agent::context::{InMemoryReviewContext, ReviewSnapshot};
use hallmark_agent::error::{AgentError, Result};
use hallmark_agent::schema::Permission;
use hallmark_agent::{AgentServer, LoopbackConfig, LoopbackServer, TokenStore};
use serde_json::{Value, json};

use crate::client::{self, ClientConfig};

const USAGE: &str = "\
hallmark — review-centric local CLI (MCP JSON-RPC 2.0 over an authenticated loopback socket)

Usage:
  hallmark [global options] <command> [command options]

Global options:
  --endpoint <path|pipe|addr>  Loopback endpoint (or HALLMARK_AGENT_ENDPOINT)
  --token <hex>                Auth token (or HALLMARK_AGENT_TOKEN; prefer keyring)
  --token-file <path>          Read (or, for serve, write with 0600) the token
  --json                       Print structured JSON payload

Review commands (same tools as MCP):
  status [--repo <id>]
  changes [--repo <id>]
  diff [--repo <id>] [--change <id>] [--pr <n>]
  risk-flags [--repo <id>] [--change <id>] [--pr <n>] [--include-suppressed]
  verify-status [--repo <id>] [--change <id>] [--fresh-only]
  ci-status [--repo <id>] [--pr <n>]
  since-review [--repo <id>] [--since <id>] [--change <id>]
  comment --repo <id> --body <text> [--path <p> --line <n> [--side old|new]]
          [--change <id>] [--pr <n>] [--thread-id <id>] [--approval-id <id>]
  suggest-change --repo <id> --body <text> --path <p> --line <n> --suggestion <text>
                 [--change <id>] [--pr <n>] [--side old|new] [--approval-id <id>]
  worktree-checkout --repo <id> [--pr <n>] [--change <id>] [--branch <ref>] [--approval-id <id>]

Local server commands:
  mcp [--fixture <snapshot.json>] [--allow <perm[,...]>]
  serve [--unix <path> | --pipe <name> | --tcp <127.0.0.1:port>]
        [--fixture <snapshot.json>] [--allow <perm[,...]>] [--token-file <path>]
";

pub async fn run(args: Vec<String>) -> Result<()> {
    let mut global = GlobalOptions::default();
    let mut positional = Vec::new();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--endpoint" => global.endpoint = Some(iter.next().ok_or(missing("--endpoint"))?),
            "--token" => global.token = Some(iter.next().ok_or(missing("--token"))?),
            "--token-file" => global.token_file = Some(iter.next().ok_or(missing("--token-file"))?),
            "--json" => global.json = true,
            "--help" | "-h" => {
                print!("{USAGE}");
                return Ok(());
            }
            "--version" | "-V" => {
                println!("hallmark {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            _ if arg.starts_with('-') => {
                return Err(AgentError::InvalidRequest(format!("unknown option: {arg}")));
            }
            _ => positional.push(arg),
        }
    }

    let Some(command) = positional.first().cloned() else {
        print!("{USAGE}");
        return Ok(());
    };
    let opts = Opts::new(&positional[1..]);
    match command.as_str() {
        "mcp" => run_mcp(&opts).await,
        "serve" => run_serve(&opts).await,
        _ => {
            let config = ClientConfig::resolve(
                global.endpoint.as_deref(),
                global.token.as_deref(),
                global.token_file.as_deref(),
            )?;
            run_command(&command, &opts, &config, global.json).await
        }
    }
}

#[derive(Default)]
struct GlobalOptions {
    endpoint: Option<String>,
    token: Option<String>,
    token_file: Option<String>,
    json: bool,
}

struct Opts {
    values: std::collections::BTreeMap<String, String>,
    flags: std::collections::BTreeSet<String>,
    positional: Vec<String>,
}

impl Opts {
    fn new(args: &[String]) -> Self {
        let mut values = std::collections::BTreeMap::new();
        let mut flags = std::collections::BTreeSet::new();
        let mut positional = Vec::new();
        let mut iter = args.iter().cloned();
        while let Some(arg) = iter.next() {
            if let Some(key) = arg.strip_prefix("--") {
                if let Some((key, value)) = key.split_once('=') {
                    values.insert(key.to_owned(), value.to_owned());
                } else if matches!(key, "include-suppressed" | "fresh-only" | "json") {
                    flags.insert(key.to_owned());
                } else if let Some(value) = iter.next() {
                    values.insert(key.to_owned(), value);
                }
            } else {
                positional.push(arg);
            }
        }
        Self {
            values,
            flags,
            positional,
        }
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    fn has(&self, key: &str) -> bool {
        self.flags.contains(key)
    }

    fn repo(&self) -> Result<String> {
        self.get("repo")
            .map(str::to_owned)
            .ok_or_else(|| AgentError::InvalidRequest("--repo <id> is required".to_owned()))
    }

    fn number(&self, key: &str) -> Result<Option<u64>> {
        self.get(key)
            .map(|value| {
                value.parse::<u64>().map_err(|_| {
                    AgentError::InvalidRequest(format!("--{key} must be a non-negative integer"))
                })
            })
            .transpose()
    }
}

fn missing(flag: &str) -> AgentError {
    AgentError::InvalidRequest(format!("{flag} needs a value"))
}

fn load_server_opts(opts: &Opts) -> Result<AgentServer> {
    let snapshot = match opts.get("fixture") {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| AgentError::InvalidRequest(format!("cannot read fixture: {e}")))?;
            ReviewSnapshot::from_json(&text)?
        }
        None => ReviewSnapshot::default(),
    };
    let permissions = InMemoryPermissionStore::new();
    if let Some(allow) = opts.get("allow") {
        let perms = allow
            .split(',')
            .map(|name| {
                name.parse::<Permission>()
                    .map_err(AgentError::InvalidRequest)
            })
            .collect::<Result<Vec<_>>>()?;
        for repo in &snapshot.repos {
            for permission in &perms {
                permissions.grant(repo.id.clone(), *permission);
            }
        }
    }
    Ok(AgentServer::new(InMemoryReviewContext::new(snapshot))
        .with_permissions(Arc::new(permissions))
        .with_approvals(Arc::new(ApprovalStore::new())))
}

async fn run_mcp(opts: &Opts) -> Result<()> {
    load_server_opts(opts)?.serve_stdio().await
}

async fn run_serve(opts: &Opts) -> Result<()> {
    let config = if let Some(path) = opts.get("unix") {
        LoopbackConfig::UnixSocket {
            path: std::path::PathBuf::from(path),
        }
    } else if let Some(name) = opts.get("pipe") {
        LoopbackConfig::NamedPipe {
            name: name.to_owned(),
        }
    } else if let Some(addr) = opts.get("tcp") {
        LoopbackConfig::LoopbackTcp {
            addr: addr.parse().map_err(|_| {
                AgentError::InvalidRequest("--tcp must be a loopback socket address".to_owned())
            })?,
        }
    } else {
        LoopbackConfig::default_local()
    };
    let token_store = Arc::new(TokenStore::system());
    let server = load_server_opts(opts)?.with_auth(Arc::clone(&token_store));
    let listener = LoopbackServer::start(config, server, (*token_store).clone()).await?;
    if let Some(path) = opts.get("token-file") {
        write_token_file(path, listener.token().expose())?;
    }
    println!("{}", listener.endpoint());
    tokio::signal::ctrl_c()
        .await
        .map_err(|e| AgentError::Transport(format!("signal error: {e}")))?;
    listener.shutdown().await
}

#[cfg(unix)]
fn write_token_file(path: &str, token: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, format!("{token}\n"))
        .map_err(|e| AgentError::Transport(format!("cannot write token file: {e}")))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| AgentError::Transport(format!("cannot set token file permissions: {e}")))
}

#[cfg(not(unix))]
fn write_token_file(path: &str, token: &str) -> Result<()> {
    std::fs::write(path, format!("{token}\n"))
        .map_err(|e| AgentError::Transport(format!("cannot write token file: {e}")))
}

async fn run_command(
    command: &str,
    opts: &Opts,
    config: &ClientConfig,
    json_output: bool,
) -> Result<()> {
    let (method, params) = match command {
        "status" => {
            let params = repo_params(opts)?;
            let repos = unpack(client::call(config, "hallmark.list_repos", json!({})).await?)?;
            let mut summaries = Vec::new();
            for repo in repos.as_array().cloned().unwrap_or_default() {
                if let Some(id) = params.get("repo")
                    && repo.get("id") != Some(id)
                {
                    continue;
                }
                let id = repo["id"].as_str().unwrap_or_default().to_owned();
                let selector = json!({ "repo": id });
                let changes =
                    unpack(client::call(config, "hallmark.list_changes", selector.clone()).await?)?;
                let risks =
                    unpack(client::call(config, "hallmark.risk_flags", selector.clone()).await?)?;
                let verification = unpack(
                    client::call(config, "hallmark.verify_status", selector.clone()).await?,
                )?;
                let checks = unpack(client::call(config, "hallmark.ci_status", selector).await?)?;
                let active_flags = risks["flags"]
                    .as_array()
                    .map(|flags| {
                        flags
                            .iter()
                            .filter(|flag| flag["suppression"].is_null())
                            .count()
                    })
                    .unwrap_or_default();
                summaries.push(json!({
                    "repo": id,
                    "name": repo.get("name").cloned().unwrap_or(Value::Null),
                    "changes": changes.as_array().map_or(0, Vec::len),
                    "active_risk_flags": active_flags,
                    "verification": verification.get("status").cloned().unwrap_or(Value::Null),
                    "verification_stale": verification.get("stale").cloned().unwrap_or(Value::Null),
                    "ci_checks": checks.as_array().map_or(0, Vec::len)
                }));
            }
            if json_output {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "repos": summaries }))?
                );
            } else {
                if summaries.is_empty() {
                    println!("No repositories in review context");
                }
                for item in &summaries {
                    println!(
                        "{}: {} changes, {} active risk flags, {} CI checks, verify={}",
                        item["repo"],
                        item["changes"],
                        item["active_risk_flags"],
                        item["ci_checks"],
                        item["verification"]
                    );
                }
            }
            return Ok(());
        }
        "changes" => ("hallmark.list_changes", repo_params(opts)?),
        "diff" => ("hallmark.diff", diff_params(opts)?),
        "risk-flags" => (
            "hallmark.risk_flags",
            diff_params_with(opts, "include_suppressed")?,
        ),
        "verify-status" => ("hallmark.verify_status", verify_params(opts)?),
        "ci-status" => ("hallmark.ci_status", ci_params(opts)?),
        "since-review" => ("hallmark.what_changed_since_review", since_params(opts)?),
        "comment" => ("hallmark.comment", comment_params(opts, false)?),
        "suggest-change" => ("hallmark.suggest_change", comment_params(opts, true)?),
        "worktree-checkout" => ("hallmark.worktree_checkout", worktree_params(opts)?),
        other => {
            return Err(AgentError::InvalidRequest(format!(
                "unknown command: {other} (try --help)"
            )));
        }
    };

    let tool_result = client::call(config, method, params).await?;
    let payload = unpack(tool_result)?;
    if json_output {
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        print_summary(command, &payload);
    }
    Ok(())
}

/// Unpack the MCP tool result's structured JSON text content.
fn unpack(tool_result: Value) -> Result<Value> {
    let text = tool_result
        .pointer("/content/0/text")
        .and_then(Value::as_str)
        .ok_or_else(|| AgentError::Transport("tool result has no text content".to_owned()))?;
    serde_json::from_str(text).map_err(AgentError::from)
}

fn print_summary(command: &str, payload: &Value) {
    match payload.get("status").and_then(Value::as_str) {
        Some("approval_required") => {
            println!(
                "Approval required for {} (permission: {}, approval_id: {})",
                payload["tool"], payload["permission"], payload["approval_id"]
            );
            println!("{}", payload["message"]);
            return;
        }
        Some("permission_denied") => {
            println!("Permission denied: {}", payload["message"]);
            return;
        }
        _ => {}
    }
    match command {
        "changes" => {
            let changes = payload.as_array().map_or(0, Vec::len);
            println!("{changes} changes");
        }
        "diff" => {
            let files = payload["files"].as_array().map_or(0, Vec::len);
            println!("{files} files in diff");
        }
        "risk-flags" => {
            let flags = payload["flags"].as_array().map_or(0, Vec::len);
            println!("{flags} risk flags");
        }
        "verify-status" => {
            if payload.is_null() {
                println!("No verification recorded");
            } else {
                println!(
                    "Verification {}: status={}, stale={}",
                    payload["id"], payload["status"], payload["stale"]
                );
            }
        }
        "ci-status" => {
            let checks = payload.as_array().map_or(0, Vec::len);
            println!("{checks} CI checks");
        }
        "since-review" => {
            println!(
                "Since {:?}: {} changed files, {} risk flags",
                payload["since_review_id"],
                payload["diff"]["files"].as_array().map_or(0, Vec::len),
                payload["risk_flags"]["flags"]
                    .as_array()
                    .map_or(0, Vec::len)
            );
        }
        "comment" | "suggest-change" => {
            println!("Recorded finding {}", payload["id"]);
        }
        "worktree-checkout" => {
            println!(
                "Created review worktree {} at {}",
                payload["id"], payload["path"]
            );
        }
        _ => println!(
            "{}",
            serde_json::to_string_pretty(payload).unwrap_or_default()
        ),
    }
}

fn repo_params(opts: &Opts) -> Result<Value> {
    match opts.get("repo") {
        Some(repo) => Ok(json!({ "repo": repo })),
        None => Ok(json!({})),
    }
}

fn diff_params(opts: &Opts) -> Result<Value> {
    diff_params_with(opts, "")
}

fn diff_params_with(opts: &Opts, extra_flag: &str) -> Result<Value> {
    let mut params = json!({});
    let repo = opts.repo()?;
    params["repo"] = json!(repo);
    if let Some(change) = opts.get("change") {
        params["change"] = json!(change);
    }
    if let Some(pr) = opts.number("pr")? {
        params["pr"] = json!(pr);
    }
    if !extra_flag.is_empty() && opts.has(extra_flag) {
        params[extra_flag] = json!(true);
    }
    Ok(params)
}

fn verify_params(opts: &Opts) -> Result<Value> {
    let mut params = json!({ "repo": opts.repo()? });
    if let Some(change) = opts.get("change") {
        params["change"] = json!(change);
    }
    if opts.has("fresh-only") {
        params["fresh_only"] = json!(true);
    }
    Ok(params)
}

fn ci_params(opts: &Opts) -> Result<Value> {
    let mut params = json!({ "repo": opts.repo()? });
    if let Some(pr) = opts.number("pr")? {
        params["pr"] = json!(pr);
    }
    Ok(params)
}

fn since_params(opts: &Opts) -> Result<Value> {
    let mut params = json!({ "repo": opts.repo()? });
    if let Some(since) = opts.get("since") {
        params["since_review_id"] = json!(since);
    }
    if let Some(change) = opts.get("change") {
        params["change"] = json!(change);
    }
    Ok(params)
}

fn comment_params(opts: &Opts, with_suggestion: bool) -> Result<Value> {
    let mut params =
        json!({ "repo": opts.repo()?, "body": opts.get("body").ok_or(missing("--body"))? });
    if let Some(change) = opts.get("change") {
        params["change"] = json!(change);
    }
    if let Some(pr) = opts.number("pr")? {
        params["pr"] = json!(pr);
    }
    if let Some(path) = opts.get("path") {
        params["path"] = json!(path);
    }
    if let Some(line) = opts.number("line")? {
        params["line"] = json!(line);
    }
    if let Some(side) = opts.get("side") {
        params["side"] = json!(side);
    }
    if let Some(thread_id) = opts.get("thread-id") {
        params["thread_id"] = json!(thread_id);
    }
    if with_suggestion {
        params["suggestion"] = json!(opts.get("suggestion").ok_or(missing("--suggestion"))?);
    }
    if let Some(approval_id) = opts.get("approval-id") {
        params["approval_id"] = json!(approval_id);
    }
    Ok(params)
}

fn worktree_params(opts: &Opts) -> Result<Value> {
    let mut params = json!({ "repo": opts.repo()? });
    if let Some(pr) = opts.number("pr")? {
        params["pr"] = json!(pr);
    }
    if let Some(change) = opts.get("change") {
        params["change"] = json!(change);
    }
    if let Some(branch) = opts.get("branch") {
        params["branch"] = json!(branch);
    }
    if let Some(approval_id) = opts.get("approval-id") {
        params["approval_id"] = json!(approval_id);
    }
    Ok(params)
}

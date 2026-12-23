//! JSON-RPC 2.0 / MCP dispatcher shared by stdio and authenticated loopback sockets.
//!
//! One newline-delimited JSON message per line. Supports single requests,
//! notifications, batch arrays, `initialize`, `tools/list`, `tools/call`,
//! `shutdown`, `notifications/exit`, `ping`, and empty `resources/list` /
//! `prompts/list` (Hallmark has no chat or prompt console).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::approval::{
    ApprovalDecision, ApprovalGate, ApprovalRequest, ApprovalRequiredResult, ApprovalStore,
    InMemoryPermissionStore, PermissionStore, RequireHumanApproval, canonical_arguments,
    request_digest,
};
use crate::context::{
    CiStatusArgs, CommentArgs, DiffArgs, DiffSelector, InMemoryReviewContext, MutationKind,
    RepoArgs, ReviewContext, RiskFlagsArgs, SinceReviewArgs, VerifyStatusArgs,
    WorktreeCheckoutArgs,
};
use crate::error::{AgentError, Result};
use crate::schema::{
    MAX_LINE_BYTES, MCP_PROTOCOL_VERSION, SCHEMA_VERSION, SERVER_NAME, ToolSpec, schema_document,
    tool, tools_list, validate_arguments,
};
use crate::token::TokenStore;

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
pub const UNAUTHORIZED: i64 = -32001;
/// Idle timeout for authenticated loopback socket connections.
pub const SOCKET_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Structured MCP tool result plus Hallmark metadata.
#[derive(Clone, Debug)]
pub struct ToolInvocation {
    pub result: Value,
    pub status: &'static str,
    pub is_error: bool,
    pub approval: Option<Value>,
}

impl ToolInvocation {
    fn ok(result: Value) -> Self {
        Self {
            result,
            status: "ok",
            is_error: false,
            approval: None,
        }
    }

    fn error(code: &str, message: impl Into<String>) -> Self {
        Self {
            result: json!({ "error": { "code": code, "message": message.into() } }),
            status: "error",
            is_error: true,
            approval: None,
        }
    }
}

/// Hallmark's MCP server, independent of the underlying transport.
#[derive(Debug, Clone)]
pub struct AgentServer {
    context: Arc<dyn ReviewContext>,
    permissions: Arc<dyn PermissionStore>,
    approvals: Arc<ApprovalStore>,
    gate: Arc<dyn ApprovalGate>,
    auth: Option<Arc<TokenStore>>,
    shutdown: Arc<AtomicBool>,
}

impl Default for AgentServer {
    fn default() -> Self {
        Self::new(InMemoryReviewContext::default())
    }
}

impl AgentServer {
    /// Create a server over a review context with read-only permissions and the
    /// human approval gate by default.
    #[must_use]
    pub fn new(context: impl ReviewContext + 'static) -> Self {
        Self {
            context: Arc::new(context),
            permissions: Arc::new(InMemoryPermissionStore::new()),
            approvals: Arc::new(ApprovalStore::new()),
            gate: Arc::new(RequireHumanApproval),
            auth: None,
            shutdown: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Install a permission store (#70 extension point).
    #[must_use]
    pub fn with_permissions(mut self, permissions: Arc<dyn PermissionStore>) -> Self {
        self.permissions = permissions;
        self
    }

    /// Install an approval gate (#70 extension point).
    #[must_use]
    pub fn with_gate(mut self, gate: Arc<dyn ApprovalGate>) -> Self {
        self.gate = gate;
        self
    }

    /// Share an approval store with the host UI (#70 extension point).
    #[must_use]
    pub fn with_approvals(mut self, approvals: Arc<ApprovalStore>) -> Self {
        self.approvals = approvals;
        self
    }

    /// Require loopback token authentication on the first `initialize` request.
    #[must_use]
    pub fn with_auth(mut self, token_store: Arc<TokenStore>) -> Self {
        self.auth = Some(token_store);
        self
    }

    /// Access the approval store so the host/UI can approve pending requests.
    #[must_use]
    pub fn approvals(&self) -> &Arc<ApprovalStore> {
        &self.approvals
    }

    /// Access the permission store.
    #[must_use]
    pub fn permissions(&self) -> &Arc<dyn PermissionStore> {
        &self.permissions
    }

    /// Whether token authentication is required.
    #[must_use]
    pub fn requires_auth(&self) -> bool {
        self.auth.is_some()
    }

    /// Whether a `shutdown` request was received.
    #[must_use]
    pub fn is_shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    /// Handle one raw NDJSON line. Returns `None` for notifications (no response).
    /// `authenticated` is per-connection state; on authenticated transports the
    /// first message must be `initialize` carrying `params.auth.token`.
    pub async fn handle_raw(&self, raw: &str, authenticated: &mut bool) -> Option<String> {
        match self.handle_message(raw, authenticated).await {
            RawOutcome::Response(Some(response)) => Some(response),
            RawOutcome::Response(None) | RawOutcome::Exit => None,
        }
    }

    /// Handle one raw NDJSON line, distinguishing session exit from a notification.
    pub async fn handle_message(&self, raw: &str, authenticated: &mut bool) -> RawOutcome {
        let value: Value = match serde_json::from_str(raw) {
            Ok(value) => value,
            Err(err) => {
                return RawOutcome::Response(Some(
                    error_response(None, PARSE_ERROR, format!("parse error: {err}")).to_string(),
                ));
            }
        };
        match value {
            Value::Array(batch) => {
                if batch.is_empty() {
                    return RawOutcome::Response(Some(
                        error_response(None, INVALID_REQUEST, "empty batch").to_string(),
                    ));
                }
                if self.auth.is_some() && !*authenticated {
                    return RawOutcome::Response(Some(
                        error_response(None, UNAUTHORIZED, "authentication required").to_string(),
                    ));
                }
                let mut responses = Vec::new();
                for item in batch {
                    match self.handle_single(item, authenticated).await {
                        SingleOutcome::Response(Some(response)) => responses.push(response),
                        SingleOutcome::Response(None) => {}
                        SingleOutcome::Exit => return RawOutcome::Exit,
                    }
                }
                RawOutcome::Response(if responses.is_empty() {
                    None
                } else {
                    Some(Value::Array(responses).to_string())
                })
            }
            single => match self.handle_single(single, authenticated).await {
                SingleOutcome::Response(response) => {
                    RawOutcome::Response(response.map(|v| v.to_string()))
                }
                SingleOutcome::Exit => RawOutcome::Exit,
            },
        }
    }

    async fn handle_single(&self, value: Value, authenticated: &mut bool) -> SingleOutcome {
        let id = value.get("id").cloned();
        let object = match value.as_object() {
            Some(obj) => obj,
            None => {
                return SingleOutcome::Response(Some(error_response(
                    id,
                    INVALID_REQUEST,
                    "request must be an object",
                )));
            }
        };
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return SingleOutcome::Response(Some(error_response(
                id,
                INVALID_REQUEST,
                "jsonrpc must be '2.0'",
            )));
        }
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            return SingleOutcome::Response(Some(error_response(
                id,
                INVALID_REQUEST,
                "missing method",
            )));
        };
        let params = object.get("params").cloned().unwrap_or(Value::Null);
        if !matches!(params, Value::Null | Value::Object(_) | Value::Array(_)) {
            return SingleOutcome::Response(Some(error_response(
                id,
                INVALID_REQUEST,
                "invalid params",
            )));
        }

        // Authenticated loopback connections must start with an authenticated initialize.
        if let Some(auth) = &self.auth
            && !*authenticated
        {
            let token = params.pointer("/auth/token").and_then(Value::as_str);
            let valid = method == "initialize"
                && token.is_some_and(|text| auth.verify(text).unwrap_or(false));
            if valid {
                *authenticated = true;
            } else {
                return SingleOutcome::Response(Some(error_response(
                    id,
                    UNAUTHORIZED,
                    "authentication required",
                )));
            }
        }

        let result = match method {
            "initialize" => Ok(self.initialize_response(params)),
            "notifications/initialized" | "notifications/cancelled" => {
                return SingleOutcome::Response(None);
            }
            // `notifications/exit` ends only this session/connection; other socket
            // clients keep their sessions. For stdio it ends the process cleanly.
            "notifications/exit" => return SingleOutcome::Exit,
            "ping" => Ok(json!({})),
            "shutdown" => {
                self.shutdown.store(true, Ordering::SeqCst);
                Ok(json!({}))
            }
            "tools/list" => Ok(tools_list(Some(&self.context.capabilities().await))),
            "tools/call" => match ToolsCallParams::deserialize(&params) {
                Ok(call) => match self.call_tool(&call.name, call.arguments).await {
                    Ok(invocation) => Ok(mcp_tool_result(invocation)),
                    Err(err) => Err((INVALID_PARAMS, err.to_string())),
                },
                Err(err) => Err((INVALID_PARAMS, format!("invalid tools/call params: {err}"))),
            },
            "resources/list" => Ok(json!({ "resources": [] })),
            "resources/templates/list" => Ok(json!({ "resourceTemplates": [] })),
            "prompts/list" => Ok(json!({ "prompts": [] })),
            _ => Err((METHOD_NOT_FOUND, format!("method not found: {method}"))),
        };

        SingleOutcome::Response(id.map(|id| match result {
            Ok(value) => success_response(id, value),
            Err((code, message)) => error_response(Some(id), code, message),
        }))
    }

    fn initialize_response(&self, params: Value) -> Value {
        let transport = if self.auth.is_some() {
            "loopback-socket"
        } else {
            "stdio"
        };
        let mut result = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {
                "tools": { "listChanged": false },
                "experimental": {
                    "hallmark": {
                        "schemaVersion": SCHEMA_VERSION,
                        "transport": transport,
                        "authenticated": self.auth.is_some()
                    }
                }
            },
            "serverInfo": { "name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION") },
            "instructions": "Hallmark is a review surface, not a chat console. Use hallmark.* tools to inspect diffs, risk flags, CI/verify status and to submit structured review findings."
        });
        if let Some(version) = params.pointer("/protocolVersion").and_then(Value::as_str)
            && version == MCP_PROTOCOL_VERSION
        {
            result["protocolVersion"] = json!(version);
        }
        result
    }

    /// Dispatch one `tools/call` to the versioned catalog.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<ToolInvocation> {
        let Some(spec) = tool(name) else {
            return Err(AgentError::InvalidRequest(format!("unknown tool: {name}")));
        };
        if let Err(message) = validate_arguments(spec, &arguments) {
            return Ok(ToolInvocation::error("invalid_arguments", message));
        }
        if spec.access == crate::schema::Access::Mutate {
            self.call_mutating(spec, &arguments).await
        } else {
            self.call_read_only(spec, &arguments).await
        }
    }

    async fn call_read_only(&self, spec: &ToolSpec, args: &Value) -> Result<ToolInvocation> {
        let result = match spec.name {
            "hallmark.schema" => schema_document(),
            "hallmark.list_repos" => serde_json::to_value(self.context.list_repos().await?)?,
            "hallmark.list_changes" => {
                let args: RepoArgs = serde_json::from_value(args.clone())?;
                serde_json::to_value(
                    self.context
                        .list_changes(&hallmark_core::RepoId(args.repo))
                        .await?,
                )?
            }
            "hallmark.diff" => {
                let args: DiffArgs = serde_json::from_value(args.clone())?;
                let selector = DiffSelector::from_args(&args.repo, args.change.as_deref(), args.pr);
                serde_json::to_value(self.context.diff(&selector).await?)?
            }
            "hallmark.risk_flags" | "hallmark.review_flags" => {
                let args: RiskFlagsArgs = serde_json::from_value(args.clone())?;
                let selector = DiffSelector::from_args(&args.repo, args.change.as_deref(), args.pr);
                serde_json::to_value(
                    self.context
                        .risk_flags(&selector, args.include_suppressed.unwrap_or(false))
                        .await?,
                )?
            }
            "hallmark.verify_status" => {
                let args: VerifyStatusArgs = serde_json::from_value(args.clone())?;
                let selector = DiffSelector::from_args(&args.repo, args.change.as_deref(), None);
                serde_json::to_value(
                    self.context
                        .verify_status(&selector, args.fresh_only.unwrap_or(false))
                        .await?,
                )?
            }
            "hallmark.ci_status" => {
                let args: CiStatusArgs = serde_json::from_value(args.clone())?;
                serde_json::to_value(
                    self.context
                        .ci_status(&hallmark_core::RepoId(args.repo), args.pr)
                        .await?,
                )?
            }
            "hallmark.what_changed_since_review" => {
                let args: SinceReviewArgs = serde_json::from_value(args.clone())?;
                serde_json::to_value(self.context.what_changed_since_review(&args).await?)?
            }
            _ => {
                return Err(AgentError::InvalidRequest(format!(
                    "unknown tool: {}",
                    spec.name
                )));
            }
        };
        Ok(ToolInvocation::ok(result))
    }

    async fn call_mutating(&self, spec: &ToolSpec, args: &Value) -> Result<ToolInvocation> {
        let permission = spec
            .permission
            .ok_or_else(|| AgentError::InvalidRequest("tool has no permission".to_owned()))?;
        let repo = args
            .get("repo")
            .and_then(Value::as_str)
            .ok_or_else(|| AgentError::InvalidRequest("missing repo".to_owned()))?;
        let repo_id = hallmark_core::RepoId(repo.to_owned());
        let canonical = canonical_arguments(args);
        let request = ApprovalRequest {
            tool: spec.name.to_owned(),
            repo: repo_id.clone(),
            permission,
            request_digest: request_digest(&canonical),
            arguments: canonical,
        };

        if !self.permissions.allows(&repo_id, permission) {
            let result = json!({
                "status": "permission_denied",
                "tool": spec.name,
                "repo": repo_id,
                "permission": permission,
                "message": format!(
                    "'{}' is not granted for repository '{}'; a person must enable it first",
                    permission.as_str(), repo_id.0
                )
            });
            return Ok(ToolInvocation {
                result,
                status: "permission_denied",
                is_error: true,
                approval: None,
            });
        }

        let approval_id = args
            .get("approval_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(id) = approval_id {
            self.approvals.verify_and_consume(&id, &request)?;
        } else {
            match self.gate.decide(&request, &self.approvals) {
                ApprovalDecision::Approved => {}
                ApprovalDecision::ApprovalRequired { approval_id } => {
                    let required = ApprovalRequiredResult::new(&request, approval_id);
                    let result = serde_json::to_value(&required)?;
                    return Ok(ToolInvocation {
                        approval: Some(result.clone()),
                        result,
                        status: "approval_required",
                        is_error: false,
                    });
                }
                ApprovalDecision::Denied { reason } => {
                    return Ok(ToolInvocation {
                        result: json!({
                            "status": "permission_denied",
                            "tool": spec.name,
                            "repo": repo_id,
                            "permission": permission,
                            "message": reason
                        }),
                        status: "permission_denied",
                        is_error: true,
                        approval: None,
                    });
                }
            }
        }

        let result = match spec.name {
            "hallmark.comment" | "hallmark.suggest_change" => {
                let args: CommentArgs = serde_json::from_value(args.clone())?;
                let kind = if spec.name == "hallmark.suggest_change" {
                    MutationKind::SuggestChange
                } else {
                    MutationKind::Comment
                };
                serde_json::to_value(self.context.submit_comment(&args, kind).await?)?
            }
            "hallmark.worktree_checkout" | "hallmark.checkout_pr_in_worktree" => {
                let args: WorktreeCheckoutArgs = serde_json::from_value(args.clone())?;
                serde_json::to_value(self.context.checkout_in_worktree(&args).await?)?
            }
            _ => {
                return Err(AgentError::InvalidRequest(format!(
                    "unknown tool: {}",
                    spec.name
                )));
            }
        };
        Ok(ToolInvocation::ok(result))
    }

    /// Serve NDJSON JSON-RPC on stdio (no idle timeout: an agent may think for a while).
    pub async fn serve_connection<R, W>(&self, reader: R, writer: W) -> Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        self.serve_connection_with_idle_timeout(reader, writer, None)
            .await
    }

    /// Serve NDJSON JSON-RPC on a loopback socket with a bounded idle timeout so
    /// a stalled peer cannot hold a connection (or a named pipe instance) open.
    pub async fn serve_socket_connection<R, W>(&self, reader: R, writer: W) -> Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        self.serve_connection_with_idle_timeout(reader, writer, Some(SOCKET_IDLE_TIMEOUT))
            .await
    }

    async fn serve_connection_with_idle_timeout<R, W>(
        &self,
        mut reader: R,
        mut writer: W,
        idle_timeout: Option<std::time::Duration>,
    ) -> Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut line = Vec::new();
        let mut authenticated = self.auth.is_none();
        loop {
            line.clear();
            let read = reader.read_until(b'\n', &mut line);
            let n = match idle_timeout {
                Some(duration) => match tokio::time::timeout(duration, read).await {
                    Ok(result) => result?,
                    Err(_) => break,
                },
                None => read.await?,
            };
            if n == 0 {
                break;
            }
            if line.len() > MAX_LINE_BYTES {
                self.write_bounded(
                    &mut writer,
                    &error_response(None, PARSE_ERROR, "message exceeds size limit").to_string(),
                    idle_timeout,
                )
                .await?;
                break;
            }
            let Ok(text) = std::str::from_utf8(&line) else {
                self.write_bounded(
                    &mut writer,
                    &error_response(None, PARSE_ERROR, "message is not valid UTF-8").to_string(),
                    idle_timeout,
                )
                .await?;
                break;
            };
            match self.handle_message(text, &mut authenticated).await {
                RawOutcome::Exit => break,
                RawOutcome::Response(Some(response)) => {
                    let unauthorized = response.contains(&format!("\"code\":{UNAUTHORIZED}"));
                    self.write_bounded(&mut writer, &response, idle_timeout)
                        .await?;
                    if unauthorized {
                        break;
                    }
                }
                RawOutcome::Response(None) => {}
            }
            if self.is_shutting_down() {
                break;
            }
        }
        Ok(())
    }

    async fn write_bounded<W: AsyncWrite + Unpin>(
        &self,
        writer: &mut W,
        response: &str,
        idle_timeout: Option<std::time::Duration>,
    ) -> Result<()> {
        let write = write_message(writer, response);
        match idle_timeout {
            Some(duration) => match tokio::time::timeout(duration, write).await {
                Ok(result) => result,
                Err(_) => Err(AgentError::Transport("socket write timed out".to_owned())),
            },
            None => write.await,
        }
    }

    /// Serve MCP JSON-RPC over process stdin/stdout until EOF or shutdown.
    pub async fn serve_stdio(&self) -> Result<()> {
        let reader = BufReader::new(tokio::io::stdin());
        let writer = tokio::io::stdout();
        self.serve_connection(reader, writer).await
    }
}

/// Outcome of dispatching one JSON-RPC message on a connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RawOutcome {
    /// A response to send (or `None` for a notification).
    Response(Option<String>),
    /// The client requested `notifications/exit`; close this session only.
    Exit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SingleOutcome {
    Response(Option<Value>),
    Exit,
}

#[derive(Deserialize)]
struct ToolsCallParams {
    name: String,
    #[serde(default)]
    arguments: Value,
}

fn mcp_tool_result(inv: ToolInvocation) -> Value {
    let mut meta = json!({
        "schemaVersion": SCHEMA_VERSION,
        "status": inv.status
    });
    if let Some(approval) = inv.approval {
        meta["approval"] = approval;
    }
    let text = serde_json::to_string_pretty(&inv.result).unwrap_or_default();
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": inv.is_error,
        "_meta": { "hallmark": meta }
    })
}

fn success_response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_response(id: Option<Value>, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.unwrap_or(Value::Null),
        "error": { "code": code, "message": message.into() }
    })
}

async fn write_message<W: AsyncWrite + Unpin>(writer: &mut W, message: &str) -> Result<()> {
    writer.write_all(message.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

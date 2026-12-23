# Hallmark agent protocol (schema version 1.0.0)

This document specifies the versioned JSON-RPC 2.0 / MCP tool schema exposed by
`crates/hallmark-agent` and consumed by the `hallmark` CLI. See
[ADR 0005](adr/0005-agent-review-interface.md) for the transport and approval
design.

## Transport

- **stdio (`hallmark mcp`)**: newline-delimited UTF-8 JSON on stdin/stdout;
  stdout carries protocol messages only.
- **loopback socket (`hallmark serve`)**: Unix domain socket (Linux/macOS),
  Windows named pipe, or optional `127.0.0.1` / `::1` TCP with mandatory token
  authentication. The first message must be `initialize` with
  `params.auth.token`. Never binds to `0.0.0.0`.

## JSON-RPC envelope

Standard JSON-RPC 2.0 (`jsonrpc: "2.0"`, `id`, `method`, `params`, `result`,
`error`). Errors use `-32700` parse error, `-32600` invalid request, `-32601`
method not found, `-32602` invalid params, `-32603` internal error and `-32001`
unauthorized. Notifications have no `id` and receive no response. Batch arrays
are supported.

`initialize` result includes `protocolVersion` (`2025-06-18`),
`capabilities.tools`, `capabilities.experimental.hallmark.schemaVersion`
(`1.0.0`), and `serverInfo`. `prompts/list` and `resources/list` return empty
lists: Hallmark has no chat or prompt console.

`tools/list` returns tool descriptors with MCP `annotations` and
`_meta.hallmark = { "access": "read" | "mutate", "permission": ..., "requiredCapabilities": [...] }`.

`tools/call` returns MCP tool results with one pretty-printed JSON text content
item and `_meta.hallmark = { "schemaVersion": "1.0.0", "status": ..., "approval": ... }`.
`status` is `"ok"`, `"approval_required"` or `"permission_denied"`.

## Tools (schema version 1.0.0)

Exact `inputSchema` objects are generated from `crates/hallmark-agent/src/schema.rs`
and are also available at runtime through `hallmark.schema`.

| Tool | Required arguments | Optional arguments | Access / permission |
|---|---|---|---|
| `hallmark.schema` | — | — | read |
| `hallmark.list_repos` | — | — | read |
| `hallmark.list_changes` | `repo` | — | read |
| `hallmark.diff` | `repo` | `change`, `pr` | read |
| `hallmark.risk_flags` | `repo` | `change`, `pr`, `include_suppressed` | read |
| `hallmark.review_flags` | `repo` | `change`, `pr`, `include_suppressed` | read (alias) |
| `hallmark.verify_status` | `repo` | `change`, `fresh_only` | read |
| `hallmark.ci_status` | `repo` | `pr` | read |
| `hallmark.what_changed_since_review` | `repo` | `since_review_id`, `change` | read |
| `hallmark.comment` | `repo`, `body` | `change`, `pr`, `path`, `line`, `side`, `thread_id`, `approval_id` | mutate / `comment` |
| `hallmark.suggest_change` | `repo`, `body`, `path`, `line`, `suggestion` | `change`, `pr`, `side`, `thread_id`, `approval_id` | mutate / `suggest_change` |
| `hallmark.worktree_checkout` | `repo` | `pr`, `change`, `branch`, `approval_id` | mutate / `worktree_checkout` |
| `hallmark.checkout_pr_in_worktree` | `repo` | `pr`, `change`, `branch`, `approval_id` | mutate / `worktree_checkout` (alias) |

Mutating calls are blocked until the repo grants the named permission **and** a
human approves the exact request. The first call returns
`{ "status": "approval_required", "approval_id": ..., "request_digest": ... }`;
retry with the identical arguments plus `approval_id` after approval.

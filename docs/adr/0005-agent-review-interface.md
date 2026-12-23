# ADR 0005: Agent review interface — MCP over stdio and authenticated loopback socket

- Status: Accepted (M6, issues #65 and #66)
- Date: 2026-12-22
- Crates: `crates/hallmark-agent`, `crates/hallmark-cli`

## Context

M6 connects coding agents and the `hallmark` CLI to Hallmark's review surface.
Per [docs/PLAN.md](../PLAN.md), Hallmark has **no chat or prompt console**: agents
are treated as another reviewer. They consume review context (diffs, hunks, risk
flags, verify/CI status, "what changed since my last review") and submit
structured findings (inline comments and suggested changes) into the same review
UI humans use. Agents never push, merge or force-push on a person's behalf.

We need a local interface that works for desktop-hosted agents, standalone CLI
invocation and local automation on Linux, macOS and Windows, without inventing a
custom wire protocol or exposing an unauthenticated network listener.

## Decision

### Transports and framing

- **MCP JSON-RPC 2.0 over stdio** (`hallmark mcp`, or `hallmark-agent-mcp`):
  one JSON message per line (NDJSON), UTF-8, no logging to stdout. Intended for
  local agents launched by a desktop app or editor. Supports `initialize`,
  `notifications/initialized`, `ping`, `tools/list`, `tools/call`,
  `resources/list`, `prompts/list`, `shutdown` and `notifications/exit`, plus
  notifications and JSON-RPC batch requests. `prompts/list` is intentionally
  empty: Hallmark is a review surface, not a prompt console.
- **Authenticated loopback local socket** for the desktop app, `hallmark` CLI
  and local agents that outlive a single stdio session:
  - Linux/macOS: Unix domain socket, created in a `0700` directory with `0600`
    permissions (default `$XDG_RUNTIME_DIR/hallmark/agent.sock`, falling back to
    a per-uid temp directory). Stale socket files are only removed when they are
    actually sockets.
  - Windows: named pipe `\\.\pipe\hallmark-agent` (per-user suffix when
    configured).
  - Optional TCP: **loopback only**, `127.0.0.1` or `::1` with an ephemeral or
    explicitly configured loopback port. `SocketAddr`s that are not loopback
    (in particular `0.0.0.0` and `::`) are rejected at construction time.
- Both socket transports use the same NDJSON JSON-RPC 2.0 dispatcher as stdio,
  so there is no custom wire protocol. The first message on an accepted socket
  must be `initialize` with `params.auth.token` equal to the current token;
  other methods are rejected with JSON-RPC `-32001` (unauthorized) and the
  connection is closed on a bad token. After authentication the session is a
  normal MCP session.

### Review-centric tool surface

All tools are namespaced `hallmark.*` and generated from one versioned catalog
(`crates/hallmark-agent/src/schema.rs`, schema version `1.0.0`). `tools/list`
advertises MCP `annotations` (`readOnlyHint`, `destructiveHint`,
`idempotentHint`) and `_meta.hallmark` permission/capability metadata.
`hallmark.schema` returns the full catalog with its version.

| Tool | Access | Permission | Purpose |
|---|---|---|---|
| `hallmark.schema` | read | — | Versioned tool schema and capability catalog |
| `hallmark.list_repos` | read | — | Repositories in the review context and their capabilities |
| `hallmark.list_changes` | read | — | Changes (working copy, staged, unstaged, commits) for a repo |
| `hallmark.diff` | read | — | `hallmark_core::Diff` (file → hunk → line) for a change or PR |
| `hallmark.risk_flags` | read | — | `hallmark_review::risk::RiskReport` for a diff |
| `hallmark.review_flags` | read | — | Alias of `hallmark.risk_flags` (issue #65 terminology) |
| `hallmark.verify_status` | read | — | `hallmark_review::verify::Verification` and staleness |
| `hallmark.ci_status` | read | — | `hallmark_core::CheckRun` list for a PR |
| `hallmark.what_changed_since_review` | read | — | Diff + risk flags since the last recorded review |
| `hallmark.comment` | mutate | `comment` | Record an inline review finding (`Comment`) |
| `hallmark.suggest_change` | mutate | `suggest_change` | Record a suggested change (`Comment.suggestion`) |
| `hallmark.worktree_checkout` | mutate | `worktree_checkout` | Create/record a review worktree for a PR or change |
| `hallmark.checkout_pr_in_worktree` | mutate | `worktree_checkout` | Alias of `hallmark.worktree_checkout` |

Read-only tools work by default. Every mutating tool declares its required
permission in `tools/list` and in the structured tool result.

### Loopback-only and authentication rules

- `LoopbackConfig::validate` rejects any non-loopback bind address; the bind is
  re-checked against `local_addr()` after creation. No listener ever binds to
  `0.0.0.0` or `::`.
- Tokens are 32 bytes from the OS CSPRNG (`rand`), encoded as 64 lowercase hex
  characters, wrapped in `SecretToken` (`Zeroizing<String>`, redacted `Debug`,
  no `Display`/`Serialize`) and stored in the OS keyring via
  `hallmark_forge::credentials` (service `dev.hallmark.agent`). Tokens are never
  written to logs, fixtures or domain types. For headless automation, a token
  can be supplied through a `0600` token file or the `HALLMARK_AGENT_TOKEN`
  environment variable.
- Starting a listener rotates its token: a fresh token replaces the keyring
  entry, invalidating the previous token. Verification compares fixed-length
  byte arrays in constant time (no early exit).
- Socket file permissions are `0600` (Unix) and the parent directory `0700`.
  Message lines are capped (1 MiB) to bound memory use.

### Approval extension point for #70

`PermissionStore` (default `InMemoryPermissionStore`) holds per-repo granted
permissions (`RepoId → Set<Permission>`); nothing is granted by default.
`ApprovalGate` decides whether a permitted mutation may run:

```rust
pub trait ApprovalGate: Send + Sync + fmt::Debug {
    fn decide(&self, request: &ApprovalRequest) -> ApprovalDecision;
}
```

With `RequireHumanApproval` (the production default), the first call to a
mutating tool returns a structured, non-error result:

```json
{
  "status": "approval_required",
  "tool": "hallmark.comment",
  "repo": "repo-1",
  "permission": "comment",
  "approval_id": "<random 64-hex id>",
  "request_digest": "<digest of canonical arguments>",
  "message": "Human approval required before posting an inline review finding."
}
```

No mutation is applied and nothing is sent to a forge. The pending approval
stores the exact canonical request bytes; a human (via the UI/permission gate
landing in #70) approves that `approval_id`. The agent may then retry the
identical tool call with `params.approval_id` set — the server verifies the id,
the approved flag and exact request byte equality before executing once, then
consumes the approval. This makes approvals single-use and bound to the exact
payload, and lets #67–#70 layer annotations, provenance, checkpoints and
persisted per-repo permission policies without changing the transport or tool
schemas.

## Testing

- Unit: catalog/schema versioning, JSON-RPC request/response parsing, error
  codes, permission and approval state machine, token generation/rotation and
  constant-time comparison, loopback address rejection, risk/verify/since-review
  projections over `hallmark_core` and `hallmark_review` types.
- Contract: scripted JSON-RPC client driving initialize → tools/list →
  tools/call for every tool, including approval-required and approved mutations,
  notifications, batch requests and shutdown.
- E2E: real child processes over stdin/stdout pipes for stdio MCP; real Unix
  sockets, Windows named pipes and loopback TCP for the socket transport, with
  auth rejection and token rotation checks; `hallmark` CLI subcommands driven
  against a live loopback listener on Linux, macOS and Windows in CI.

## Consequences

- Positive: one JSON vocabulary (`hallmark-core`, `hallmark-review`) across UI,
  CLI and agents; no custom wire protocol; loopback-only authenticated listeners;
  mutations are inert until a person grants both repo permission and approval.
- Negative: the in-memory review context is a projection owned by the host app
  until M6 wires live backend/forge subscriptions; CLI and agents therefore see
  the snapshot the app or fixture supplies, which keeps the protocol testable
  without live forge credentials.

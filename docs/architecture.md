# Architecture

Hallmark is a Rust workspace (`edition = 2024`, Rust 1.100.1) for reviewing changes: your own
before you push, other people's pull/merge requests, and work produced by coding agents. The UI
is built with [Rune](https://github.com/anomalyco/rune), pinned to one exact `dev` revision.
See [docs/PLAN.md](PLAN.md) for the milestone plan, [docs/user-guide.md](user-guide.md) for the
end-user workflow, and [docs/adr/](adr/README.md) for the decisions behind the design.

## Guiding principles

1. **One review vocabulary.** Every visual surface (working copy, commit history, PR/MR, agent
   finding) is expressed with the same `Diff > FileDiff > Hunk > DiffLine`, `Change`, `Comment`
   and `Operation` types from `hallmark-core`.
2. **Explicit capabilities.** `VcsBackend` and `ForgeProvider` expose named capability flags;
   the UI reads them to hide or adapt actions rather than branching on a backend's name.
3. **Never block a UI frame.** Reads and writes run on off-thread task pools (`rune::task::spawn`
   / `serve`, `ProcessPool`, `reqwest`); filesystem events are debounced and delivered through a
   `Waker`. No repository or network I/O happens inside `view`.
4. **No hidden side effects.** `detect` is read-only, `.jj/` is never created without consent,
   credentials live only in the OS keyring, and agent mutations require per-repo permission plus
   human approval. See [SECURITY.md](../SECURITY.md).

## Workspace crates

| Crate | Responsibility | Key modules / types |
|---|---|---|
| `hallmark-core` | Shared, JSON-serializable domain model, opaque IDs, diff invariants, capability sets and backend traits | `Diff`, `FileDiff`, `Hunk`, `DiffLine`, `Repo`, `Change`, `Branch`, `Bookmark`, `Worktree`, `Operation`, `Conflict`, `PullRequest`, `Comment`, `CheckRun`, `VcsCapabilities`, `ForgeCapabilities`, `VcsBackend`, `ForgeProvider` |
| `hallmark-git` | Git backend: `gix` for in-process reads, `git` CLI for writes through a bounded process pool | `GitBackend`, `ProcessPool`, `Status`, `Staging` / `PartialStaging`, `StashManager`, `RepoRegistry`, `RepoWatcher`, `Sync`, `branch`, `commit`, `history` |
| `hallmark-jj` | First-class, opt-in Jujutsu backend behind the same `VcsBackend` trait; never creates `.jj/` implicitly | `JjBackend`, `JjCli`, `DetectionReport` / `ColocationApproval`, `gix_reads`, `diff`, `bookmarks`, `history_edit` (split/squash/absorb), `undo`, `conflict`, `template` |
| `hallmark-forge` | `ForgeProvider` implementations and direct-API clients for GitHub (REST + GraphQL), GitLab, Forgejo and Gitea; shared HTTP, credentials, auth, account mapping and unified inbox | `ForgeHttpClient`, `CredentialStore` / `OsCredentialStore`, `ForgeCredentials`, `GitHubDeviceFlow`, `GhImporter`, `glab_import`, `tea_import`, `AccountStore`, `unified_inbox`, `github`, `gitlab`, `forgejo`, `gitea` |
| `hallmark-review` | Risk flags, suppression rules, "did the tests actually run" verification runner and "since last review" anchors | `RiskEngine`, `RiskConfig`, `RuleSet`, `FlagKind`, `VerifyConfig`, `VerifyRunner` |
| `hallmark-agent` | Review-centric agent integration: MCP server over stdio, authenticated loopback socket (Unix socket / Windows named pipe), per-repo permissions and checkpoints. *Stub in M0; planned for M6.* | `NAME` (planned: MCP, local socket, permissions, checkpoints) |
| `hallmark-cli` | `hallmark` command-line entry point. *Version/status stub in M0; planned CLI commands for M6.* | `main` |
| `hallmark-app` | Rune desktop UI: window shell, command palette, keybindings, Changes view, diff viewer, History view, pre-push Review view, headless test harness | `State`, `CommandRegistry`, `Keymap`, `default_commands`, `changes`, `diff_view`, `history`, `pre_push`, `shell`, `syntax`, `word_diff` |
| `hallmark-test` | Shared fixtures and test harness: scripted real `git` / `jj` repos, `proptest` strategies, headless Rune driver | `GitFixture`, `jj` fixtures, `strategy`, `headless::HeadlessApp` |
| `hallmark-conformance` | One backend-agnostic `VcsBackend` conformance suite plus fixed-seed `proptest` configuration used by both Git and jj | `run_all`, `ConformanceHooks`, `ConformanceReport`, `pbt` |

`Cargo.toml` pins shared dependencies in `[workspace.dependencies]`; every Rune dependency
inherits a single `(git URL, rev)` pair enforced by `scripts/check_rune_pins.py`
([ADR 0001](adr/0001-rune-platform.md), [CONTRIBUTING.md](../CONTRIBUTING.md)).

## Core traits and capabilities

Both traits are `async_trait`, object-safe (`&dyn VcsBackend`, `&dyn ForgeProvider`),
`Send + Sync`, and return owned values so futures can run on Rune's off-thread task pool
([ADR 0002](adr/0002-domain-model.md)).

- `VcsBackend` covers detection/open/init/refresh, worktrees, changes and diffs, branches and
  bookmarks, operations, conflicts, hunk staging/unstaging, commit, undo, conflict resolution,
  push and fetch. `supports(&[VcsCapability])` checks capability flags; calling a method whose
  capability is absent returns `CoreError::UnsupportedCapability`.
- `ForgeProvider` covers `current_user`, PR listing/detail, comments, posting comments, submitting
  reviews, check runs and check logs. `supports(&[ForgeCapability])` guards provider-specific
  actions such as resolvable threads, suggested changes or CI logs.

Capabilities are named booleans (`VcsCapabilities`, `ForgeCapabilities`) with a matching enum
(`VcsCapability`, `ForgeCapability`), `#[serde(default, deny_unknown_fields)]` and reference
profiles `git()` / `jj()` and `github()` / `gitlab()` / `forgejo()` / `gitea()`.

| Capability group | Git | jj | Why the UI cares |
|---|---|---|---|
| `staging_index`, `partial_staging`, `stash`, `reflog`, `rerere`, `pull`, `submodules` | yes | no | Git's index and stash workflows; hidden for jj |
| `working_copy_change`, `bookmarks`, `op_log`, `split`, `absorb`, `colocated`, `first_class_conflicts` | no | yes | jj's mutable `@`, op-log undo and first-class conflicts |
| `branches` | yes | no | Git branches vs jj bookmarks |
| `undo`, `rebase`, `squash`, `cherry_pick`, `worktrees`, `conflict_markers`, `push`, `fetch` | yes | yes | Shared baseline with different implementations |

| Forge capability | GitHub | GitLab | Forgejo / Gitea |
|---|---|---|---|
| Terminology | `pull_requests` | `merge_requests` | `pull_requests` |
| `inline_comments`, `approvals`, `ci_status`, `worktree_checkout` | yes | yes | yes |
| `review_threads`, `resolve_threads`, `suggested_changes`, `ci_logs` | yes | yes | no (conservative baseline) |
| `request_changes`, `cross_repo_prs` | yes | no | yes |
| `graphql` | yes | no | no |

Forgejo (including Codeberg) and Gitea share a deliberately conservative baseline that can be
refined per provider after live verification.

## Data flow

```
                        ┌────────────────────────────────────────────┐
                        │ hallmark-app (Rune UI, off-thread tasks)   │
                        │ shell · CommandRegistry · Changes · Diff   │
                        │ History · Pre-push Review                  │
                        └───┬──────────┬──────────┬──────────┬───────┘
                            │          │          │          │
             VcsBackend     │          │          │          │  ForgeProvider
        ┌───────────────────┘          │          │          └──────────────────┐
        ▼                              ▼          ▼                             ▼
┌──────────────────────┐   ┌────────────────────────────┐   ┌──────────────────────────┐
│ hallmark-git         │   │ hallmark-review            │   │ hallmark-forge           │
│ gix reads            │   │ risk flags · verify runner │   │ ForgeHttpClient (reqwest)│
│ git CLI writes via   │   │ "since last review"        │   │ REST + GraphQL · cache   │
│ ProcessPool          │   └─────────────┬──────────────┘   │ OS keyring credentials   │
│ RepoWatcher (inotify/│                 │                  │ accounts / auth          │
│ FSEvents/RDCW)       │                 ▼                  └────────────┬─────────────┘
└──────┬───────────────┘   configured test command                        │ direct API
       │                  (real exit code + output)                       ▼
       │                                                        GitHub / GitLab /
       │ VcsBackend                                             Forgejo / Gitea
       ▼
┌──────────────────────┐
│ hallmark-jj (opt-in) │  jj CLI (explicit argv) + gix reads for colocated Git metadata
└──────────────────────┘

                       ┌───────────────────────────────────────────┐
                       │ hallmark-agent (M6, planned)              │
                       │ MCP stdio + authenticated loopback socket│
                       │ findings → inline comments / suggestions │
                       │ own worktree + checkpoints + approval    │
                       └─────────────────┬─────────────────────────┘
                                         │ serializes the same hallmark-core types
                                         ▼
                                    coding agents
```

### Local Git (`hallmark-git`)

- **Reads** use `gix` in-process: repository open/detection, status (`status_at` targets low
  latency), revwalk and visual commit graph, trees and blob diffs. A native `RepoWatcher`
  (`inotify` on Linux, `FSEvents` on macOS, `ReadDirectoryChangesW` on Windows) debounces
  `.git/` changes and wakes the UI.
- **Writes** spawn the `git` CLI with explicit argument vectors through a bounded `ProcessPool`
  with cancellation and progress streaming, so writes are serialized and never run on the UI
  thread. This covers whole-file and hunk/line staging (`git apply --cached` on synthesized
  patches), commit/amend/signing, branch switch with auto-stash, push/pull/fetch with
  ahead/behind counts, reflog-based plain-language undo, worktrees, and conflict resolution
  including `rerere`. See [ADR 0001](adr/0001-rune-platform.md) (Windows file-handling note)
  and [ADR 0002](adr/0002-domain-model.md) (Git mapping).
- The working tree produces two synthetic `Change` values (`Unstaged` and `Staged`) so the
  Changes view shows one diff across both states.

### Jujutsu (`hallmark-jj`)

- `detect` is read-only: it detects an existing `.jj/` and presents an explicit colocation
  approval prompt before Hallmark ever initializes jj.
- Reads combine `gix` for colocated Git remotes/HEAD with `jj` CLI commands using jj 0.48.0
  JSON templates (`jj log`, `jj diff --git`, `jj op log`, `jj bookmark list`).
- Writes use a bounded `jj` CLI runner with explicit argv: bookmarks, split/squash/absorb,
  operation-log undo (`jj op restore`), first-class conflicts and workspaces.
- `@` maps to a single `WorkingCopy` change with `is_working_copy = true`; there is no index,
  so `stage_hunks` / `unstage_hunks` return `UnsupportedCapability` and the UI hides staging
  controls.

### Forges (`hallmark-forge`)

- All providers call the forge's HTTP API directly; `gh`, `glab` and `tea` are used only for
  one-time user-initiated credential import, never as runtime dependencies.
- `ForgeHttpClient` provides one conditional ETag/Last-Modified cache, normalized rate-limit
  state with visible `BackoffEvent`s, jittered retries, timeouts and proxy support, and redacts
  URLs and headers in `Debug` output.
- Tokens are stored in the OS keyring through `CredentialStore` / `OsCredentialStore`
  (`rune::credentials::Credentials::system()`) as zeroizing `SecretToken`s; blocking keyring
  calls run off the UI thread. [ADR 0003](adr/0003-forge-http-and-credentials.md).
- GitHub sign-in uses public-client OAuth 2.0 device flow (minimal `read:user repo` scopes),
  optional read-only `gh` import, and `AccountId` `{forge}/{host}/{login}` with per-repo,
  per-org and per-host account resolution. [ADR 0004](adr/0004-github-auth-and-accounts.md).
- Native PR/MR payloads are normalized into `PullRequest`, `Comment` and `CheckRun` values;
  GitHub's timeline derives "what changed since my last review" from review anchors.

### Review and verification (`hallmark-review`)

`RiskEngine` evaluates pluggable rules (`FlagKind`: deleted or skipped tests, new dependencies,
lockfile churn, possible secrets, CI config changes, rewriting published history, unusually large
diffs, permission changes) with file/line anchors, severity and explicit suppressions with
reasons. `VerifyConfig` / `VerifyRunner` run the repo's configured test command, stream real
output and exit code, cancel stale runs, and let the UI distinguish "tests passed" from "tests
were not run".

### Agent integration (`hallmark-agent`, M6 planned)

Agents are treated as another reviewer, not a chat surface. The planned crate exposes an MCP
server over stdio plus an authenticated loopback-only local socket (Unix socket / Windows named
pipe; optional token-authenticated localhost TCP, never `0.0.0.0`). Findings arrive as
`Comment`s / suggested edits serialized with the shared `hallmark-core` types; agent edits live
in their own worktree and branch with `Operation` checkpoints and one-click rollback. Applying
an edit or pushing/merging requires per-repo permission and explicit human approval.

### UI and command registry (`hallmark-app`)

`State` owns the `CommandRegistry`, active `ViewId` (`Changes`, `Review`, `History`,
`Keybindings`) and backend handle. Every action is a `Command` with a stable `CommandId`, title,
category and default `Chord`; `default_commands()` combines the shell commands with those from
`diff_view`, `history`, `changes` and `pre_push`. `Keymap` resolves `ChordMod::Primary` per
platform (⌘ on macOS, Ctrl on Linux/Windows) and rejects default chord conflicts on all three
platforms. The [keyboard reference](keyboard.md) is generated from this registry.

## Testing architecture

- `hallmark-test` builds real Git and optional colocated jj fixtures, `proptest` strategies and
  a headless Rune driver (`--script`, `--tree`, PNG snapshots).
- `hallmark-conformance` runs one `VcsBackend` suite against both `GitBackend` and `JjBackend`,
  declaring required capabilities so unsupported checks are reported as `Skipped` and
  not-yet-wired trait methods as `Pending` rather than silently passing.
- CI (`.github/workflows/ci.yml`) runs fmt, clippy `-D warnings`, workspace tests, Rune pin
  checks and headless smoke checks on Linux, macOS and Windows, plus `cargo-deny`, `cargo audit`
  and a coverage gate. `.github/workflows/docs.yml` runs the documentation link and generated
  keyboard reference checks; see [CONTRIBUTING.md](../CONTRIBUTING.md).

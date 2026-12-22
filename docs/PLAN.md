# Hallmark: project plan

Hallmark is a desktop Git and forge client built around **reviewing changes**: your own before you push, other people's pull requests, and work produced by coding agents. UI is built with [Rune](https://github.com/anomalyco/rune), a GPU-rendered Rust UI framework.

Licence: Apache-2.0. Platforms at launch: Linux, macOS, Windows. No mobile or web in v1.

## Decisions

| Area | Decision |
|---|---|
| UI | Rune (pre-release; pin a `dev` rev). Headless mode is used for end-to-end tests. |
| Language | Rust workspace. |
| Git writes | `git` CLI (staging via `git apply --cached` on computed hunks, rebase, stash, worktree, reflog, cherry-pick, rerere). Run through a process pool so the UI never blocks. |
| Git reads | `gix` (gitoxide): repo open, revwalk, trees, blob diffs, status. |
| libgit2 | Not used. Possible fallback only if in-process writes are ever needed. |
| jj | First-class, opt-in second backend behind the same `VcsBackend` trait, with explicit capability flags. Never creates `.jj/` without user consent. |
| Forges | Direct APIs: GitHub REST + GraphQL, GitLab, Forgejo, Gitea (Codeberg runs Forgejo). Credentials imported from `gh`, `glab` and `tea` as a convenience, never a runtime dependency. |
| Agent interface | MCP over stdio, plus an authenticated loopback local socket (Unix socket / Windows named pipe; optional localhost TCP with token). No custom wire protocol. Never binds to `0.0.0.0`. ACP only if Hallmark later hosts agents. |
| Agents | Treated as another reviewer. Hallmark has no chat or prompt console. |
| Secrets | OS keyring (Keychain, Secret Service, Credential Manager). |

## Architecture

```
crates/
  hallmark-core      shared domain model (Repo, Change, Diff file>hunk>line, Branch/Bookmark, Worktree, Operation, Conflict)
  hallmark-git       GitBackend: gix reads + git CLI writes
  hallmark-jj        JjBackend
  hallmark-forge     ForgeProvider trait + GitHub, GitLab, Forgejo, Gitea
  hallmark-review    review model, risk flags, verification runner, "since last review"
  hallmark-agent     MCP server, local socket, permissions, checkpoints
  hallmark-cli       `hallmark` CLI
  hallmark-app       Rune UI
```

`VcsBackend` and `ForgeProvider` expose capability sets. The UI reads capabilities, so jj (no index) and each forge's quirks are explicit rather than hidden.

## Phases and milestones

| Milestone | Focus |
|---|---|
| M0 Foundation | Rune spike on 3 OSes, workspace and CI, app shell, command palette, backend/forge traits, test harness |
| M1 Local Git MVP | Open/clone/switch repos, Changes view with file/hunk/line staging, commit/push/pull/fetch with ahead/behind, branches with auto-stash, history and side-by-side diffs, conflict resolver, plain-language undo, pre-push review with risk flags |
| M2 jj backend | Detection and opt-in colocation, working-copy view, bookmarks, split/squash/absorb, op-log undo, conformance tests |
| M3 GitHub review | Auth and `gh` import, PR inbox, one-click worktree checkout, inline comments and suggestions, approve/request changes, CI status and logs, "what changed since my last review" |
| M4 Other forges | GitLab, Forgejo, Gitea, multi-account scoping, cross-forge "waiting on you" inbox |
| M5 Standout UX and performance | Drag and drop squash/reorder/cherry-pick, stacked PRs, worktree dashboard, huge-diff virtualization |
| M6 Agent review integration | MCP server, local socket and CLI, findings as inline annotations, provenance and intent grouping, checkpoints and rollback, per-repo permissions |
| Cross-cutting | PBT suite, E2E suite, docs, packaging and release |

**MVP** = M0 + M1 + M3 (local Git with pre-push review, plus GitHub review). If scope shrinks, cut from the end.

Risk flags and "did the tests actually run" belong to M1 and M3, not M6. They serve reviewing your own push and other people's PRs regardless of agents.

## Review model

- One diff view for staged and unstaged changes, PRs and agent work. Side-by-side and unified, hunk navigation.
- Risk flags: deleted or skipped tests, new dependencies and lockfile churn, possible secrets, CI config changes, rewriting published history, unusually large diffs, permission changes.
- Verify step: Hallmark runs the repo's configured test command and shows the real exit code and output.
- Agent findings arrive as inline annotations or suggested changes. Applying one goes through the Changes view with explicit confirmation. Agent edits live in their own worktree and branch with checkpoints and one-click rollback. Hallmark never pushes, merges or force-pushes for an agent without approval.

## Testing strategy

Every implementation issue states acceptance criteria and its required test level.

1. **Unit** tests per crate.
2. **Property-based** tests (`proptest`) over generated repo histories and diffs: stage/unstage round-trips, hunk and line patches apply cleanly, undo restores the prior state, diff/patch inverses, CRLF handling, merge resolution invariants.
3. **Backend conformance suite**: one suite run against `GitBackend` and `JjBackend` on real repositories.
4. **Forge contract tests**: recorded fixtures plus a local Forgejo/Gitea container, with one shared normalized-model contract for all providers.
5. **End-to-end**: headless Rune (PNG snapshots, element-tree assertions, scripted input) against real git and jj repos.
6. **Fuzzing** for diff, patch and API-response parsers. **Benchmarks** for huge diffs, with regression gates.
7. **CI** matrix on Linux, macOS and Windows, with a coverage gate and `cargo deny` / audit.

## Platform work to budget for

Credential storage per OS, CRLF and case sensitivity, symlinks, file watching (inotify, FSEvents, ReadDirectoryChangesW), sockets vs named pipes, detection of `git`/`jj`, packaging (AppImage/Flatpak/deb, .app/DMG, MSIX/installer).

## Security

Tokens only in the OS keyring. No credentials in fixtures, logs or the repo. Local listeners are loopback-only and authenticated. MCP mutations are gated by per-repo permissions and human approval.

## Open items

- Confirm Rune platform support and licence terms in the M0 spike (its README states MIT).
- Decide per-repo config format for the verify command and permissions.

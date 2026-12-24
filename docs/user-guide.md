# Hallmark user guide

Hallmark is a desktop Git and forge client built around **reviewing changes**: your own before
you push, other people's pull/merge requests, and work produced by coding agents. It runs on
Linux, macOS and Windows. See [docs/PLAN.md](PLAN.md) for the milestone roadmap and
[docs/architecture.md](architecture.md) for how the pieces fit together.

> **Status:** Hallmark is in early development. The MVP is M0 + M1 + M3 (local Git with
> pre-push review, plus GitHub review). Features labelled **Planned** describe the design in
> `docs/PLAN.md` and are not yet available in the desktop UI; the underlying crate APIs may
> already exist in the workspace.

## Quick start

**Requirements**

- `git` on `PATH` for Git repositories; `jj` 0.48.0+ only if you opt in to Jujutsu.
- On Linux, Rune loads `libxkbcommon0`, `libwayland-client0`, `libxkbcommon-x11-0` and
  `mesa-vulkan-drivers` (install the runtime packages to open a window).
- For GitHub sign-in, a Hallmark build with `HALLMARK_GITHUB_CLIENT_ID` configured by the
  person deploying/building the app (public OAuth client ID; no embedded secret).

**Open a repository**

The desktop app opens the repository passed at startup:

```sh
hallmark-app --hallmark-repo /path/to/repo
# or
HALLMARK_REPO=/path/to/repo hallmark-app
```

`--hallmark-view changes|review|history|keymap` (or `HALLMARK_VIEW`) selects the initial view.
Without a repository, the app shows a virtualized sample diff so the UI can be exercised safely.

- **Implemented (`hallmark-git::repos`):** `RepoRegistry` detects, opens, clones and adds repos,
  tracks a recent list, exposes a fuzzy quick switcher and manages linked worktrees.
- **Planned (desktop UI):** the repo picker, clone dialog and quick switcher wired into the
  window shell for M1.

**Command palette and keybindings**

Press `mod+p` to open the command palette, type to fuzzy-search commands by title, category or
id, then use the arrow keys and Enter. `mod+k` opens the in-app keybindings view. Key chords
are configurable through `CommandRegistry::rebind` / `Keymap`; `mod` means **⌘ on macOS** and
**Ctrl on Linux/Windows**. Every default command and its per-platform label is listed in the
generated [keyboard reference](keyboard.md).

## Changes view

The **Changes** view (`mod+1`) shows staged and unstaged changes in one diff, with file, hunk
and line selection. Navigation and staging commands (all in [keyboard.md](keyboard.md)):

| Task | Command / keys |
|---|---|
| Switch Staged / Unstaged section | `alt+1`, `alt+2` |
| Next / previous changed file | `alt+j`, `alt+k` |
| Stage / unstage a file | `alt+s`, `alt+u` |
| Stage all changes | `mod+shift+a` |
| Stage / unstage the selected hunk | `alt+h`, `alt+r` |
| Stage / unstage the selected line | `alt+l`, `alt+shift+l` |
| Load full diff for a large file | `alt+o` |
| Discard file changes (with confirmation) | `alt+d`, then `alt+y` to confirm or `alt+n` to cancel |
| Undo last discard | `alt+z` |

Line-level staging is implemented by `hallmark-git::partial_stage`, which synthesizes patches
for the selected lines/hunks and applies them with `git apply --cached` (and `-R` to unstage).
It requires the `partial_staging` capability, so it is hidden for jj. Binary, conflicted and
very large files are shown as single header rows until explicitly loaded.

The diff viewer supports unified and side-by-side modes (`mod+d`), whitespace display
(`mod+shift+w`), CRLF markers (`mod+shift+m`), syntax highlighting (`mod+shift+s`) and word
highlights (`mod+shift+e`), plus hunk navigation (`mod+down`, `mod+up`).

### Commit, push, pull and fetch

- **Implemented (`hallmark-git`):** commit (with amend, sign-off, GPG/SSH signing, hooks and
  message templates), push, pull, fetch, ahead/behind counts and plain-language sync error
  explanations. Writes run serially through a bounded `ProcessPool` so the UI never blocks.
- **Planned (desktop UI):** commit message editor, remote/branch pickers and force-push
  approval dialog in M1.

### Branches and auto-stash

- **Implemented (`hallmark-git::branch`, `stash`):** create, switch, rename and delete branches,
  search branch commands, and branch-tied automatic stashing with conflict surfacing and safety
  backups (`AUTO_STASH_PREFIX`). Switching branches with local edits stashes them automatically
  and restores them on return; conflicts are surfaced rather than silently overwritten.
- **Planned (desktop UI):** branch switcher UI and auto-stash prompts in M1.

### History and side-by-side diffs

The **History** view (`mod+3`) displays a visual commit graph built from a `gix` revwalk,
together with message, author and path filters:

| Task | Command / keys |
|---|---|
| Focus message search / clear all filters | `mod+f`, `mod+shift+f` |
| Focus author / path filter | `alt+a`, `alt+p` |
| Next / previous commit | `alt+down`, `alt+up` |
| Open selected commit diff | `alt+enter` |

Selecting a commit opens the shared diff viewer, which can toggle side-by-side mode (`mod+d`)
and the display toggles listed above.

### Conflict resolver

- **Implemented:** conflict detection from `gix` status and working-tree markers
  (`FileStatus::Conflicted`, `Conflict` with `ours`/`theirs`/`base`), plus `VcsBackend::resolve_conflict`
  and `git rerere` support. `hallmark-jj` additionally exposes first-class conflicts.
- **Planned (desktop UI):** three-pane conflict resolver with marker-aware editing and
  accept-ours/accept-theirs actions in M1. Do not discard a conflicted file; Hallmark asks you
  to resolve it first.

### Plain-language undo

Hallmark describes undoable operations in plain language (for example, "Undo: discard of
`src/main.rs`") instead of raw commit hashes. A confirmed discard produces a recoverable
`UndoSnapshot`; press `alt+z` or use **Undo discard** to restore it. Git operations also map
to reflog entries (`Operation`), and jj operations map to its operation-log DAG with
restore-to support.

## Pre-push review

The **Review** view (`mod+2`) inspects outgoing commits before you push. It combines one diff
with risk annotations and a verification step:

1. **Risk flags** from `hallmark-review`: deleted or skipped tests, new dependencies,
   lockfile churn, possible secrets, CI config changes, rewriting published history,
   unusually large diffs, and permission changes. Flags carry a severity and a file/line
   anchor; `alt+f` jumps to the next risk flag and `alt+x` suppresses a flag with a reason.
   `mod+shift+r` marks the current hunk reviewed; `alt+m` marks all outgoing hunks reviewed.
2. **Verify step** (`mod+shift+v`): Hallmark runs the repo's configured test command and shows
   the real exit code and output, not just a green icon. Configuration lives in
   `.hallmark/verify.json` (`commands` + `stop_on_failure`); when absent, Hallmark conservatively
   auto-detects `cargo test --locked`, `npm test` or `go test ./...` from the manifest files.
   Verification results are tied to a digest of the diff so stale results are never reused.
3. **Push gate** (`mod+shift+p`): pushes reviewed commits only after review/verify checks pass.
   High-risk flags or a failed/not-run verify step block the push until explicitly handled.
   Low-risk flags, unreviewed hunks or missing verification warn and require a second press to
   confirm the push; pressing the same chord again completes it.

In the M7 tabbed workspace each session tab keeps its own pre-push review drawer (`mod+r`,
`Esc` to close) with its reviewed marks, risk suppressions and verification results. Active
risk flag (`!N`) and verification (`Vok`, `Vx`, `V~`, `V?`) badges appear on the tab before you
open the drawer, and verification results turn stale whenever the outgoing diff changes.

Risk flags and verification are part of M1 and M3 for *all* changes, not just agent work.

## GitHub sign-in and pull request review

- **Sign-in:** GitHub uses public-client OAuth 2.0 device flow with minimal `read:user repo`
  scopes (or `read:user public_repo` for public-only use). Hallmark shows the verification URL
  and user code before you authorize. No OAuth client secret is embedded in the app — the
  deployer sets `HALLMARK_GITHUB_CLIENT_ID`. Tokens go straight into the OS keyring
  (Keychain / Secret Service / Credential Manager). See
  [ADR 0004](adr/0004-github-auth-and-accounts.md).
- **`gh` import:** optionally import existing host-scoped `gh` tokens in one click. Hallmark
  parses `gh`'s `hosts.yml` read-only (falling back to `gh auth status` and
  `gh auth token --hostname <host>`), previews accounts and scopes, and never modifies `gh`
  state. `gh`, `glab` and `tea` are never runtime dependencies.
- **Multiple accounts:** an `AccountId` is `{forge}/{host}/{login}` (e.g.
  `github/github.com/alice`), so GitHub.com, GitHub Enterprise and self-hosted instances do
  not collide. Per-repo, per-org and per-host mapping rules select the account for a remote;
  ambiguous matches ask you instead of guessing.

**PR review workflow**

| Feature | Status |
|---|---|
| PR inbox (review requests, "waiting on you"), CI status badges | Implemented in `hallmark-forge::github` (inbox, `PrDetail`, `CheckRun`); **Planned** in desktop UI for M3 |
| One-click worktree checkout of a PR head | Capability `worktree_checkout`; **Planned** in UI for M3 |
| Inline comments and suggested changes | `post_comment`, `submit_review` and suggestion parsing implemented; **Planned** in UI for M3 |
| Approve / request changes | `submit_review` with `ReviewEvent` implemented; **Planned** in UI for M3 |
| CI status and check logs | `check_runs` / `check_logs` implemented; **Planned** in UI for M3 |
| "What changed since my last review" | `PrDetail::since_last_review(reviewer)` computes the review anchor; **Planned** in UI for M3 |

## Other forges

`hallmark-forge` talks directly to **GitLab** (merge requests, discussions, pipeline jobs),
**Forgejo** (including **Codeberg**) and **Gitea** (pull requests, review comments, commit
statuses). Every provider normalizes into the same `PullRequest`, `Comment` and `CheckRun`
model, and `ForgeCapabilities` exposes the differences: GitLab uses merge-request terminology
and pipelines but no `request_changes`; Forgejo/Gitea currently have a conservative baseline
without resolvable threads, suggested changes or CI log retrieval. Credentials can be imported
read-only from `glab` and `tea` as a convenience. Multi-account scoping and the cross-forge
"waiting on you" unified inbox are implemented in `hallmark-forge`; **wiring them into the
desktop UI is planned for M4.** See [ADR 0003](adr/0003-forge-http-and-credentials.md).

## Jujutsu (opt-in colocation)

`hallmark-jj` is a first-class backend behind the same `VcsBackend` trait. Hallmark **never
creates `.jj/` without your consent**: detection is read-only and presents an explicit
colocation approval prompt. Once enabled in a colocated Git + jj repo, the UI reads
capabilities and adapts:

- No index or staged/unstaged split; `@` is a single mutable working-copy change. Hunk/line
  staging controls are hidden (`staging_index` and `partial_staging` are false).
- Bookmarks replace Git branches (`bookmarks`, `branches` false).
- Undo uses jj's operation log (`op_log`, restore-to) instead of Git's reflog.
- Split, squash, absorb and first-class conflicts are available via the `jj` CLI runner;
  colocated Git metadata is read with `gix`.

## Worktrees and stacked work (M5, planned)

- **Implemented in `hallmark-git`:** linked worktree listing and `VcsBackend::worktrees`.
- **Planned in the UI (M3/M5):** one-click PR worktree checkout, a worktree dashboard, and
  drag-and-drop squash/reorder/cherry-pick and stacked PRs.

## Agents and MCP (M6, planned)

Agents are treated as **another reviewer**, not a chat surface — Hallmark has no prompt console.
The planned `hallmark-agent` crate exposes:

- An **MCP server over stdio** and an **authenticated loopback-only local socket** (Unix socket
  or Windows named pipe; optional token-authenticated localhost TCP, never `0.0.0.0`).
- Agent findings as inline annotations and suggested edits using the shared `hallmark-core`
  types. Applying a suggestion goes through the Changes view with explicit confirmation.
- Agent edits in their own worktree and branch with `Operation` checkpoints and one-click
  rollback, gated by per-repo permissions. Hallmark never pushes, merges or force-pushes for an
  agent without approval.

See [docs/architecture.md](architecture.md) and [SECURITY.md](../SECURITY.md).

## Where to go next

- [Keyboard shortcut reference](keyboard.md) — every command and its platform-specific keys.
- [Architecture](architecture.md) — crates, traits, capabilities and data flow.
- [ADR index](adr/README.md) — design decisions and the pinned Rune revision.
- [Contributing](../CONTRIBUTING.md) — local setup and checks before opening a PR.

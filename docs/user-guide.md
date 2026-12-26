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

## Themes and appearance

Hallmark uses a Yaru-inspired Ubuntu × GitButler palette owned by the app (see
[ADR 0007](adr/0007-yaru-inspired-theming.md)). Every surface, text, border, diff, risk, CI and
syntax color comes from one contrast-checked `ThemeTokens` vocabulary; Hallmark never loads Yaru
CSS or GTK widget code.

### Theme modes

| Mode | `theme.json` / `HALLMARK_THEME` value | Appearance |
|---|---|---|
| System | `system` | Follows the OS light/dark preference: resolves to Yaru Light or Yaru Dark. |
| Yaru Light (default) | `light` | `#FAFAFA` window, `#F2F2F2` chrome, `#FFFFFF` cards, `#333333` body text. |
| Yaru Dark | `dark` | `#303030` window, `#262626` chrome, `#383838` cards, `#FAFAFA` body text. |
| Yaru Mixed | `mixed` | Dark Aubergine `#2C001E` headerbar and sidebar with light content surfaces. |
| Yaru High Contrast | `high_contrast` (alias `high-contrast`) | Pure black/white high-contrast surfaces, opaque semantic fills, strong borders and no shadows; ≥5.5:1 on every registered token pair. |

Switch modes with **Cycle theme mode** (`mod+shift+t`, command `theme.cycle_mode`) in the command
palette; the cycle order is `Light → Dark → Mixed → High Contrast → System`. **Use Yaru Mixed theme**
(`alt+shift+h`, `desktop.mixed_theme`) selects the darker Aubergine headerbar with lighter content
directly, and **Follow system theme** (`mod+alt+y`, `desktop.follow_system`) returns to `System`.
Both also appear in the Settings rail panel. Whenever a startup theme override or a custom-theme
error is active, the status bar shows `Theme: <mode> · <accent>`.

### Accent picker

Twelve Yaru hues are available: **Ubuntu Orange** (default), Bark, Sage, Olive, Viridian,
Prussian Green, Blue, Purple, Magenta, Red, Yellow and Warty Brown. The raw base hue is never
painted directly: Hallmark optimizes it along the Oklab lightness axis so `accent`, `accent_bg`,
`accent_hover` and `header_accent` meet the variant's contrast target (4.51:1 light, 4.8:1 dark,
5.11:1 Mixed Aubergine header, ≥5.5:1 High Contrast) while button labels stay legible.

**Select next accent** (`alt+shift+a`, `theme.select_accent`) advances through the picker;
**Reset theme to default** (`alt+shift+r`, `theme.reset`) restores Yaru Light / Ubuntu Orange.
A dedicated settings palette UI is planned; today the command palette (`mod+p`) and these chords
are the interface. All theme commands and chords are listed in [keyboard.md](keyboard.md#theme).

### High-contrast mode

Yaru High Contrast replaces subtle elevation with opaque strong borders and an always-visible
≥2 px focus ring, and uses the OS dark preference to select light (`#FFFFFF`) or symmetric dark
(`#000000`) polarity. Semantic state is never conveyed by color alone: diff gutters show `+`, `-`
or `·` plus diagonal hatching on added/removed rows, word highlights add an outline ring, risk
badges use `[i]`, `[!]`, `[!!]` and `[X]`, CI check states use `[+]`, `[X]`, `[>]`, `[...]`, `[-]`
and `[i]`, and review/approval states use `[+]`, `[!]`, `[i]`, `[~]`, `[?]` and `[X]`. The CI
contrast gate (`.github/workflows/contrast.yml`) fails if any built-in `ThemeTokens` pair drops
below its WCAG AA (≥4.5:1 text, ≥3:1 UI boundaries) or High Contrast (≥5.5:1) target.

### System preference behaviour

In `system` mode Hallmark resolves Yaru Dark, Yaru Light or Yaru High Contrast from the OS
preference, and follows the OS accent when no explicit accent is configured:

- **Linux:** GNOME `gsettings org.gnome.desktop.interface color-scheme`, `gtk-theme` and
  `gtk-application-prefer-dark-theme`, Yaru GTK theme hue suffixes (`Yaru-purple-dark`,
  `Yaru-blue`, …), the XDG Settings portal `org.freedesktop.appearance accent-color` (via Rune),
  then `GTK_THEME` and `COLORFGBG`. A GTK High Contrast theme selects Yaru High Contrast.
- **macOS:** `defaults read -g AppleInterfaceStyle`.
- **Windows:** `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize\AppsUseLightTheme`.

`HALLMARK_SYSTEM_DARK=1|0|true|false|yes|no|dark|light`, `HALLMARK_COLOR_SCHEME=dark|light`,
`HALLMARK_SYSTEM_ACCENT=<yaru hue or #RRGGBB>`, `HALLMARK_GTK_THEME=<theme name>` and
`HALLMARK_SYSTEM_HIGH_CONTRAST=1|0` override detection on every platform (useful for testing or
headless captures). A background watcher checks the preference every 2 seconds and wakes the
renderer when it changes, so the window repaints live without a restart. Hallmark only reads OS
appearance settings; it never changes them.

### Headerbar and Linux desktop integration

The top chrome is a headerbar-style band combining Rune's OS window controls (traffic lights on
macOS, caption buttons on Windows, and Rune's client-side frame following the desktop's button
layout on Linux) with the target branch and upstream pill, the session tab strip, the repository
switcher and **New session**. `Cx::chrome_insets()` reserves space for whatever controls Rune
actually draws; where neither OS controls nor server-side decorations are present (such as headless
Linux captures), an in-app Ubuntu-style minimize / maximize / close cluster is shown instead. The
band is a `.window_drag_thresholded()` region, so dragging empty headerbar space moves the window
without stealing presses from buttons.

On Linux, forge tokens use Rune's Secret Service integration behind [ADR 0003](adr/0003-forge-http-and-credentials.md)
and **Open repository…** (`mod+o`, `desktop.open_repository`) uses Rune's native / XDG desktop
portal file chooser. Both are capability-gated: headless runs and hosts without a session D-Bus
report an explicit status message instead of failing. The Settings rail panel shows the detected
OS, window-control source, keyring backend, file-chooser availability and GTK preferences.

### Configuration files and overrides

Theme selection persists in `~/.hallmark/theme.json` (global) and `<repo>/.hallmark/theme.json`
(per-repo override, which takes precedence for that repository). On Linux, an existing
`XDG_CONFIG_HOME/hallmark/theme.json` is used when present; `HALLMARK_CONFIG_DIR` redirects the
config directory to `HALLMARK_CONFIG_DIR/.hallmark/theme.json` for portable installs and tests.
On macOS the fallback is `~/Library/Application Support/hallmark/theme.json`, and on Windows it is
`%APPDATA%\hallmark\theme.json`.

```json
{
  "version": 1,
  "mode": "mixed",
  "accent": "prussian_green",
  "custom_theme": "my-theme.toml",
  "repos": {
    "/path/to/repo": { "version": 1, "mode": "dark", "accent": "blue" }
  }
}
```

`version` is `1`; `mode` is `system`, `light`, `dark`, `mixed` or `high_contrast`; `accent` uses
snake_case names such as `ubuntu_orange` or `prussian_green`. With a repository open,
cycle/select/reset write only `<repo>/.hallmark/theme.json`; `theme.reset` deletes that file so
the global selection applies again. `HALLMARK_THEME=<mode>` or `HALLMARK_THEME=<mode>:<accent>`
(for example `HALLMARK_THEME=high_contrast:blue`) is an ephemeral startup override and is never
written to config. Malformed or credential-like `theme.json` files fall back safely to Yaru Light.

#### Custom theme files

Set `custom_theme` in `theme.json` to a path relative to the config directory (or relative to
`<repo>/.hallmark/` when the override comes from a per-repo file) or to an absolute path. Both JSON
and a practical TOML subset are supported; only the fields you want to change are needed, and any
omitted token inherits from the resolved built-in variant. Nested `"tokens"` / `[tokens]` tables
and flat token keys are both accepted:

```toml
# ~/.hallmark/my-theme.toml (or <repo>/.hallmark/my-theme.toml)
mode = "dark"
accent = "blue"

[tokens]
bg = "#121212"
header_bg = "#1C1C1C"
accent = "#7AB8FF"
radius_md = 8.0
focus_ring_width = 2.0
```

```json
{
  "tokens": {
    "bg": "#FAFAFA",
    "card": "#FFFFFF",
    "radius_sm": 6.0
  }
}
```

Colors are `#RRGGBB` or `#RRGGBBAA` hex strings; numeric fields are radii, widths, offsets,
font sizes or line height; `font_sans` / `font_mono` accept
`{ "primary": "...", "fallbacks": ["..."] }`. Unknown fields, invalid hex, malformed syntax and
credential-like keys (`password`, `secret`, `api_key`, `access_token`, ...) are rejected with a
descriptive error; Hallmark then falls back to the built-in palette and shows
`(custom theme ignored)` in the status bar. Custom overrides replace the contrast-optimized
built-in palettes, so keep your foreground/background pairs legible (the CI contrast gate covers
all built-in modes and accents). The full `ThemeTokens` field list is in
[ADR 0007](adr/0007-yaru-inspired-theming.md#serde-safe-model).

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

### Operations Timeline (M7)

Open the **Operations Timeline** from the navigation rail (`mod+alt+t`) to see plain-language
operations with timestamps and the affected session (#128). Git entries combine the HEAD reflog,
byte-exact discard snapshots and automatic stash backups; jj entries come from `jj op log` and
restore via `jj op restore`. Workspace actions such as hunk assignment and absorb are also
recorded with the session they affected.

- Filter the timeline with the **All sessions** / session buttons above the list or `mod+alt+d`
  to cycle the session filter.
- Navigate entries with `mod+alt+i` / `mod+alt+m` (or click a row), then `mod+alt+q` to inspect
  the snapshot preview: affected files, unified diff and any safety warnings.
- Press `mod+alt+z` or click **Revert selected operation** for one-click undo. Where safe, Hallmark
  restores HEAD, index, working tree and session metadata. When uncommitted changes or an
  in-progress merge/rebase would be lost, the revert is refused with a plain-language warning.

## Unassigned changes column (M7 workspace)

The first column of the lane board (`mod+alt+l`) lists every working-tree change not yet assigned
to a lane: added, modified, deleted, renamed, untracked, conflicted, binary and copied files (#117).
Each card shows a status word, path, `+`/`−` line counts, hunk count, risk flag badges from
`RiskEngine` and notices for binary, conflicted, large or huge files.

- Drag a file, hunk or individual line card onto a lane's **Start a commit...** zone to assign it,
  or onto a commit card in a lane's rail to preview absorbing it into that commit
  (`mod+alt+shift+enter` confirms, `mod+alt+shift+x` cancels). The commit card highlights as the
  drop target; the confirmation shows the exact diff to be absorbed and the commits that will be
  rewritten when the commits above are restacked. Rewriting published commits requires explicit
  approval (`alt+shift+c`), conflicts open the resolver, and **Undo rewrite** in the operations
  timeline restores the pre-absorb history and uncommitted remainder with one click.
- The keyboard equivalent is **Absorb selection into commit** (`alt+shift+e`) followed by
  `mod+alt+shift+down` / `mod+alt+shift+up` to cycle target commits and `mod+alt+shift+enter` to
  apply.
- Keyboard equivalents are `alt+s` (stage file), `alt+h` (stage hunk), `alt+l` (stage line),
  `mod+alt+enter` (assign to focused lane), and the **Assignment** commands in the command palette
  (`mod+p`). Expand a file card's **hunks** button to select individual hunks and lines.
- **New branch / Start session** (`mod+alt+shift+b`, also a button in the column) prompts for a
  branch/session name, then creates a new branch-lane session from the selected unassigned changes
  and confirms the result in plain language.
- Binary files show a text-diff-unavailable notice; large files offer **Load** (`alt+o`), and
  files at or above 100,000 diff lines offer **Stream** (`mod+alt+shift+i`) to opt in to the
  bounded streaming huge-diff viewer.

### Assigning and unassigning lanes (M7)

Drop a file, hunk or line onto a lane card or its **Start a commit...** staged drop zone to assign
it (#119). The same action is available from the command palette with **Assign selection to
focused lane** (`mod+alt+enter`), **Assign selection to new lane** (`mod+alt+shift+n`) and
**Unassign selection from lane** (`mod+alt+shift+u`). Unassignment reverses the exact staged
selection and restores the change to Unassigned, leaving working-tree bytes untouched.

Assignment follows explicit backend capabilities: Git sessions stage whole files or individual
hunks/lines in the index (or an isolated lane worktree) through the bounded `ProcessPool`, while
jj sessions map assignment to `jj split` and unassignment to `jj restore` / operation-log undo
without pretending a Git index exists. Conflicted or diverged files are refused and explained in
the **Conflict resolver** panel on the lane board.

## Focus pane (M7 workspace)

The **Focus** view (`mod+5`, or the Focus button in the navigation rail) is the third column of
the M7 three-pane lane board: **Unassigned** files on the left, **Lanes** with commit cards in the
middle, and the **Focus** diff on the right (#125).

- Choose **Staged** (`alt+3`), **Unstaged** (`alt+4`) or **Outgoing** (`alt+5`) in the Focus
  header. Selecting a file in Unassigned or a commit card in a lane updates the Focus diff to
  that source and path.
- The Focus diff reuses the shared diff viewer: unified or side-by-side (`mod+d`), word and
  syntax highlights, whitespace (`mod+shift+w`), CRLF (`mod+shift+m`), syntax (`mod+shift+s`)
  and word-diff (`mod+shift+e`) toggles, and hunk navigation (`mod+down` / `mod+up`).
- Per-hunk reviewed marks (`[✓]` in the gutter, `mod+shift+r` to mark and advance), line-anchored
  risk flags (`[F]`) and agent findings (`[C]`) share the same `LineAnchor` vocabulary as the
  review and agent panels.
- Move keyboard focus between the three columns with `alt+right` / `alt+left`.
- Diffs of 100,000 lines or more switch automatically to the streaming huge-diff viewer with a
  bounded window and file/hunk jump index.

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

## Lane cards and commit rails (M7, #118)

Open the lane board with `mod+alt+l` (or `--hallmark-view=lane-board` in headless captures).
Each lane card's header shows the lane name, session kind icon, ahead/behind and unpushed
counts, linked PR badge, CI status and per-lane risk summary. Push, Create PR and View PR
buttons only appear as enabled when the active `CapabilitySet` and approval gates allow them;
every lane action is a command in `CommandRegistry` and is available from the command palette.

- The vertical commit rail renders commits oldest-to-newest by default; **Order**
  (`mod+alt+shift+o`) switches to newest-to-oldest. Each commit has a drag handle and can be
  expanded to show its changed files (**Files** / `mod+alt+shift+f`).
- Drag files or individual hunks from the Unassigned column onto **"Start a commit..."** to
  stage them into that lane; press **"Start a commit"** (or `mod+alt+c`) to open the commit
  message editor and submit with **Commit** (`mod+alt+shift+t`). Staging and commit controls
  respect the backend capabilities — jj working-copy sessions never expose a fake index.
- Both lane cards and commit rails use bounded, virtualized scrolling so 100+ commits and many
  lanes stay responsive; see `cargo bench -p hallmark-app --bench lane_board`.

### jj lanes and sessions (#129)

When the open workspace has jj capabilities (`working_copy_change` without `staging_index`),
the lane board adapts instead of showing a fake Git staging area:

- The `@` working-copy change is the active lane; local jj bookmarks become additional lanes.
  jj snapshots every file edit into `@` automatically, explained in plain language on the board.
- **Start a commit...**, **Staged**, and hunk/file staging drag handles are hidden. The lane
  actions are **Split file / hunk / line**, **Restore**, **Squash**, **Absorb**, **Bookmark**,
  and **Undo op**, each enabled only when its `VcsCapability` flag is set. A gated action
  reports why it is unavailable rather than failing silently.
- The jj commit rail shows the `@` change id, local bookmarks with their target change ids,
  and operation-log entries. Selecting an operation undoes it by restoring its parent
  operation (`UndoEntry` / `restore_to_operation`).

## Apply and unapply lanes (M7, #124)

GitButler-style virtual branch lanes share one working tree. **Apply** (`mod+alt+a`, or the
**Apply** button on a lane card) materializes only that lane's staged or branch changes into the
working tree; **Unapply** (`mod+alt+e`, or **Unapply** on the card) removes only that lane's
changes by restoring the exact bytes saved before applying. Both actions show a confirmation
listing the files that would be affected before changing anything.

- Unapply refuses if the applied files have uncommitted overlapping edits, names the exact
  conflicting files and leaves the working tree untouched.
- When more than one lane is applied, a plain-language notice appears in the workspace bar and on
  the lane board: stock `git switch` and Git index commands operate on one branch at a time and
  can mix or lose lane changes. Use Hallmark's Apply / Unapply actions instead.
- Every apply and unapply saves an exact index and working-tree snapshot plus a lane-tied stash
  and is undoable from the [Operations Timeline](#operations-timeline-m7).
- Apply/unapply uses Git branch, index and stash capabilities; jj sessions use `jj split` and
  `jj restore` instead.

## Commit card actions (M7, #122)

Expand a commit card (**Files** / `mod+alt+shift+f`) to see its changed files with `+`/`−` line
stats and rubbing actions: **Edit**, **Uncommit** (remove the selected file from the commit),
**Undo** (drop the commit, leaving its changes uncommitted), **Squash** with the older commit,
**Split** (leave an empty commit and uncommitted changes to drag into new commits), **Up** /
**Down**, and **Move** to another lane. Every action has a command-palette equivalent (see
[Keyboard shortcut reference](keyboard.md)).

Drag a commit handle onto an adjacent commit to squash, or onto another lane's
**"Start a commit..."** zone to move it there. Dragging never writes directly to the repository:
each gesture opens a preview requiring confirmation. Rewriting published commits requires an
explicit confirmation, and every applied rewrite surfaces a one-click plain-language undo from
the Operations Timeline (`undo.rs`); conflicts from rebase/restack open the guided resolver
without losing work.

## Stacked lanes and dependent branches (M7, #121)

Dependent branches form a stack where each branch starts at the tip of the one below it
(`main` → `stack/a` → `stack/b` → …). The lane header shows the visual stack order
(`stack 1/2 · #3/4 · depth 2`) alongside stack PR badges with base/target PR numbers, CI state,
and `needs restack` / `base merged` hints from `hallmark_forge::github::stacked`.

- Press **`+`** on a lane header (or run **Create dependent child branch**, `mod+alt+h`) to create
  a child branch at the current tip. No push or PR is created.
- Drag a lane's branch handle onto another lane's card or **"Start a commit..."** zone to reorder
  within a stack or move between stacks. Keyboard equivalents are **Move branch up/down in stack**
  (`mod+shift+up` / `mod+shift+down`), **Move branch to next stack** (`mod+shift+right`), and
  **Restack active stack** (`mod+shift+u`).
- Every stack mutation first checks the `hallmark_git::stacked` approval gate and shows a
  plain-language confirmation bar (**Confirm** `mod+shift+enter`, **Cancel** `mod+shift+escape`).
  Only confirmation calls `restack_branch`, `restack_stack` or `create_child_branch` with
  `RestackApproval::Confirmed`. `StackOps` writes `refs/stack-backup/<branch>/<old-tip>` before
  rewriting history and surfaces the backup ref if a conflict stops the restack. Completed
  operations appear in the [Operations Timeline](#operations-timeline-m7).

## Edit mode (M7, #123)

Click **Edit commit** on an expanded commit card (or press `alt+shift+q` with a commit card
selected) to isolate that commit in the working directory. Hallmark safely auto-stashes all
other work — including staged and untracked files — and checks out the target commit alone.

A prominent **Edit mode** banner names the isolated commit and offers **Save & exit**
(`mod+alt+shift+s`) and **Cancel** (`alt+shift+u`). Edits made while isolated appear as ordinary
changes in the Unassigned column, with the full file/hunk/line diff, review, risk flags and
keyboard assignment controls.

- **Save & exit** stages and amends the isolated commit, then rebases dependent commits onto
  the amended result. Conflicts open the guided resolver without losing work, and a
  plain-language one-click undo restores the pre-edit branch tip.
- **Cancel** restores the exact prior working tree and index. The edits made during isolation
  are kept in a named, recoverable stash rather than discarded.

Published commits require explicit confirmation before rewriting, and every step is guarded by
byte-exact stash backups so no work is lost on failure.

## Split view and repository tab groups (M7, #132)

Open a side-by-side comparison with **Split view horizontally** (`mod+alt+shift+h`) or stack two
panes with **Split view vertically** (`mod+alt+shift+v`). Pane 1 shows the active session; pane 2
shows another session from the same repository group when available, with its own diff hunks,
lanes and agent findings. Focus moves between panes with `alt+shift+g` / `alt+shift+v`,
panes swap with `mod+alt+shift+w` and the split closes with `mod+alt+shift+c`.

Drag the **split sash** between the panes to resize them (or use `mod+alt+shift+pageup` /
`mod+alt+shift+pagedown` as keyboard equivalents). **Synchronized hunk navigation**
(`mod+alt+shift+y`) keeps both panes on the same hunk so two diffs or lanes can be reviewed
together; when off, each pane tracks its own hunk.

When tabs span multiple repositories, a repository group bar above the tab strip lists each
repository with its target branch and upstream commit status. Use `mod+alt+shift+right` /
`mod+alt+shift+left`, `mod+shift+6`–`mod+shift+9`, or click a group to switch between them.
`mod+alt+shift+0` cycles the active group's target branch. The split axis, sash position,
focused pane, sync mode and group targets are saved with `.hallmark/sessions.json` and restored
at launch.

## Where to go next

- [Keyboard shortcut reference](keyboard.md) — every command and its platform-specific keys.
- [Architecture](architecture.md) — crates, traits, capabilities and data flow.
- [ADR index](adr/README.md) — design decisions and the pinned Rune revision.
- [Contributing](../CONTRIBUTING.md) — local setup and checks before opening a PR.

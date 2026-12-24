# ADR 0006: Tabbed session workspace and GitButler lane mapping

- Status: Accepted (M7, issue #112)
- Date: 2026-12-23
- Crates: `crates/hallmark-core`, `crates/hallmark-app`
- Depends on: [ADR 0001 — Rune as the Hallmark UI platform](0001-rune-platform.md),
  [ADR 0002 — Shared domain model, capability sets and backend traits](0002-domain-model.md),
  [ADR 0005 — Agent review interface](0005-agent-review-interface.md)

## Context

M7 ([docs/PLAN.md](../PLAN.md) and [epic #111](https://github.com/HuntedRaven7/Hallmark/issues/111))
evolves Hallmark's single-view shell into a GitButler-inspired workspace of **tabbed sessions**:
a top tab strip where each tab is a unit of work (branch lane, dependent stack, jj change/bookmark
stack, PR review, or agent task), a left navigation rail, a top workspace bar, and a three-pane
lane board (Unassigned / Lanes / Focus). The goal is to review and shape parallel work in one
repository without losing Hallmark's review-first guarantees: one diff vocabulary, risk flags,
verification, CI/review badges, inline annotations, approval gates and plain-language undo.

Hallmark already has the building blocks in `crates/hallmark-app/src/`: the shell and command
registry ([`shell.rs`](../../crates/hallmark-app/src/shell.rs),
[`command.rs`](../../crates/hallmark-app/src/command.rs)), the shared virtualized diff viewer
([`diff_view.rs`](../../crates/hallmark-app/src/diff_view.rs)), Changes and pre-push review
([`changes.rs`](../../crates/hallmark-app/src/changes.rs),
[`pre_push.rs`](../../crates/hallmark-app/src/pre_push.rs)), commit reorder and cherry-pick
([`reorder.rs`](../../crates/hallmark-app/src/reorder.rs),
[`history.rs`](../../crates/hallmark-app/src/history.rs)), worktree management
([`worktree_dashboard.rs`](../../crates/hallmark-app/src/worktree_dashboard.rs)), jj adaptation
([`jj_view.rs`](../../crates/hallmark-app/src/jj_view.rs)), agent review
([`agent_review.rs`](../../crates/hallmark-app/src/agent_review.rs)), and huge-diff streaming
([`huge_diff.rs`](../../crates/hallmark-app/src/huge_diff.rs)). The domain vocabulary, capability
flags and backend traits live in `hallmark-core` (ADR 0002).

Two constraints shape this decision:

1. **Backend differences are data, not UI branches.** Git has a staging index, partial staging,
   branches and a reflog; jj has a mutable working-copy change `@`, bookmarks, split/absorb and an
   op-log DAG with no index. The UI must read `CapabilitySet` and never render a fake staging area
   for jj.
2. **Rune frame discipline (ADR 0001).** `view` only reads in-memory state; `El::virtual_rows`
   requires a specific scroll/child nesting, and no file I/O occurs in the frame loop (Windows
   antivirus filter callbacks make repeated opens and renames unreliable).

## Decision

Adopt a serde-safe **session → tab → lane → card → assignment** model in `hallmark-core` /
`hallmark-app`, rendered by one Rune `El` tree with a tab strip, navigation rail, top workspace bar
and a three-pane lane board. All repository, forge and agent work stays off the UI thread, and
existing `hallmark-app` modules are reused rather than duplicated.

### 1. Session domain model

The authoritative Rust shapes are (all derive `Serialize`, `Deserialize`, `Debug`, `Clone`,
`PartialEq`; IDs are opaque `String` newtypes following ADR 0002; no credentials or tokens):

```rust
/// A unit of work opened by the user. One `Session` backs one tab.
pub struct Session {
    pub id: SessionId,
    pub kind: SessionKind,
    pub title: String,
    pub repo_id: RepoId,
    /// Base ref for "upstream commits" and stacking (e.g. `refs/remotes/origin/main`).
    pub target_branch: Option<RefName>,
    /// Isolated worktree for PR / agent / worktree-task sessions; `None` for the primary workspace.
    pub worktree: Option<WorktreeId>,
    pub lanes: Vec<Lane>,
    pub selected_lane: Option<LaneId>,
    pub badges: SessionBadges,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    /// Git virtual branch lanes backed by one working tree (no per-lane checkout).
    BranchLane,
    /// Dependent branch stack within a BranchLane session.
    Stack,
    /// Read-mostly PR review in an isolated worktree.
    PullRequest,
    /// jj change / bookmark stack (mutable working-copy `@` plus bookmarks).
    JjChange,
    /// Coding-agent task in an isolated worktree, with checkpoints and approvals.
    WorktreeTask,
}

/// Visual tab in the top strip, referencing a session and preserving per-tab UI state.
pub struct SessionTab {
    pub id: TabId,
    pub session_id: SessionId,
    pub pinned: bool,
    pub selected_lane: Option<LaneId>,
    pub selected_card: Option<CardId>,
    /// Selected diff row / hunk anchor in the Focus pane.
    pub selected_anchor: Option<LineAnchor>,
    pub focus_scroll: f32,
    pub lane_scroll: f32,
    pub filter: String,
    pub review_marks: BTreeSet<(String, usize)>,
    pub badges: SessionBadges,
    pub order: usize,
}

/// One vertical column on the lane board: a branch, bookmark or dependent stack.
pub struct Lane {
    pub id: LaneId,
    pub session_id: SessionId,
    pub name: String,
    pub base: Option<RefName>,
    /// For `Stack` sessions, the ordered child branch names / jj bookmarks.
    pub stack: Vec<RefName>,
    pub cards: Vec<LaneCard>,
    /// `None` for the primary workspace; set when the lane is checked out in its own worktree.
    pub worktree: Option<WorktreeId>,
    pub applied: bool,
    pub head: Option<CommitId>,
    pub ahead: u64,
    pub behind: u64,
    pub ci: Option<CheckStatus>,
}

/// One commit/change card in a lane's vertical rail, or a "Start a commit..." drop zone.
pub struct LaneCard {
    pub id: CardId,
    pub lane_id: LaneId,
    pub kind: LaneCardKind, // Commit(ChangeId) | WorkingCopy | StartCommit
    pub short_id: Option<String>,
    pub title: String,
    pub changes: Vec<Assignment>,
    pub published: bool,
    pub risk_flags: usize,
    pub order: usize,
}

/// Exact portion of the working tree assigned to a lane or card.
pub struct Assignment {
    pub id: AssignmentId,
    pub repo_id: RepoId,
    pub lane_id: LaneId,
    /// `None` until absorbed/committed into a `LaneCard`.
    pub card_id: Option<CardId>,
    pub path: String,
    pub granularity: AssignmentGranularity, // File | Hunk | Line
    /// UI-side stable line address; see `LineAnchor` below.
    pub anchor: Option<LineAnchor>,
    pub hunk_index: Option<usize>,
    pub line_indices: Option<Vec<usize>>,
    /// Backend selection passed to `VcsBackend::stage_hunks` / `JjBackend` split requests.
    pub selection: Option<HunkSelection>,
    /// Present for jj assignments so a split/restore can be reversed.
    pub operation: Option<OperationId>,
}

pub struct SessionBadges {
    pub unassigned: usize,
    pub risk_flags: usize,
    pub ci: Option<CheckStatus>,
    pub review_state: Option<ReviewState>,
    pub agent_findings: usize,
    pub approvals_needed: usize,
    pub since_last_review: usize,
    pub ahead: u64,
    pub behind: u64,
}
```

Review-critical tab badges (#127) are projected off the frame loop from normalized
`ChecksReport` (blocking vs optional checks and duration), `InboxItem` (approved / changes
requested / review requested and approvals needed), `ReviewAnchorStore` / `ReviewRange`
(`since_last_review` commit count and anchor), and `AgentReviewState` (open findings).
`crates/hallmark-app/src/badge_cues.rs` keeps those projections serde-safe and pairs every badge
with a bracketed non-color cue (`[X]`, `[>]`, `[+]`, `[?]`, `[!]`, `[F]`, `[R]`) plus an accessible
label and a typed jump target (`file/hunk`, `check_log`, `review_thread`, `agent_finding`,
`since_last_review`). Jumps are gated by `CapabilitySet` (`ci_logs`, `review_threads`) with explicit
skip reasons on forges such as Gitea/Forgejo, and badge colors resolve only through
`ThemeTokens` so Yaru High Contrast never depends on hue alone.

`SessionRegistry` (owned by the app state, keyed by `SessionId` and `TabId`) provides
`add`, `remove`, `find`, `switch`, `reorder`, `pin`, `update_badges` and `duplicate_guard`.
Inactive tabs evict expensive `Diff` / `HugeDiffModel` caches while retaining `SessionTab`
selection, marks, badges and scroll offsets, keeping memory bounded with 30+ tabs (#135).
Sessions persist as a versioned JSON store at `.hallmark/sessions.json` (gitignored, no secrets,
paths relative where possible, graceful default on missing/corrupt files; #116). Closing a session
**never discards work**: tabs in the primary workspace only drop UI state, while isolated
worktree sessions prompt before cleanup if the worktree is dirty.

#### Mapping onto `hallmark-core`

| Workspace type | `hallmark-core` / existing UI counterpart | Notes |
|---|---|---|
| `Session.repo_id`, `target_branch` | `Repo { id, name, root, kind, remotes, head, colocated, worktree }`, `RefName` | Target ref comes from `Repo`/`Branch`, never a hard-coded `main` (#114). |
| `Lane`, `LaneCard` (Git) | `Branch` / `CommitId`, `Change { id, commit_id, parents, kind, status, title, diff, is_working_copy, has_conflicts }`, `ChangeKind::{Staged, Unstaged, Commit}` | Working-tree lanes commit through `VcsBackend::commit`; `LaneCard` reuses `Change` summaries and `CommitInfo` from `reorder.rs`. |
| `Lane`, `LaneCard` (jj) | `Bookmark { name, target, remote, is_tracked }`, `ChangeKind::WorkingCopy` (`@`), jj change IDs | No `Staged`/`Unstaged` synthetic changes; lanes represent jj changes/bookmarks. |
| `Assignment`, Focus diff | `Diff → FileDiff → Hunk → DiffLine`, `HunkSelection { path, hunk_index, line_indices }`, `LineAnchor` | `LineAnchor` is `diff_view::LineAnchor { path, side, old_line, new_line, hunk_index, line_index }`, keyed by `LineAnchor::key()`; `same_target` matches forge comments and risk flags across backends. |
| `Session.worktree`, `Lane.worktree` | `Worktree { id, path, head, working_copy, status, is_main }`, `WorktreeId`, `VcsCapability::Worktrees`, `ForgeCapability::WorktreeCheckout` | PR and agent sessions always own a linked worktree / jj workspace. |
| Timeline & undo | `Operation { id, kind, description, parents, ... }`, `OperationId`, `VcsCapability::{Reflog, OpLog, Undo}` | Git reflog entries have `parents: []`; jj op-log entries carry `parents` for DAG restore. |
| Capability gating | `CapabilitySet`, `VcsCapabilities::{git, jj}`, `ForgeCapabilities::{github, gitlab, forgejo, gitea}`, `require_vcs` / `require_forge` | Every mutating lane, session and drag action declares required flags; the UI checks `CapabilitySet::supports(...)` proactively and the backend guards with `CoreError::UnsupportedCapability`. |

`Session`, `SessionTab`, `SessionKind`, `Lane`, `LaneCard`, `Assignment`, `SessionBadges` and the
drag payloads in section 6 use `#[serde(default, deny_unknown_fields)]` where fields are optional,
so versioned `.hallmark/sessions.json` files and fixtures round-trip like ADR 0002 domain types.

### 2. Exact Rune layout and `virtual_rows` nesting

The window uses the same token vocabulary as ADR 0001 (`tok::theme(true)`, `tok::accent(...)`,
`tok::space::{S1, S2, S3, S6}`, `tok::type_::{BODY, LABEL, SECTION, TITLE, MONO_CAPTION}`,
`tok::radius::{SM, MD, LG}`). All interactive elements carry `.role(...)`, `.label(...)`,
`.focusable(true)` and a visible `.focus_ring(2.0, 2.0, accent).focus_ring_always()`.

```text
col().key("hallmark-window").role("application").w_full().h_full()
 ├─ row().key("session-tab-strip").role("tablist").w_full().h(36.0)
 │   └─ scroll viewport (h(36.0)) → child row().growth(GrowthSpec::default())
 │       └─ virtual_rows(tab_count, 32.0, "tab-{i}", render_tab)   // 30+ tabs bounded
 │           each tab: .role("tab").checked(active).on_press(switch_tab)
 │                     + tab drag/reorder + close button + badges
 ├─ row().key("workspace-top-bar").role("toolbar").w_full().h(44.0)
 │   └─ target branch selector · "N upstream commits" pill · repo switcher ·
 │      "New session" button · command palette button
 ├─ row().key("workspace-body").w_full().grow(1.0).min_h(0.0)
 │   ├─ col().key("nav-rail").role("navigation").w(56.0).h_full()
 │   │   └─ buttons: Workspace, Reviews/Inbox, History, Worktrees,
 │   │      Agent sessions, Operations Timeline, Keybindings, Settings
 │   └─ col().key("workspace-pane").role("main").grow(1.0).min_w(0.0).min_h(0.0)
 │       ├─ row().key("workspace-status").h(26.0)   // active session, capability/backend notice
 │       └─ row().key("lane-board").w_full().grow(1.0).min_h(0.0)
 │           ├─ col().key("unassigned-column").w(260.0).min_w(0.0).h_full()
 │           │   └─ scroll viewport → growth + virtual_rows(unassigned_rows, 22.0, ...)
 │           ├─ col().key("lanes-column").grow(1.0).min_w(0.0).h_full()
 │           │   └─ row() of lane cards (horizontal overflow when needed)
 │           │       each lane card: col().key("lane-{id}")
 │           │         ├─ lane header (name, ahead/behind, CI, PR, risk badges)
 │           │         ├─ "Start a commit..." staged drop zone
 │           │         └─ scroll viewport → growth + virtual_rows(card_count, 28.0, ...)
 │           └─ col().key("focus-column").w(420.0).min_w(0.0).h_full()
 │               └─ diff_view::view(...)  // shared diff viewer viewport + virtual_rows
 ├─ row().key("shell-status").role("status").w_full().h(26.0)
 └─ optional overlays: command palette, reorder/preview confirmation, edit-mode banner
```

**`virtual_rows` nesting rule (ADR 0001, mandatory for every scrollable list above).** A bounded
`.scroll(ScrollSpec::default())` viewport (`.w_full().grow(1.0).min_h(0.0)`) is the *parent*; its
**child** column carries **both** `.growth(GrowthSpec::default())` and
`.virtual_rows(count, row_height, key_fn, build_fn)`:

```rust
let viewport = col()
    .key("lanes-rail-viewport")
    .role("region")
    .label("Lane commit rail")
    .w_full()
    .grow(1.0)
    .min_h(0.0)
    .scroll(ScrollSpec::default())
    .child(
        col()
            .key("lanes-rail-rows")
            .w_full()
            .growth(GrowthSpec::default())
            .virtual_overscan(OVERSCAN_VIEWPORTS, OVERSCAN_EDGE)
            .virtual_rows(
                card_count,
                LANE_CARD_HEIGHT,
                |_s: &State, i| Cow::Owned(format!("lane-card-{i}")),
                |s: &State, i| render_lane_card(s, i),
            ),
    );
```

Putting `.growth(..)` on the scroll viewport is rejected in debug builds; putting `virtual_rows`
outside `.scroll(..)` silently mounts every row. Bound ancestors of `.scroll(..)` with `.h(..)` or
`.h_full()`, put `.min_h(0.0)` / `.min_w(0.0)` on intermediate flex columns, and remember that Rune
items do not shrink by default and text stays single-line until `.wrap()` is set. No outer
`.scroll(..)` wraps the whole lane board: each of the three columns owns its own bounded viewport
so scrolling one does not mount rows in the others. `render_lane_card`, `render_tab`,
`render_unassigned_row` and `diff_view::render_row` are pure `(&State, usize) -> El` functions;
keys derive from stable IDs (`tab-{id}`, `lane-{id}`, `assignment-{id}`, `diff-line-{i}`) so pure
scroll remounts skip re-running `view`. High-frequency scroll offsets move through `Live<f32>` /
`Tx::live_only()`, and geometry reads use `Cx::layout_size` / `Cx::layout_with` rather than whole
rects. The Focus pane switches to `huge_diff::view` when the selected diff exceeds the streaming
threshold, using the identical viewport/growth/`virtual_rows` nesting.

**No I/O in the frame loop.** `view` and row builders only read precomputed `State`. All `git`,
`jj`, forge and keyring operations run off the UI thread via `rune::task::spawn` / `serve` and
`ProcessPool`, and results arrive as events drained by `AppSpec::poll` (as in `shell.rs::poll`,
`changes::RepoEvent`, `reorder::ReorderEvent`, `worktree_dashboard::WorktreeEvent` and
`jj_view::JjMeta`). Startup loads run once in `State::open_repo` before the first frame; headless
E2E runs dispatch synchronously for deterministic snapshots. Workspace/lane data is refreshed by
`rune-fs-watch` events debounced off-thread and delivered through a `Waker`. Session JSON
persistence is written by an off-thread task on session transitions, never from `view`.

### 3. Git vs jj capability mapping and worktree isolation

The board is one UI with capability-driven presentation; `CapabilitySet` (ADR 0002) is the single
source of truth:

| Board concept | Git (`VcsCapabilities::git()`) | jj (`VcsCapabilities::jj()`) |
|---|---|---|
| Unassigned column | Working-tree files/hunks/lines from `ChangeKind::Unstaged` / `Staged` + `HunkSelection` | Working-copy `@` diff (`ChangeKind::WorkingCopy`) vs its parent; auto-snapshot explained in plain language |
| Assignment | `staging_index` + `partial_staging`: `git apply --cached` on computed hunks via `ProcessPool`, then commit to a virtual branch lane; `stash` / `switch_with_autostash` for Edit Mode | **No fake staging area**: `staging_index = false`, `partial_staging = false`. File/hunk/line assignment maps to `jj split` (`SplitSelection`), `jj restore`, `squash`, `absorb` and `bookmark` from `JjBackend` |
| Lane header & rail | `branches`, `push`, `fetch`, `pull`; `Branch { ahead, behind }`; commits from `reorder::ReorderState` / `history` | `bookmarks`, `working_copy_change`; `@` is the active lane; rail shows jj change IDs, bookmarks and description; `first_class_conflicts` in the rail |
| Stack / dependent lanes | `create_child_branch`, `restack_branch`, `restack_stack` with backup refs and `PublishedApproval` | Parent/child jj changes and bookmarks; `rebase` / `squash` / `absorb` |
| Timeline & undo | `reflog`, `undo` (reflog + discard snapshots + stash backups); `Operation.parents = []` | `op_log`, `undo` (`UndoEntry`, `jj op log` / `restore_to_operation`); `Operation.parents` is the op DAG |
| Conflicts | `conflict_markers`, `rerere` → guided marker resolver | `first_class_conflicts` → materialized `Conflict { ours, theirs, base, resolved_text }` |

Explicit rules:

- **Never render a Staged/Unstaged split, "Stage" buttons or an index drop zone when
  `!caps.vcs.staging_index`.** `jj_view::apply_capabilities` already sets this profile on
  `ChangesState` and `JjViewState`; M7 reuses the same gate for lane drop zones. A jj "Start a
  commit..." zone means "split into a new change", using `JjAction::SplitFile` / `SplitHunk` /
  `SplitLine` and `RestoreFile`, never `stage_hunks`.
- **Branches vs bookmarks.** Git lanes are backed by `Branch` refs; jj lanes are backed by
  `Bookmark { is_tracked, remote }` and change IDs. `Branch` stays empty in a jj-only repo and
  `Bookmark` stays empty in a Git repo, per ADR 0002. A colocated repo is detected read-only
  (`jj_view::open_jj`), never creates `.jj/` without consent, and uses the jj capability profile
  when `.jj/` is present (matching `State::open_repo` today).
- **Reflog vs op-log.** The Operations Timeline renders `Operation` entries for both backends:
  Git combines reflog, discard snapshots and stash backups; jj renders `Operation.parents` from
  `jj op log` and restores via `jj op restore`. Plain-language undo descriptions are shared.
- **Apply/unapply safety.** Multiple GitButler virtual branches applied to one working directory
  are incompatible with direct `git switch` or index commands; the workspace bar shows a
  plain-language notice when more than one lane is applied (#124). Apply/unapply is undoable via
  `Operation` snapshots and refuses overlapping uncommitted edits.

**Worktree isolation.** `SessionKind::PullRequest` and `SessionKind::WorktreeTask` always set
`Session.worktree = Some(WorktreeId)` for a linked `Worktree` (or jj workspace) dedicated to that
PR head or agent task, created through `PrCheckoutManager` / `worktree_dashboard` actions and
gated by `ForgeCapability::WorktreeCheckout` and `VcsCapability::Worktrees`. The primary
workspace working tree is never modified by PR checkout, agent edits, verification runs or
suggestion application. Closing an isolated session keeps the worktree if dirty and requires
`WorktreeRemovalApproval` (with `WorktreeDashboardState::pending_removal` confirmation) before
cleanup. Per ADR 0005, agent mutations need per-repo permission plus single-use human approval;
Hallmark never pushes, merges or force-pushes for an agent, and PR review mutations are
approval-gated and multi-account aware.

### 4. Reuse of existing `hallmark-app` modules

M7 composes existing modules instead of reimplementing diff, review or backend logic:

| Module | Reused in M7 | Extension |
|---|---|---|
| [`changes.rs`](../../crates/hallmark-app/src/changes.rs) | `ChangeEntry`, `ChangeSection`, `display_rows`, `LIST_ROW_HEIGHT`, `RepoSnapshot` / `RepoAction` / `RepoEvent`, staging/discard commands | Feed the Unassigned column; `Assignment` records target lane/card; `alt+s` / `alt+h` / `alt+l` become keyboard assignment equivalents |
| [`diff_view.rs`](../../crates/hallmark-app/src/diff_view.rs) | `DiffViewerState`, `ROW_HEIGHT`, `LineAnchor`, `HunkAnchor`, `Annotation` / `AnnotationKind`, unified/side-by-side, word and syntax highlights, whitespace/CRLF toggles | Focus pane for the selected lane/commit; `LineAnchor` keys tie assignments, risk flags and agent findings to the same rows |
| [`pre_push.rs`](../../crates/hallmark-app/src/pre_push.rs) | `PushDecision`, `RiskConfig` / `RiskReport`, `VerifyRunner` / `VerificationStore`, reviewed marks, guarded push | Per-session pre-push drawer and tab badges (#126) |
| [`agent_review.rs`](../../crates/hallmark-app/src/agent_review.rs) | `AgentReviewState`, `CheckpointSummary`, `ApprovalItem`, intent grouping, findings as `LineAnchor` annotations, two-step suggestion confirmation, Hallmark-run verify | WorktreeTask session tab; no chat or prompt console (#131) |
| [`worktree_dashboard.rs`](../../crates/hallmark-app/src/worktree_dashboard.rs) | `WorktreeRow`, `WorktreeAction` / `WorktreeEvent`, `WorktreeRemovalApproval`, unsaved-work confirmation | PR and agent worktree isolation and safe close (#130, #131) |
| [`reorder.rs`](../../crates/hallmark-app/src/reorder.rs) | `CommitDrag`, `DragMode`, `ReorderAction` / `ReorderEvent`, preview-overlay confirmation, `PublishedApproval`, cherry-pick targets | Commit rubbing (squash/split/move/undo) and `CommitDrag` drops onto lane rails and stacks (#120–#122) |
| [`jj_view.rs`](../../crates/hallmark-app/src/jj_view.rs) | `JjMeta`, `JjAction::{SplitFile, SplitHunk, SplitLine, RestoreFile, UndoLast, CreateBookmark}`, `apply_capabilities`, `open_jj` | JjChange lanes, capability gating and op-log undo (#129) |
| [`huge_diff.rs`](../../crates/hallmark-app/src/huge_diff.rs) | `HugeDiffModel`, streaming 100k+ line rows, `.virtual_overscan(..)` | Focus pane for huge lane/PR diffs (#125, #135) |
| [`history.rs`](../../crates/hallmark-app/src/history.rs), [`shell.rs`](../../crates/hallmark-app/src/shell.rs), [`command.rs`](../../crates/hallmark-app/src/command.rs) | History graph and commit rows; `ViewId`, `CommandRegistry`, `Keymap`, command palette, `on_key_capture`, `poll` | Existing `ViewId` views stay reachable from the navigation rail so current headless smoke scripts keep passing; all new actions register commands in `default_commands()` |

New commands introduced for M7 are registered through the same `CommandRegistry` with explicit
`Command` definitions so `python3 scripts/check_docs.py` (which reads `COMMAND_SOURCE_ORDER` in
`scripts/check_docs.py`) and the generated [keyboard reference](../keyboard.md) stay in sync (#133).

### 5. Drag payloads and keyboard equivalents

Dragging never writes to the repository: each payload produces a typed drop target and a
preview/confirmation step (as in `reorder::overlay`), with published-history approval and
plain-language undo after application. Payloads use Rune's `DragPayload::new(value)` and
`p.is::<T>()` / `.on_payload_drop_as(...)` APIs already used by `history.rs` and `reorder.rs`:

```rust
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDrag {
    pub repo_id: RepoId,
    pub path: String,
    pub section: ChangeSection, // Unassigned Staged/Unstaged, or lane staged zone
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HunkDrag {
    pub repo_id: RepoId,
    pub path: String,
    pub hunk_index: usize,
    pub anchor: LineAnchor,
    pub section: ChangeSection,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineDrag {
    pub repo_id: RepoId,
    pub path: String,
    pub hunk_index: usize,
    pub line_indices: Vec<usize>,
    pub anchor: LineAnchor,
    pub selection: HunkSelection,
}

/// Extends `reorder::CommitDrag { oid, index, selection }` with the source lane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitDrag {
    pub oid: String,
    pub index: usize,
    pub selection: Vec<String>,
    pub from_lane: Option<LaneId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaneDrag {
    pub lane_id: LaneId,
    pub session_id: SessionId,
    pub stack_index: Option<usize>,
}
```

| Drag | Drop target | Result (subject to `CapabilitySet`) |
|---|---|---|
| `FileDrag`, `HunkDrag`, `LineDrag` | Lane card "Start a commit..." zone | Create `Assignment`; Git `stage_hunks` + virtual-branch commit, jj `split` / `restore` |
| `FileDrag`, `HunkDrag`, `LineDrag` | Specific `LaneCard` in a commit rail | Absorb into that commit and restack above (preview + `PublishedApproval` if published; #120) |
| `FileDrag`, `HunkDrag`, `LineDrag` | Unassigned column | Unassign: reverse assignment, restore working-tree bytes (#119) |
| `CommitDrag` | Another commit in the same rail | Reorder / squash per `reorder::DragMode` (#122) |
| `CommitDrag` | Another lane card or branch target | Move commit between lanes or preview cherry-pick (#122, `reorder.rs`) |
| `LaneDrag` | Another lane header / stack | Move lane between stacks or reorder within a stack (acyclic topology check; #121) |
| `LaneDrag` (tab strip) | Another tab | Reorder session tabs (#113) |

Every drag has a keyboard/command-palette equivalent, with no default chord conflicts on any
platform (`CommandRegistry` rejects conflicts via `Chord::same_keys`, and `mod` is
`ChordMod::Primary` — ⌘ on macOS, Ctrl on Linux/Windows):

| Gesture | Keyboard equivalent (command id) |
|---|---|
| Select next / previous unassigned file, hunk, lane, commit | `alt+j` / `alt+k` (`changes.next_file` / `changes.previous_file`) plus lane/tab navigation commands in `Session` category |
| Assign selected file / hunk / line to focused lane | `alt+s` (`changes.stage_file`), `alt+h` (`changes.stage_hunk`), `alt+l` (`changes.stage_line`) + "Assign to lane…" lane picker command |
| Unassign selected change | `alt+u` (`changes.unstage_file`) / "Unassign from lane…" command |
| Absorb into commit | "Absorb into commit…" command with commit picker (reuses `alt+shift+p` preview / `alt+shift+enter` apply pattern from `reorder.rs`) |
| Reorder / squash / cherry-pick commits | `alt+shift+m`, `alt+shift+up`/`down`, `alt+shift+s`, `alt+shift+p`, `alt+shift+enter`, `alt+shift+x`, `alt+shift+z` (existing `reorder.*` / `cherry.*` commands) |
| Move lane / switch / reorder / close tab | Session and tab commands in `CommandRegistry`; `mod+1..9` and `mod+Tab` for tab activation |
| Switch view / open palette | `mod+1`–`mod+4` (`view.*`), `mod+p` (`palette.open`), `mod+k` (`view.keymap`) |

Interactive tab, lane, commit card and drag-handle elements all carry `.role(...)`, `.label(...)`,
`.focusable(true)` and a visible focus ring; `on_key_capture` runs before Rune's focus navigation
and lets text inputs keep text-editing keys. The generated keyboard reference is updated as M7
commands land.

### 6. Testing

- **Unit / property-based:** session registry transitions (no lost work on close/switch), serde
  round-trips and corrupt-store recovery, capability gating assertions that never render staging UI
  for jj, acyclic stack topology, assign/unassign content preservation, operation → undo
  invariants.
- **Headless Rune E2E:** PNG + element-tree snapshots and scripted key/drag input on real Git and
  jj fixtures, plus mounted-node count assertions proving `virtual_rows` bounds for tabs, lanes,
  commit rails and huge diffs (ADR 0001, [docs/e2e-snapshots.md](../e2e-snapshots.md)).
- **Docs:** `python3 scripts/check_docs.py` remains green (relative links, ADR index coverage and
  generated keyboard reference).

## Consequences

- Positive: one review-first workspace across Git, jj, PRs and agent tasks; parallel work in one
  folder with drag-and-drop plus full keyboard parity; explicit capability flags prevent fake jj
  staging; PR and agent work cannot disturb the primary working tree; existing Rune modules and
  virtualized diff machinery are reused.
- Negative: session persistence and multi-lane apply/unapply add state that must be reconciled
  with stock Git operations; 30+ tabs and many lanes need bounded virtualization and cache eviction;
  new M7 commands must be registered with conflict-free chords so the generated keyboard reference
  stays accurate.

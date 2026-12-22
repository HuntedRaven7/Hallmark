# ADR 0002: Shared domain model, capability sets and backend traits

- Status: Accepted (M0)
- Date: 2026-12-22
- Crate: `crates/hallmark-core`

## Context

Hallmark must present one reviewing UI over two very different local VCS models
(Git with an index and jj with a mutable working-copy change and op log) and four
different forge APIs (GitHub, GitLab, Forgejo, Gitea). `docs/PLAN.md` requires
that backend differences be explicit rather than hidden: "the UI reads
capabilities, so jj (no index) and each forge's quirks are explicit rather than
hidden." `hallmark-git`, `hallmark-jj`, `hallmark-forge`, `hallmark-review`,
`hallmark-agent`, `hallmark-cli` and `hallmark-app` all build on the same types,
and recorded fixtures plus the MCP agent interface have to serialize those types
without custom adapters.

## Decision

### Module layout and serialization policy

`hallmark-core` exposes a flat public API from six internal modules:

| Module | Contents |
|---|---|
| `ids` | Opaque `String`-backed newtypes: `RepoId`, `ChangeId`, `CommitId`, `OperationId`, `WorktreeId`, `RefName` |
| `diff` | `Diff` → `FileDiff` → `Hunk` → `DiffLine`, plus `LineKind`, `LineRange`, `FileStatus`, `FileMode`, `BinaryDiff`, `Rename`, `DiffStats` |
| `model` | `Repo`, `Remote`, `Author`, `Change`, `ChangeKind`, `ChangeStatus`, `Branch`, `Bookmark`, `Worktree`, `WorktreeStatus`, `Operation`, `OperationKind`, `Conflict`, `ConflictSide`, `ConflictStatus` |
| `forge` | Normalized `PullRequest`, `Reviewer`, `ReviewState`, `Comment`, `DiffSide`, `CheckRun`, `CheckStatus`, `PullRequestFilter`, `NewComment`, `ReviewEvent` |
| `capabilities` | `VcsKind`, `ForgeKind`, `VcsCapability`, `VcsCapabilities`, `ForgeCapability`, `ForgeCapabilities`, `Capability`, `CapabilitySet` |
| `traits` | `VcsBackend`, `ForgeProvider`, `HunkSelection`, `ConflictResolution`, `require_vcs`, `require_forge` |

Every domain type derives `serde::Serialize` + `serde::Deserialize`, `Debug`,
`Clone` and `PartialEq` (`Eq` wherever appropriate; `Copy` for plain enums and
newtypes). `CoreError` derives `thiserror::Error`. Timestamps are Unix seconds
(`i64`), paths are repo-relative `/`-separated UTF-8 `String`s, and identifiers
are opaque strings (jj change IDs are disambiguated prefixes, Git OIDs are hashes,
forge IDs may be base64 node IDs) so fixtures are JSON-safe on all three OSes.
No credentials or tokens appear in any domain type.

### Diff invariants

`Hunk::validate`, `FileDiff::validate` and `Diff::validate` check:

- every hunk has at least one line; `old_range.count` and `new_range.count`
  equal the number of lines on the old and new sides, which are contiguous from
  the corresponding range start;
- `Added` lines only exist on the new side, `Removed` only on the old side,
  `Context` on both;
- binary and metadata-only (`mode_change_only`) file diffs have no hunks;
- rename metadata requires `FileStatus::Renamed` or `Copied`, `rename.to ==
  FileDiff::path`, and `similarity <= 100`;
- file paths in a `Diff` are unique.

Line `text` omits the trailing LF but retains a CR from CRLF, so
`Hunk::apply_to_text` and `Hunk::reversed` round-trip CRLF text losslessly.
`BinaryDiff` stores only sizes and a `content_differs` flag, never blob bytes.

### Capability model

Capabilities are explicit named boolean fields (`VcsCapabilities`,
`ForgeCapabilities`) so UI code can write `caps.vcs.staging_index` or check an
enum flag dynamically via `CapabilitySet::supports(VcsCapability::StagingIndex)`
and `CapabilitySet::enabled()`. Capability structs use
`#[serde(default, deny_unknown_fields)]`: missing flags in fixtures default to
`false`, unknown flag names are rejected. `require_vcs` / `require_forge` return
`CoreError::UnsupportedCapability` naming the first missing flag, as a runtime
guard behind the UI's proactive checks.

Reference profiles are provided by `VcsCapabilities::{git, jj}` and
`ForgeCapabilities::{github, gitlab, forgejo, gitea}`; concrete backends return
their own `CapabilitySet` and may refine these flags as features land.

| `VcsCapability` flag | Git | jj | Why it matters to the UI |
|---|---|---|---|
| `staging_index` | yes | **no** | hide the Staged section and index actions for jj |
| `partial_staging` | yes | **no** | hunk/line staging via `git apply --cached` is Git-only |
| `working_copy_change` | no | yes | jj's `@` is a first-class mutable change |
| `branches` | yes | no | Git branch list vs jj bookmarks |
| `bookmarks` | no | yes | jj bookmark create/move/delete |
| `op_log` | no | yes | jj operation DAG with parents and restore-to |
| `reflog` | yes | no | Git reflog history |
| `undo` | yes | yes | plain-language undo (different implementations) |
| `rebase`, `squash`, `cherry_pick` | yes | yes | shared change manipulation |
| `split`, `absorb`, `colocated`, `first_class_conflicts` | no | yes | jj-specific workflows |
| `stash`, `rerere`, `pull`, `submodules` | yes | no | Git-specific workflows |
| `worktrees`, `conflict_markers`, `push`, `fetch` | yes | yes | shared baseline |

| `ForgeCapability` flag | GitHub | GitLab | Forgejo | Gitea | UI effect |
|---|---|---|---|---|---|
| `pull_requests` | yes | no | yes | yes | PR vs MR terminology and endpoints |
| `merge_requests` | no | yes | no | no | as above |
| `forks`, `draft_prs`, `labels`, `milestones`, `reviewers`, `worktree_checkout` | yes | yes | yes | yes | shared baseline |
| `inline_comments`, `approvals` | yes | yes | yes | yes | inline review and approve action |
| `review_threads`, `resolve_threads` | yes | yes | no | no | thread grouping and resolve buttons |
| `suggested_changes` | yes | yes | no | no | apply-suggestion action |
| `request_changes` | yes | no | yes | yes | review decision menu |
| `ci_status` | yes | yes | yes | yes | CI badge on PR rows |
| `ci_logs` | yes | yes | no | no | fetch log action |
| `graphql` | yes | no | no | no | batching strategy |
| `cross_repo_prs` | yes | no | yes | yes | fork-origin PRs |

Forgejo (including Codeberg) and Gitea share a deliberately conservative
baseline; capabilities can be enabled per provider once verified against live
instances.

### Trait contracts

Both traits use `async_trait`, take `&self`, avoid generic methods and return
owned values, so `&dyn VcsBackend` and `&dyn ForgeProvider` are object-safe and
`Send + Sync`. Async methods are boxed by `async-trait` with a `Send` bound,
which fits Rune's off-thread task pool (`rune::task::spawn` / `serve`); callers
never perform repository or network I/O in a UI frame.

```rust
#[async_trait]
pub trait VcsBackend: Send + Sync + fmt::Debug {
    fn name(&self) -> &'static str;
    fn capabilities(&self) -> CapabilitySet;
    fn supports(&self, required: &[VcsCapability]) -> bool { /* default */ }
    async fn detect(&self, path: &Path) -> Result<Option<Repo>>;
    async fn open(&self, path: &Path) -> Result<Repo>;
    async fn init(&self, path: &Path) -> Result<Repo>;
    async fn refresh(&self, repo: &RepoId) -> Result<Repo>;
    async fn worktrees(&self, repo: &RepoId) -> Result<Vec<Worktree>>;
    async fn change(&self, repo: &RepoId, id: &ChangeId) -> Result<Change>;
    async fn diff(&self, repo: &RepoId, id: &ChangeId) -> Result<Diff>;
    async fn branches(&self, repo: &RepoId) -> Result<Vec<Branch>>;
    async fn bookmarks(&self, repo: &RepoId) -> Result<Vec<Bookmark>>;
    async fn operations(&self, repo: &RepoId, limit: usize) -> Result<Vec<Operation>>;
    async fn conflicts(&self, repo: &RepoId, id: &ChangeId) -> Result<Vec<Conflict>>;
    async fn stage_hunks(&self, repo: &RepoId, hunks: &[HunkSelection]) -> Result<()>;
    async fn unstage_hunks(&self, repo: &RepoId, hunks: &[HunkSelection]) -> Result<()>;
    async fn commit(&self, repo: &RepoId, message: &str) -> Result<Change>;
    async fn undo(&self, repo: &RepoId, op: Option<&OperationId>) -> Result<Operation>;
    async fn resolve_conflict(&self, repo: &RepoId, conflict: &Conflict,
                              resolution: ConflictResolution) -> Result<()>;
    async fn push(&self, repo: &RepoId, target: &RefName, remote: &str) -> Result<()>;
    async fn fetch(&self, repo: &RepoId, remote: &str) -> Result<()>;
}

#[async_trait]
pub trait ForgeProvider: Send + Sync + fmt::Debug {
    fn name(&self) -> &'static str;
    fn kind(&self) -> ForgeKind;
    fn capabilities(&self) -> CapabilitySet;
    fn supports(&self, required: &[ForgeCapability]) -> bool { /* default */ }
    async fn current_user(&self) -> Result<String>;
    async fn list_pull_requests(&self, repo: &Remote, filter: PullRequestFilter)
        -> Result<Vec<PullRequest>>;
    async fn pull_request(&self, repo: &Remote, number: u64) -> Result<PullRequest>;
    async fn comments(&self, repo: &Remote, number: u64) -> Result<Vec<Comment>>;
    async fn post_comment(&self, repo: &Remote, number: u64, comment: &NewComment)
        -> Result<Comment>;
    async fn submit_review(&self, repo: &Remote, number: u64, event: ReviewEvent,
                           body: Option<&str>) -> Result<()>;
    async fn check_runs(&self, repo: &Remote, number: u64) -> Result<Vec<CheckRun>>;
    async fn check_logs(&self, repo: &Remote, number: u64, check_id: &str)
        -> Result<String>;
}
```

Methods that require an absent capability return
`CoreError::UnsupportedCapability`; `detect` never creates a repository; `init`
is called only after explicit user consent. `VcsBackend` writes are serialized
by the concrete backend's process pool (ADR 0001, Windows file-handling note).

### Mapping Git onto the model

- `gix` reads repo metadata (`Repo`), revwalk/trees/blobs (`Diff`, `Change`),
  status and branches (`Branch` with `ahead`/`behind` from upstream).
- The working tree produces two synthetic `Change` values with
  `ChangeKind::Unstaged` and `ChangeKind::Staged` (`is_working_copy = true`),
  letting the Changes view show "one diff view for staged and unstaged changes".
  `HunkSelection { path, hunk_index, line_indices }` feeds `git apply --cached`
  / `git apply --cached -R` for line-level staging; unsupported for jj.
- `git` CLI writes implement `commit`, `push`, `fetch`, `undo` (reflog) and
  `resolve_conflict`; Git reflog entries map to `Operation { kind, parents: [] }`.
- Linked worktrees map to `Worktree`, conflict markers in the working tree map
  to `Conflict` with `marker_start`/`marker_end`.

### Mapping jj onto the model

- `jj repo info` / `jj log` populate `Repo { kind: VcsKind::Jj, colocated }`
  and committed `Change` values; `ChangeId` is jj's change id while `CommitId`
  is its concrete commit id (a change id can be empty before commit).
- The working-copy change `@` maps to `ChangeKind::WorkingCopy` with
  `is_working_copy = true` and no `Staged`/`Unstaged` split. There is no index,
  so `stage_hunks`/`unstage_hunks` return `UnsupportedCapability` and the UI
  hides the staging controls.
- jj bookmarks map to `Bookmark { is_tracked, remote }`; `Branch` remains empty
  in a jj-only repo. `jj op log` entries map directly to `Operation` with
  `parents` (op-log DAG), and `undo(Some(op_id))` maps to `jj op restore`.
- First-class jj conflicts populate `Conflict { ours, theirs, base,
  resolved_text }` on materialized snapshots; `Worktree` maps to jj workspaces.
- Hallmark never creates `.jj/` implicitly: `JjBackend::detect` only detects an
  existing `.jj/`, and `init` is opt-in via explicit user action.

### Mapping the four forges onto the model

All providers convert their native PR/MR payloads into `PullRequest` with a
normalized `Diff`, `Comment` list (inline comments use `path`, `line`, `side`,
`thread_id`, `suggestion`) and `CheckRun` list:

| Forge | Native → normalized | Notable adaptations |
|---|---|---|
| GitHub | REST + GraphQL PR / review / check-run APIs | review threads with `resolve_threads`, suggested changes, `RequestChanges`, CI logs; `graphql` enabled for batched inbox queries; tokens from keyring or `gh` import |
| GitLab | Project merge requests, discussion notes, pipeline jobs | `ReviewState` maps WIP/Draft MRs; discussions map to `review_threads`, approvals to `Approved`, no `RequestChanges`; MRs are project-scoped (`cross_repo_prs = false`) |
| Forgejo | PRs, review comments, commit statuses (Codeberg runs Forgejo) | no GitHub-style resolvable threads or suggestion blocks; conservative `ci_logs = false` |
| Gitea | PRs, review comments, commit statuses | same conservative baseline as Forgejo; can be refined independently later |

`Remote { url, forge: Option<ForgeKind> }` carries the repository identity;
provider authentication is injected into concrete provider structs and never
serialized into `hallmark-core` types or fixtures.

### Review model and agent interface

`hallmark-review` builds risk flags and "since last review" state on top of
`Change`, `Diff` and `PullRequest`; `hallmark-agent` serializes the same types
for MCP findings (inline `Comment`s / suggested edits), keeping agent work in
its own worktree with `Operation` checkpoints. Applying an agent edit goes
through `VcsBackend::stage_hunks`/`commit` with explicit human approval.

## Testing

- Unit tests cover reference capability profiles, capability guards and errors,
  diff validation and stats, binary/rename/mode-change handling, CRLF-preserving
  hunk application and reversal, `RefName` parsing, change mutability, and
  object-safety assertions for both traits.
- Property-based tests (`proptest`, in `crates/hallmark-core/src/tests/proptests.rs`)
  generate valid diffs and full `DomainFixture` values and assert JSON
  serialization round-trips, diff structural invariants, `DiffStats`
  consistency, hunk reversal involution (modulo the forward-only unified
  header), and patch-inverse invariants (`apply(hunk)` then
  `apply(hunk.reversed())` restores the original CRLF text).

## Consequences

- Positive: one JSON-serializable vocabulary across UI, CLI, conformance suites,
  recorded forge fixtures and the agent interface; backend quirks are visible
  data rather than `if backend == "jj"` branches scattered through the UI;
  `dyn` dispatch keeps plugin/backend wiring simple.
- Negative: `async-trait` boxes futures (one allocation per async call, fine at
  UI interaction rates); opaque string IDs are not type-checked for format, so
  backends must handle malformed IDs defensively; capability profiles are
  conservative until each provider is exercised against live services.

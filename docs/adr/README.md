# Architecture Decision Records (ADRs)

This directory records significant design decisions for Hallmark. Each ADR is a numbered,
immutable Markdown file; when a decision changes, add a new ADR rather than rewriting history.
See [docs/PLAN.md](../PLAN.md) for the overall plan and [docs/architecture.md](../architecture.md)
for the current crate-level architecture.

## Index

| ADR | Status | Date | Decision summary |
|---|---|---|---|
| [0001 — Rune as the Hallmark UI platform](0001-rune-platform.md) | Accepted (M0 spike verified on Linux, macOS and Windows in CI) | 2026-12-22 | Adopt [Rune](https://github.com/anomalyco/rune) as the GPU-rendered Rust UI platform, pinned to one exact `dev` revision inherited by every Rune crate (`[workspace.dependencies].rune`); rely on first-party windowing, file watching, credentials and headless `--snap`/`--tree` testing. |
| [0002 — Shared domain model, capability sets and backend traits](0002-domain-model.md) | Accepted (M0) | 2026-12-22 | Define one JSON-safe domain vocabulary in `hallmark-core` (`Diff > FileDiff > Hunk > DiffLine`, `Repo`, `Change`, `PullRequest`, `Operation`, `Conflict`) with explicit `VcsCapabilities` / `ForgeCapabilities` and object-safe `VcsBackend` / `ForgeProvider` traits so backend differences are data, not UI branches. |
| [0003 — Shared forge HTTP layer and OS credential storage](0003-forge-http-and-credentials.md) | Accepted (M3, issues #38 and #40) | 2026-12-22 | Share one `ForgeHttpClient` (ETag conditional cache, visible rate limits, jittered retries, timeouts, proxies, rustls) across all forge providers and store tokens only in the OS keyring via `CredentialStore` / `SecretToken` backed by `rune::credentials::Credentials::system()`. |
| [0004 — GitHub sign-in, `gh` import and multiple accounts](0004-github-auth-and-accounts.md) | Accepted (M3, issues #39 and #41) | 2026-12-22 | Use public-client OAuth 2.0 device flow with a deployer-supplied `HALLMARK_GITHUB_CLIENT_ID` and minimal `read:user repo` scopes; offer optional read-only `gh` credential import; identify accounts as `{forge}/{host}/{login}` with explicit per-repo, per-org and per-host mapping. |
| [0005 — Agent review interface: MCP over stdio and authenticated loopback socket](0005-agent-review-interface.md) | Accepted (M6, issues #65 and #66) | 2026-12-22 | Expose Hallmark's review surface to coding agents and the `hallmark` CLI via MCP JSON-RPC 2.0 over stdio plus an authenticated loopback-only socket (Unix socket / Windows named pipe / optional localhost TCP); read-only by default with per-repo permission and single-use human approval gates on mutations; no chat console and no custom wire protocol. |
| [0006 — Tabbed session workspace and GitButler lane mapping](0006-tabbed-session-workspace.md) | Accepted (M7, issue #112) | 2026-12-23 | Define the M7 tabbed-session workspace (`Session`, `SessionTab`, `SessionKind`, `Lane`, `LaneCard`, `Assignment`) mapped onto `hallmark-core`, its exact Rune layout with `virtual_rows` nesting, Git vs jj capability mapping (no fake jj staging), worktree isolation for PR/agent sessions, reuse of existing `hallmark-app` modules, and typed drag payloads with keyboard equivalents. |
| [0007 — Yaru-inspired default theme and theming architecture](0007-yaru-inspired-theming.md) | Accepted (M7, issue #136) | 2026-12-23 | Define Hallmark's Yaru-inspired Ubuntu × GitButler identity (Ubuntu Orange, Aubergine, flat chrome, light/dark/mixed/high-contrast variants, 12 contrast-optimized accents), a serde-safe `HallmarkTheme` / `ThemeTokens` model replacing `rune::tok::theme` / `tok::accent`, original Apache-2.0 asset licensing boundaries, and the #137–#143 migration plan. |

## Pinned Rune revision

ADR 0001 pins Rune to dev rev `c62320682976b6886bfdcc3145913c95ab4bb96e`. ADR 0003 relies on
that same pin for `rune::credentials::Credentials::system()` and `rune::task::spawn`. Every Rune
dependency in the workspace inherits `[workspace.dependencies].rune`, `scripts/check_rune_pins.py`
verifies a single resolved Rune git source, and `RUNE_REV` in `.github/workflows/ci.yml` is kept
in sync. When bumping the pin, follow [CONTRIBUTING.md](../../CONTRIBUTING.md) and record notable
platform changes in a new ADR.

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

## Pinned Rune revision

ADR 0001 pins Rune to dev rev `c62320682976b6886bfdcc3145913c95ab4bb96e`. ADR 0003 relies on
that same pin for `rune::credentials::Credentials::system()` and `rune::task::spawn`. Every Rune
dependency in the workspace inherits `[workspace.dependencies].rune`, `scripts/check_rune_pins.py`
verifies a single resolved Rune git source, and `RUNE_REV` in `.github/workflows/ci.yml` is kept
in sync. When bumping the pin, follow [CONTRIBUTING.md](../../CONTRIBUTING.md) and record notable
platform changes in a new ADR.

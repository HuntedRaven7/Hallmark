# Testing forge providers

Hallmark's forge layer is verified at three levels, all sharing one normalized
`hallmark-core` model (`PullRequest`, `Comment`, `CheckRun`, `Reviewer`, `Diff`,
`CapabilitySet`, `CoreError`):

1. **Shared provider contract** (`crates/hallmark-forge/tests/provider_contract.rs`):
   one parameterized contract suite executed against all four `ForgeProvider`
   implementations — `GitHubProvider`, `GitLabProvider`, `ForgejoProvider` and
   `GiteaProvider` — using sanitized recorded fixtures under
   `crates/hallmark-forge/tests/fixtures/`, replayed through `wiremock`.
2. **Live-container contract**: the same normalized invariants exercised against
   running local Forgejo / Gitea servers when the `HALLMARK_*_E2E_*` variables
   are set.
3. **Container smoke tests** (`crates/hallmark-forge/tests/container_smoke.rs`):
   Docker-gated E2E checks against the seeded local instances from #58.

See [docs/PLAN.md](PLAN.md) for the overall testing strategy.

## Shared provider contract suite

```sh
cargo test -p hallmark-forge --test provider_contract -- --nocapture
```

Four thin entry points (`contract_github`, `contract_gitlab`, `contract_forgejo`,
`contract_gitea`) invoke the single `verify_contract` function, which asserts:

| Area | Invariants |
|---|---|
| Identity & capabilities | `name()`, `kind()`, exact `CapabilitySet::forge(...)`, every `ForgeCapability::all()` flag against `supports()`, exactly one of `pull_requests` / `merge_requests` |
| `current_user` | Resolves the fixture login via provider-specific auth header and reuses the ETag-cached body on a second call (`304 Not Modified`) |
| `list_pull_requests` | Non-empty normalized list, `PullRequest` invariants, `assigned_to`, `author`, `state` and `limit` filters |
| `pull_request` | `Diff::validate()`, non-empty files/additions, comment and check invariants, `comments()` equals `pr.comments`, `check_runs()` equals `pr.checks` |
| `check_logs` | Log marker for providers with `ci_logs`; `UnsupportedCapability` guard for the rest |
| `post_comment` | Top-level and inline comment normalization with echoed bodies, `suggestion` and thread-reply capability guards |
| `submit_review` | `Comment`, `Approve` and `RequestChanges` decisions, plus `UnsupportedCapability` when absent |
| Error mapping | 404 -> `CoreError::NotFound`, 503 -> `CoreError::Backend`, malformed remote -> `CoreError::Backend` |
| Token hygiene | Example tokens never appear in provider/client `Debug`, request URLs, request bodies, errors, diffs, comments or logs; auth header matches the provider scheme |
| ETag / invalidation | Repeat `pull_request()` returns an equal model with `cache_stats().not_modified` increased; mutations invalidate cached PR URLs |

### Capability-gated skips

Checks that depend on a missing capability print a reason such as:

```text
SKIP check_logs for forgejo: lacks capability ci_logs
SKIP post_comment(suggestion) for gitea: lacks capability suggested_changes
SKIP submit_review(RequestChanges) for gitlab: lacks capability request_changes
```

and verify that the corresponding trait method returns
`CoreError::UnsupportedCapability` instead of failing the suite.

## Local Forgejo and Gitea test containers

The compose files bind loopback ports only:

| Service | Compose file | HTTP | SSH | Image |
|---|---|---|---|---|
| Forgejo | `docker/forgejo.yml` | `127.0.0.1:3000` | `127.0.0.1:2222` | `codeberg.org/forgejo/forgejo:11.0` |
| Gitea | `docker/gitea.yml` | `127.0.0.1:3001` | `127.0.0.1:2223` | `docker.io/gitea/gitea:1.24` |

`scripts/forge-containers.sh` starts the stacks, waits for `/api/v1/version`,
and seeds both instances via their admin CLI and REST API:

- users: `hallmark` (admin), `alice` (admin reviewer), `bob` (PR author);
- org/repo: `acme/widget` (initialized on `main`);
- branch `feature/etag` with a `src/lib.rs` commit;
- open PR #1 from `bob`, assigned/review-requested to `alice`;
- an issue comment, an `APPROVED` review from `alice`, and a `ci/unit`
  success commit status on the PR head.

```sh
# Launch and seed both servers (writes ephemeral test env to a mode-0600 file)
./scripts/forge-containers.sh up

# Inspect readiness / print exportable test env / run live E2E
./scripts/forge-containers.sh status
./scripts/forge-containers.sh env
./scripts/forge-containers.sh test

# Stop (add -v to wipe the named volumes for a fresh seed)
./scripts/forge-containers.sh down
./scripts/forge-containers.sh down -v
```

To run the live contract directly with the exported variables:

```sh
set -a
source "${HALLMARK_CONTAINER_ENV_FILE:-/tmp/hallmark-forge-containers.env}"
set +a
cargo test -p hallmark-forge --test container_smoke --test provider_contract -- --nocapture
```

### Optional live-instance environment variables

Both families use the same four required variables plus an optional expected
login:

| Forgejo | Gitea | Meaning |
|---|---|---|
| `HALLMARK_FORGEJO_E2E_URL` | `HALLMARK_GITEA_E2E_URL` | Base URL, e.g. `http://127.0.0.1:3000` |
| `HALLMARK_FORGEJO_E2E_TOKEN` | `HALLMARK_GITEA_E2E_TOKEN` | Test access token (never a real credential) |
| `HALLMARK_FORGEJO_E2E_REMOTE` | `HALLMARK_GITEA_E2E_REMOTE` | Git remote URL, e.g. `http://127.0.0.1:3000/acme/widget.git` |
| `HALLMARK_FORGEJO_E2E_PR` | `HALLMARK_GITEA_E2E_PR` | Seeded PR number, e.g. `1` |
| `HALLMARK_FORGEJO_E2E_USER` | `HALLMARK_GITEA_E2E_USER` | Optional expected login (default `alice`) |

Additional knobs:

- `HALLMARK_CONTAINER_ENV_FILE`: path for the generated mode-0600 env file
  (defaults to `${TMPDIR:-/tmp}/hallmark-forge-containers.env`; CI uses
  `$RUNNER_TEMP/hallmark-forge-containers.env`).
- `HALLMARK_FORGE_CONTAINERS`: comma-separated subset `forgejo,gitea`.
- `HALLMARK_FORGE_CONTAINER_E2E`: `0` disables container smoke tests;
  `1` opts in on non-Linux hosts where Docker is available.

### Security

The fixed admin password in `scripts/forge-containers.sh` is a well-known
fixture credential for throwaway loopback containers only. Generated access
tokens are written solely to the mode-0600 env file outside the repository and
are redacted from the script's normal output. **Never commit real credentials,
tokens or private server URLs to fixtures or logs.**

## CI behaviour

`.github/workflows/forge-containers.yml` runs on Linux (`ubuntu-latest`): it
checks Docker and `docker compose` availability, validates the compose files,
launches and seeds both containers, runs `container_smoke` and `provider_contract`
with `--nocapture`, and tears the containers down.

Desktop jobs (`cargo test --workspace` on macOS/Windows) and container-less
runs skip the container smoke tests cleanly with a printed reason such as
`SKIP Gitea container smoke: container E2E runs on Linux CI by default` or
`SKIP Forgejo container smoke: Docker daemon is not available`.

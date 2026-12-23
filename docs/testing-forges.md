# Testing forge providers

Hallmark's forge layer is tested at three levels:

1. **Shared provider contract** (`crates/hallmark-forge/tests/provider_contract.rs`):
   one parameterized suite for `GitHubProvider`, `GitLabProvider`, `ForgejoProvider`
   and `GiteaProvider`, replaying sanitized recorded fixtures through `wiremock`.
2. **Optional live-container contract** in the same file: the same normalized-model
   invariants exercised against local Forgejo / Gitea servers.
3. **Container smoke tests** (`crates/hallmark-forge/tests/container_smoke.rs`):
   Docker-gated E2E checks against seeded local instances.

See [docs/PLAN.md](PLAN.md) for the testing strategy.

## Running the shared contract suite

```sh
cargo test -p hallmark-forge --test provider_contract -- --nocapture
```

Every capability-gated check prints `SKIP <check>: <provider> lacks <capability>`
when a provider does not advertise the required flag, and instead asserts that the
corresponding trait method returns `CoreError::UnsupportedCapability`.

## Local Forgejo and Gitea containers

See the sections below (updated as the container setup lands).

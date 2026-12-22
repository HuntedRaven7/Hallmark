# Contributing to Hallmark

Hallmark is an Apache-2.0 Rust workspace. See [docs/PLAN.md](docs/PLAN.md) for the architecture and milestone plan.

## Local setup

- Rust 1.100.1 (pinned in `rust-toolchain.toml`); `rustfmt` and `clippy` components.
- On Linux, Rune loads `libxkbcommon0` and `libwayland-client0` at runtime; install them to open windows or run keyboard tests. Headless `--snap`/`--tree` runs need no display server.
- Python 3.11+ for the Rune pin and smoke-artifact checks.

## Workspace layout

| Crate | Responsibility |
|---|---|
| `hallmark-core` | Shared domain model and capability sets |
| `hallmark-git` | `gix` reads + `git` CLI writes |
| `hallmark-jj` | Opt-in jj backend |
| `hallmark-forge` | ForgeProvider + GitHub/GitLab/Forgejo/Gitea |
| `hallmark-review` | Review model, risk flags, verification runner |
| `hallmark-agent` | MCP over stdio, loopback socket, permissions, checkpoints |
| `hallmark-cli` | `hallmark` CLI |
| `hallmark-app` | Rune desktop UI |

## Before opening a PR

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
python3 scripts/check_rune_pins.py
cargo build -p hallmark-app
target/debug/hallmark-app --snap smoke/diff.png --settle --size 900x640
target/debug/hallmark-app --tree smoke/tree.json --settle
python3 scripts/check_smoke.py smoke/diff.png smoke/tree.json
```

CI runs the above on Linux, macOS and Windows, plus `cargo-deny`, `cargo audit` and a coverage gate.

## Fuzzing

`fuzz/` holds a standalone `cargo-fuzz` target for the risk flag engine (`risk_flags`),
kept outside the workspace so CI and `cargo-deny` use the workspace lockfile:

```sh
cargo +nightly fuzz run risk_flags
```

## Rune dependency rules

Rune is pre-release. All Rune dependencies must inherit `[workspace.dependencies].rune` so that every line uses the same `git` URL and `rev`. Do not add `[patch.crates-io]` entries unless the pinned Rune revision requires them; `scripts/check_rune_pins.py` enforces this. When bumping the pin, update `RUNE_REV` in `.github/workflows/ci.yml`, regenerate `Cargo.lock`, run the checks above, and record notable platform changes in `docs/adr/`.

## Headless UI checks

Rune apps can render to PNG and dump their element tree without a display server:

```sh
target/debug/hallmark-app --snap out.png --settle --size 900x640
target/debug/hallmark-app --tree tree.json --settle
```

Use `App::headless_runtime` or `rune::Runtime` for integration tests inside `cargo test`. Give elements stable `.key(..)` values so element-tree assertions are meaningful.

## Commits and issues

Keep commits focused and reference the issue they close. Every implementation issue should state its acceptance criteria and required test level.

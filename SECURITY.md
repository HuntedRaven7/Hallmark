# Security Policy

## Reporting a vulnerability

Please report security issues privately via GitHub's private vulnerability reporting on this repository, or by contacting the maintainers directly. Do not open a public issue with exploit details or credentials.

## Secrets

- Tokens and credentials are stored only in the OS keyring (Keychain, Secret Service, Credential Manager), via Rune's `credentials` API or an equivalent platform bridge.
- Never commit credentials, API tokens, or real account data to fixtures, logs, snapshots, or tests. Use dedicated test accounts and sanitized fixtures.
- Importing credentials from `gh`, `glab` or `tea` is a one-time user-initiated convenience; those CLIs are never runtime dependencies.

## Local listeners and subprocesses

- Local listeners (agent socket, MCP bridge) bind loopback only (`127.0.0.1`, `::1`, Unix socket, or Windows named pipe) and require authentication. Never bind to `0.0.0.0`.
- Git, jj and verification commands are spawned with explicit argument vectors (never a shell string) and with per-repo permissions and human approval for agent mutations.

## Dependency and CI checks

CI runs `cargo deny check advisories bans licenses sources` and `cargo audit` on every push and pull request. `deny.toml` restricts Git sources to the pinned Rune revision.

## Design references

- [ADR 0003](docs/adr/0003-forge-http-and-credentials.md): shared forge HTTP layer, URL/header
  redaction and OS keyring credential storage.
- [ADR 0004](docs/adr/0004-github-auth-and-accounts.md): public-client OAuth device flow, minimal
  scopes, read-only `gh` import and token-free account metadata.
- [docs/architecture.md](docs/architecture.md): process boundaries, capability guards and the
  planned MCP / loopback agent interface.

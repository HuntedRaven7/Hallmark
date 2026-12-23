# ADR 0004: GitHub sign-in, `gh` import and multiple accounts

- Status: Accepted (M3, issues #39 and #41)
- Date: 2026-12-22
- Crate: `crates/hallmark-forge`

## Context

M3 (#39, #41) needs GitHub sign-in and multiple accounts per forge, with per-repo
account selection. Hallmark is a desktop app distributed to end users, so it must
not embed an OAuth client secret, must never modify the user's `gh` configuration,
and must keep every token in the OS keyring via `ForgeCredentials` (ADR 0003).

## Decision

### Public-client OAuth device flow (`hallmark_forge::auth::device_flow`)

Hallmark uses GitHub's OAuth 2.0 Device Authorization Grant with **only a public
`client_id`**. GitHub's device flow does not require `client_secret`: the
`POST /login/device/code` and `POST /login/oauth/access_token` endpoints take
`client_id`, `scope`, `device_code` and the device-code grant type. The OAuth App
must have **device flow enabled** in its GitHub app settings (GitHub disabled it by
default for new apps in 2022 to limit phishing); otherwise the token endpoint
returns `device_flow_disabled`, which Hallmark reports with an actionable message.

- The client ID is **configured by the person deploying/building Hallmark**, never
  embedded in source, fixtures or logs: `HALLMARK_GITHUB_CLIENT_ID` (or
  `DeviceFlowConfig { client_id, .. }` constructed programmatically). No field,
  environment variable or wire request in Hallmark carries a client secret.
- Endpoints are configurable (`HALLMARK_GITHUB_DEVICE_CODE_URL`,
  `HALLMARK_GITHUB_TOKEN_URL`, `HALLMARK_GITHUB_API_URL`) so GitHub Enterprise
  Server and local mock servers work with the same code path.
- `GitHubDeviceFlow::begin` returns a `DeviceAuthorizationPrompt` containing the
  verification URL, the `user_code`, the expiry/interval and the exact minimal
  scopes being requested. The UI **must display this prompt before the person
  authorizes**; the secret `device_code` stays inside `DeviceFlowSession`
  (`Debug` redacted, never `Serialize`).
- Polling honours the server's `interval` and `expires_in`, increases the interval
  on `slow_down`, and maps `authorization_pending`, `access_denied`,
  `expired_token`, `device_flow_disabled`, `incorrect_client_credentials` and
  `incorrect_device_code` to distinct outcomes/errors. No token or device code
  appears in any error message.
- After authorization, Hallmark calls `GET /user` with the token to resolve the
  authenticated `login` and stores the token under its `AccountId` key in
  `ForgeCredentials` using `AsyncCredentialStore` (off the UI thread).

#### Minimal scopes (`hallmark_forge::auth::scopes`)

Classic GitHub OAuth scopes are coarse. The default `ScopeProfile::Review` asks
for **`read:user repo`**: `read:user` identifies the signed-in account via
`/user`, and `repo` is the narrowest classic scope that allows reading private
pull requests and posting review comments/inline suggestions. `ScopeProfile::PublicOnly`
asks for `read:user public_repo` for public-repo-only use. Each scope carries a
plain-language description for the consent prompt. Hallmark never asks for
`workflow`, `admin:*`, `gist` or `delete_repo`. Server-granted scopes are read
from the `scope` response field for display only.

### Optional, read-only `gh` import (`hallmark_forge::auth::gh_import`)

`GhImporter` offers one-click import of existing host-scoped `gh` tokens:

1. **Preferred**: read-only parse of `gh`'s `hosts.yml` (`GH_CONFIG_DIR`,
   `XDG_CONFIG_HOME/gh`, `$HOME/.config/gh`, `%APPDATA%\gh`), extracting
   `oauth_token`, `user` and `scopes` per host with a small YAML-subset parser
   (no new dependency, no writes).
2. **Fallback**: run read-only `gh auth status` to discover hosts/logins/scopes,
   then `gh auth token --hostname <host>` to obtain each host's token.

A command allowlist at the `GhCliRunner` boundary permits **only** `auth status`
and `auth token --hostname <host>`; `auth login`, `auth logout`, `auth refresh`,
`auth set` and `config` are rejected before spawning. Every subprocess uses
`stdin = null`, `GH_PROMPT_DISABLED=1` and a timeout, so no interactive `gh`
prompt can ever appear. `GhImportPreview` shows the accounts and scopes to be
imported without exposing tokens; imported tokens go directly into
`ForgeCredentials`. Import is entirely optional and never changes `gh` state.

### Multiple accounts (`hallmark_forge::accounts`)

An `AccountId` is a canonical, token-free string `{forge}/{host}/{login}`, e.g.
`github/github.com/alice`. It encodes the forge kind and host (including port),
so self-hosted instances never collide with github.com or with each other.

`AccountStore` owns an `Arc<ForgeCredentials>` plus in-memory non-secret
account selection state:

- `add_account`, `remove_account`, `set_active`, `set_default`, `sign_out`.
  Removing an account deletes its keyring token and all mapping rules pointing
  to it, and updates the active/default selection.
- `list()` returns `Vec<AccountInfo>` — plain `Serialize`/`Deserialize` metadata
  (id, forge, host, login, source, active/default flags) with **no secrets** — for
  the UI account switcher.
- Remote-to-account resolution (`account_for_remote`, `token_for_remote`) parses
  HTTPS, SSH, `ssh://`, `git://` and scp-like remotes into `RemoteIdentity {
  host, owner, name, forge }`. Precedence:
  1. explicit per-repo `AccountMappingRule::Repo { host, repo, account }`;
  2. `AccountMappingRule::Org { host, org, account }`;
  3. `AccountMappingRule::Host { host, account }`;
  4. account with matching host + forge whose login equals the remote's URL
     user (e.g. `https://alice@github.com/org/repo.git`);
  5. default account for that host + forge, then the active account for that
     host + forge, then the sole account for that host + forge.
  When multiple accounts match and none is selected, resolution returns `None`
  so the UI can ask the person rather than guessing. `select_account_for_repo`
  persists a per-repo rule in memory; the host config layer can seed or export
  rules. Explicit rules are validated against the known accounts.

## Testing

- **Unit**: scope profiles and descriptions, `DeviceFlowConfig` validation and
  form encoding, RFC 8628 status mapping and interval growth, `hosts.yml` and
  `gh auth status` parsing, read-only command allowlist, `AccountId` and remote
  URL parsing, mapping precedence, add/remove/switch invariants, secret redaction
  in `Debug` and errors.
- **Contract** (`tests/auth_contract.rs`): recorded fixtures replayed through
  `wiremock` for device-code/token polling, scope display, denial/expiry,
  `device_flow_disabled`, and both `gh` import paths.
- **E2E** (`tests/accounts_e2e.rs`): full device-flow and `gh`-import sign-ins
  against a mock GitHub server, per-repo/org/host account mapping, switching and
  removal, verifying that API requests carry the right bearer token and that no
  token appears in serialized account lists or logs.

## Consequences

- Positive: no secret is embedded in the binary; sign-in works for GitHub.com,
  GitHub Enterprise and mock servers; `gh` remains untouched; one credential
  store and one account model serve all four forges in M4.
- Negative: OAuth classic scopes are coarser than fine-grained PATs; private
  repository review requires the `repo` scope. Per-repo mapping rules are held in
  memory until the app configuration layer persists them, so selections reset on
  restart unless re-seeded from config.

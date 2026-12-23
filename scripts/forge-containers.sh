#!/usr/bin/env bash
# Launch, seed and inspect local Forgejo and Gitea test servers (issue #58).
#
# Everything here is for local/CI testing only. The fixed admin password below is a
# well-known *test fixture* credential for ephemeral loopback containers; generated
# access tokens are written only to a mode-0600 env file outside the repository.
# Never reuse these credentials on a real forge.
#
# Usage:
#   scripts/forge-containers.sh up       # start, wait, seed both servers (default)
#   scripts/forge-containers.sh seed     # seed already-running servers
#   scripts/forge-containers.sh status   # report readiness and seeded PR numbers
#   scripts/forge-containers.sh env      # print exported HALLMARK_*_E2E_* variables
#   scripts/forge-containers.sh test     # run container smoke + live contract tests
#   scripts/forge-containers.sh down     # stop and remove volumes (-v for clean reset)
#
# Environment:
#   HALLMARK_CONTAINER_ENV_FILE   where to write test env exports (default: ${TMPDIR:-/tmp}/hallmark-forge-containers.env)
#   HALLMARK_FORGE_CONTAINERS     comma-separated subset: forgejo,gitea (default: both)

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ENV_FILE="${HALLMARK_CONTAINER_ENV_FILE:-${TMPDIR:-/tmp}/hallmark-forge-containers.env}"
FORGEJO_URL="${HALLMARK_FORGEJO_E2E_URL:-http://127.0.0.1:3000}"
GITEA_URL="${HALLMARK_GITEA_E2E_URL:-http://127.0.0.1:3001}"

# Test-only fixture credentials for throwaway loopback containers.
E2E_ADMIN="hallmark"
E2E_PASSWORD="hallmark-e2e-local-only"
E2E_USER="alice"
E2E_AUTHOR="bob"
ORG="acme"
REPO="widget"
BRANCH="feature/etag"

RESPONSE_BODY=""
RESPONSE_STATUS=""

log() { printf '[forge-containers] %s\n' "$*"; }
die() { printf '[forge-containers] ERROR: %s\n' "$*" >&2; exit 1; }

require_tools() {
  command -v docker >/dev/null 2>&1 || die "docker is not installed"
  docker info >/dev/null 2>&1 || die "Docker daemon is not reachable"
  docker compose version >/dev/null 2>&1 || die "docker compose plugin is not available"
  command -v curl >/dev/null 2>&1 || die "curl is not installed"
  command -v jq >/dev/null 2>&1 || die "jq is not installed"
}

compose() {
  local file="$1"; shift
  docker compose -f "$ROOT/docker/$file" "$@"
}

cli_run() {
  local file="$1" service="$2" binary="$3"; shift 3
  # Compose starts as root so the entrypoint can chown the named volume, then
  # drops to git (1000:1000). Exec as that non-root user too: Forgejo/Gitea
  # refuse to run admin CLI commands as root.
  compose "$file" exec -T -u 1000:1000 "$service" "$binary" \
    --work-path /data --config /data/gitea/conf/app.ini "$@"
}

# Set RESPONSE_BODY and RESPONSE_STATUS; returns success for any 2xx status.
http_json() {
  local method="$1" url="$2" token="$3" data="${4:-}"
  local -a args=(-sS -X "$method" -H "Authorization: token $token" -H "Accept: application/json")
  if [[ -n "$data" ]]; then
    args+=(-H "Content-Type: application/json" --data "$data")
  fi
  local raw
  if ! raw="$(curl "${args[@]}" -w '\n%{http_code}' "$url")"; then
    RESPONSE_STATUS="000"
    RESPONSE_BODY=""
    return 1
  fi
  RESPONSE_STATUS="${raw##*$'\n'}"
  RESPONSE_BODY="${raw%$'\n'*}"
  [[ "$RESPONSE_STATUS" =~ ^2 ]]
}

# Ignore HTTP 409 Conflict when seeding already-running containers.
ignore_conflict() {
  local status="$1"
  if [[ "$status" == "409" ]]; then
    return 0
  fi
  die "unexpected HTTP $status: $RESPONSE_BODY"
}

wait_for_version() {
  local label="$1" base_url="$2"
  for _ in $(seq 1 90); do
    if curl -fsS "$base_url/api/v1/version" >/dev/null 2>&1; then
      local version
      version="$(curl -fsS "$base_url/api/v1/version" | jq -r '.version // "unknown"')"
      log "$label ready at $base_url (version $version)"
      return 0
    fi
    sleep 2
  done
  log "$label logs:"
  compose "$label.yml" logs --tail 40 || true
  die "$label did not become ready at $base_url"
}

cli_token() {
  local file="$1" service="$2" binary="$3" username="$4"
  cli_run "$file" "$service" "$binary" admin user generate-access-token \
    --username "$username" --token-name hallmark-e2e --scopes all --raw 2>/dev/null \
    | tail -n 1 | tr -d '\r\n'
}

create_user() {
  local file="$1" service="$2" binary="$3" username="$4" admin_flag="${5:-}"
  local args=(admin user create --username "$username" \
    --password "$E2E_PASSWORD" --email "${username}@example.invalid" \
    --must-change-password=false)
  if [[ -n "$admin_flag" ]]; then
    args+=(--admin)
  fi
  local out
  if out="$(cli_run "$file" "$service" "$binary" "${args[@]}" 2>&1)"; then
    log "created user $username"
  elif [[ "$out" == *"already exists"* || "$out" == *"User already exists"* ]]; then
    log "user $username already exists"
  else
    die "could not create user $username: $out"
  fi
}

seed_instance() {
  local label="$1" base_url="$2" file="$3" service="$4" binary="$5" prefix="$6"
  local api="$base_url/api/v1" remote_url="$base_url/$ORG/$REPO.git"
  log "seeding $label ..."

  create_user "$file" "$service" "$binary" "$E2E_ADMIN" "--admin"
  create_user "$file" "$service" "$binary" "$E2E_USER" "--admin"
  create_user "$file" "$service" "$binary" "$E2E_AUTHOR"
  # Idempotent on re-seeding: clear the forced password-change flag on any users.
  cli_run "$file" "$service" "$binary" admin user must-change-password --all --unset >/dev/null 2>&1 || true

  local admin_token alice_token
  admin_token="$(cli_token "$file" "$service" "$binary" "$E2E_ADMIN")"
  alice_token="$(cli_token "$file" "$service" "$binary" "$E2E_USER")"
  [[ -n "$admin_token" && -n "$alice_token" ]] \
    || die "failed to generate $label access tokens"

  if http_json POST "$api/orgs" "$admin_token" "{\"username\":\"$ORG\"}"; then
    log "created org $ORG"
  else
    ignore_conflict "$RESPONSE_STATUS"
  fi

  if http_json POST "$api/orgs/$ORG/repos" "$admin_token" \
    "{\"name\":\"$REPO\",\"description\":\"Hallmark forge E2E fixture\",\"auto_init\":true,\"default_branch\":\"main\"}"; then
    log "created repo $ORG/$REPO"
  else
    ignore_conflict "$RESPONSE_STATUS"
  fi

  http_json GET "$api/repos/$ORG/$REPO" "$admin_token" \
    || die "could not read seeded repo: $RESPONSE_BODY"
  local base_branch
  base_branch="$(printf '%s' "$RESPONSE_BODY" | jq -r '.default_branch')"
  [[ -n "$base_branch" ]] || die "seeded repo has no default branch"

  if http_json POST "$api/repos/$ORG/$REPO/branches" "$admin_token" \
    "{\"new_branch_name\":\"$BRANCH\",\"old_branch_name\":\"$base_branch\",\"old_ref_name\":\"refs/heads/$base_branch\"}"; then
    log "created branch $BRANCH from $base_branch"
  else
    ignore_conflict "$RESPONSE_STATUS"
  fi

  local file_content
  file_content="$(printf 'pub fn greet() -> &%sstatic str { "hello" }\n' "'" | base64 | tr -d '\n')"
  if http_json POST "$api/repos/$ORG/$REPO/contents/src/lib.rs" "$admin_token" \
    "{\"content\":\"$file_content\",\"message\":\"Add inline comment target\",\"branch\":\"$BRANCH\"}"; then
    log "committed src/lib.rs on $BRANCH"
  else
    ignore_conflict "$RESPONSE_STATUS"
  fi

  http_json GET "$api/repos/$ORG/$REPO/branches?limit=50" "$admin_token" \
    || die "could not list branches: $RESPONSE_BODY"
  local head_sha
  head_sha="$(printf '%s' "$RESPONSE_BODY" | jq -r --arg branch "$BRANCH" \
    '.[] | select(.name == $branch) | .commit.id // empty' | head -n 1)"
  [[ -n "$head_sha" ]] || die "branch $BRANCH has no commit"

  local pr_number=""
  if http_json GET "$api/repos/$ORG/$REPO/pulls?state=open" "$admin_token"; then
    pr_number="$(printf '%s' "$RESPONSE_BODY" | jq -r '.[0].number // empty')"
  fi
  if [[ -z "$pr_number" ]]; then
    http_json POST "$api/repos/$ORG/$REPO/pulls" "$admin_token" \
      "{\"title\":\"Cache conditional requests\",\"body\":\"Reuse validated GET bodies on 304 responses.\",\"head\":\"$BRANCH\",\"base\":\"$base_branch\",\"assignees\":[\"$E2E_USER\"]}" \
      || die "could not create PR: $RESPONSE_BODY"
    pr_number="$(printf '%s' "$RESPONSE_BODY" | jq -r '.number')"
    log "created PR #$pr_number"
  else
    log "PR #$pr_number already exists"
  fi

  if ! http_json POST "$api/repos/$ORG/$REPO/pulls/$pr_number/requested_reviewers" "$admin_token" \
    "{\"reviewers\":[\"$E2E_USER\"]}"; then
    log "reviewer request skipped (HTTP $RESPONSE_STATUS)"
  fi

  http_json GET "$api/repos/$ORG/$REPO/issues/$pr_number/comments" "$admin_token" \
    || die "could not list PR comments: $RESPONSE_BODY"
  if [[ "$(printf '%s' "$RESPONSE_BODY" | jq 'length')" == "0" ]]; then
    http_json POST "$api/repos/$ORG/$REPO/issues/$pr_number/comments" "$admin_token" \
      '{"body":"Please add a test for 304 reuse"}' \
      || die "could not seed PR comment: $RESPONSE_BODY"
    log "seeded PR comment"
  fi

  http_json GET "$api/repos/$ORG/$REPO/pulls/$pr_number/reviews" "$alice_token" \
    || die "could not list PR reviews: $RESPONSE_BODY"
  # Requested-reviewer entries may appear as pending reviews; ensure an actual
  # APPROVED decision exists rather than just checking for a non-empty list.
  if ! printf '%s' "$RESPONSE_BODY" | jq -e 'any(.[]; .state == "APPROVED")' >/dev/null; then
    http_json POST "$api/repos/$ORG/$REPO/pulls/$pr_number/reviews" "$alice_token" \
      '{"event":"APPROVED","body":"Looks good to me"}' \
      || die "could not seed PR review: $RESPONSE_BODY"
    log "seeded APPROVED review from $E2E_USER"
  fi

  http_json GET "$api/repos/$ORG/$REPO/commits/$head_sha/statuses" "$admin_token" \
    || die "could not list commit statuses: $RESPONSE_BODY"
  if [[ "$(printf '%s' "$RESPONSE_BODY" | jq 'length')" == "0" ]]; then
    http_json POST "$api/repos/$ORG/$REPO/statuses/$head_sha" "$admin_token" \
      "{\"state\":\"success\",\"context\":\"ci/unit\",\"description\":\"42 passed\",\"target_url\":\"$base_url/$ORG/$REPO/actions\"}" \
      || die "could not seed commit status: $RESPONSE_BODY"
    log "seeded ci/unit status on $head_sha"
  fi

  ENV_LINES+=(
    "export HALLMARK_${prefix}_E2E_URL='$base_url'"
    "export HALLMARK_${prefix}_E2E_TOKEN='$alice_token'"
    "export HALLMARK_${prefix}_E2E_REMOTE='$remote_url'"
    "export HALLMARK_${prefix}_E2E_PR='$pr_number'"
  )
  log "$label seeded: PR #$pr_number at $remote_url (test token written to env file)"
}

selected_instances() {
  local list="${HALLMARK_FORGE_CONTAINERS:-forgejo,gitea}"
  printf '%s' "$list" | tr ',' '\n' | sed 's/[[:space:]]//g' | sed '/^$/d'
}

up_or_seed() {
  local seed_only="$1"
  require_tools
  ENV_LINES=()
  for instance in $(selected_instances); do
    case "$instance" in
      forgejo)
        if [[ "$seed_only" == "false" ]]; then
          compose forgejo.yml up -d
          wait_for_version Forgejo "$FORGEJO_URL"
        fi
        seed_instance Forgejo "$FORGEJO_URL" forgejo.yml forgejo forgejo FORGEJO
        ;;
      gitea)
        if [[ "$seed_only" == "false" ]]; then
          compose gitea.yml up -d
          wait_for_version Gitea "$GITEA_URL"
        fi
        seed_instance Gitea "$GITEA_URL" gitea.yml gitea gitea GITEA
        ;;
      *) die "unknown instance '$instance' (expected forgejo or gitea)" ;;
    esac
  done
  umask 077
  printf '%s\n' "${ENV_LINES[@]}" > "$ENV_FILE.tmp"
  mv "$ENV_FILE.tmp" "$ENV_FILE"
  chmod 600 "$ENV_FILE"
  log "wrote ephemeral test environment to $ENV_FILE (mode 600; tokens redacted from logs)"
}

down() {
  require_tools
  local purge="${1:-}"
  local -a args=(down)
  if [[ "$purge" == "-v" ]]; then
    args+=(-v)
  fi
  compose forgejo.yml "${args[@]}" || true
  compose gitea.yml "${args[@]}" || true
  log "containers stopped${purge:+ and volumes removed}"
}

status() {
  command -v jq >/dev/null 2>&1 || die "jq is not installed"
  for pair in "Forgejo|$FORGEJO_URL" "Gitea|$GITEA_URL"; do
    IFS='|' read -r label url <<< "$pair"
    if curl -fsS "$url/api/v1/version" >/dev/null 2>&1; then
      log "$label ready at $url ($(curl -fsS "$url/api/v1/version" | jq -r '.version'))"
    else
      log "$label not running at $url (start with: $0 up)"
    fi
  done
}

main() {
  local cmd="${1:-up}"
  case "$cmd" in
    up) up_or_seed false ;;
    seed) up_or_seed true ;;
    down) down "${2:-}" ;;
    status) status ;;
    env)
      [[ -f "$ENV_FILE" ]] || die "no env file at $ENV_FILE; run '$0 up' first"
      cat "$ENV_FILE"
      ;;
    test)
      [[ -f "$ENV_FILE" ]] || die "no env file at $ENV_FILE; run '$0 up' first"
      set -a
      # shellcheck disable=SC1090
      source "$ENV_FILE"
      set +a
      cargo test -p hallmark-forge --locked \
        --test container_smoke --test provider_contract -- --nocapture
      ;;
    *) die "unknown command '$cmd' (up|seed|status|env|test|down)" ;;
  esac
}

main "$@"

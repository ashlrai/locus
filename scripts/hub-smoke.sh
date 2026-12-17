#!/usr/bin/env bash
# hub-smoke.sh — validate Phantom CLI contracts against a throwaway LOCUS_HOME.
#
# From the repository root, run: ./scripts/hub-smoke.sh
# Prerequisites: Bash, jq, Rust and Cargo (the workspace's supported toolchain),
# standard Unix utilities including mktemp, od, tr, grep and head, /dev/urandom,
# and writable temporary storage and target/ directory. Cargo builds locus-cli
# if the local debug binary is absent, even when locus is already on PATH.
# The script uses a throwaway LOCUS_HOME; no real binding or credentials needed.
#
# Resilience notes (CI):
#   After heavy cargo tests, the first authority-broker spawn can race a tight
#   handoff window (debug binary cold start + executable identity hash + socket
#   bind). Core defaults to a 10s wait and honors
#   LOCUS_AUTHORITY_BROKER_START_TIMEOUT_MS; this script also retries init/pin
#   a few times so hub-smoke stays green under runner load. Webhook/export
#   code is not on this path — pin only needs a live local broker.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

SMOKE_HOME=""
SMOKE_PROJ=""
SMOKE_ERR=""
cleanup() { rm -rf -- "$SMOKE_HOME" "$SMOKE_PROJ" "$SMOKE_ERR"; }
trap cleanup EXIT

if ! SMOKE_HOME="$(mktemp -d "${TMPDIR:-/tmp}/locus-hub-smoke.XXXXXX")"; then
  echo "error: hub-smoke could not create temporary home" >&2
  exit 1
fi
if ! SMOKE_PROJ="$(mktemp -d "${TMPDIR:-/tmp}/locus-hub-proj.XXXXXX")"; then
  echo "error: hub-smoke could not create temporary project directory" >&2
  exit 1
fi
if ! SMOKE_ERR="$(mktemp "${TMPDIR:-/tmp}/locus-hub-smoke-err.XXXXXX")"; then
  echo "error: hub-smoke could not create temporary error file" >&2
  exit 1
fi

# Prefer freshly built binaries over an older cargo install.
export PATH="${ROOT}/target/debug:${ROOT}/target/release:${HOME}/.cargo/bin:${PATH}"
export LOCUS_CONTROL_CAPABILITY="${LOCUS_CONTROL_CAPABILITY:-$(od -An -N32 -tx1 /dev/urandom | tr -d ' \n')}"
# Give the supervised broker more headroom on contested CI runners (clamped in core).
export LOCUS_AUTHORITY_BROKER_START_TIMEOUT_MS="${LOCUS_AUTHORITY_BROKER_START_TIMEOUT_MS:-15000}"

if ! command -v jq >/dev/null 2>&1; then
  echo "error: jq is required" >&2
  exit 1
fi

# Always ensure a local debug build has `agent report`.
if ! locus agent report --help >/dev/null 2>&1; then
  echo "building locus with agent report…"
  (cd "$ROOT" && cargo build -q -p locus-cli)
fi
# Rebuild if target is stale relative to sources (best-effort).
if [[ ! -x "${ROOT}/target/debug/locus" ]]; then
  (cd "$ROOT" && cargo build -q -p locus-cli)
fi

export LOCUS_HOME="$SMOKE_HOME"
unset LOCUS_SESSION_ID || true

echo "== hub-smoke LOCUS_HOME=$LOCUS_HOME =="
echo "locus: $(command -v locus) ($(locus --version 2>/dev/null || true))"

# Pre-fault the binary into page cache so the broker child is less likely to
# miss the handoff window on cold CI disks.
locus --help >/dev/null 2>&1 || true

# init + pin both need the live authority broker (require_local_control).
# Retry a few times; leave between attempts so a half-started broker can exit.

smoke_init_and_pin() {
  local attempt=1
  local max_attempts=3
  while (( attempt <= max_attempts )); do
    : >"$SMOKE_ERR"
    if locus init --with-samples >/dev/null 2>"$SMOKE_ERR" \
      && locus pin personal >/dev/null 2>"$SMOKE_ERR"; then
      return 0
    fi
    if (( attempt == max_attempts )); then
      echo "error: hub-smoke init/pin failed after ${max_attempts} attempts" >&2
      head -c 800 "$SMOKE_ERR" >&2 || true
      echo >&2
      # Surface a final un-silenced pin for CI logs.
      locus pin personal 2>&1 || true
      return 1
    fi
    echo "warn: hub-smoke init/pin attempt ${attempt} failed; retrying…" >&2
    head -c 400 "$SMOKE_ERR" >&2 || true
    echo >&2
    locus leave >/dev/null 2>&1 || true
    sleep "$attempt"
    attempt=$((attempt + 1))
  done
  return 1
}

smoke_init_and_pin

# Project dir with MCP registration so agent status can become ready
cd "$SMOKE_PROJ"
printf '%s\n' '{"mcpServers":{"locus":{"command":"locus-mcp","args":[]}}}' > .mcp.json

fail=0

check_json() {
  local name="$1"
  local cmd="$2"
  local jq_expr="$3"
  local out code=0
  set +e
  out="$(eval "$cmd" 2>/dev/null)"
  code=$?
  set -e
  # doctor / agent report may exit non-zero (WARN/protected) — still must emit valid JSON
  if ! printf '%s' "$out" | jq -e . >/dev/null 2>&1; then
    echo "FAIL  $name — not JSON (exit=$code)"
    head -c 400 <<<"$out"
    fail=1
    return
  fi
  if ! printf '%s' "$out" | jq -e "$jq_expr" >/dev/null 2>&1; then
    echo "FAIL  $name — jq predicate failed: $jq_expr"
    head -c 800 <<<"$(jq -c . <<<"$out" 2>/dev/null || printf '%s' "$out")"
    echo
    fail=1
    return
  fi
  # Secret hygiene: refuse common token prefixes in JSON payload
  if grep -EEq 'ghp_|sk-[a-zA-Z0-9]{10,}|xox[baprs]-' <<< "$out"; then
    echo "FAIL  $name — possible secret material in output"
    fail=1
    return
  fi
  echo "ok    $name (exit=$code)"
}

check_json "agent report --json" \
  "locus agent report --json" \
  '(.status | IN("ready","protected","unsafe"))
   and (.ready | type) == "boolean"
   and (.exit_code | IN(0,1,2))
   and (.status_oneline | type) == "string"
   and .mcp_command == "locus-mcp"
   and (.required_servers | index("locus") != null)
   and (.required_servers | index("phantom") != null)
   and has("mcp_registered")
   and has("doctor")
   and has("commands")
   and has("home")
   and .doctor.home != null
   and (.doctor.verdict | IN("SAFE","WARN","UNSAFE"))'

check_json "doctor --json" \
  "locus doctor --json" \
  'has("version") and has("home") and has("seal_ok") and has("bindings")
   and has("runtime") and has("approvals") and has("pending_approvals")
   and has("dual_control_waiting") and has("phantom_on_path")
   and has("unresolved_phm") and has("autopin") and has("workspace")
   and has("audit") and has("findings") and has("issues")
   and has("verdict") and has("ok")
   and (.verdict | IN("SAFE","WARN","UNSAFE"))'

check_json "whoami --json" \
  "locus whoami --json" \
  'has("session_id") and has("binding_alias") and has("tenant")
   and has("providers") and has("seal_ok") and has("mode")'

check_json "status --json" \
  "locus status --json" \
  '.pinned == true and has("binding") and has("tenant") and has("session_id")'

oneline="$(locus status --oneline)"
if [[ "$oneline" != *":"* ]]; then
  echo "FAIL  status --oneline expected alias:tenant, got: $oneline"
  fail=1
else
  echo "ok    status --oneline ($oneline)"
fi

# Unpinned path still produces agent report JSON
locus leave >/dev/null 2>&1 || true
check_json "agent report unpinned" \
  "locus agent report --json" \
  '.status_oneline == "unpinned" and .ready == false'

# Multi-tenant MCP grant CLI contract (feature-detected; soft-skip on older CLI).
# Token is validated in-memory via jq and never echoed.
if locus mcp mint --help >/dev/null 2>&1; then
  MINT_JSON="$(locus mcp mint --binding personal --ttl 5m --label hub-smoke --json 2>/dev/null || true)"
  if printf '%s' "$MINT_JSON" | jq -e '
    (.grant_id | test("^[a-f0-9]+$"))
    and (.token | test("^lmt_[a-f0-9]+\\.[a-f0-9]+$"))
    and (.grant_id as $g | .token | startswith("lmt_" + $g + "."))
    and (.session_id | startswith("ses_"))
    and .binding == "personal"
    and (.expires_at | type) == "string"
  ' >/dev/null 2>&1; then
    echo "ok    mcp mint --json grant contract (token validated, not echoed)"
  else
    echo "FAIL  mcp mint --json grant contract"
    fail=1
  fi
  MINT_GRANT_ID="$(printf '%s' "$MINT_JSON" | jq -r .grant_id 2>/dev/null || true)"

  LIST_JSON="$(locus mcp list --json 2>/dev/null || true)"
  if printf '%s' "$LIST_JSON" | jq -e --arg g "$MINT_GRANT_ID" '
    type == "array"
    and (map(has("token")) | any | not)
    and (map(select(.grant_id == $g)) | first
         | .revoked == false and (.live_http_sessions | type == "number"))
  ' >/dev/null 2>&1 && ! grep -q 'lmt_' <<< "$LIST_JSON"; then
    echo "ok    mcp list --json values-free roster"
  else
    echo "FAIL  mcp list --json roster contract"
    fail=1
  fi

  # Revoke deletes the record (after a fail-closed revoked marking), so the
  # grant must vanish from the roster.
  if locus mcp revoke "$MINT_GRANT_ID" >/dev/null 2>&1 \
    && locus mcp list --json 2>/dev/null | jq -e --arg g "$MINT_GRANT_ID" '
      map(select(.grant_id == $g)) | length == 0
    ' >/dev/null 2>&1; then
    echo "ok    mcp revoke removes grant from roster"
  else
    echo "FAIL  mcp revoke contract"
    fail=1
  fi
else
  echo "skip  mcp mint/list/revoke (locus mcp subcommand unavailable)"
fi

# Schema files present
for f in agent-report.schema.json doctor.schema.json hub-gate.schema.json mcp-grant.schema.json; do
  if [[ -f "$ROOT/schema/$f" ]]; then
    echo "ok    schema/$f present"
  else
    echo "FAIL  schema/$f missing"
    fail=1
  fi
done

# Docs present
for f in docs/hub-integration.md integrations/phantom/README.md integrations/phantom/fleet-preflight.md; do
  if [[ -f "$ROOT/$f" ]]; then
    echo "ok    $f present"
  else
    echo "FAIL  $f missing"
    fail=1
  fi
done

if [[ "$fail" -ne 0 ]]; then
  echo "== hub-smoke FAILED =="
  exit 1
fi
echo "== hub-smoke OK =="

#!/usr/bin/env bash
# Run: bash scripts/tests/dogfood-tmpdir.sh
# Exercise dogfood home and multi-tenant probe allocation and cleanup beneath
# an explicit TMPDIR without running Locus or contacting a provider.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
REAL_MKTEMP="$(command -v mktemp)"
TEST_ROOT="$("$REAL_MKTEMP" -d "${TMPDIR:-/tmp}/locus-dogfood-tmpdir-test.XXXXXX")"
# An inherited trailing-slash TMPDIR leaves a doubled separator in the mktemp
# path; collapse it so every comparison below works on one canonical spelling.
TEST_ROOT="$(cd "$TEST_ROOT" && pwd)"
trap 'rm -rf "$TEST_ROOT"' EXIT

fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }

SCRATCH="$TEST_ROOT/controlled tmp root"
mkdir -p "$SCRATCH"
printf 'keep' > "$SCRATCH/sentinel"

# dogfood.sh resolves its repo root from its own path and prepends
# $ROOT/target/debug to PATH, so a fixture checkout — the copied script plus
# stub binaries — runs the real mainline without building or invoking Locus.
# The recording mktemp proves the template the script selects; the locus stub
# asserts containment while the home exists, then stops the run at a
# controlled quickstart or sandbox attestation failure.
FIXTURE="$TEST_ROOT/fixture"
mkdir -p "$FIXTURE/scripts" "$FIXTURE/target/debug" "$TEST_ROOT/home"
cp "$ROOT/scripts/dogfood.sh" "$FIXTURE/scripts/dogfood.sh"

cat > "$FIXTURE/target/debug/cargo" <<'EOF'
#!/bin/sh
exit 0
EOF
cat > "$FIXTURE/target/debug/locus-mcp" <<'EOF'
#!/bin/sh
exit 0
EOF
# Dogfood checks for jq before setup, but the fixture exits before using it.
cat > "$FIXTURE/target/debug/jq" <<'EOF'
#!/bin/sh
exit 92
EOF
cat > "$FIXTURE/target/debug/mktemp" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\${!#}" >> "\$MKTEMP_TEMPLATES"
exec "$REAL_MKTEMP" "\$@"
EOF
cat > "$FIXTURE/target/debug/locus" <<'EOF'
#!/usr/bin/env bash
case "$1" in
  init)
    if [[ "$LOCUS_HOME" == "$TMPDIR"/locus-sandbox-dogfood.*/home ]]; then
      [[ -n "${SANDBOX_PROBE_FILE:-}" ]] || exit 75
      sandbox_root="${LOCUS_HOME%/home}"
      main_home="$(cat "$PROBE_FILE")"
      [[ "${sandbox_root%/*}" == "$TMPDIR" && "$PWD" == "$sandbox_root/project" &&
         -d "$main_home/project" ]] || exit 76
      mkdir -p "$LOCUS_HOME" && touch "$LOCUS_HOME/partial" || exit 77
      printf '%s\n' "$sandbox_root" > "$SANDBOX_PROBE_FILE"
      exit 0
    fi
    # Containment must be physical: the allocated home is a real directory
    # entry inside the controlled root, not a link, and the run already cds
    # into the project beneath it.
    [[ -d "$LOCUS_HOME" && ! -L "$LOCUS_HOME" ]] || exit 71
    [[ -d "$TMPDIR/${LOCUS_HOME##*/}" ]] || exit 72
    [[ "$PWD" == "$LOCUS_HOME/project" ]] || exit 73
    [[ "$(find "$TMPDIR" -mindepth 1 -maxdepth 1 -type d | wc -l | tr -d ' ')" == 1 ]] || exit 74
    ls -A "$TMPDIR" | sort > "$ROOT_LISTING"
    printf '%s\n' "$LOCUS_HOME" > "$PROBE_FILE"
    ;;
  binding) ;;
  --version) ;;
  quickstart) [[ -n "${SANDBOX_PROBE_FILE:-}" ]] || exit 42 ;;
  *) exit 92 ;;
esac
EOF
chmod +x "$FIXTURE/target/debug/"*

status=0
env -i PATH="$PATH" HOME="$TEST_ROOT/home" \
    TMPDIR="$SCRATCH" \
    PROBE_FILE="$TEST_ROOT/probe" \
    ROOT_LISTING="$TEST_ROOT/listing" \
    MKTEMP_TEMPLATES="$TEST_ROOT/templates" \
    bash "$FIXTURE/scripts/dogfood.sh" >"$TEST_ROOT/stdout" 2>"$TEST_ROOT/stderr" || status=$?

[[ "$status" -eq 42 ]] \
  || fail "run must reach the controlled quickstart stop (status=$status): $(tail -n 5 "$TEST_ROOT/stderr")"

# Selection: the only template ever requested sits directly beneath the
# supplied root.
[[ -f "$TEST_ROOT/templates" ]] || fail "mktemp was never invoked"
[[ "$(wc -l < "$TEST_ROOT/templates" | tr -d ' ')" == 1 ]] \
  || fail "expected exactly one allocation: $(cat "$TEST_ROOT/templates")"
[[ "$(cat "$TEST_ROOT/templates")" == "$SCRATCH/locus-dogfood.XXXXXX" ]] \
  || fail "selected template was not beneath the supplied TMPDIR: $(cat "$TEST_ROOT/templates")"

# Creation: the recorded home is a single mktemp component directly inside it.
[[ -f "$TEST_ROOT/probe" ]] || fail "locus init never ran"
home="$(cat "$TEST_ROOT/probe")"
[[ "${home%/*}" == "$SCRATCH" ]] \
  || fail "home was not created directly beneath TMPDIR: $home"
case "${home##*/}" in
  locus-dogfood.*) ;;
  *) fail "unexpected home leaf: $home" ;;
esac
grep -Fq "isolated LOCUS_HOME=$home" "$TEST_ROOT/stdout" \
  || fail "script did not confirm the isolated home it selected"

# The controlled root held only the sentinel plus the new home at init time.
expected_listing="$(printf '%s\n%s\n' "${home##*/}" sentinel | sort)"
[[ "$(cat "$TEST_ROOT/listing")" == "$expected_listing" ]] \
  || fail "TMPDIR held unexpected entries at init: $(cat "$TEST_ROOT/listing")"

# Cleanup: the exit trap removes the home and nothing else.
[[ ! -e "$home" && ! -L "$home" ]] || fail "home was not removed on exit: $home"
[[ "$(ls -A "$SCRATCH")" == sentinel && "$(cat "$SCRATCH/sentinel")" == keep ]] \
  || fail "cleanup disturbed unrelated content in TMPDIR"

printf 'PASS: dogfood home was created beneath the supplied TMPDIR and cleaned up\n'

# Let quickstart succeed. The sandbox fixture leaves its binding file absent
# so attestation fails after creating state in both temporary directories.
status=0
env -i PATH="$PATH" HOME="$TEST_ROOT/home" TMPDIR="$SCRATCH" \
    PROBE_FILE="$TEST_ROOT/attestation-home" \
    SANDBOX_PROBE_FILE="$TEST_ROOT/attestation-probe" \
    ROOT_LISTING="$TEST_ROOT/attestation-listing" \
    MKTEMP_TEMPLATES="$TEST_ROOT/attestation-templates" \
    bash "$FIXTURE/scripts/dogfood.sh" >"$TEST_ROOT/attestation-out" 2>"$TEST_ROOT/attestation-error" || status=$?

[[ "$status" -eq 1 && -s "$TEST_ROOT/attestation-home" && -s "$TEST_ROOT/attestation-probe" ]] \
  || fail "run did not reach sandbox attestation with both directories present (status=$status)"
grep -Fq 'sandbox probe binding missing' "$TEST_ROOT/attestation-error" \
  || fail "sandbox probe did not reach the injected missing binding"
grep -Fq 'upstream sandbox attestation failed' "$TEST_ROOT/attestation-error" \
  || fail "dogfood did not report the sandbox failure"
home="$(cat "$TEST_ROOT/attestation-home")"
sandbox_root="$(cat "$TEST_ROOT/attestation-probe")"
[[ ! -e "$home" && ! -L "$home" ]] || fail "dogfood home survived sandbox failure"
[[ ! -e "$sandbox_root" && ! -L "$sandbox_root" ]] || fail "sandbox root survived sandbox failure"
[[ "$(ls -A "$SCRATCH")" == sentinel && "$(cat "$SCRATCH/sentinel")" == keep ]] \
  || fail "sandbox failure cleanup disturbed unrelated content in TMPDIR"
printf 'PASS: sandbox attestation failure removes both temporary directories\n'

# Stub only the probe's external operations. Let the real mktemp and EXIT
# trap handle a partially initialized probe home.
env -i PATH="$PATH" HOME="$TEST_ROOT/home" TMPDIR="$SCRATCH" \
    bash -s -- "$ROOT/scripts/dogfood.sh" "$TEST_ROOT/mt-probe" <<'EOF'
source "$1"
marker="$2"
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }

unexpected() {
  touch "$marker.unexpected"
  return 91
}
MCP_BIN=unexpected
curl() { unexpected; }
locus() {
  [[ "$#" == 1 && "$1" == init ]] || { unexpected; return 91; }
  [[ "$PWD" == "$TMPDIR"/locus-mt-dogfood.* && "${PWD%/*}" == "$TMPDIR" &&
     -d "$PWD" && ! -L "$PWD" && "$LOCUS_HOME" == "$PWD/home" ]] || return 92
  mkdir -p "$LOCUS_HOME" && touch "$LOCUS_HOME/partial" || return 93
  printf '%s\n' "$PWD" > "$marker" || return 94
  return 42
}

# The production OR-list disables errexit inside the probe.
status=0
mt_grant_probe || status=$?
[[ "$status" == 1 ]] || fail "multi-tenant probe did not report initialization failure"
[[ -s "$marker" ]] || fail "initialization did not populate the allocated probe directory"
[[ ! -e "$marker.unexpected" ]] || fail "multi-tenant probe continued after initialization failed"
probe_root="$(cat "$marker")"
[[ ! -e "$probe_root" && ! -L "$probe_root" ]] || fail "multi-tenant probe directory survived the failure"
[[ "$(ls -A "$TMPDIR")" == sentinel && "$(cat "$TMPDIR/sentinel")" == keep ]] \
  || fail "multi-tenant cleanup changed the surrounding temporary directory"
printf 'PASS: multi-tenant probe removes its temporary directory after initialization fails\n'
EOF

# The success path still needs offline proof that the recorded probe_root is
# removed before mt_grant_probe returns. Stub curl and locus so the full
# lifecycle completes without a real server or provider.
env -i PATH="$PATH" HOME="$TEST_ROOT/home" TMPDIR="$SCRATCH" \
    bash -s -- "$ROOT/scripts/dogfood.sh" "$TEST_ROOT/mt-success-probe" "$TEST_ROOT/mt-success-revoked" "$TEST_ROOT/mt-success-mcp" <<'EOF'
source "$1"
marker="$2"
revoked="$3"
mcp_bin="$4"
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }

cat > "$mcp_bin" <<'INNER'
#!/bin/sh
while :; do sleep 1; done
INNER
chmod +x "$mcp_bin"
MCP_BIN="$mcp_bin"

curl() {
  local args="$*" out=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      -o) out="$2"; shift 2 ;;
      *) shift ;;
    esac
  done
  if [[ "$args" == *'/health'* ]]; then
    return 0
  fi
  local code=401 body='invalid_grant'
  if [[ "$args" == *'X-Locus-Tenant-Token: lmt_fixture'* && ! -f "$revoked" ]]; then
    code=200
    body='{}'
  fi
  [[ -n "$out" ]] && printf '%s' "$body" > "$out"
  [[ "$args" == *'%{http_code}'* ]] && printf '%s' "$code"
  return 0
}

locus() {
  case "${1-} ${2-}" in
    'init ')
      [[ "$PWD" == "$TMPDIR"/locus-mt-dogfood.* && "${PWD%/*}" == "$TMPDIR" && \
         -d "$PWD" && ! -L "$PWD" && "$LOCUS_HOME" == "$PWD/home" ]] || return 71
      mkdir -p "$LOCUS_HOME" || return 72
      printf '%s\n' "$PWD" > "$marker" || return 73
      ;;
    'binding add')
      mkdir -p "$LOCUS_HOME/bindings" || return 74
      touch "$LOCUS_HOME/bindings/${3-}.toml" || return 75
      ;;
    'mcp mint')
      [[ -f "$LOCUS_HOME/bindings/mt-probe.toml" ]] || return 76
      printf '%s\n' '{"grant_id":"grant_fixture","token":"lmt_fixture"}'
      ;;
    'mcp list')
      if [[ -f "$revoked" ]]; then printf '[]\n'
      else printf '%s\n' '[{"grant_id":"grant_fixture","revoked":false,"expired":false}]'; fi
      ;;
    'mcp revoke')
      [[ "${3-}" == grant_fixture ]] || return 77
      touch "$revoked" || return 78
      ;;
    *) return 90 ;;
  esac
}

mt_grant_probe || fail 'multi-tenant probe did not complete the offline success path'
[[ -s "$marker" ]] || fail 'successful probe did not record its allocated directory'
probe_root="$(cat "$marker")"
[[ ! -e "$probe_root" && ! -L "$probe_root" ]] || fail "successful probe left its directory behind: $probe_root"
[[ -f "$revoked" ]] || fail 'successful probe did not reach revoke'
[[ "$(ls -A "$TMPDIR")" == sentinel && "$(cat "$TMPDIR/sentinel")" == keep ]] \
  || fail 'successful multi-tenant cleanup changed the surrounding temporary directory'
printf 'PASS: successful multi-tenant probe removes its recorded temporary directory\n'
EOF

# A failed allocator can still print a plausible path. The probe must stop
# before using that path, even when its caller disables errexit with an OR-list.
env -i PATH="$PATH" HOME="$TEST_ROOT/home" TMPDIR="$SCRATCH" \
    bash -s -- "$ROOT/scripts/dogfood.sh" "$TEST_ROOT" <<'EOF'
source "$1"
test_root="$2"
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }

decoy="$TMPDIR/locus-mt-dogfood.decoy0"
mkdir "$decoy"
printf 'keep' > "$decoy/sentinel"

mktemp() {
  printf '%s\n' "$@" >> "$test_root/mt-allocation-args"
  printf '%s\n' "$decoy"
  printf 'injected multi-tenant mktemp failure\n' >&2
  return 1
}
unexpected() {
  printf '%s\n' "$1" >> "$test_root/mt-after-allocation-failure"
  return 91
}
cd() { unexpected cd; }
rm() { unexpected rm; }
locus() { unexpected locus; }
curl() { unexpected curl; }
MCP_BIN=unexpected

status=0
mt_grant_probe >/dev/null 2>"$test_root/mt-allocation-error" || status=$?
[[ ! -e "$test_root/mt-after-allocation-failure" ]] \
  || fail "multi-tenant probe continued after allocation failed"
[[ "$status" == 1 ]] || fail "multi-tenant probe did not report allocation failure"
expected_args="$(printf '%s\n' -d "$TMPDIR/locus-mt-dogfood.XXXXXX")"
[[ "$(cat "$test_root/mt-allocation-args")" == "$expected_args" ]] \
  || fail "expected one multi-tenant allocation beneath TMPDIR"
grep -Fxq 'injected multi-tenant mktemp failure' "$test_root/mt-allocation-error" \
  || fail "multi-tenant allocation diagnostic was lost"
[[ -f "$decoy/sentinel" && "$(cat "$decoy/sentinel")" == keep ]] \
  || fail "multi-tenant probe changed the directory named by the failed allocator"
printf 'PASS: multi-tenant probe reports allocation failure and stops\n'
EOF

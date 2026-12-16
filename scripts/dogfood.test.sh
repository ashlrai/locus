#!/usr/bin/env bash
# Run: bash scripts/dogfood.test.sh
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
test_root="$(mktemp -d "${TMPDIR:-/tmp}/locus-dogfood-test.XXXXXX")"
trap 'rm -rf "$test_root"' EXIT

(
  source "$ROOT/scripts/dogfood.sh"
  mktemp() {
    printf '%s\n' "$*" > "$test_root/mktemp-called"
    printf 'injected allocation failure\n' >&2
    return 1
  }
  locus() { printf 'locus\n' >> "$test_root/unexpected"; return 1; }
  cd() { printf 'cd\n' >> "$test_root/unexpected"; return 1; }
  rm() { printf 'rm\n' >> "$test_root/unexpected"; return 1; }

  # Match the production caller: an OR-list suppresses Bash errexit in the probe.
  if mt_grant_probe; then
    printf 'FAIL: multi-tenant probe accepted an allocation failure\n' >&2
    exit 1
  fi
) 2>"$test_root/stderr"

[[ "$(cat "$test_root/mktemp-called")" == "-d ${TMPDIR:-/tmp}/locus-mt-dogfood.XXXXXX" ]] || {
  printf 'FAIL: unexpected multi-tenant allocation request\n' >&2; exit 1;
}
grep -q 'injected allocation failure' "$test_root/stderr" || {
  printf 'FAIL: allocation failure was not reported\n' >&2; exit 1;
}
[[ ! -e "$test_root/unexpected" ]] || {
  printf 'FAIL: probe ran commands after allocation failed\n' >&2; exit 1;
}
printf 'PASS: multi-tenant probe stops when directory creation fails\n'

# A failed allocator may still write to stdout. Its output is not a usable
# directory, and must not cause the probe to proceed even in an OR-list.
(
  source "$ROOT/scripts/dogfood.sh"
  mktemp() { printf '%s\n' "$test_root/not-created"; return 1; }
  locus() { printf 'locus\n' >> "$test_root/unexpected-output"; }
  cd() { printf 'cd\n' >> "$test_root/unexpected-output"; }
  rm() { printf 'rm\n' >> "$test_root/unexpected-output"; }
  if mt_grant_probe; then
    printf 'FAIL: multi-tenant probe accepted output from a failed allocation\n' >&2
    exit 1
  fi
)
[[ ! -e "$test_root/unexpected-output" && ! -e "$test_root/not-created" ]] || {
  printf 'FAIL: probe used output from a failed allocation\n' >&2; exit 1;
}
printf 'PASS: multi-tenant probe ignores output from a failed allocation\n'

# A successful offline multi-tenant probe must clean up its private root after
# returning, while preserving the caller-visible success result outside it.
scratch="$test_root/mt-success tmp"
mkdir -p "$scratch"
printf 'keep\n' > "$scratch/unrelated"
server="$test_root/mt-success-server.sh"
cat > "$server" <<'EOF'
#!/usr/bin/env bash
exec sleep 120
EOF
chmod 700 "$server"
(
  export TMPDIR="$scratch"
  export MCP_BIN="$server"
  export PROBE_FILE="$test_root/mt-success.probe"
  export RESULT_FILE="$test_root/mt-success.result"
  export TRACE_FILE="$test_root/mt-success.trace"
  export STATE_DIR="$test_root/mt-success.state"
  mkdir -p "$STATE_DIR"
  source "$ROOT/scripts/dogfood.sh"
  locus() {
    local second="${2-}"
    printf '%s\n' "$1 ${second}" >> "$TRACE_FILE"
    case "$1 ${second}" in
      'init ')
        printf '%s\n' "$PWD" > "$PROBE_FILE"
        mkdir -p "$LOCUS_HOME"
        touch "$LOCUS_HOME/sentinel"
        ;;
      'binding add')
        [[ -f "$LOCUS_HOME/sentinel" ]] || return 1
        ;;
      'mcp mint')
        printf '%s\n' '{"grant_id":"grant_fixture","token":"lmt_fixture"}'
        ;;
      'mcp list')
        if [[ -f "$STATE_DIR/revoked" ]]; then
          printf '%s\n' '[]'
        else
          printf '%s\n' '[{"grant_id":"grant_fixture","revoked":false,"expired":false}]'
        fi
        ;;
      'mcp revoke')
        [[ "$3" == 'grant_fixture' ]] || return 1
        touch "$STATE_DIR/revoked"
        ;;
      *)
        return 1
        ;;
    esac
  }
  curl() {
    local out="" tenant="" url="" header=""
    local args=("$@")
    local i=0
    while [[ $i -lt ${#args[@]} ]]; do
      case "${args[$i]}" in
        -o)
          i=$((i + 1))
          out="${args[$i]}"
          ;;
        -H)
          i=$((i + 1))
          header="${args[$i]}"
          [[ "$header" == X-Locus-Tenant-Token:* ]] && tenant="${header#X-Locus-Tenant-Token: }"
          ;;
        http://*|https://*)
          url="${args[$i]}"
          ;;
      esac
      i=$((i + 1))
    done
    if [[ "$url" == */health ]]; then
      return 0
    fi
    if [[ -z "$tenant" ]]; then
      [[ -n "$out" && "$out" != /dev/null ]] && printf 'invalid_grant' > "$out"
      printf '401'
      return 0
    fi
    if [[ "$tenant" == 'lmt_fixture' && ! -f "$STATE_DIR/revoked" ]]; then
      [[ -n "$out" && "$out" != /dev/null ]] && : > "$out"
      printf '200'
      return 0
    fi
    [[ -n "$out" && "$out" != /dev/null ]] && : > "$out"
    printf '401'
  }
  mt_grant_probe
  printf 'success\n' > "$RESULT_FILE"
)
probe_root="$(cat "$test_root/mt-success.probe")"
scratch_real="$(cd "$scratch" && pwd -P)"
probe_parent_real="$(cd "$(dirname "$probe_root")" 2>/dev/null && pwd -P || true)"
[[ -f "$test_root/mt-success.result" && "$(cat "$test_root/mt-success.result")" == 'success' ]] || {
  printf 'FAIL: successful multi-tenant probe result was not preserved\n' >&2; exit 1;
}
[[ "$probe_parent_real" == "$scratch_real" && ! -e "$probe_root" ]] || {
  printf 'FAIL: successful multi-tenant probe left its directory behind\n' >&2; exit 1;
}
[[ "$(cat "$scratch/unrelated")" == 'keep' ]] || {
  printf 'FAIL: successful multi-tenant probe disturbed neighboring files\n' >&2; exit 1;
}
cmp -s "$test_root/mt-success.trace" <(printf 'init \nbinding add\nmcp mint\nmcp list\nmcp revoke\nmcp list\n') || {
  printf 'FAIL: successful multi-tenant probe did not preserve its success trace\n' >&2; exit 1;
}
printf 'PASS: successful multi-tenant probe removes its directory and preserves the success result\n'

# Interrupt each isolated probe after it has allocated its home, without running
# a real Locus command or contacting a provider.
for probe in sandbox_attestation mt_grant_probe; do
  marker="$test_root/$probe.home"
  status=0
  (
    export TMPDIR="$test_root"
    source "$ROOT/scripts/dogfood.sh"
    locus() {
      printf '%s\n' "$LOCUS_HOME" > "$marker"
      sh -c 'kill -TERM "$PPID"'
    }
    "$probe"
  ) >"$test_root/$probe.out" 2>&1 || status=$?

  [[ "$status" -eq 143 && -s "$marker" ]] || {
    cat "$test_root/$probe.out" >&2
    printf 'FAIL: %s did not reach the interrupted command\n' "$probe" >&2; exit 1;
  }
  probe_home="$(cat "$marker")"
  [[ "$probe_home" == "$test_root"/*/home && ! -e "${probe_home%/home}" ]] || {
    printf 'FAIL: %s left its temporary directory after interruption\n' "$probe" >&2; exit 1;
  }
  printf 'PASS: %s removes its temporary directory after interruption\n' "$probe"
done

# Exercise real allocation and cleanup with spaces in the caller's TMPDIR.
# The stub stops each probe at its first Locus command, before any network I/O.
spaced_tmp="$test_root/temp directory with spaces"
mkdir -p "$spaced_tmp"
printf 'keep\n' > "$spaced_tmp/unrelated"
for probe in sandbox_attestation mt_grant_probe; do
  marker="$test_root/$probe.spaced-home"
  status=0
  (
    export TMPDIR="$spaced_tmp"
    source "$ROOT/scripts/dogfood.sh"
    locus() {
      [[ -d "${LOCUS_HOME%/home}" && "${LOCUS_HOME%/home}" == "$TMPDIR"/* ]] || exit 42
      printf '%s\n' "$LOCUS_HOME" > "$marker"
      sh -c 'kill -TERM "$PPID"'
    }
    "$probe"
  ) >"$test_root/$probe.spaced.out" 2>&1 || status=$?

  [[ "$status" -eq 143 && -s "$marker" ]] || {
    cat "$test_root/$probe.spaced.out" >&2
    printf 'FAIL: %s did not allocate under the spaced TMPDIR\n' "$probe" >&2; exit 1;
  }
  probe_home="$(cat "$marker")"
  [[ "${probe_home%/home}" == "$spaced_tmp"/* && ! -e "${probe_home%/home}" && -f "$spaced_tmp/unrelated" ]] || {
    printf 'FAIL: %s did not clean up its spaced temporary directory\n' "$probe" >&2; exit 1;
  }
  printf 'PASS: %s allocates and cleans up under a spaced TMPDIR\n' "$probe"
done

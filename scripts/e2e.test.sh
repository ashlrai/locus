#!/usr/bin/env bash
# Offline regression tests for temporary home privacy and resource cleanup in e2e.sh.
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fixture="$(mktemp -d "${TMPDIR:-/tmp}/locus-workspace-test.XXXXXX")"
trap 'rm -rf "$fixture"' EXIT
root="$fixture/custom tmp  root"
mkdir -p "$root" "$fixture/home"
touch "$root/keep"

# Load the production functions without executing the network-capable suite.
for name in e2e_cleanup e2e_install_traps create_workspace create_locus_home create_graph_home create_security_home create_security_workspace; do
  definition="$(sed -n "/^${name}() {/,/^}/p" "$script_dir/e2e.sh")"
  [[ -n "$definition" ]] || { printf 'Missing %s\n' "$name" >&2; exit 1; }
  eval "$definition"
done

(
  export TMPDIR="$root"
  LOCUS_HOME="$fixture/home"
  WS_DIR="" GRAPH_HOME="" SECURITY_HOME="" SECURITY_WS="" HTTP_MCP_PID="" MT_MCP_PID=""
  trap 'e2e_cleanup' EXIT
  create_workspace
  [[ -d "$WS_DIR" && "${WS_DIR%/*}" == "$TMPDIR" && "${WS_DIR##*/}" == locus-ws.* ]]
  printf '%s' "$WS_DIR" > "$fixture/workspace-path"
  mkdir "$WS_DIR/nested directory"
  touch "$WS_DIR/nested directory/sentinel"
)
workspace="$(cat "$fixture/workspace-path")"
[[ ! -e "$workspace" && ! -L "$workspace" && -f "$root/keep" && -d "$root" ]]
printf 'ok: custom TMPDIR workspace is created and cleaned on exit\n'

# Run the production section-2d rehearsal offline in isolation. The extracted
# block must allocate the workspace beneath its spaced TMPDIR as one mktemp
# argument, run the setup command inside that exact directory, and clean the
# workspace before the block returns.
workspace_block="$fixture/workspace-section.sh"
workspace_defs="$fixture/workspace-defs.sh"
block_begin="$(grep -n '^log "2d\. workspace creation honors a space-containing TMPDIR"' "$script_dir/e2e.sh" | head -1 | cut -d: -f1)"
[[ -n "$block_begin" ]] || { echo 'FAIL: section 2d start not found in e2e.sh' >&2; exit 1; }
block_ok="$(grep -n '^ok "workspace creation succeeds beneath a TMPDIR containing spaces"' "$script_dir/e2e.sh" | head -1 | cut -d: -f1)"
[[ -n "$block_ok" && "$block_ok" -gt "$block_begin" ]] \
  || { echo 'FAIL: section 2d success marker not found in e2e.sh' >&2; exit 1; }
sed -n "${block_begin},${block_ok}p" "$script_dir/e2e.sh" >"$workspace_block"
for name in e2e_cleanup create_workspace; do
  sed -n "/^${name}() {/,/^}/p" "$script_dir/e2e.sh" >>"$workspace_defs"
done
(
  test_dir="$fixture/workspace-setup"
  mkdir -p "$test_dir/home"

  cat >"$test_dir/prelude.sh" <<'PRELUDE'
set -euo pipefail
log() { :; }
ok() { printf 'ok %s\n' "$*" >>"$TEST_DIR/ok-log"; }
die() { printf 'FAIL %s\n' "$*" >&2; exit 1; }
mktemp() {
  local created
  created="$(command mktemp "$@")" || return
  case "${2:-}" in
    */locus-ws.XXXXXX)
      printf '%s' "$#" >"$TEST_DIR/workspace-mktemp-argc"
      printf '%s' "${2:-}" >"$TEST_DIR/workspace-mktemp-template"
      printf '%s' "$created" >"$TEST_DIR/workspace-created"
      ;;
  esac
  printf '%s\n' "$created"
}
PRELUDE
  cat >"$test_dir/app" <<'APP'
#!/usr/bin/env bash
case "$1" in
  init)
    printf 'stub init\n' >"$LOCUS_HOME/init-stamp"
    exit 0
    ;;
  workspace)
    pwd -P >"$TEST_DIR/workspace-pwd"
    printf '%s' "$#" >"$TEST_DIR/workspace-setup-argc"
    printf '%s\n' "$@" >"$TEST_DIR/workspace-setup-argv"
    printf '# stub workspace config\n' > .locus.toml
    exit 0
    ;;
esac
printf 'unexpected Locus command: %s\n' "$*" >&2
exit 91
APP
  chmod +x "$test_dir/app"

  status=0
  env TMPDIR="$root" LOCUS_HOME="$fixture/home" LOCUS_BIN="$test_dir/app" MCP_BIN="$test_dir/app" \
    TEST_DIR="$test_dir" PRELUDE="$test_dir/prelude.sh" WORKSPACE_DEFS="$workspace_defs" \
    WORKSPACE_BLOCK="$workspace_block" \
    bash -c 'source "$PRELUDE"; source "$WORKSPACE_DEFS"; source "$WORKSPACE_BLOCK"' \
    >"$test_dir/stdout" 2>"$test_dir/stderr" || status=$?
  [[ "$status" -eq 0 ]] || {
    echo 'workspace setup rehearsal did not exit successfully' >&2
    cat "$test_dir/stderr" >&2 || true
    exit 1
  }

  canonicalize_path() {
    printf '%s' "$1" | sed -e 's#^/private##' -e 's#//*#/#g'
  }
  workspace="$(cat "$test_dir/workspace-created")"
  template="$(cat "$test_dir/workspace-mktemp-template")"
  observed_pwd="$(cat "$test_dir/workspace-pwd")"
  [[ "$(cat "$test_dir/workspace-mktemp-argc")" == 2 ]] \
    || { echo 'workspace mktemp did not receive exactly -d and one template argument' >&2; exit 1; }
  [[ "$workspace" == *" "* ]] || { echo 'workspace path lost its spaces during setup' >&2; exit 1; }
  [[ "$(cat "$test_dir/workspace-setup-argc")" == 5 ]] \
    || { echo 'workspace setup command received unexpected arguments' >&2; exit 1; }
  grep -Fxq 'workspace' "$test_dir/workspace-setup-argv" \
    || { echo 'workspace setup command was not observed' >&2; exit 1; }
  grep -Fxq -- '--default' "$test_dir/workspace-setup-argv" \
    || { echo 'workspace setup command lost --default' >&2; exit 1; }
  grep -Fxq -- '--allow' "$test_dir/workspace-setup-argv" \
    || { echo 'workspace setup command lost --allow' >&2; exit 1; }
  [[ "${workspace%/*}/locus-ws.XXXXXX" == "$template" ]] \
    || { echo 'workspace template did not stay a single spaced argument' >&2; exit 1; }
  [[ "$(canonicalize_path "$observed_pwd")" == "$(canonicalize_path "$workspace")" ]] \
    || { echo 'workspace setup did not run inside the allocated workspace path' >&2; exit 1; }
  [[ ! -e "$workspace" && ! -L "$workspace" ]] || { echo 'workspace survived setup cleanup' >&2; exit 1; }
  grep -Fxq 'ok workspace creation succeeds beneath a TMPDIR containing spaces' "$test_dir/ok-log" \
    || { echo 'section 2d success marker was not reached' >&2; exit 1; }
)
printf 'ok: workspace setup under spaced TMPDIR keeps one path argument and cleans up\n'

# Exercise every suite allocator together under a spaced root, and verify the
# shared exit trap removes each allocation without removing the caller's root.
for expected_status in 0 42; do
  paths="$fixture/allocated-paths-$expected_status"
  home_mode="$fixture/home-mode-$expected_status"
  allocation_args="$fixture/allocation-args-$expected_status"
  cleanup_args="$fixture/cleanup-args-$expected_status"
  # A separate shell keeps errexit active even while we capture its status.
  set +e
  (
    set -e
    export TMPDIR="$root"
    WS_DIR="" GRAPH_HOME="" GRAPH_HOMES="" SECURITY_HOME="" SECURITY_WS="" HTTP_MCP_PID="" MT_MCP_PID=""
    die() { exit 1; }
    # Record argument boundaries, not $*: paths containing spaces must reach
    # both commands intact. Delegate only to local filesystem utilities.
    mktemp() {
      printf '%s\0' "$#" "$@" >> "$allocation_args"
      command mktemp "$@"
    }
    rm() {
      printf '%s\0' "$#" "$@" >> "$cleanup_args"
      command rm "$@"
    }
    # Even a permissive caller must get a private home for suite state.
    umask 000
    create_locus_home
    e2e_install_traps
    create_workspace
    create_graph_home
    create_security_home
    create_security_workspace
    [[ "$LOCUS_HOME" != "$WS_DIR" && ! "$LOCUS_HOME" -ef "$WS_DIR" ]]
    printf 'home' > "$LOCUS_HOME/sentinel"
    printf 'workspace' > "$WS_DIR/sentinel"
    [[ "$(cat "$LOCUS_HOME/sentinel")" == home && "$(cat "$WS_DIR/sentinel")" == workspace ]]
    # Record permissions while the populated home is in use, before EXIT
    # removes it. GNU and BSD stat use different flags for the octal mode.
    if stat -c '%a' "$LOCUS_HOME" > "$home_mode" 2>/dev/null; then
      :
    else
      stat -f '%Lp' "$LOCUS_HOME" > "$home_mode"
    fi
    for path in "$LOCUS_HOME" "$WS_DIR" "$GRAPH_HOME" "$SECURITY_HOME" "$SECURITY_WS"; do
      [[ -d "$path" && "${path%/*}" == "$TMPDIR" ]]
      printf '%s\n' "$path" >> "$paths"
      touch "$path/sentinel"
    done
    exit "$expected_status"
  )
  status=$?
  set -e
  [[ "$status" -eq "$expected_status" ]]
  for prefix in locus-e2e locus-ws locus-graph-imp locus-security-e2e locus-security-ws; do
    printf '%s\0' 2 -d "$root/$prefix.XXXXXX"
  done > "$fixture/expected-allocation-args"
  cmp "$fixture/expected-allocation-args" "$allocation_args"
  allocated=()
  while IFS= read -r path; do
    allocated+=("$path")
  done < "$paths"
  # Cleanup removes all five paths, then revisits the registered graph home.
  {
    printf '%s\0' 6 -rf "${allocated[@]}"
    printf '%s\0' 3 -rf -- "${allocated[2]}"
  } > "$fixture/expected-cleanup-args"
  cmp "$fixture/expected-cleanup-args" "$cleanup_args"
  printf 'ok: mktemp and rm receive each spaced path as one argument on exit %s\n' "$expected_status"
  [[ "$(cat "$home_mode")" == 700 ]] || {
    printf 'temporary home was not private (0700) while in use\n' >&2; exit 1;
  }
  while IFS= read -r path; do
    [[ ! -e "$path" && ! -L "$path" ]]
  done < "$paths"
  [[ $(sort -u "$paths" | wc -l | tr -d ' ') == 5 ]]
  [[ -d "$root" && -f "$root/keep" ]]
  [[ $(find "$root" -mindepth 1 -maxdepth 1 | wc -l | tr -d ' ') == 1 ]]
  printf 'ok: distinct temporary paths honor spaced TMPDIR and are cleaned on exit %s\n' "$expected_status"
  printf 'ok: populated temporary home is private (0700) before exit %s\n' "$expected_status"
done

# Run the production interruption rehearsal offline. Its readiness handshake
# ensures SIGTERM arrives only after the child has created its temporary paths.
(
  LOCUS_HOME="$fixture/interrupt-parent"
  mkdir "$LOCUS_HOME"
  log() { :; }
  ok() { :; }
  die() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
  # shellcheck source=scripts/e2e.d/90-workspace-interruption.sh
  source "$script_dir/e2e.d/90-workspace-interruption.sh"
)
printf 'ok: interruption removes temporary paths\n'

# Offline regression: failure of the first home allocation stops before Locus.
(
  root="$(cd "$(dirname "$0")/.." && pwd)"
  test_dir="$(mktemp -d "${TMPDIR:-/tmp}/locus-e2e-failure-test.XXXXXX")"
  trap 'rm -rf -- "$test_dir"' EXIT

  cat >"$test_dir/stubs.sh" <<'STUBS'
cargo() { return 0; }
mktemp() { printf 'attempted\n' >"$TEST_DIR/mktemp-called"; return 73; }
STUBS
  cat >"$test_dir/app" <<'APP'
#!/usr/bin/env bash
printf 'invoked\n' >>"$TEST_DIR/app-called"
exit 0
APP
  chmod +x "$test_dir/app"

  status=0
  TEST_DIR="$test_dir" BASH_ENV="$test_dir/stubs.sh" \
    LOCUS_CONTROL_CAPABILITY=synthetic LOCUS_BIN="$test_dir/app" MCP_BIN="$test_dir/app" \
    bash "$root/scripts/e2e.sh" >"$test_dir/stdout" 2>"$test_dir/stderr" || status=$?

  [[ $status -ne 0 ]] || { echo 'home allocation failure returned success' >&2; exit 1; }
  [[ -f "$test_dir/mktemp-called" ]] || { echo 'home allocation was not attempted' >&2; exit 1; }
  [[ ! -e "$test_dir/app-called" ]] || { echo 'application ran after home allocation failure' >&2; exit 1; }
  grep -Fq 'FAIL could not create LOCUS_HOME' "$test_dir/stderr" || {
    echo 'home allocation failure was not reported' >&2; exit 1;
  }
)
printf 'ok: home allocation failure stops before Locus\n'

# Run the real entry point through its containment check, then exit normally
# before invoking Locus. Use real mktemp and the production EXIT trap, and
# record the cleanup arguments so the initial home path is removed intact.
(
  test_dir="$fixture/startup"
  scratch="$test_dir/tmp  root with spaces"
  decoy="$test_dir/tmp"
  mkdir -p "$scratch" "$test_dir/home" "$test_dir/bin" "$decoy"
  printf 'unrelated' >"$scratch/keep"
  printf 'decoy' >"$decoy/keep"

  cat >"$test_dir/stubs.sh" <<'STUBS'
cargo() { return 0; }
printf() {
  if [[ $# -eq 2 && "$1" == '  ok  %s\n' && "$2" == 'isolated home is created directly beneath TMPDIR' ]]; then
    [[ -d "$LOCUS_HOME" && "${LOCUS_HOME%/*}" == "$TMPDIR" && "${LOCUS_HOME##*/}" == locus-e2e.* ]] || exit 1
    touch "$LOCUS_HOME/cleanup-sentinel"
    command printf '%s' "$LOCUS_HOME" >"$TEST_DIR/home-path"
    exit 0
  fi
  command printf "$@"
}
STUBS
  cat >"$test_dir/bin/rm" <<'RM'
#!/usr/bin/env bash
set -euo pipefail
if [[ -f "$HOME_PATH" ]]; then
  home="$(cat "$HOME_PATH")"
  for arg in "$@"; do
    if [[ "$arg" == "$home" ]]; then
      printf '%s' "$arg" >"$CLEANED_HOME"
    fi
  done
fi
exec /bin/rm "$@"
RM
  chmod +x "$test_dir/bin/rm"
  env -i HOME="$test_dir/home" PATH="$test_dir/bin:/usr/bin:/bin" TMPDIR="$scratch" \
    TEST_DIR="$test_dir" HOME_PATH="$test_dir/home-path" CLEANED_HOME="$test_dir/cleaned-home" \
    BASH_ENV="$test_dir/stubs.sh" LOCUS_CONTROL_CAPABILITY=synthetic \
    LOCUS_BIN=/usr/bin/false MCP_BIN=/usr/bin/false \
    bash "$script_dir/e2e.sh" >"$test_dir/stdout" 2>"$test_dir/stderr" || {
      echo 'offline startup did not exit successfully' >&2
      exit 1
    }

  [[ -s "$test_dir/home-path" ]] || { echo 'home containment checkpoint was not reached' >&2; exit 1; }
  [[ -s "$test_dir/cleaned-home" ]] || { echo 'cleanup did not receive the initial home path' >&2; exit 1; }
  home="$(cat "$test_dir/home-path")"
  [[ "$(cat "$test_dir/cleaned-home")" == "$home" ]] \
    || { echo 'cleanup did not receive the intact initial home path' >&2; exit 1; }
  [[ ! -e "$home" && ! -L "$home" ]] || { echo 'home survived successful exit' >&2; exit 1; }
  [[ "$(cat "$scratch/keep")" == unrelated ]]
  [[ "$(cat "$decoy/keep")" == decoy ]]
  shopt -s dotglob
  entries=("$scratch"/*)
  [[ ${#entries[@]} -eq 1 ]]
)
printf 'ok: startup passes its initial home path intact to cleanup under spaced TMPDIR\n'

# Run the actual script offline and interrupt it at its first ready checkpoint,
# after LOCUS_HOME exists and the production cleanup traps have been installed.
(
  test_dir="$(mktemp -d "${TMPDIR:-/tmp}/locus-e2e-term-test.XXXXXX")"
  trap 'rm -rf -- "$test_dir"' EXIT
  mkdir "$test_dir/scratch with spaces"
  touch "$test_dir/scratch with spaces/keep"

  cat >"$test_dir/stubs.sh" <<'STUBS'
cargo() { return 0; }
printf() {
  if [[ $# -eq 2 && "$1" == '  ok  %s\n' && "$2" == 'isolated home ready' ]]; then
    [[ -d "$LOCUS_HOME" ]] || exit 74
    touch "$LOCUS_HOME/cleanup-sentinel"
    command printf '%s' "$LOCUS_HOME" >"$TEST_DIR/home-path"
    kill -TERM "$$"
    # If TERM fails to stop the script, fail without allowing later probes.
    exit 75
  fi
  command printf "$@"
}
STUBS
  cat >"$test_dir/app" <<'APP'
#!/usr/bin/env bash
touch "$TEST_DIR/app-called"
exit 76
APP
  chmod +x "$test_dir/app"

  status=0
  TEST_DIR="$test_dir" TMPDIR="$test_dir/scratch with spaces" \
    BASH_ENV="$test_dir/stubs.sh" LOCUS_CONTROL_CAPABILITY=synthetic \
    LOCUS_BIN="$test_dir/app" MCP_BIN="$test_dir/app" \
    bash "$script_dir/e2e.sh" >"$test_dir/stdout" 2>"$test_dir/stderr" || status=$?

  [[ $status -eq 143 ]] || { echo 'TERM did not exit with status 143' >&2; exit 1; }
  [[ -s "$test_dir/home-path" ]] || { echo 'TERM checkpoint was not reached' >&2; exit 1; }
  home="$(cat "$test_dir/home-path")"
  [[ "${home%/*}" == "$test_dir/scratch with spaces" && "${home##*/}" == locus-e2e.* ]]
  [[ ! -e "$home" && ! -L "$home" ]] || { echo 'home survived TERM cleanup' >&2; exit 1; }
  [[ -f "$test_dir/scratch with spaces/keep" ]]
  [[ $(find "$test_dir/scratch with spaces" -mindepth 1 -maxdepth 1 | wc -l | tr -d ' ') == 1 ]]
  [[ ! -e "$test_dir/app-called" ]] || { echo 'application ran before TERM' >&2; exit 1; }
)
printf 'ok: TERM removes the created home and exits nonzero\n'

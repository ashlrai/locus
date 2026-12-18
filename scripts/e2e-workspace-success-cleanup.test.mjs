// Run: node --test scripts/e2e-workspace-success-cleanup.test.mjs
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const script = join(dirname(fileURLToPath(import.meta.url)), 'e2e.sh');
const source = readFileSync(script, 'utf8');

function functionSource(name) {
  const match = source.match(new RegExp(`^${name}\\(\\) \\{[\\s\\S]*?^\\}`, 'm'));
  assert.ok(match, `missing ${name} function`);
  return match[0];
}

test('offline temporary directory lifecycle preserves paths beneath a parent containing a single quote', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-quoted-tmp-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, "caller's temp root");
  const allocations = join(root, 'allocation-args');
  const created = join(root, 'allocated-paths');
  const removals = join(root, 'cleanup-args');
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'unrelated');

  // Run the script's allocation helpers and real EXIT trap. NUL-delimited
  // records preserve argument boundaries, including the literal apostrophe.
  const result = spawnSync('/bin/bash', ['-c', `set -euo pipefail
die() { printf '%s\\n' "$*" >&2; exit 1; }
mktemp() {
  printf '%s\\0' "$@" >> "$ALLOCATIONS"
  local path
  path="$(command mktemp "$@")" || return
  [[ -d "$path" ]] || return 71
  printf '%s\\0' "$path" >> "$CREATED"
  printf '%s\\n' "$path"
}
rm() {
  printf '%s\\0' "$@" >> "$REMOVALS"
  command rm "$@"
}
${functionSource('create_locus_home')}
${functionSource('create_workspace')}
${functionSource('create_security_home')}
${functionSource('create_security_workspace')}
${functionSource('create_graph_home')}
${functionSource('e2e_cleanup')}
${functionSource('e2e_install_traps')}
create_locus_home
e2e_install_traps
create_workspace
create_security_home
create_security_workspace
create_graph_home
for path in "$LOCUS_HOME" "$WS_DIR" "$SECURITY_HOME" "$SECURITY_WS" "$GRAPH_HOME"; do
  [[ -d "$path" ]] || exit 72
  touch "$path/cleanup-sentinel"
done
`], {
    env: { HOME: root, PATH: '/usr/bin:/bin', TMPDIR: scratch,
      ALLOCATIONS: allocations, CREATED: created, REMOVALS: removals },
    encoding: 'utf8',
    timeout: 5_000,
  });

  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 0, result.stderr);
  const prefixes = ['locus-e2e', 'locus-ws', 'locus-security-e2e', 'locus-security-ws', 'locus-graph-imp'];
  assert.deepEqual(readFileSync(allocations, 'utf8').split('\0'),
    [...prefixes.flatMap(prefix => ['-d', `${scratch}/${prefix}.XXXXXX`]), ''],
    'each complete template must reach mktemp as one argument');
  const paths = readFileSync(created, 'utf8').split('\0').slice(0, -1);
  assert.equal(new Set(paths).size, prefixes.length);
  const cleanupArgs = readFileSync(removals, 'utf8').split('\0');
  for (const path of paths) {
    assert.equal(dirname(path), scratch);
    assert.ok(cleanupArgs.includes(path), 'rm must receive the complete allocated path as one argument');
    assert.throws(() => lstatSync(path), { code: 'ENOENT' }, 'allocated directory survived shell exit');
  }
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'unrelated');
});

for (const [outcome, status, failAllocation] of [
  ['success', 0, false],
  ['command failure', 73, false],
  ['allocation failure', 73, true],
]) {
  const title = failAllocation
    ? 'offline main workspace allocation failure removes the earlier home'
    : `offline main workspace is removed on ${outcome}`;
  test(title, (t) => {
    const root = mkdtempSync(join(tmpdir(), 'locus-ws-exit-test-'));
    t.after(() => rmSync(root, { recursive: true, force: true }));
    const scratch = join(root, 'scratch  with spaces');
    const record = join(root, 'workspace-used');
    const homeRecord = join(root, 'home-at-allocation');
    const allocations = join(root, 'allocation-args');
    const sibling = join(scratch, 'locus-ws.unrelated');
    mkdirSync(sibling, { recursive: true });
    writeFileSync(join(sibling, 'keep'), 'unrelated');

    // Keep the real startup wiring and workspace block. Stub the CLI calls
    // so the probe needs neither release binaries nor a provider connection.
    const startup = source.indexOf('\ncreate_locus_home() {');
    const startupEnd = source.indexOf('\n# A supplied TMPDIR is the containment boundary', startup);
    const workspace = source.indexOf('\nlog "4. workspace allowlist');
    const workspaceEnd = source.indexOf('\n# leave force-pin;', workspace);
    assert.ok(startup >= 0 && startupEnd > startup, 'missing cleanup setup');
    assert.ok(workspace >= 0 && workspaceEnd > workspace, 'missing main workspace block');

    const result = spawnSync('/bin/bash', ['-c', `set -euo pipefail
log() { :; }
ok() { :; }
die() { printf '%s\\n' "$*" >&2; exit 1; }
mktemp() {
  printf '%s\\0' "$#" "$@" >> "$ALLOCATIONS" || return
  if [[ "$#" == 2 && "$1" == -d && "$2" == "$TMPDIR/locus-ws.XXXXXX" ]]; then
    [[ -d "$LOCUS_HOME" && "\${LOCUS_HOME%/*}" == "$TMPDIR" &&
       -f "$LOCUS_HOME/cleanup-sentinel" ]] || return 76
    printf '%s' "$LOCUS_HOME" > "$HOME_RECORD" || return 76
    if [[ "$FAIL_ALLOCATION" == true ]]; then
      printf 'injected main workspace allocation failure\\n' >&2
      return 73
    fi
  fi
  command mktemp "$@"
}
locus() {
  case "$*" in
    'workspace --default acme --allow acme,acme-ro --require-pin --force')
      [[ -d "$WS_DIR" && "$PWD" -ef "$WS_DIR" ]] || return 74
      printf 'fixture\\n' > .locus.toml || return 74
      printf '%s' "$WS_DIR" > "$WORKSPACE_RECORD" || return 74
      return "$WORKSPACE_STATUS" ;;
    'pin personal') printf 'not allowed\\n' >&2; return 1 ;;
    'pin personal --force') return 0 ;;
    *) return 75 ;;
  esac
}
${source.slice(startup, startupEnd)}
${functionSource('create_workspace')}
touch "$LOCUS_HOME/cleanup-sentinel"
${source.slice(workspace, workspaceEnd)}
`], {
      env: { HOME: root, PATH: '/usr/bin:/bin', TMPDIR: scratch,
        HOME_RECORD: homeRecord, FAIL_ALLOCATION: String(failAllocation),
        WORKSPACE_RECORD: record, WORKSPACE_STATUS: String(status), ALLOCATIONS: allocations },
      encoding: 'utf8',
      timeout: 5_000,
    });

    assert.ifError(result.error);
    assert.equal(result.signal, null);
    assert.equal(result.status, status, result.stderr);
    assert.deepEqual(readFileSync(allocations, 'utf8').split('\0'), [
      '2', '-d', `${scratch}/locus-e2e.XXXXXX`,
      '2', '-d', `${scratch}/locus-ws.XXXXXX`, '',
    ], 'the main home and workspace must request distinct templates under the supplied TMPDIR');
    const home = readFileSync(homeRecord, 'utf8');
    assert.equal(dirname(home), scratch);
    assert.match(home, /\/locus-e2e\.[^/]+$/);
    assert.throws(() => lstatSync(home), { code: 'ENOENT' }, 'home survived shell exit');
    if (failAllocation) {
      assert.match(result.stderr, /injected main workspace allocation failure/);
      assert.throws(() => lstatSync(record), { code: 'ENOENT' }, 'workspace setup ran after allocation failed');
    } else {
      const used = readFileSync(record, 'utf8');
      assert.equal(dirname(used), scratch);
      assert.throws(() => lstatSync(used), { code: 'ENOENT' }, 'workspace survived shell exit');
    }
    assert.deepEqual(readdirSync(scratch), ['locus-ws.unrelated']);
    assert.equal(readFileSync(join(sibling, 'keep'), 'utf8'), 'unrelated');
  });
}

test('offline workspace rehearsal preserves command arguments under a spaced TMPDIR and cleans up', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-ws-success-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const home = join(root, 'main home');
  const stub = join(root, 'locus');
  const record = join(root, 'workspace-used');
  mkdirSync(home);
  writeFileSync(join(home, 'keep'), 'unrelated');
  writeFileSync(stub, `#!/bin/bash
set -euo pipefail
case "$1" in
  init) [[ -d "$LOCUS_HOME" ]] ;;
  workspace)
    [[ -d "$PWD" && -d "$LOCUS_HOME" ]]
    printf 'allowlist\n' > .locus.toml
    printf '%s\\0' "$PWD" "$@" > "$WORKSPACE_RECORD" ;;
  *) exit 1 ;;
esac
`, { mode: 0o755 });

  const start = source.indexOf('log "2d. workspace creation honors');
  const end = source.indexOf('# A plain custom TMPDIR', start);
  assert.ok(start >= 0 && end > start, 'missing workspace rehearsal');
  const result = spawnSync('bash', ['-c', `set -euo pipefail
log() { :; }
ok() { :; }
die() { printf '%s\\n' "$*" >&2; exit 1; }
${functionSource('create_workspace')}
${functionSource('e2e_cleanup')}
${source.slice(start, end)}
`], {
    env: { ...process.env, LOCUS_HOME: home, LOCUS_BIN: stub, WORKSPACE_RECORD: record },
    encoding: 'utf8',
  });

  assert.equal(result.signal, null);
  assert.equal(result.status, 0, result.stderr);
  const workspace = readFileSync(join(home, 'workspace  ws temp root', 'workspace-path'), 'utf8');
  assert.ok(workspace.includes(' '), 'the command must run in a workspace whose path contains spaces');
  assert.deepEqual(readFileSync(record, 'utf8').split('\0'),
    [workspace, 'workspace', '--default', 'acme', '--allow', 'acme', ''],
    'the stub must receive the complete workspace as its cwd and each CLI argument intact');
  assert.equal(existsSync(workspace), false, 'the populated workspace must be removed on success');
  assert.equal(readFileSync(join(home, 'keep'), 'utf8'), 'unrelated');
  assert.ok(existsSync(join(home, 'workspace', 'decoy-sentinel')));
});

test('offline e2e command failure removes its populated workspace', { timeout: 15_000 }, (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-ws-failure-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'scratch with spaces');
  const stub = join(root, 'locus');
  const hook = join(root, 'hook');
  const record = join(root, 'workspace-used');
  const cleaned = join(root, 'workspace-cleaned');
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'unrelated');
  writeFileSync(stub, `#!/bin/bash
set -euo pipefail
case "$*" in
  init) touch "$LOCUS_HOME/initialized" ;;
  'workspace --default acme --allow acme')
    [[ -d "$PWD" && -f "$LOCUS_HOME/initialized" ]]
    printf 'allowlist\\n' > .locus.toml
    printf '%s' "$PWD" > "$WORKSPACE_RECORD"
    exit 73 ;;
  *) exit 74 ;;
esac
`, { mode: 0o755 });
  // Stub the build, so this executes the actual script without Rust or network
  // access. Observe workspace removal separately: removing the outer home
  // would otherwise hide a missing cleanup trap in the rehearsal subshell.
  writeFileSync(hook, `cargo() { :; }
rm() {
  local workspace="" arg matched=0
  if [[ -f "$WORKSPACE_RECORD" ]]; then
    workspace="$(cat "$WORKSPACE_RECORD")"
    for arg in "$@"; do
      if [[ "$arg" == "$workspace" ]]; then
        [[ -s "$workspace/.locus.toml" ]] || return 75
        matched=1
      fi
    done
  fi
  command rm "$@" || return $?
  if [[ "$matched" == 1 ]]; then
    [[ ! -e "$workspace" && ! -L "$workspace" ]] || return 76
    printf '%s' "$workspace" > "$WORKSPACE_CLEANED"
  fi
}
`);
  const result = spawnSync('bash', [script], {
    env: { ...process.env, BASH_ENV: hook, TMPDIR: scratch,
      LOCUS_BIN: stub, MCP_BIN: stub, WORKSPACE_RECORD: record, WORKSPACE_CLEANED: cleaned },
    encoding: 'utf8',
    timeout: 10_000,
  });

  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 1, 'the failed rehearsal must stop the full script');
  assert.match(result.stderr, /FAIL workspace was not created beneath the space-containing TMPDIR/);
  assert.doesNotMatch(result.stdout, /==> 2d2\./, 'execution must stop after the command failure');
  const workspace = readFileSync(record, 'utf8');
  const home = dirname(dirname(workspace));
  assert.equal(dirname(home), scratch, 'workspace must belong to this run');
  assert.match(workspace, /\/workspace  ws temp root\/locus-ws\.[^/]+$/);
  assert.equal(readFileSync(cleaned, 'utf8'), workspace, 'the workspace trap must remove the populated directory');
  assert.equal(existsSync(workspace), false, 'workspace survived failure cleanup');
  assert.equal(existsSync(home), false, 'outer home survived failure cleanup');
  assert.deepEqual(readdirSync(scratch), ['keep'], 'cleanup must spare unrelated files');
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'unrelated');
});

test('offline e2e containment failure removes the misplaced WS_DIR', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-ws-misplaced-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'scratch');
  const misplacedRoot = join(root, 'misplaced workspace root');
  const record = join(root, 'workspace-created');
  const hook = join(root, 'hook');
  const stub = join(root, 'locus');
  mkdirSync(scratch);
  mkdirSync(misplacedRoot);
  writeFileSync(join(misplacedRoot, 'keep'), 'unrelated');
  writeFileSync(stub, `#!/bin/bash
case "$1" in
  init) touch "$LOCUS_HOME/initialized" ;;
  *) printf 'unexpected Locus command\\n' >&2; exit 1 ;;
esac
`, { mode: 0o755 });

  // Keep the misplaced workspace outside the suite home so only direct
  // workspace cleanup can remove it. Stub the build and earlier home setup.
  writeFileSync(hook, `cargo() { :; }
mktemp() {
  if [[ "$#" -eq 2 && "$1" == -d && "$2" == "$TMPDIR/locus-ws.XXXXXX" ]]; then
    local workspace
    workspace="$(command mktemp -d "$MISPLACED_ROOT/locus-ws.XXXXXX")" || return
    touch "$workspace/sentinel" || return
    printf '%s' "$workspace" > "$WORKSPACE_RECORD" || return
    printf '%s\\n' "$workspace"
    return
  fi
  command mktemp "$@"
}
`);
  const result = spawnSync('/bin/bash', [script], {
    env: { HOME: root, PATH: '/usr/bin:/bin', TMPDIR: scratch, BASH_ENV: hook,
      LOCUS_BIN: stub, MCP_BIN: stub,
      MISPLACED_ROOT: misplacedRoot, WORKSPACE_RECORD: record },
    encoding: 'utf8',
    timeout: 10_000,
  });

  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 1, result.stderr);
  assert.match(result.stderr, /FAIL workspace was not created beneath the space-containing TMPDIR/);
  assert.doesNotMatch(result.stderr, /unexpected Locus command/, 'containment must fail before workspace setup');
  const workspace = readFileSync(record, 'utf8');
  assert.equal(dirname(workspace), misplacedRoot);
  assert.throws(() => lstatSync(workspace), { code: 'ENOENT' }, 'misplaced workspace survived exit');
  assert.deepEqual(readdirSync(scratch), [], 'the outer suite home survived exit');
  assert.deepEqual(readdirSync(misplacedRoot), ['keep'], 'cleanup must preserve unrelated files');
});

// Run: node --test scripts/e2e-security-cleanup.test.mjs
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, existsSync, lstatSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const e2e = join(root, 'scripts', 'e2e.sh');
const source = readFileSync(e2e, 'utf8');

test('e2e.sh stops before security checks when its first security home allocation fails', (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'locus-e2e-security-startup-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const scratch = join(dir, 'scratch with spaces');
  const inheritedHome = join(dir, 'inherited locus home');
  const calls = join(dir, 'calls');
  const hook = join(dir, 'hook');
  const stub = join(dir, 'locus-stub');
  mkdirSync(scratch);
  mkdirSync(inheritedHome);
  writeFileSync(join(inheritedHome, 'keep'), 'inherited');
  writeFileSync(stub, `#!/bin/bash
# Section 2h needs a populated home before the security rehearsal.
if [[ ! -e "$CALLS" && "$*" == init && "$LOCUS_HOME" == "$TMPDIR"/locus-e2e.* ]]; then
  touch "$LOCUS_HOME/init-stamp"
  exit $?
fi
printf 'unexpected locus call\\n' >> "$CALLS"
exit 74
`, { mode: 0o755 });
  // Fail inside the first security rehearsal. Any later allocation or CLI
  // call is observable even if the script eventually fails for another reason.
  writeFileSync(hook, `cargo() { :; }
mktemp() {
  if [[ -e "$CALLS" ]]; then
    printf 'unexpected allocation\\n' >> "$CALLS"
  elif [[ "$#" == 2 && "$1" == -d && "$2" == "$TMPDIR/locus-security-e2e.XXXXXX" ]]; then
    printf 'security home allocation failed\\n' > "$CALLS"
    return 73
  fi
  command mktemp "$@"
}
`);

  const result = spawnSync('/bin/bash', [e2e], {
    env: {
      PATH: '/usr/bin:/bin', HOME: dir, TMPDIR: scratch, LOCUS_HOME: inheritedHome,
      BASH_ENV: hook, CALLS: calls, LOCUS_BIN: stub, MCP_BIN: stub,
    },
    encoding: 'utf8',
    timeout: 5_000,
  });
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.notEqual(result.status, 0, 'the allocation failure must fail the suite');
  assert.ok(existsSync(calls), 'the stubbed security-home allocation must be reached');
  assert.equal(readFileSync(calls, 'utf8'), 'security home allocation failed\n',
    'the failure must prevent further allocations and all security commands');
  assert.match(result.stderr, /FAIL failed to create security home\s*$/m);
  assert.deepEqual(readdirSync(scratch), [], 'exit cleanup must remove the suite home');
  assert.deepEqual(readdirSync(inheritedHome), ['keep']);
  assert.equal(readFileSync(join(inheritedHome, 'keep'), 'utf8'), 'inherited');
});

test('e2e.sh cleans startup resources when the first security workspace allocation fails', (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'locus-e2e-security-ws-startup-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const scratch = join(dir, 'scratch with spaces');
  const calls = join(dir, 'calls');
  const seen = join(dir, 'seen');
  const hook = join(dir, 'hook');
  const stub = join(dir, 'locus-stub');
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'unrelated');
  writeFileSync(stub, `#!/bin/bash
if [[ ! -e "$CALLS" && "$*" == init && "$LOCUS_HOME" == "$TMPDIR"/locus-e2e.* ]]; then
  touch "$LOCUS_HOME/init-stamp"
  exit $?
fi
printf 'unexpected locus call\\n' >> "$CALLS"
exit 74
`, { mode: 0o755 });
  writeFileSync(hook, `cargo() { :; }
mktemp() {
  if [[ -e "$CALLS" ]]; then
    printf 'unexpected allocation\\n' >> "$CALLS"
    return 74
  fi
  if [[ "$#" == 2 && "$1" == -d && "$2" == "$TMPDIR/locus-security-ws.XXXXXX" ]]; then
    [[ -d "$SECURITY_HOME" && -d "$LOCUS_HOME" ]] || return 74
    touch "$SECURITY_HOME/cleanup-sentinel" || return 74
    printf 'security workspace allocation failed\\n' > "$CALLS"
    return 73
  fi
  local created
  created="$(command mktemp "$@")" || return $?
  printf '%s\\n' "$created" >> "$SEEN"
  printf '%s\\n' "$created"
}
`);
  const result = spawnSync('/bin/bash', [e2e], {
    env: { PATH: '/usr/bin:/bin', HOME: dir, TMPDIR: scratch, BASH_ENV: hook,
      CALLS: calls, SEEN: seen, LOCUS_BIN: stub, MCP_BIN: stub },
    encoding: 'utf8', timeout: 5_000,
  });
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.notEqual(result.status, 0);
  assert.equal(readFileSync(calls, 'utf8'), 'security workspace allocation failed\n');
  assert.match(result.stderr, /FAIL security directories were not created distinctly/);
  const paths = readFileSync(seen, 'utf8').trimEnd().split('\n');
  const mainHome = paths[0];
  assert.equal(dirname(mainHome), scratch);
  assert.match(mainHome, /\/locus-e2e\.[^/]+$/);
  assert.equal(paths.length, 4, 'three initial homes and the security home must be allocated');
  assert.equal(dirname(paths[3]), join(mainHome, 'custom temp'));
  assert.match(paths[3], /\/locus-security-e2e\.[^/]+$/);
  for (const path of paths) assert.throws(() => lstatSync(path), { code: 'ENOENT' });
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'unrelated');
});

// Use the suite's setup, cleanup, and section 24 probes. The recording mktemp
// delegates to the real allocator and the locus binary is an offline fixture.
function piece(re, what) {
  const m = source.match(re)?.[0];
  assert.ok(m, `e2e.sh must contain ${what}`);
  return m;
}
function section24Head() {
  const start = source.indexOf('log "24.');
  const endMarker = 'ok "binding add rejects conflicting content and preserves the existing file"';
  const end = source.indexOf(endMarker, start);
  assert.ok(start >= 0 && end > start, 'e2e.sh must contain the section 24 binding probes');
  return source.slice(start, end + endMarker.length);
}

function section24() {
  const start = source.indexOf('log "24.');
  const end = source.indexOf('# ── 25.', start);
  assert.ok(start >= 0 && end > start, 'e2e.sh must contain section 24');
  return source.slice(start, end);
}

// Stub locus: `binding add` is idempotent for identical input and rejects a
// different account, unless STUB_MODE=mutate, where every add rewrites the
// file so the "identical retry changed existing file" probe must fail.
const STUB = `#!/usr/bin/env bash
set -eu
case "$*" in
  init) mkdir -p "$LOCUS_HOME/bindings" ;;
  'binding add conflict-probe '*)
    f="$LOCUS_HOME/bindings/conflict-probe.toml"
    acct=""; while [[ $# -gt 0 ]]; do [[ "$1" == --account ]] && acct="$2"; shift; done
    if [[ "\${STUB_MODE:-}" == mutate ]]; then date +%s%N > "$f"; exit 0; fi
    if [[ ! -e "$f" ]]; then echo "$acct" > "$f"
    elif [[ "$(cat "$f")" != "$acct" ]]; then echo "binding 'conflict-probe' already exists" >&2; exit 1
    fi ;;
  'binding add release-test '*) exit 1 ;;
  'binding list')
    printf '%s\\n' 'migrate-credential-refs legacy --write'
    exit 1 ;;
  'binding migrate-credential-refs legacy --write')
    printf '%s\\n' 'credential_ref = "phm:LEGACY_RELEASE_LOCATOR_CANARY"' > "$LOCUS_HOME/bindings/legacy.toml"
    mkdir -p "$LOCUS_HOME/audit"
    printf '%s\\n' '{"op":"binding.credential_refs_migrated"}' > "$LOCUS_HOME/audit/events.jsonl"
    printf '%s\\n' 'migrated 1 credential reference' ;;
  'run -b legacy --strict-creds -- /usr/bin/true')
    printf '%s\\n' 'Phantom credential integration unsupported; use env:VAR'
    exit 1 ;;
  '--json ci mint -b legacy' | '--json binding show legacy' | '--json graph list')
    printf '{}\\n' ;;
  'binding add env-probe '*) ;;
  'run -b env-probe -- env')
    printf 'GH_TOKEN=%s\\n' "$LOCUS_RELEASE_ENV_LOCATOR_CANARY" ;;
  'pin env-probe --force' | 'run -b env-probe --force -- true' | '--json doctor')
    [[ -L .locus.toml && ! -e .locus.toml ]] || exit 74
    if [[ "$*" == '--json doctor' ]]; then
      printf '%s\\n' "$PWD" > "$WORKSPACE_USED"
      if [[ "\${STUB_MODE:-}" == doctor-error ]]; then
        exit 73
      fi
      printf '%s\\n' '{"verdict":"UNSAFE","workspace":{"valid":false}}'
      exit 2
    fi
    printf '%s\\n' 'workspace policy is broken or unreadable'
    exit 1 ;;
  *) exit 75 ;;
esac
`;

function run(t, mode, probes = section24Head()) {
  const dir = mkdtempSync(join(tmpdir(), 'locus-e2e-security-cleanup-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const scratch = join(dir, 'scratch with  spaces');
  const stub = join(dir, 'locus-stub');
  const seen = join(dir, 'seen');
  const workspaceUsed = join(dir, 'workspace-used');
  const unrelatedWorkspace = join(scratch, 'locus-security-ws.unrelated');
  mkdirSync(unrelatedWorkspace, { recursive: true });
  writeFileSync(join(unrelatedWorkspace, 'keep'), 'unrelated');
  writeFileSync(stub, STUB);
  chmodSync(stub, 0o755);
  const script = `set -euo pipefail
mktemp() {
  local created
  created="$(command mktemp "$@")" || return $?
  [[ -d "$created" ]] || return 72
  touch "$created/cleanup-sentinel"
  printf '%s\\n' "$created" >> "$SEEN"
  printf '%s\\n' "$created"
}
${piece(/^create_security_home\(\) \{[\s\S]*?^\}/m, 'create_security_home')}
${piece(/^create_security_workspace\(\) \{[\s\S]*?^\}/m, 'create_security_workspace')}
log() { :; }
ok() { printf 'ok %s\\n' "$*"; }
die() { printf 'FAIL %s\\n' "$*" >&2; exit 1; }
LOCUS_BIN="$STUB"
${piece(/^create_locus_home\(\) \{[\s\S]*?^ok "isolated home ready"$/m, 'isolated home setup')}
${probes}
`;
  const result = spawnSync('bash', ['-c', script], {
    env: { PATH: process.env.PATH, HOME: dir, TMPDIR: scratch, STUB: stub, SEEN: seen,
      STUB_MODE: mode, WORKSPACE_USED: workspaceUsed },
    encoding: 'utf8',
    timeout: 30_000,
  });
  return { scratch, seen, workspaceUsed, result };
}

function assertSecurityDirectoriesRemoved({ scratch, seen, result }, workspaceCount = 1) {
  assert.ifError(result.error);
  assert.equal(result.signal, null, 'the shell must exit normally');
  const paths = readFileSync(seen, 'utf8').trimEnd().split('\n');
  assert.equal(paths.length, 2 + workspaceCount, 'all temporary allocations must be recorded');
  assert.equal(new Set(paths).size, paths.length, 'temporary directories must be distinct');
  const [mainHome, home, ...workspaces] = paths;
  assert.match(mainHome, /\/locus-e2e\.[^/]+$/);
  assert.match(home, /\/locus-security-e2e\.[^/]+$/);
  for (const workspace of workspaces) assert.match(workspace, /\/locus-security-ws\.[^/]+$/);
  for (const path of paths) {
    assert.equal(dirname(path), scratch, 'each directory must be directly beneath TMPDIR');
    assert.throws(() => lstatSync(path), { code: 'ENOENT' },
      'each populated security directory must be removed on exit');
  }
  assert.deepEqual(readdirSync(scratch), ['locus-security-ws.unrelated']);
  assert.equal(readFileSync(join(scratch, 'locus-security-ws.unrelated', 'keep'), 'utf8'), 'unrelated');
  return workspaces;
}

test('security home and workspace are removed when section 24 passes', (t) => {
  const observed = run(t, 'ok');
  const { result } = observed;
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /ok binding add rejects conflicting content/);
  assertSecurityDirectoriesRemoved(observed);
});

test('security home and workspace are removed when a security probe fails', (t) => {
  const observed = run(t, 'mutate');
  const { result } = observed;
  assert.equal(result.status, 1, 'the failed probe must fail the suite');
  assert.match(result.stderr, /FAIL identical binding retry changed existing file/);
  assertSecurityDirectoriesRemoved(observed);
});

test('completing section 24 leaves none of its three security workspaces after exit', (t) => {
  const observed = run(t, 'ok', section24());
  assert.equal(observed.result.status, 0, observed.result.stderr);
  assert.match(observed.result.stdout, /ok two security workspaces are distinct/);
  const [liveWorkspace] = assertSecurityDirectoriesRemoved(observed, 3);
  assert.equal(readFileSync(observed.workspaceUsed, 'utf8').trimEnd(), liveWorkspace,
    'doctor must run in the first workspace with the broken policy link');
});

test('a failed doctor security probe removes the populated workspace it used', (t) => {
  const observed = run(t, 'doctor-error', section24());
  assert.equal(observed.result.status, 1, 'the unexpected doctor status must fail the suite');
  assert.match(observed.result.stderr, /FAIL doctor did not report UNSAFE for broken workspace link/);
  assert.doesNotMatch(observed.result.stdout, /ok broken workspace link blocks force\/run/);
  const [workspace] = assertSecurityDirectoriesRemoved(observed);
  assert.equal(readFileSync(observed.workspaceUsed, 'utf8').trimEnd(), workspace,
    'the failing doctor must have used the workspace removed by exit cleanup');
});

test('a later suite failure removes the workspace used by the completed security probe', (t) => {
  const observed = run(t, 'ok', `${section24()}
exit 73
`);
  assert.equal(observed.result.status, 73, 'cleanup must preserve the later failure status');
  assert.match(observed.result.stdout, /ok broken workspace link blocks force\/run and makes doctor UNSAFE/);
  assert.match(observed.result.stdout, /ok two security workspaces are distinct/);
  const [liveWorkspace] = assertSecurityDirectoriesRemoved(observed, 3);
  assert.equal(readFileSync(observed.workspaceUsed, 'utf8').trimEnd(), liveWorkspace,
    'the workspace the doctor probe used must be among those removed');
});

function assertSecurityHomeAllocationFailure(t, { resetGraphHome = false } = {}) {
  const dir = mkdtempSync(join(tmpdir(), 'locus-e2e-security-failure-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const scratch = join(dir, 'scratch with spaces');
  const seen = join(dir, 'seen');
  const attempts = join(dir, 'attempts');
  const failure = join(dir, 'failure');
  const probe = join(dir, 'probe');
  const stub = join(dir, 'locus-stub');
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'unrelated');
  writeFileSync(stub, '#!/usr/bin/env bash\ntouch "$PROBE"\n');
  chmodSync(stub, 0o755);
  // Use the real setup, trap installation and creators. Fail only the
  // security-home allocation, after checking that earlier fixtures are live.
  const script = `set -euo pipefail
mktemp() {
  printf '%s\\n' "\${2:-}" >> "$ATTEMPTS"
  if [[ "$#" == 2 && "$1" == -d && "$2" == "$TMPDIR/locus-security-e2e.XXXXXX" ]]; then
    while IFS= read -r path; do
      [[ -f "$path/cleanup-sentinel" ]] || return 74
    done < "$SEEN"
    touch "$FAILURE" || return 74
    return 73
  fi
  local created
  created="$(command mktemp "$@")" || return $?
  touch "$created/cleanup-sentinel" || return $?
  printf '%s\\n' "$created" >> "$SEEN" || return $?
  printf '%s\\n' "$created"
}
${piece(/^create_workspace\(\) \{[\s\S]*?^\}/m, 'create_workspace')}
${piece(/^create_graph_home\(\) \{[\s\S]*?^\}/m, 'create_graph_home')}
${piece(/^create_security_home\(\) \{[\s\S]*?^\}/m, 'create_security_home')}
${piece(/^create_security_workspace\(\) \{[\s\S]*?^\}/m, 'create_security_workspace')}
log() { :; }
ok() { :; }
fail=0
${piece(/^die\(\)[^\n]+/m, 'die')}
LOCUS_BIN="$STUB"
${piece(/^create_locus_home\(\) \{[\s\S]*?^ok "isolated home ready"$/m, 'isolated home setup')}
create_workspace
create_graph_home
${resetGraphHome ? 'create_graph_home\nGRAPH_HOME=""' : ''}
${section24Head()}
`;
  const result = spawnSync('bash', ['-c', script], {
    env: { PATH: '/usr/bin:/bin', HOME: dir, TMPDIR: scratch, STUB: stub,
      ATTEMPTS: attempts, PROBE: probe, SEEN: seen, FAILURE: failure },
    encoding: 'utf8', timeout: 30_000,
  });
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 1, 'the allocation failure must fail the suite');
  assert.match(result.stderr, /FAIL failed to create security home/);
  assert.ok(existsSync(failure), 'the targeted stub must fail while all previous fixtures still exist');
  const prefixes = ['locus-e2e.', 'locus-ws.', 'locus-graph-imp.'];
  if (resetGraphHome) prefixes.push('locus-graph-imp.');
  assert.deepEqual(readFileSync(attempts, 'utf8').trim().split('\n'),
    [...prefixes, 'locus-security-e2e.'].map((prefix) => join(scratch, `${prefix}XXXXXX`)),
    'only security-home creation must fail; security-workspace allocation must not run');
  const paths = readFileSync(seen, 'utf8').trim().split('\n');
  assert.equal(paths.length, prefixes.length, 'all earlier allocations must succeed');
  assert.equal(new Set(paths).size, paths.length, 'earlier allocations must be distinct');
  for (const [index, path] of paths.entries()) {
    assert.equal(dirname(path), scratch);
    assert.ok(path.startsWith(join(scratch, prefixes[index])));
    assert.throws(() => lstatSync(path), { code: 'ENOENT' },
      'each previously populated temporary directory must be removed');
  }
  assert.ok(!existsSync(probe), 'the security checks must not run');
  assert.deepEqual(readdirSync(scratch), ['keep'], 'cleanup must preserve unrelated files');
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'unrelated');
}

test('security home creation failure removes all previously allocated temporary paths', (t) => {
  assertSecurityHomeAllocationFailure(t);
});

test('security home creation failure removes graph homes after GRAPH_HOME is reset', (t) => {
  assertSecurityHomeAllocationFailure(t, { resetGraphHome: true });
});

test('security workspace creation failure removes the security home and all earlier resources', (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'locus-e2e-security-ws-failure-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const scratch = join(dir, 'scratch with spaces');
  const inheritedWorkspace = join(dir, 'inherited workspace');
  const seen = join(dir, 'seen');
  const attempts = join(dir, 'attempts');
  const probe = join(dir, 'probe');
  const stub = join(dir, 'locus-stub');
  mkdirSync(scratch);
  mkdirSync(inheritedWorkspace);
  writeFileSync(join(inheritedWorkspace, 'keep'), 'inherited');
  writeFileSync(join(scratch, 'keep'), 'unrelated');
  writeFileSync(stub, '#!/usr/bin/env bash\ntouch "$PROBE"\n');
  chmodSync(stub, 0o755);
  // Run the actual setup and populate earlier resources before section 24.
  // Two graph homes exercise the registry as well as the current graph path.
  const script = `set -euo pipefail
mktemp() {
  [[ "$#" == 2 && "$1" == -d ]] || return 74
  printf '%s\\n' "$2" >> "$ATTEMPTS"
  if [[ "$2" == "$TMPDIR/locus-security-ws.XXXXXX" ]]; then
    [[ -d "$SECURITY_HOME" && -d "$LOCUS_HOME" && -z "$SECURITY_WS" ]] || return 74
    while IFS= read -r path; do
      [[ -f "$path/cleanup-sentinel" ]] || return 74
    done < "$SEEN"
    return 73
  fi
  local created
  created="$(command mktemp "$@")" || return $?
  touch "$created/cleanup-sentinel" || return 74
  printf '%s\\n' "$created" >> "$SEEN"
  printf '%s\\n' "$created"
}
${piece(/^create_workspace\(\) \{[\s\S]*?^\}/m, 'create_workspace')}
${piece(/^create_graph_home\(\) \{[\s\S]*?^\}/m, 'create_graph_home')}
${piece(/^create_security_home\(\) \{[\s\S]*?^\}/m, 'create_security_home')}
${piece(/^create_security_workspace\(\) \{[\s\S]*?^\}/m, 'create_security_workspace')}
log() { :; }
ok() { :; }
die() { exit 1; }
LOCUS_BIN="$STUB"
${piece(/^create_locus_home\(\) \{[\s\S]*?^ok "isolated home ready"$/m, 'isolated home setup')}
create_workspace
create_graph_home
create_graph_home
${section24Head()}
`;
  const result = spawnSync('bash', ['-c', script], {
    env: { PATH: process.env.PATH, HOME: dir, TMPDIR: scratch, SECURITY_WS: inheritedWorkspace, STUB: stub,
      ATTEMPTS: attempts, SEEN: seen, PROBE: probe },
    encoding: 'utf8', timeout: 30_000,
  });
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 73, 'workspace allocation failure must fail the suite');
  const prefixes = ['locus-e2e.', 'locus-ws.', 'locus-graph-imp.', 'locus-graph-imp.', 'locus-security-e2e.'];
  assert.deepEqual(readFileSync(attempts, 'utf8').trim().split('\n'),
    [...prefixes, 'locus-security-ws.'].map((prefix) => join(scratch, `${prefix}XXXXXX`)),
    'only the security workspace allocation must fail');
  const paths = readFileSync(seen, 'utf8').trimEnd().split('\n');
  assert.equal(paths.length, prefixes.length, 'all earlier allocations must succeed');
  assert.equal(new Set(paths).size, paths.length, 'all resources must be distinct');
  for (const [index, path] of paths.entries()) {
    assert.equal(dirname(path), scratch);
    assert.ok(path.startsWith(join(scratch, prefixes[index])));
    assert.throws(() => lstatSync(path), { code: 'ENOENT' },
      'each previously populated temporary directory must be removed');
  }
  assert.deepEqual(readdirSync(scratch), ['keep'], 'cleanup must preserve unrelated files');
  assert.equal(readFileSync(join(inheritedWorkspace, 'keep'), 'utf8'), 'inherited');
  assert.ok(!existsSync(probe), 'security checks must not run after allocation failure');
});

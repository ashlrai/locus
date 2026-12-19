// Run offline: node --test scripts/e2e-home-failure.test.mjs
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, lstatSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const script = fileURLToPath(new URL('./e2e.sh', import.meta.url));

function checkInitialHomeCleanup(t, useTmpdir) {
  const fixture = mkdtempSync(join(tmpdir(), 'locus-e2e-early-exit-'));
  const home = join(fixture, 'home');
  const scratch = join(fixture, 'tmp with spaces');
  const bin = join(fixture, 'bin');
  const observed = join(fixture, 'observed');
  const expectedParent = useTmpdir ? scratch : '/tmp';
  t.after(() => {
    // A broken EXIT trap may leave the real /tmp allocation behind. Remove
    // only the recorded, test-owned home after the cleanup assertion runs.
    if (existsSync(observed)) {
      const allocated = readFileSync(observed, 'utf8');
      if (/^\/tmp\/locus-e2e\.[A-Za-z0-9]{6}$/.test(allocated)) {
        rmSync(allocated, { recursive: true, force: true });
      }
    }
    rmSync(fixture, { recursive: true, force: true });
  });
  for (const dir of [home, scratch, bin]) mkdirSync(dir);
  writeFileSync(join(scratch, 'keep'), 'untouched');
  writeFileSync(join(bin, 'cargo'), '#!/bin/bash\nexit 0\n', { mode: 0o755 });
  for (const name of ['locus', 'locus-mcp']) {
    writeFileSync(join(bin, name), '#!/bin/bash\nexit 99\n', { mode: 0o755 });
  }
  // Fail at the first operation after the real script has installed its trap.
  // Record only after checking that the initial home exists at the expected
  // location. Use real mktemp and real cleanup in both cases.
  writeFileSync(join(bin, 'mkdir'), `#!/bin/bash
if [[ "$EXPECTED_PARENT" == /tmp ]]; then
  [[ "\${TMPDIR+x}" != x ]] || exit 97
fi
[[ -d "$LOCUS_HOME" && ! -L "$LOCUS_HOME" && "\${LOCUS_HOME%/*}" == "$EXPECTED_PARENT" && "\${LOCUS_HOME##*/}" == locus-e2e.* ]] || exit 98
printf '%s' "$LOCUS_HOME" > "$OBSERVED"
touch "$LOCUS_HOME/cleanup-sentinel" || exit 96
exit 73
`, { mode: 0o755 });
  const result = spawnSync('/bin/bash', [script], {
    env: { HOME: home, ...(useTmpdir ? { TMPDIR: scratch } : {}),
      TMP: scratch, TEMP: scratch, EXPECTED_PARENT: expectedParent,
      PATH: `${bin}:/usr/bin:/bin`, OBSERVED: observed,
      LOCUS_BIN: join(bin, 'locus'), MCP_BIN: join(bin, 'locus-mcp') },
    encoding: 'utf8', timeout: 5_000,
  });
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 73, 'the injected early failure must propagate');
  assert.ok(existsSync(observed), 'the initial home existed before the failure');
  const allocated = readFileSync(observed, 'utf8');
  assert.equal(dirname(allocated), expectedParent);
  assert.throws(() => lstatSync(allocated), { code: 'ENOENT' },
    'the exit trap must remove the populated initial home');
  assert.deepEqual(readdirSync(scratch), ['keep'], 'cleanup must preserve unrelated entries');
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'untouched');
}

test('early failure removes the initial home under a spaced TMPDIR', (t) => {
  checkInitialHomeCleanup(t, true);
});

test('unset TMPDIR creates the initial home under /tmp and removes it on early exit', (t) => {
  checkInitialHomeCleanup(t, false);
});

function checkHomeAllocationFailure(t, preserveUnrelated) {
  const fixture = mkdtempSync(join(tmpdir(), 'locus-e2e-home-failure-'));
  t.after(() => rmSync(fixture, { recursive: true, force: true }));
  const home = join(fixture, 'home');
  const scratch = join(fixture, 'tmp with spaces');
  const inheritedHome = join(scratch, 'locus-e2e.abc123');
  const bin = join(fixture, 'bin');
  const calls = join(fixture, 'calls');
  mkdirSync(home);
  mkdirSync(scratch);
  mkdirSync(bin);
  if (preserveUnrelated) {
    // A failed allocation owns no temporary paths, including an inherited home
    // whose name matches the suite's usual allocation prefix.
    mkdirSync(inheritedHome);
    writeFileSync(join(inheritedHome, 'keep'), 'existing home contents');
    writeFileSync(join(scratch, 'keep'), 'unrelated temporary file');
  }

  // Satisfy the build preflight without Cargo or compiled binaries.
  writeFileSync(join(bin, 'cargo'), '#!/bin/bash\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'mktemp'), `#!/bin/bash
if [[ $# == 2 && "$1" == -d && "$2" == "$TMPDIR/locus-e2e.XXXXXX" ]]; then
  printf 'home allocation failed\\n' >> "$CALLS"
  exit 73
fi
printf 'unexpected allocation\\n' >> "$CALLS"
exit 1
`, { mode: 0o755 });
  // Catch suite commands and prevent writes if startup continues with an empty home.
  for (const name of ['mkdir', 'locus', 'locus-mcp']) {
    writeFileSync(join(bin, name), `#!/bin/bash
printf '%s\\n' "${name}" >> "$CALLS"
exit 1
`, { mode: 0o755 });
  }

  const result = spawnSync('/bin/bash', [script], {
    env: {
      HOME: home, TMPDIR: scratch, PATH: `${bin}:/usr/bin:/bin`, CALLS: calls,
      ...(preserveUnrelated ? { LOCUS_HOME: inheritedHome } : {}),
      LOCUS_BIN: join(bin, 'locus'), MCP_BIN: join(bin, 'locus-mcp'),
    },
    encoding: 'utf8',
    timeout: 5_000,
  });

  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 73, 'e2e.sh must propagate the allocation failure');
  assert.match(result.stderr, /FAIL could not create LOCUS_HOME/);
  assert.doesNotMatch(result.stdout, /^==> 2\. |^e2e PASS/m);
  assert.equal(readFileSync(calls, 'utf8'), 'home allocation failed\n');
  if (preserveUnrelated) {
    assert.deepEqual(readdirSync(scratch).sort(), ['keep', basename(inheritedHome)],
      'failed startup must preserve unrelated temporary entries');
    assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'unrelated temporary file');
    assert.deepEqual(readdirSync(inheritedHome), ['keep']);
    assert.equal(readFileSync(join(inheritedHome, 'keep'), 'utf8'), 'existing home contents');
  } else {
    assert.deepEqual(readdirSync(scratch), [], 'failed startup must leave TMPDIR empty');
  }
}

test('e2e.sh stops before running the suite when LOCUS_HOME creation fails', (t) => {
  checkHomeAllocationFailure(t, false);
});

test('e2e.sh preserves unrelated files when LOCUS_HOME creation fails', (t) => {
  checkHomeAllocationFailure(t, true);
});

test('graph import stops and cleans up when its temporary home cannot be created', (t) => {
  const fixture = mkdtempSync(join(tmpdir(), 'locus-e2e-graph-failure-'));
  t.after(() => rmSync(fixture, { recursive: true, force: true }));
  const source = readFileSync(script, 'utf8');
  // Run the real fallback and error handler without the build or unrelated stages.
  const die = source.match(/^die\(\)[^\n]+/m)?.[0];
  const create = source.match(/^create_graph_home\(\) \{[\s\S]*?^\}/m)?.[0];
  const cleanup = source.match(/^e2e_cleanup\(\) \{[\s\S]*?^\}/m)?.[0];
  const installTraps = source.match(/^e2e_install_traps\(\) \{[\s\S]*?^\}/m)?.[0];
  const graph = source.slice(source.indexOf('# ── 16. graph'), source.indexOf('# ── 17. ci'));
  assert.ok(die && create && cleanup && installTraps && graph.includes('create_graph_home'),
    'missing graph import or cleanup code');

  for (const failure of ['error', 'empty']) {
    const scratch = join(fixture, `tmp with spaces (${failure})`);
    const home = join(scratch, 'main-home');
    const workspace = join(scratch, 'main-workspace');
    const calls = join(fixture, `${failure}-calls`);
    mkdirSync(home, { recursive: true });
    mkdirSync(workspace);
    writeFileSync(join(home, 'keep-until-exit'), 'home fixture');
    writeFileSync(join(workspace, 'keep-until-exit'), 'workspace fixture');
    writeFileSync(join(scratch, 'keep'), 'unrelated');
    const result = spawnSync('/bin/bash', ['-c', `set -euo pipefail
GRAPH_HOME="" GRAPH_HOMES="" SECURITY_HOME="" SECURITY_WS="" HTTP_MCP_PID="" MT_MCP_PID=""
fail=0
${die}
${cleanup}
${installTraps}
e2e_install_traps
log() { :; }
ok() { :; }
skip() { exit 90; }
has_cmd() { return 0; }
mktemp() {
  [[ "$#" == 2 && "$1" == -d && "$2" == "$TMPDIR/locus-graph-imp.XXXXXX" ]] || return 91
  printf 'allocate graph home\\n' >> "$TEST_CALLS"
  [[ "$TEST_FAILURE" == empty ]] || return 73
}
locus() {
  local home=unexpected
  case "$LOCUS_HOME" in
    "$TEST_MAIN_HOME") home=main ;;
    '') home=empty ;;
  esac
  case "$1:\${2:-}" in
    graph:export) printf 'LOCUSGRAPH00' > "$4" ;;
    graph:import)
      printf 'import %s %s\\n' "$home" "\${4:-normal}" >> "$TEST_CALLS"
      return 1 ;;
    init) printf 'init %s\\n' "$home" >> "$TEST_CALLS" ;;
    *) return 92 ;;
  esac
}
${create}
${graph}
`], {
      cwd: scratch,
      env: {
        HOME: fixture, PATH: '/usr/bin:/bin', TMPDIR: scratch, LOCUS_HOME: home, WS_DIR: workspace,
        TEST_MAIN_HOME: home, TEST_CALLS: calls, TEST_FAILURE: failure,
      },
      encoding: 'utf8', timeout: 5_000,
    });
    assert.ifError(result.error);
    assert.equal(result.signal, null);
    assert.equal(result.status, 1, failure);
    assert.match(result.stderr, /FAIL could not create GRAPH_HOME for graph import/);
    assert.deepEqual(readFileSync(calls, 'utf8').trim().split('\n'),
      ['import main normal', 'import main --force', 'allocate graph home'],
      'only the two imports into the existing home may run before allocation fails');
    for (const path of [home, workspace]) {
      assert.throws(() => lstatSync(path), { code: 'ENOENT' }, 'earlier directory survived the failed allocation');
    }
    assert.deepEqual(readdirSync(scratch), ['keep']);
    assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'unrelated');
  }
});

for (const failAt of [1, 2]) {
  test(`e2e.sh cleans up earlier allocations when graph rehearsal ${failAt} cannot allocate`, (t) => {
    const fixture = mkdtempSync(join(tmpdir(), 'locus-e2e-graph-allocation-'));
    t.after(() => rmSync(fixture, { recursive: true, force: true }));
    const home = join(fixture, 'home');
    const scratch = join(fixture, 'tmp with spaces');
    const bin = join(fixture, 'bin');
    const created = join(fixture, 'created');
    const attempts = join(fixture, 'graph-attempts');
    const sibling = join(scratch, 'locus-graph-imp.unrelated');
    for (const dir of [home, bin, sibling]) mkdirSync(dir, { recursive: true });
    writeFileSync(join(sibling, 'keep'), 'untouched');
    writeFileSync(join(bin, 'cargo'), '#!/bin/bash\nexit 0\n', { mode: 0o755 });
    writeFileSync(join(bin, 'locus-mcp'), '#!/bin/bash\nexit 99\n', { mode: 0o755 });
    writeFileSync(join(bin, 'locus'), `#!/bin/bash
case "$*" in
  init) [[ -d "$LOCUS_HOME" ]] && printf 'populated' > "$LOCUS_HOME/init-stamp" ;;
  'workspace --default acme --allow acme') printf 'stub workspace' > .locus.toml ;;
  *) exit 99 ;;
esac
`, { mode: 0o755 });
    // Fail only the requested graph allocation. Record every earlier successful
    // allocation outside the suite's home so cleanup cannot erase the evidence.
    writeFileSync(join(bin, 'mktemp'), `#!/bin/bash
set -eu
[[ "$#" == 2 && "$1" == -d && "$2" == "$SCRATCH"/* ]] || exit 98
if [[ "$2" == */locus-graph-imp.XXXXXX ]]; then
  printf '%s\\n' "$2" >> "$ATTEMPTS"
  if [[ "$(wc -l < "$ATTEMPTS" | tr -d ' ')" == "$FAIL_AT" ]]; then
    printf 'injected graph allocation failure\\n' >&2
    exit 73
  fi
fi
allocated="$(/usr/bin/mktemp "$@")"
printf 'populated' > "$allocated/allocation-stamp"
printf '%s\\n' "$allocated" >> "$CREATED"
printf '%s\\n' "$allocated"
`, { mode: 0o755 });

    const result = spawnSync('/bin/bash', [script], {
      env: {
        HOME: home, TMPDIR: scratch, PATH: `${bin}:/usr/bin:/bin`,
        SCRATCH: scratch, CREATED: created, ATTEMPTS: attempts, FAIL_AT: String(failAt),
        LOCUS_BIN: join(bin, 'locus'), MCP_BIN: join(bin, 'locus-mcp'),
      },
      encoding: 'utf8', timeout: 30_000,
    });

    assert.ifError(result.error);
    assert.equal(result.signal, null);
    assert.equal(result.status, 1, 'the injected allocation failure must stop e2e.sh');
    assert.match(result.stderr, /injected graph allocation failure/);
    assert.match(result.stderr, /FAIL could not create GRAPH_HOME for graph import/);
    assert.doesNotMatch(result.stdout, /==> 2a\. doctor immediately after fresh quickstart/);
    const paths = readFileSync(created, 'utf8').trimEnd().split('\n');
    const mainHome = paths[0];
    assert.equal(dirname(mainHome), scratch);
    assert.match(mainHome, /\/locus-e2e\.[^/]+$/);
    const graphTemplate = join(mainHome, 'graph  home temp root', 'locus-graph-imp.XXXXXX');
    assert.deepEqual(readFileSync(attempts, 'utf8').trimEnd().split('\n'),
      Array(failAt).fill(graphTemplate), 'the failure must occur in the intended graph rehearsal');
    for (const prefix of ['locus-ws', 'locus-security-e2e', 'locus-security-ws']) {
      assert.ok(paths.some(path => basename(path).startsWith(`${prefix}.`)),
        `an earlier ${prefix} directory must have been allocated`);
    }
    assert.equal(paths.filter(path => basename(path).startsWith('locus-graph-imp.')).length,
      failAt - 1, 'only graph allocations preceding the failure may succeed');
    for (const path of paths) {
      assert.throws(() => lstatSync(path), { code: 'ENOENT' }, `temporary directory survived: ${path}`);
    }
    assert.deepEqual(readdirSync(scratch), ['locus-graph-imp.unrelated']);
    assert.equal(readFileSync(join(sibling, 'keep'), 'utf8'), 'untouched');
  });
}

test('e2e.sh removes populated graph homes after both rehearsal exits', (t) => {
  const fixture = mkdtempSync(join(tmpdir(), 'locus-e2e-graph-exit-'));
  t.after(() => rmSync(fixture, { recursive: true, force: true }));
  const home = join(fixture, 'home');
  const scratch = join(fixture, 'tmp with spaces');
  const bin = join(fixture, 'bin');
  const locus = join(bin, 'locus');
  const recorded = join(bin, 'graph-homes');
  for (const dir of [home, scratch, bin]) mkdirSync(dir);
  writeFileSync(join(scratch, 'keep'), 'unrelated');
  writeFileSync(join(bin, 'cargo'), '#!/bin/bash\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'locus-mcp'), '#!/bin/bash\nexit 99\n', { mode: 0o755 });
  // Support the startup rehearsals, recording each real graph allocation only
  // after init has populated it. The next stage (quickstart) runs in a clean
  // environment, so find the record beside the stub using its executable path.
  writeFileSync(locus, `#!/bin/bash
set -eu
record="\${0%/*}/graph-homes"
case "$*" in
  init)
    [[ -d "$LOCUS_HOME" ]] || exit 98
    printf 'populated' > "$LOCUS_HOME/init-stamp"
    if [[ "\${LOCUS_HOME##*/}" == locus-graph-imp.* ]]; then
      printf '%s\\n' "$LOCUS_HOME" >> "$record"
    fi ;;
  'workspace --default acme --allow acme')
    printf 'stub workspace' > .locus.toml ;;
  quickstart)
    # Check before the outer EXIT trap can hide a missing graph cleanup by
    # recursively deleting the main home. Then stop the suite intentionally.
    while IFS= read -r graph_home; do
      [[ ! -e "$graph_home" && ! -L "$graph_home" ]] || exit 96
      [[ -f "\${graph_home%/*}/keep" ]] || exit 97
    done < "$record"
    printf 'checked' > "$record.checked"
    exit 73 ;;
  *) exit 99 ;;
esac
`, { mode: 0o755 });
  const result = spawnSync('/bin/bash', [script], {
    env: {
      HOME: home, TMPDIR: scratch, PATH: `${bin}:/usr/bin:/bin`,
      LOCUS_BIN: locus, MCP_BIN: join(bin, 'locus-mcp'),
    },
    encoding: 'utf8', timeout: 15_000,
  });

  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 1, result.stderr);
  assert.match(result.stdout, /ok  GRAPH_HOME creation succeeds beneath a TMPDIR containing spaces/);
  assert.match(result.stderr, /FAIL fresh quickstart failed/);
  assert.equal(readFileSync(`${recorded}.checked`, 'utf8'), 'checked',
    'both graph homes must be removed before the outer exit trap runs');
  const homes = readFileSync(recorded, 'utf8').trimEnd().split('\n');
  assert.equal(homes.length, 2, 'both the zero and nonzero exit rehearsals must allocate a home');
  assert.notEqual(homes[0], homes[1], 'the rehearsals must use distinct directories');
  for (const graphHome of homes) {
    assert.match(graphHome, /\/locus-graph-imp\.[^/]+$/);
    assert.equal(dirname(dirname(dirname(graphHome))), scratch,
      'the graph home must be nested beneath the suite temporary root');
    assert.throws(() => lstatSync(graphHome), { code: 'ENOENT' });
  }
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'unrelated');
});

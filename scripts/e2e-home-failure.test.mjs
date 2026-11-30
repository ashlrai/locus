// Run offline: node --test scripts/e2e-home-failure.test.mjs
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const script = fileURLToPath(new URL('./e2e.sh', import.meta.url));

test('early failure removes the initial home under a spaced TMPDIR', (t) => {
  const fixture = mkdtempSync(join(tmpdir(), 'locus-e2e-early-exit-'));
  t.after(() => rmSync(fixture, { recursive: true, force: true }));
  const home = join(fixture, 'home');
  const scratch = join(fixture, 'tmp with spaces');
  const bin = join(fixture, 'bin');
  const observed = join(fixture, 'observed');
  for (const dir of [home, scratch, bin]) mkdirSync(dir);
  writeFileSync(join(scratch, 'keep'), 'untouched');
  writeFileSync(join(bin, 'cargo'), '#!/bin/bash\nexit 0\n', { mode: 0o755 });
  for (const name of ['locus', 'locus-mcp']) {
    writeFileSync(join(bin, name), '#!/bin/bash\nexit 99\n', { mode: 0o755 });
  }
  // Fail at the first operation after the real script has installed its trap.
  // Record only after checking that the initial home exists and is in TMPDIR.
  writeFileSync(join(bin, 'mkdir'), `#!/bin/bash
[[ -d "$LOCUS_HOME" && "\${LOCUS_HOME%/*}" == "$TMPDIR" && "\${LOCUS_HOME##*/}" == locus-e2e.* ]] || exit 98
printf '%s' "$LOCUS_HOME" > "$OBSERVED"
exit 73
`, { mode: 0o755 });
  const result = spawnSync('/bin/bash', [script], {
    env: { HOME: home, TMPDIR: scratch, PATH: `${bin}:/usr/bin:/bin`, OBSERVED: observed,
      LOCUS_BIN: join(bin, 'locus'), MCP_BIN: join(bin, 'locus-mcp') },
    encoding: 'utf8', timeout: 5_000,
  });
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 73, 'the injected early failure must propagate');
  assert.ok(existsSync(observed), 'the initial home existed before the failure');
  const allocated = readFileSync(observed, 'utf8');
  assert.equal(existsSync(allocated), false, 'the exit trap must remove the initial home');
  assert.deepEqual(readdirSync(scratch), ['keep'], 'cleanup must preserve unrelated entries');
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'untouched');
});

test('e2e.sh stops before running the suite when LOCUS_HOME creation fails', (t) => {
  const fixture = mkdtempSync(join(tmpdir(), 'locus-e2e-home-failure-'));
  t.after(() => rmSync(fixture, { recursive: true, force: true }));
  const home = join(fixture, 'home');
  const scratch = join(fixture, 'tmp with spaces');
  const bin = join(fixture, 'bin');
  const calls = join(fixture, 'calls');
  mkdirSync(home);
  mkdirSync(scratch);
  mkdirSync(bin);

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
  assert.deepEqual(readdirSync(scratch), [], 'failed startup must leave TMPDIR empty');
});

test('graph import stops clearly when its temporary home cannot be created', (t) => {
  const fixture = mkdtempSync(join(tmpdir(), 'locus-e2e-graph-failure-'));
  t.after(() => rmSync(fixture, { recursive: true, force: true }));
  const source = readFileSync(script, 'utf8');
  // Run the real fallback and error handler without the build or unrelated stages.
  const die = source.match(/^die\(\)[^\n]+/m)?.[0];
  const create = source.match(/^create_graph_home\(\) \{[\s\S]*?^\}/m)?.[0];
  const graph = source.slice(source.indexOf('# ── 16. graph'), source.indexOf('# ── 17. ci'));
  assert.ok(die && create && graph.includes('create_graph_home'), 'missing graph import code');

  for (const failure of ['error', 'empty']) {
    const scratch = join(fixture, `tmp with spaces (${failure})`);
    const home = join(scratch, 'main-home');
    const calls = join(fixture, `${failure}-calls`);
    mkdirSync(home, { recursive: true });
    const result = spawnSync('/bin/bash', ['-c', `set -euo pipefail
GRAPH_HOME=""
fail=0
${die}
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
        HOME: fixture, PATH: '/usr/bin:/bin', TMPDIR: scratch, LOCUS_HOME: home,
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
  }
});

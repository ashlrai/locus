// Run offline: node --test scripts/e2e-prerequisite-failure.test.mjs
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const script = join(dirname(fileURLToPath(import.meta.url)), 'e2e.sh');
const source = readFileSync(script, 'utf8');

function piece(re, what) {
  const match = source.match(re)?.[0];
  assert.ok(match, `missing ${what}`);
  return match;
}

function section20() {
  const start = source.indexOf('log "20. dashboard health curl (if serve available)"');
  const end = source.indexOf('# ── 21. forensics export', start);
  assert.ok(start >= 0 && end > start, 'missing dashboard health section');
  return source.slice(start, end);
}

test('a failing dashboard curl prerequisite reports the error and removes already-created temporary directories', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-e2e-prerequisite-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'scratch with spaces');
  const observed = join(root, 'observed');
  const calls = join(root, 'calls');
  const unexpected = join(root, 'unexpected');
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'sentinel');

  const harness = `set -euo pipefail
pass=0
fail=0
skip=0
log() { :; }
ok() { :; }
skip() { :; }
${piece(/^die\(\)\s*\{[^\n]+\}/m, 'die')}
${piece(/^create_locus_home\(\) \{[\s\S]*?^\}/m, 'create_locus_home')}
${piece(/^need\(\)\s*\{[^\n]+\}/m, 'need')}
${piece(/^e2e_cleanup\(\) \{[\s\S]*?^\}/m, 'e2e_cleanup')}
${piece(/^e2e_install_traps\(\) \{[\s\S]*?^\}/m, 'e2e_install_traps')}
${piece(/^create_workspace\(\) \{[\s\S]*?^\}/m, 'create_workspace')}
has_cmd() {
  [[ "$1" == dashboard ]]
}
command() {
  if [[ "$1" == -v && "$2" == curl ]]; then
    printf 'curl prerequisite check\n' >> "$CALLS"
    return 42
  fi
  builtin command "$@"
}
curl() {
  printf 'curl invoked unexpectedly\n' >> "$UNEXPECTED"
  return 97
}
python3() {
  printf 'python3 invoked unexpectedly\n' >> "$UNEXPECTED"
  return 98
}
LOCUS_HOME=""
WS_DIR=""
GRAPH_HOME=""
SECURITY_HOME=""
SECURITY_WS=""
HTTP_MCP_PID=""
MT_MCP_PID=""
GRAPH_HOMES=""
create_locus_home
create_workspace
[[ -d "$LOCUS_HOME" && -d "$WS_DIR" && "$LOCUS_HOME" != "$WS_DIR" ]] || exit 95
touch "$LOCUS_HOME/cleanup-sentinel" "$WS_DIR/cleanup-sentinel"
printf '%s\n%s\n' "$LOCUS_HOME" "$WS_DIR" > "$OBSERVED"
e2e_install_traps
${section20()}
`;

  const result = spawnSync('/bin/bash', ['-c', harness], {
    env: {
      HOME: root,
      PATH: '/usr/bin:/bin',
      TMPDIR: scratch,
      OBSERVED: observed,
      CALLS: calls,
      UNEXPECTED: unexpected,
    },
    encoding: 'utf8',
    timeout: 5_000,
  });

  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 1, 'the missing curl prerequisite must fail the shell');
  assert.match(result.stderr, /FAIL missing required tool: curl/);
  assert.equal(readFileSync(calls, 'utf8'), 'curl prerequisite check\n',
    'the dashboard probe must stop at the failing curl prerequisite check');
  assert.equal(existsSync(unexpected), false, 'no later dashboard commands may run after the prerequisite failure');

  const [home, workspace] = readFileSync(observed, 'utf8').trimEnd().split('\n');
  assert.equal(dirname(home), scratch);
  assert.equal(dirname(workspace), scratch);
  assert.equal(existsSync(home), false, 'cleanup must remove the populated isolated home');
  assert.equal(existsSync(workspace), false, 'cleanup must remove the populated workspace');
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'sentinel');
});

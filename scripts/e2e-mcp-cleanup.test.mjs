// Run: node --test scripts/e2e-mcp-cleanup.test.mjs
// Once scripts/e2e.sh has started its optional HTTP MCP servers, a later
// suite failure must still reap those background processes and every temporary
// directory the run owns. This probe replays the script's own allocators,
// cleanup trap, and both PID variables so a regression in either optional
// server branch is caught without needing the full online suite.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { lstatSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const source = readFileSync(join(dirname(fileURLToPath(import.meta.url)), 'e2e.sh'), 'utf8');

function extract(name) {
  const body = source.match(new RegExp(`^${name}\\(\\) \\{[\\s\\S]*?^\\}`, 'm'))?.[0];
  assert.ok(body, `e2e.sh must define ${name}`);
  return body;
}

test('the EXIT trap reaps optional MCP server pids after a later failure', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-e2e-mcp-cleanup-'));
  const scratch = join(root, 'scratch dir with spaces');
  const pidFile = join(root, 'server-pids');
  const pathsFile = join(root, 'allocated-paths');
  let serverPids = [];

  t.after(() => {
    for (const pid of serverPids) {
      try {
        process.kill(pid, 'SIGKILL');
      } catch (error) {
        if (error.code !== 'ESRCH') throw error;
      }
    }
    rmSync(root, { recursive: true, force: true });
  });

  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'unrelated');

  const result = spawnSync('/bin/bash', ['-c', `set -euo pipefail
${extract('create_locus_home')}
${extract('create_workspace')}
${extract('create_security_home')}
${extract('create_security_workspace')}
${extract('create_graph_home')}
${extract('e2e_cleanup')}
${extract('e2e_install_traps')}
create_locus_home
export LOCUS_HOME
HTTP_MCP_PID=""
MT_MCP_PID=""
WS_DIR=""
GRAPH_HOME=""
GRAPH_HOMES=""
SECURITY_HOME=""
SECURITY_WS=""
e2e_install_traps
create_workspace
create_security_home
create_security_workspace
create_graph_home
for path in "$LOCUS_HOME" "$WS_DIR" "$SECURITY_HOME" "$SECURITY_WS" "$GRAPH_HOME"; do
  [[ -d "$path" ]] || exit 71
  touch "$path/cleanup-sentinel"
  printf '%s\n' "$path" >> "$PATHS_FILE"
done
sleep 120 </dev/null >/dev/null 2>&1 &
HTTP_MCP_PID=$!
sleep 120 </dev/null >/dev/null 2>&1 &
MT_MCP_PID=$!
printf '%s\n%s\n' "$HTTP_MCP_PID" "$MT_MCP_PID" > "$PID_FILE"
exit 73
`], {
    env: { HOME: root, PATH: '/usr/bin:/bin', TMPDIR: scratch, PID_FILE: pidFile, PATHS_FILE: pathsFile },
    encoding: 'utf8',
    timeout: 5_000,
  });

  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 73, result.stderr);

  serverPids = readFileSync(pidFile, 'utf8').trimEnd().split('\n').map((value) => Number(value));
  assert.deepEqual(serverPids.length, 2, 'both optional MCP servers must start before the failure');
  for (const [index, pid] of serverPids.entries()) {
    assert.ok(Number.isInteger(pid) && pid > 0, `server pid ${index + 1} must be valid`);
    assert.throws(() => process.kill(pid, 0), { code: 'ESRCH' },
      `optional MCP server ${index + 1} survived the EXIT trap`);
  }

  const paths = readFileSync(pathsFile, 'utf8').trimEnd().split('\n');
  assert.equal(paths.length, 5, 'the run must allocate all temporary directories before failing');
  for (const path of paths) {
    assert.equal(dirname(path), scratch, 'every owned temporary directory must be created under TMPDIR');
    assert.throws(() => lstatSync(path), { code: 'ENOENT' },
      'every owned temporary directory must be removed on failure');
  }
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'unrelated');
});

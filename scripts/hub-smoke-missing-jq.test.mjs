// Run offline: node --test scripts/hub-smoke-missing-jq.test.mjs
// Hermetic: run an isolated copy of hub-smoke.sh with stubbed mktemp/rm and no
// jq on PATH. The script must fail before any smoke workload command runs,
// return nonzero, and remove only its own temporary paths.
import assert from 'node:assert/strict';
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawnSync } from 'node:child_process';
import { test } from 'node:test';

const script = join(dirname(fileURLToPath(import.meta.url)), 'hub-smoke.sh');

const realDirname = spawnSync('which', ['dirname'], { encoding: 'utf8' }).stdout.trim();
const realMktemp = spawnSync('which', ['mktemp'], { encoding: 'utf8' }).stdout.trim();
const realOd = spawnSync('which', ['od'], { encoding: 'utf8' }).stdout.trim();
const realRm = spawnSync('which', ['rm'], { encoding: 'utf8' }).stdout.trim();
const realTr = spawnSync('which', ['tr'], { encoding: 'utf8' }).stdout.trim();

test('missing jq exits nonzero offline and cleans all temporary paths before smoke commands run', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-hub-smoke-jq-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));

  const fakeRoot = join(root, 'repo');
  const bin = join(root, 'bin');
  const home = join(root, 'home');
  const scratch = join(root, 'scratch with spaces');
  const calls = join(root, 'unexpected-calls');
  const allocations = join(root, 'allocations');
  const cleanup = join(root, 'cleanup-record');
  const isolatedScript = join(fakeRoot, 'scripts', 'hub-smoke.sh');

  for (const path of [bin, home, scratch, join(fakeRoot, 'scripts')]) mkdirSync(path, { recursive: true });
  copyFileSync(script, isolatedScript);
  writeFileSync(join(scratch, 'keep'), 'sentinel');

  for (const [name, target] of [['dirname', realDirname], ['od', realOd], ['tr', realTr]]) {
    symlinkSync(target, join(bin, name));
  }

  writeFileSync(join(bin, 'mktemp'), `#!/bin/bash
path="$($REAL_MKTEMP "$@")" || exit 1
printf '%s\\n' "$path" >> "$ALLOCATIONS"
printf '%s\\n' "$path"
`, { mode: 0o755 });
  writeFileSync(join(bin, 'rm'), `#!/bin/bash
printf '%s\\n' "$*" > "$CLEANUP_RECORD"
exec "$REAL_RM" "$@"
`, { mode: 0o755 });
  for (const [tool, code] of [['cargo', 91], ['head', 92], ['locus', 93], ['sleep', 94]]) {
    writeFileSync(join(bin, tool), `#!/bin/bash
printf '%s\\n' ${JSON.stringify(tool)} >> "$CALLS"
exit ${code}
`, { mode: 0o755 });
  }

  const result = spawnSync('/bin/bash', [isolatedScript], {
    cwd: root,
    env: {
      PATH: bin,
      HOME: home,
      TMPDIR: scratch,
      REAL_MKTEMP: realMktemp,
      REAL_RM: realRm,
      ALLOCATIONS: allocations,
      CLEANUP_RECORD: cleanup,
      CALLS: calls,
    },
    encoding: 'utf8',
    timeout: 5_000,
  });

  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 1, 'missing jq must fail the smoke script');
  assert.equal(result.stdout, '');
  assert.equal(result.stderr, 'error: jq is required\n');
  assert.equal(existsSync(calls), false, 'no smoke workload command may run after the missing jq check');

  const paths = readFileSync(allocations, 'utf8').trim().split('\n');
  assert.equal(paths.length, 3, 'all three temporary resources must be allocated before the jq check');
  for (const [index, prefix] of ['locus-hub-smoke.', 'locus-hub-proj.', 'locus-hub-smoke-err.'].entries()) {
    assert.equal(dirname(paths[index]), scratch);
    assert.ok(paths[index].slice(scratch.length + 1).startsWith(prefix));
    assert.equal(existsSync(paths[index]), false, `${prefix} must be removed by cleanup`);
  }
  assert.match(readFileSync(cleanup, 'utf8'), /^-rf -- .+ .+ .+\n$/);
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'sentinel');
});

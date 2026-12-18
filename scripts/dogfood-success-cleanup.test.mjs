// Run offline: node --test scripts/dogfood-success-cleanup.test.mjs
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { test } from 'node:test';
import { writeSuccessFixture } from './tests/dogfood-success-fixture.mjs';

test('successful dogfood run allocates beneath TMPDIR, removes its home and preserves neighboring files', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-success-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'temporary directory with spaces and $metacharacters');
  const homeDir = join(root, 'home');
  const tools = join(root, 'bin');
  for (const dir of [scratch, homeDir, tools]) mkdirSync(dir);
  writeFileSync(join(scratch, 'keep'), 'preserve');

  const fixtureRoot = writeSuccessFixture(root);
  const probe = join(root, 'probe');
  const allocations = join(root, 'mktemp-args');
  // The final required probe verifies the populated main home is still in use.
  writeFileSync(join(fixtureRoot, 'scripts', 'hub-smoke.sh'), `#!/bin/bash
set -eu
[[ "$LOCUS_HOME" == "$(cat "$PROBE_FILE")" ]]
[[ -f "$LOCUS_HOME/sentinel" && -s "$LOCUS_HOME/pack.json" ]]
printf 'present\\n' > "$PROBE_FILE.ready"
`);

  // Expose only local utilities and the fixture stubs to the copied script.
  const commands = ['bash', 'cat', 'chmod', 'dirname', 'grep', 'jq', 'mkdir', 'mktemp', 'od', 'rm', 'touch', 'tr', 'wc'];
  const resolved = spawnSync('/bin/bash', ['-c', 'type -P -- "$@"', 'dogfood-test', ...commands], {
    env: { PATH: process.env.PATH, HOME: homeDir },
    encoding: 'utf8',
  });
  assert.ifError(resolved.error);
  assert.equal(resolved.status, 0, 'all local dogfood test utilities must be installed');
  const paths = resolved.stdout.trim().split('\n');
  assert.equal(paths.length, commands.length);
  for (const [index, command] of commands.entries()) {
    if (command === 'mktemp') {
      // Record argument boundaries before delegating to the real allocator.
      writeFileSync(join(tools, command), `#!/bin/bash
printf '%s\\n' "$#" "$@" >> "$MKTEMP_RECORD"
exec "$REAL_MKTEMP" "$@"
`, { mode: 0o755 });
    } else {
      symlinkSync(paths[index], join(tools, command));
    }
  }

  const result = spawnSync('/bin/bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
    cwd: root,
    env: { PATH: tools, HOME: homeDir, TMPDIR: scratch, PROBE_FILE: probe, FIXTURE_ROOT: root,
      MKTEMP_RECORD: allocations, REAL_MKTEMP: paths[commands.indexOf('mktemp')] },
    encoding: 'utf8',
    timeout: 10_000,
  });
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /^DOGFOOD READY$/m);
  assert.deepEqual(readFileSync(allocations, 'utf8').trimEnd().split('\n'), [
    '2', '-d', `${scratch}/locus-dogfood.XXXXXX`,
    '2', '-d', `${scratch}/locus-sandbox-dogfood.XXXXXX`,
  ], 'main and sandbox home allocations use a single template argument beneath TMPDIR');
  assert.equal(readFileSync(`${probe}.ready`, 'utf8').trim(), 'present');
  const home = readFileSync(probe, 'utf8').trim();
  assert.equal(dirname(home), scratch);
  assert.match(basename(home), /^locus-dogfood\.[A-Za-z0-9]{6}$/);
  assert.equal(existsSync(home), false, 'the main temporary home must be removed on successful exit');
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
});

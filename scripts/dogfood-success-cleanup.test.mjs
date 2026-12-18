// Run offline: node --test scripts/dogfood-success-cleanup.test.mjs
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { test } from 'node:test';
import { writeSuccessFixture } from './tests/dogfood-success-fixture.mjs';

test('successful dogfood run passes spaced temporary paths as single arguments and removes them', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-success-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'temporary directory with spaces and $metacharacters');
  const homeDir = join(root, 'home');
  const tools = join(root, 'bin');
  for (const dir of [scratch, homeDir, tools]) mkdirSync(dir);
  writeFileSync(join(scratch, 'keep'), 'preserve');

  const fixtureRoot = writeSuccessFixture(root);
  const probe = join(root, 'probe');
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
  for (const [index, command] of commands.entries()) symlinkSync(paths[index], join(tools, command));

  // Record argument boundaries and actual allocations. Delegate to the real
  // utilities only for the expected temporary resources.
  const bin = join(fixtureRoot, 'target', 'debug');
  const allocations = join(root, 'allocations');
  const mktempArgs = join(root, 'mktemp-args');
  const rmArgs = join(root, 'rm-args');
  writeFileSync(join(bin, 'mktemp'), `#!/bin/bash
set -eu
printf '%s\\0' "$#" "$@" >> "$MKTEMP_ARGS"
[[ "$#" == 2 && "$1" == -d ]] || exit 91
case "$2" in
  "$TMPDIR/locus-dogfood.XXXXXX"|"$TMPDIR/locus-sandbox-dogfood.XXXXXX") ;;
  *) exit 92 ;;
esac
allocated="$("$TEST_TOOLS/mktemp" "$@")"
printf '%s\\n' "$allocated" >> "$ALLOCATIONS"
printf '%s\\n' "$allocated"
`, { mode: 0o755 });
  writeFileSync(join(bin, 'rm'), `#!/bin/bash
set -eu
printf '%s\\0' "$#" "$@" >> "$RM_ARGS"
[[ "$#" == 2 && "$1" == -rf ]] || exit 93
grep -Fxq -- "$2" "$ALLOCATIONS" || exit 94
exec "$TEST_TOOLS/rm" "$@"
`, { mode: 0o755 });

  const result = spawnSync('/bin/bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
    cwd: root,
    env: { PATH: tools, HOME: homeDir, TMPDIR: scratch, PROBE_FILE: probe, FIXTURE_ROOT: root,
      TEST_TOOLS: tools, ALLOCATIONS: allocations, MKTEMP_ARGS: mktempArgs, RM_ARGS: rmArgs },
    encoding: 'utf8',
    timeout: 10_000,
  });
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /^DOGFOOD READY$/m);
  assert.equal(readFileSync(`${probe}.ready`, 'utf8').trim(), 'present');
  const home = readFileSync(probe, 'utf8').trim();
  assert.equal(dirname(home), scratch);
  assert.match(basename(home), /^locus-dogfood\.[A-Za-z0-9]{6}$/);
  assert.deepEqual(readFileSync(mktempArgs, 'utf8').split('\0'), [
    '2', '-d', join(scratch, 'locus-dogfood.XXXXXX'),
    '2', '-d', join(scratch, 'locus-sandbox-dogfood.XXXXXX'), '',
  ]);
  const created = readFileSync(allocations, 'utf8').trim().split('\n');
  assert.equal(created.length, 2);
  assert.equal(created[0], home);
  const sandbox = created[1];
  assert.equal(dirname(sandbox), scratch);
  assert.match(basename(sandbox), /^locus-sandbox-dogfood\.[A-Za-z0-9]{6}$/);
  assert.deepEqual(readFileSync(rmArgs, 'utf8').split('\0'), [
    '2', '-rf', sandbox, '2', '-rf', home, '',
  ]);
  assert.equal(existsSync(sandbox), false, 'the sandbox temporary root must be removed on successful exit');
  assert.equal(existsSync(home), false, 'the main temporary home must be removed on successful exit');
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
});

// Run offline: node --test scripts/dogfood-success-cleanup.test.mjs
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, renameSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { test } from 'node:test';
import { writeSuccessFixture } from './tests/dogfood-success-fixture.mjs';

function localTools(root, homeDir, extraCommands = []) {
  const tools = join(root, 'bin');
  mkdirSync(tools);
  // Expose only local utilities and the fixture stubs to the copied script.
  const commands = ['bash', 'cat', 'chmod', 'dirname', 'grep', 'jq', 'mkdir', 'mktemp', 'od', 'rm', 'touch', 'tr', 'wc', ...extraCommands];
  const resolved = spawnSync('/bin/bash', ['-c', 'type -P -- "$@"', 'dogfood-test', ...commands], {
    env: { PATH: process.env.PATH, HOME: homeDir },
    encoding: 'utf8',
  });
  assert.ifError(resolved.error);
  assert.equal(resolved.status, 0, 'all local dogfood test utilities must be installed');
  const paths = resolved.stdout.trim().split('\n');
  assert.equal(paths.length, commands.length);
  for (const [index, command] of commands.entries()) symlinkSync(paths[index], join(tools, command));
  return tools;
}

test('successful dogfood run passes spaced temporary paths as single arguments and removes them', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-success-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'temporary directory with spaces and $metacharacters');
  const homeDir = join(root, 'home');
  for (const dir of [scratch, homeDir]) mkdirSync(dir);
  const tools = localTools(root, homeDir);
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

test('multi-tenant mktemp failure cleans up earlier allocations without using the failed path offline', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-mt-allocation-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'controlled tmp root');
  const homeDir = join(root, 'home');
  const decoy = join(scratch, 'locus-mt-dogfood.decoy0');
  for (const dir of [scratch, homeDir, decoy]) mkdirSync(dir);
  writeFileSync(join(decoy, 'keep'), 'preserve');
  const tools = localTools(root, homeDir);
  const fixtureRoot = writeSuccessFixture(root);
  const bin = join(fixtureRoot, 'target', 'debug');
  const probe = join(root, 'probe');
  const allocations = join(root, 'allocations');
  const attempts = join(root, 'attempts');
  const failed = join(root, 'failed');
  const unexpected = join(root, 'unexpected');

  // Only step 8b fails. Even when mktemp prints a plausible existing path,
  // the probe must stop and leave cleanup to the enclosing dogfood run.
  writeFileSync(join(bin, 'mktemp'), String.raw`#!/bin/bash
set -eu
printf '%s\0' "$#" "$@" >> "$ATTEMPTS"
[[ "$#" == 2 && "$1" == -d ]] || exit 91
case "$2" in
  "$TMPDIR/locus-dogfood.XXXXXX"|"$TMPDIR/locus-sandbox-dogfood.XXXXXX") ;;
  "$TMPDIR/locus-mt-dogfood.XXXXXX")
    [[ -d "$LOCUS_HOME/project" && -f "$LOCUS_HOME/sentinel" && -s "$LOCUS_HOME/pack.json" ]] || exit 92
    touch "$FAILED"
    printf '%s\n' "$DECOY"
    printf 'injected multi-tenant mktemp failure\n' >&2
    exit 1 ;;
  *) exit 93 ;;
esac
allocated="$("$TEST_TOOLS/mktemp" "$@")"
[[ -d "$allocated" ]]
printf '%s\n' "$allocated" >> "$ALLOCATIONS"
printf '%s\n' "$allocated"
`, { mode: 0o755 });
  renameSync(join(bin, 'locus'), join(bin, 'locus-base'));
  writeFileSync(join(bin, 'locus'), String.raw`#!/bin/bash
if [[ -f "$FAILED" ]]; then touch "$UNEXPECTED"; exit 94; fi
if [[ "$*" == 'mcp mint --help' ]]; then exit 0; fi
exec "$(dirname "$0")/locus-base" "$@"
`, { mode: 0o755 });
  writeFileSync(join(bin, 'locus-mcp'), String.raw`#!/bin/bash
if [[ -f "$FAILED" ]]; then touch "$UNEXPECTED"; exit 95; fi
if [[ "$*" == --help ]]; then printf '%s\n' '--multi-tenant'; exit 0; fi
touch "$UNEXPECTED"
exit 95
`, { mode: 0o755 });
  writeFileSync(join(bin, 'curl'), '#!/bin/bash\ntouch "$UNEXPECTED"\nexit 96\n', { mode: 0o755 });
  writeFileSync(join(bin, 'rm'), String.raw`#!/bin/bash
if [[ "$#" != 2 || "$1" != -rf ]] || ! grep -Fxq -- "$2" "$ALLOCATIONS"; then
  touch "$UNEXPECTED"
  exit 97
fi
exec "$TEST_TOOLS/rm" "$@"
`, { mode: 0o755 });

  const result = spawnSync('/bin/bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
    cwd: root,
    env: { PATH: tools, HOME: homeDir, TMPDIR: scratch, DOGFOOD_MT: '1',
      FIXTURE_ROOT: root, PROBE_FILE: probe, TEST_TOOLS: tools, DECOY: decoy,
      ALLOCATIONS: allocations, ATTEMPTS: attempts, FAILED: failed, UNEXPECTED: unexpected },
    encoding: 'utf8',
    timeout: 10_000,
  });
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 1, result.stderr);
  assert.match(result.stderr, /injected multi-tenant mktemp failure/);
  assert.match(result.stderr, /FAIL multi-tenant probe failed/);
  assert.doesNotMatch(result.stdout, /DOGFOOD READY|ok  multi-tenant probe/);
  assert.equal(existsSync(failed), true, 'the injected allocation failure must be reached');
  assert.equal(existsSync(unexpected), false, 'no probe command or unowned cleanup may run after allocation fails');
  assert.deepEqual(readFileSync(attempts, 'utf8').split('\0'), [
    '2', '-d', join(scratch, 'locus-dogfood.XXXXXX'),
    '2', '-d', join(scratch, 'locus-sandbox-dogfood.XXXXXX'),
    '2', '-d', join(scratch, 'locus-mt-dogfood.XXXXXX'), '',
  ]);
  const created = readFileSync(allocations, 'utf8').trim().split('\n');
  assert.equal(created.length, 2);
  assert.equal(created[0], readFileSync(probe, 'utf8').trim());
  assert.match(basename(created[0]), /^locus-dogfood\.[A-Za-z0-9]{6}$/);
  assert.match(basename(created[1]), /^locus-sandbox-dogfood\.[A-Za-z0-9]{6}$/);
  for (const path of created) {
    assert.equal(dirname(path), scratch);
    assert.equal(existsSync(path), false, 'earlier allocations must be removed before test teardown');
  }
  assert.deepEqual(readdirSync(scratch), [basename(decoy)]);
  assert.deepEqual(readdirSync(decoy), ['keep']);
  assert.equal(readFileSync(join(decoy, 'keep'), 'utf8'), 'preserve');
});

test('dogfood reports a failed granted-tenant request and removes the probe directory offline', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-mt-http-failure-'));
  const pidFile = join(root, 'server-pid');
  let serverStopped = false;
  t.after(() => {
    if (!serverStopped && existsSync(pidFile)) {
      const pid = Number(readFileSync(pidFile, 'utf8').trim());
      if (Number.isInteger(pid) && pid > 0) {
        try { process.kill(pid); }
        catch (error) { if (error.code !== 'ESRCH') throw error; }
      }
    }
    rmSync(root, { recursive: true, force: true });
  });
  const scratch = join(root, 'controlled tmp root');
  const homeDir = join(root, 'home');
  for (const dir of [scratch, homeDir]) mkdirSync(dir);
  const tools = localTools(root, homeDir, ['seq', 'sleep']);
  writeFileSync(join(scratch, 'keep'), 'preserve');

  const fixtureRoot = writeSuccessFixture(root);
  const bin = join(fixtureRoot, 'target', 'debug');
  const probe = join(root, 'probe');
  const mtProbe = join(root, 'mt-probe');
  const trace = join(root, 'trace');
  // Reuse the successful mainline fixture and stub only the grant lifecycle.
  renameSync(join(bin, 'locus'), join(bin, 'locus-base'));
  writeFileSync(join(bin, 'locus'), String.raw`#!/bin/bash
set -e
case "$1 $2" in
  'init ')
    if [[ "$LOCUS_HOME" == "$TMPDIR"/locus-mt-dogfood.*/home ]]; then
      [[ "$LOCUS_HOME" == "$PWD/home" && -d "$PWD" ]]
      mkdir -p "$LOCUS_HOME"
      touch "$LOCUS_HOME/partial"
      printf '%s\n' "$PWD" > "$MT_PROBE_FILE"
    fi ;;
  'mcp mint')
    [[ "$3" != --help ]] || exit 0
    [[ -f "$LOCUS_HOME/partial" && -f "$LOCUS_HOME/bindings/mt-probe.toml" ]]
    printf 'mint\n' >> "$TRACE_FILE"
    printf '%s\n' '{"grant_id":"grant_fixture","token":"lmt_fixture"}'
    exit 0 ;;
  'mcp list')
    printf 'list\n' >> "$TRACE_FILE"
    printf '%s\n' '[{"grant_id":"grant_fixture","revoked":false,"expired":false}]'
    exit 0 ;;
  'mcp revoke')
    printf 'unexpected revoke\n' >> "$TRACE_FILE"
    exit 90 ;;
esac
exec "$(dirname "$0")/locus-base" "$@"
`, { mode: 0o755 });
  writeFileSync(join(bin, 'locus-mcp'), String.raw`#!/bin/bash
set -eu
if [[ "$1" == --help ]]; then
  printf '%s\n' '--multi-tenant'
  exit 0
fi
[[ "$#" == 3 && "$1" == --http && "$3" == --multi-tenant ]]
printf '%s\n' "$$" > "$PID_FILE"
exec /bin/sleep 30
`, { mode: 0o755 });
  // No socket is opened. The health response waits for the stub process so
  // the failing request exercises cleanup with a running server.
  writeFileSync(join(bin, 'curl'), String.raw`#!/bin/bash
set -eu
if [[ "$*" == */health ]]; then
  [[ -s "$PID_FILE" ]] && kill -0 "$(cat "$PID_FILE")"
  exit
fi
[[ -f "$LOCUS_HOME/partial" ]]
if [[ "$*" == *'X-Locus-Tenant-Token: lmt_fixture'* ]]; then
  printf 'granted\n' >> "$TRACE_FILE"
  printf '503'
else
  [[ "$1" == -sS && "$2" == -o && "$3" == "$PWD/notenant.body" ]]
  printf 'tenantless\n' >> "$TRACE_FILE"
  printf 'invalid_grant' > "$3"
  printf '401'
fi
`, { mode: 0o755 });

  const result = spawnSync('/bin/bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
    cwd: root,
    env: { PATH: tools, HOME: homeDir, TMPDIR: scratch, DOGFOOD_MT: '1',
      FIXTURE_ROOT: root, PROBE_FILE: probe, MT_PROBE_FILE: mtProbe,
      PID_FILE: pidFile, TRACE_FILE: trace },
    encoding: 'utf8',
    timeout: 15_000,
  });
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 1, result.stderr);
  assert.match(result.stderr, /mt probe: granted tenant initialize expected 200, got 503/);
  assert.match(result.stderr, /FAIL multi-tenant probe failed/);
  assert.doesNotMatch(result.stdout, /DOGFOOD READY|ok  multi-tenant probe/);
  assert.deepEqual(readFileSync(trace, 'utf8').trim().split('\n'), ['mint', 'list', 'tenantless', 'granted']);
  const probeRoot = readFileSync(mtProbe, 'utf8').trim();
  assert.equal(dirname(probeRoot), scratch);
  assert.match(basename(probeRoot), /^locus-mt-dogfood\.[A-Za-z0-9]{6}$/);
  assert.equal(existsSync(probeRoot), false, 'the failed probe must remove its temporary directory');
  assert.equal(existsSync(readFileSync(probe, 'utf8').trim()), false, 'the main dogfood home must also be removed');
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
  const pid = Number(readFileSync(pidFile, 'utf8').trim());
  assert.ok(Number.isInteger(pid) && pid > 0);
  assert.throws(() => process.kill(pid, 0), { code: 'ESRCH' }, 'the probe server must be reaped');
  serverStopped = true;
});

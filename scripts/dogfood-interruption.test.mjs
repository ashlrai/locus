// Run offline: node --test scripts/dogfood-interruption.test.mjs
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { test } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { writeSuccessFixture } from './tests/dogfood-success-fixture.mjs';

function linkUtilities(homeDir, tools) {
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
}

test('SIGTERM after main dogfood home allocation removes the isolated home', { timeout: 10000 }, async (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-interrupt-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));

  const scratch = join(root, 'temporary directory with spaces and $metacharacters');
  const homeDir = join(root, 'home');
  const tools = join(root, 'bin');
  for (const dir of [scratch, homeDir, tools]) mkdirSync(dir);
  writeFileSync(join(scratch, 'keep'), 'preserve');

  const fixtureRoot = writeSuccessFixture(root);
  const fixtureScript = join(fixtureRoot, 'scripts', 'dogfood.sh');
  const source = readFileSync(fixtureScript, 'utf8');
  const marker = '  export LOCUS_DOGFOOD_TOKEN="dogfood-local-${PPID}-${RANDOM}"\n';
  assert.ok(source.includes(marker), 'review the interruption fixture if dogfood allocation changes');
  writeFileSync(fixtureScript, source.replace(marker, [
    '  printf \'%s\\n\' "$LOCUS_HOME" > "$OBSERVED_FILE"',
    '  : > "$READY_FILE"',
    '  read -r ignored',
    marker.trimEnd(),
  ].join('\n') + '\n'));

  linkUtilities(homeDir, tools);

  const readyFile = join(root, 'ready');
  const observedFile = join(root, 'observed');
  const child = spawn('/bin/bash', [fixtureScript], {
    cwd: root,
    env: { PATH: tools, HOME: homeDir, TMPDIR: scratch, FIXTURE_ROOT: root, READY_FILE: readyFile, OBSERVED_FILE: observedFile },
    stdio: ['pipe', 'ignore', 'pipe'],
  });
  t.after(() => {
    if (child.exitCode === null && child.signalCode === null) child.kill('SIGKILL');
  });

  let stderr = '';
  child.stderr.on('data', (chunk) => {
    stderr += chunk.toString();
  });

  const exited = new Promise((resolve, reject) => {
    child.once('error', reject);
    child.once('exit', (code, signal) => resolve({ code, signal }));
  });

  for (let i = 0; i < 200 && !existsSync(readyFile); i++) {
    if (child.exitCode !== null || child.signalCode !== null) break;
    await delay(20);
  }
  assert.ok(existsSync(readyFile), `script did not reach the post-allocation interruption point${stderr ? `: ${stderr}` : ''}`);

  const dogfoodHome = readFileSync(observedFile, 'utf8').trim();
  assert.equal(dirname(dogfoodHome), scratch);
  assert.match(basename(dogfoodHome), /^locus-dogfood\.[A-Za-z0-9]{6}$/);
  assert.equal(existsSync(dogfoodHome), true, 'the main temporary home must exist before interruption');

  assert.ok(child.kill('SIGTERM'));
  const result = await exited;
  assert.deepEqual(result, { code: 143, signal: null }, stderr);
  assert.equal(existsSync(dogfoodHome), false, 'the main temporary home must be removed after interruption');
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
});

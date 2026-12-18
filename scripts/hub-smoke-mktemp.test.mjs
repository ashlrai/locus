// Run: node --test scripts/hub-smoke-mktemp.test.mjs
// Offline: hub-smoke.sh allocates three temp paths (home, project, error file).
// A recording mktemp stub captures every allocation template so the test can
// check each has its own distinct prefix, sits under the caller's TMPDIR, and
// uses the right kind (-d for the two directories, none for the error file).
// The script's real mainline runs against a fixture checkout whose locus,
// cargo and locus-mcp are stubs; no cargo build, broker or network is used.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const script = join(dirname(fileURLToPath(import.meta.url)), 'hub-smoke.sh');

test('hub-smoke allocates three distinct mktemp templates under TMPDIR', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-hub-smoke-mktemp-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));

  const fixtureRoot = join(root, 'fixture');
  const bin = join(fixtureRoot, 'target', 'debug');
  const stubs = join(root, 'stubs');
  const scratch = join(root, 'scratch tmp');
  const record = join(root, 'templates.log');
  mkdirSync(bin, { recursive: true });
  mkdirSync(join(fixtureRoot, 'scripts'));
  mkdirSync(stubs);
  mkdirSync(scratch);
  writeFileSync(join(fixtureRoot, 'scripts', 'hub-smoke.sh'), readFileSync(script));
  const exe = (path, body) => {
    writeFileSync(path, body);
    chmodSync(path, 0o755);
  };
  // Every locus/cargo call succeeds quietly; checks that need real output fail
  // after allocation, which is irrelevant here.
  exe(join(bin, 'locus'), '#!/bin/sh\nexit 0\n');
  exe(join(bin, 'cargo'), '#!/bin/sh\nexit 0\n');
  // Recording mktemp: log "<args>" per call, then delegate to the real one.
  exe(join(stubs, 'mktemp'), `#!/bin/sh
printf '%s\\n' "$*" >> "$RECORD_FILE"
exec "$REAL_MKTEMP" "$@"
`);
  const realMktemp = spawnSync('sh', ['-c', 'command -v mktemp'], { encoding: 'utf8' }).stdout.trim();

  const result = spawnSync('bash', [join(fixtureRoot, 'scripts', 'hub-smoke.sh')], {
    cwd: root,
    env: {
      ...process.env,
      PATH: `${stubs}:${process.env.PATH}`,
      TMPDIR: scratch,
      RECORD_FILE: record,
      REAL_MKTEMP: realMktemp,
      LOCUS_CONTROL_CAPABILITY: 'test',
    },
    encoding: 'utf8',
  });
  assert.equal(result.signal, null);

  const calls = readFileSync(record, 'utf8').trim().split('\n');
  assert.equal(calls.length, 3, `expected exactly three mktemp calls, got: ${calls.join(' | ')}`);
  const [home, proj, err] = calls;
  assert.equal(home, `-d ${scratch}/locus-hub-smoke.XXXXXX`);
  assert.equal(proj, `-d ${scratch}/locus-hub-proj.XXXXXX`);
  assert.equal(err, `${scratch}/locus-hub-smoke-err.XXXXXX`);

  const prefixes = calls.map((c) => c.split('/').pop().replace(/XXXXXX$/, ''));
  assert.equal(new Set(prefixes).size, 3, `prefixes must be distinct: ${prefixes}`);
  // No prefix may be a prefix of another's leaf, so globbing one never hits another.
  for (const a of prefixes) for (const b of prefixes) if (a !== b) assert.ok(!b.startsWith(a), `${a} shadows ${b}`);
});

// Run: node --test scripts/hub-smoke-err-create-failure.test.mjs
// If hub-smoke cannot allocate SMOKE_ERR, it must exit nonzero immediately and
// clean up the already-created home and project directories.
import assert from 'node:assert/strict';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const script = join(root, 'scripts/hub-smoke.sh');
const diagnostic = 'error: hub-smoke could not create temporary error file';

test('SMOKE_ERR allocation failure exits nonzero and removes earlier temporary directories', (t) => {
  const fixture = mkdtempSync(join(tmpdir(), 'hub-smoke-err-create-'));
  t.after(() => rmSync(fixture, { recursive: true, force: true }));

  const bin = join(fixture, 'bin');
  const scratch = join(fixture, 'scratch with spaces');
  const created = join(fixture, 'created');
  const attempts = join(fixture, 'attempts');
  const marker = join(fixture, 'smoke-command-ran');
  const hook = join(fixture, 'guard.sh');
  mkdirSync(bin);
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'sentinel');
  writeFileSync(join(scratch, 'locus-hub-smoke.unrelated'), 'matching prefix');
  mkdirSync(join(scratch, 'unrelated'));
  writeFileSync(join(scratch, 'unrelated', 'nested'), 'untouched');
  writeFileSync(hook, `locus() { : > "$SMOKE_MARKER"; return 1; }
cargo() { : > "$SMOKE_MARKER"; return 1; }
jq() { : > "$SMOKE_MARKER"; return 1; }
`);

  const lookup = spawnSync('which', ['mktemp'], { encoding: 'utf8' });
  assert.equal(lookup.status, 0);

  writeFileSync(join(bin, 'mktemp'), `#!/usr/bin/env bash
printf '%s\n' "\${!#}" >> "$ATTEMPTS"
attempt="$(wc -l < "$ATTEMPTS" | tr -d ' ')"
if [[ "$attempt" == 3 ]]; then exit 1; fi
path="$("$REAL_MKTEMP" "$@")" || exit 1
[[ "$1" == -d && -d "$path" ]] || exit 1
mkdir "$path/nested"
printf 'payload\n' > "$path/nested/file"
printf '%s\n' "$path" >> "$CREATED"
printf '%s\n' "$path"
`, { mode: 0o755 });

  const result = spawnSync('bash', [script], {
    env: { ...process.env, BASH_ENV: hook, TMPDIR: scratch, PATH: `${bin}:${process.env.PATH}`,
      CREATED: created, ATTEMPTS: attempts, REAL_MKTEMP: lookup.stdout.trim(), SMOKE_MARKER: marker },
    encoding: 'utf8',
    timeout: 15_000,
  });

  assert.equal(result.error, undefined);
  assert.equal(result.signal, null);
  assert.equal(result.status, 1, 'allocation failure must exit nonzero');
  assert.equal(result.stdout, '', 'allocation failure must stop before the startup banner');
  assert.equal(result.stderr.trim(), diagnostic);
  assert.equal(existsSync(marker), false, 'smoke commands must not run after allocation failure');

  assert.deepEqual(readFileSync(attempts, 'utf8').trim().split('\n').map((path) => path.slice(scratch.length + 1)), [
    'locus-hub-smoke.XXXXXX',
    'locus-hub-proj.XXXXXX',
    'locus-hub-smoke-err.XXXXXX',
  ]);

  const paths = readFileSync(created, 'utf8').trim().split('\n');
  assert.equal(paths.length, 2, 'home and project directories must be created before error-file failure');
  for (const [index, path] of paths.entries()) {
    assert.equal(dirname(path), scratch);
    assert.ok(path.slice(scratch.length + 1).startsWith(index === 0 ? 'locus-hub-smoke.' : 'locus-hub-proj.'));
    assert.equal(existsSync(path), false, `temporary directory ${index} must be cleaned up`);
  }

  assert.deepEqual(readdirSync(scratch).sort(), ['keep', 'locus-hub-smoke.unrelated', 'unrelated']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'sentinel');
  assert.equal(readFileSync(join(scratch, 'locus-hub-smoke.unrelated'), 'utf8'), 'matching prefix');
  assert.equal(readFileSync(join(scratch, 'unrelated', 'nested'), 'utf8'), 'untouched');
  assert.ok(existsSync(scratch), 'TMPDIR itself must remain');
});

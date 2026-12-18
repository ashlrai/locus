// Run: node --test scripts/hub-smoke-mktemp-args.test.mjs
import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const script = join(root, 'scripts/hub-smoke.sh');
const realMktemp = execFileSync('which', ['mktemp'], { encoding: 'utf8' }).trim();

test('offline smoke records mktemp arguments and keeps every allocation under TMPDIR with the expected prefix', (t) => {
  const fixture = mkdtempSync('/tmp/locus-hub-smoke-mktemp-');
  t.after(() => rmSync(fixture, { recursive: true, force: true }));

  const bin = join(fixture, 'bin');
  const scratch = join(fixture, 'tmpdir with spaces');
  const argsRecord = join(fixture, 'mktemp-args');
  const pathsRecord = join(fixture, 'mktemp-paths');
  const hook = join(fixture, 'offline-hook.sh');

  mkdirSync(bin);
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'sentinel');

  writeFileSync(join(bin, 'mktemp'), `#!/usr/bin/env bash
printf '%s\t%s\t%s\n' "$#" "\${1:-}" "\${2:-__MISSING__}" >> "$MKTEMP_ARGS_RECORD"
path="$("$REAL_MKTEMP" "$@")" || exit
printf '%s\n' "$path" >> "$MKTEMP_PATHS_RECORD"
printf '%s\n' "$path"
`, { mode: 0o755 });

  writeFileSync(hook, `jq() { cat >/dev/null; }
cargo() { :; }
locus() {
  if [[ "\${1:-}" == init ]]; then
    [[ -d "$SMOKE_HOME" && "$SMOKE_HOME" == "$TMPDIR"/locus-hub-smoke.* ]] || return 74
    [[ -d "$SMOKE_PROJ" && "$SMOKE_PROJ" == "$TMPDIR"/locus-hub-proj.* ]] || return 74
    [[ -f "$SMOKE_ERR" && "$SMOKE_ERR" == "$TMPDIR"/locus-hub-smoke-err.* ]] || return 74
  elif [[ "\${1:-} \${2:-}" == 'status --oneline' ]]; then
    printf 'personal:tenant\n'
  else
    printf '{}\n'
  fi
}
`);

  const result = spawnSync('bash', [script], {
    env: {
      ...process.env,
      BASH_ENV: hook,
      TMPDIR: scratch,
      PATH: `${bin}:${process.env.PATH}`,
      REAL_MKTEMP: realMktemp,
      MKTEMP_ARGS_RECORD: argsRecord,
      MKTEMP_PATHS_RECORD: pathsRecord,
    },
    encoding: 'utf8',
    maxBuffer: 4 * 1024 * 1024,
  });

  assert.equal(result.error, undefined);
  assert.equal(result.signal, null);
  assert.equal(result.status, 0, 'offline smoke must succeed');
  assert.match(result.stdout, /^== hub-smoke OK ==$/m);
  assert.doesNotMatch(result.stdout, /^skip\s/m, 'all offline smoke checks must run');

  const args = readFileSync(argsRecord, 'utf8').trim().split('\n').map((line) => line.split('\t'));
  assert.deepEqual(args, [
    ['2', '-d', `${scratch}/locus-hub-smoke.XXXXXX`],
    ['2', '-d', `${scratch}/locus-hub-proj.XXXXXX`],
    ['1', `${scratch}/locus-hub-smoke-err.XXXXXX`, '__MISSING__'],
  ]);

  const paths = readFileSync(pathsRecord, 'utf8').trim().split('\n');
  assert.equal(paths.length, 3);
  for (const [index, path] of paths.entries()) {
    const prefix = ['locus-hub-smoke.', 'locus-hub-proj.', 'locus-hub-smoke-err.'][index];
    assert.equal(dirname(path), scratch);
    assert.ok(path.slice(scratch.length + 1).startsWith(prefix));
    assert.equal(existsSync(path), false, `${prefix} must be removed`);
  }

  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'sentinel');
});

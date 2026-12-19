// Run: node --test scripts/hub-smoke-spaced-tmpdir.test.mjs
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const script = join(dirname(fileURLToPath(import.meta.url)), 'hub-smoke.sh');

test('offline smoke uses three distinct paths under a spaced, glob-like TMPDIR and cleans them', (t) => {
  const root = mkdtempSync('/tmp/lhs-');
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'a [*] b');
  const home = join(root, 'home');
  const record = join(root, 'created');
  const observed = join(root, 'resources-used');
  const hook = join(root, 'hook.sh');
  mkdirSync(scratch);
  mkdirSync(home);
  writeFileSync(join(scratch, 'locus-hub-smoke.unrelated'), 'keep');
  writeFileSync(hook, `mktemp() {
  case "\${1:-}" in
    -d) [[ $# -eq 2 && "$2" == "$TMPDIR"/locus-hub-*.XXXXXX ]] || return 71 ;;
    *) [[ $# -eq 1 && "$1" == "$TMPDIR"/locus-hub-*.XXXXXX ]] || return 71 ;;
  esac
  local path
  path="$(command mktemp "$@")" || return
  printf '%s\\n' "$path" >> "$SMOKE_RECORD"
  printf '%s\\n' "$path"
}
cargo() { return 0; }
jq() { cat >/dev/null; printf '%s\\n' grant; }
locus() {
  case "$*" in
    'init --with-samples')
      {
        IFS= read -r smoke_home && IFS= read -r smoke_proj && IFS= read -r smoke_err
      } < "$SMOKE_RECORD" || return 72
      [[ "$LOCUS_HOME" == "$smoke_home" && -d "$smoke_home" ]] || return 72
      ;;
    'pin personal')
      printf '%s\\n' 'pin stderr fixture' >&2
      ;;
    'agent report --json')
      [[ "$PWD" -ef "$smoke_proj" && -f .mcp.json && -f "$smoke_err" ]] || return 72
      [[ $(<"$smoke_err") == 'pin stderr fixture' ]] || return 72
      printf '%s\\n' "$LOCUS_HOME" "$PWD" "$SMOKE_ERR" >> "$SMOKE_OBSERVED"
      ;;
    'status --oneline')
      printf '%s\\n' personal:tenant
      return
      ;;
  esac
  printf '%s\\n' '{}'
}
`);
  const result = spawnSync('bash', [script], {
    env: { PATH: '/usr/bin:/bin', HOME: home, BASH_ENV: hook, TMPDIR: scratch, SMOKE_RECORD: record, SMOKE_OBSERVED: observed },
    encoding: 'utf8',
    timeout: 10_000,
  });
  assert.equal(result.error, undefined);
  assert.equal(result.signal, null);
  assert.equal(result.status, 0);
  assert.match(result.stdout, /^== hub-smoke OK ==$/m);
  assert.doesNotMatch(result.stdout, /^skip\s/m);
  const paths = readFileSync(record, 'utf8').trim().split('\n');
  assert.equal(paths.length, 3);
  assert.equal(new Set(paths).size, 3, 'home, project and stderr paths must be distinct');
  const usedPaths = readFileSync(observed, 'utf8').trimEnd().split('\n');
  assert.deepEqual(usedPaths, [...paths, ...paths],
    'pinned and unpinned agent reports must use the exact same three allocated paths');
  for (const [index, prefix] of ['locus-hub-smoke.', 'locus-hub-proj.', 'locus-hub-smoke-err.'].entries()) {
    assert.equal(dirname(paths[index]), scratch);
    assert.ok(paths[index].slice(scratch.length + 1).startsWith(prefix));
    assert.equal(existsSync(paths[index]), false);
  }
  assert.deepEqual(readdirSync(scratch), ['locus-hub-smoke.unrelated']);
  assert.equal(readFileSync(join(scratch, 'locus-hub-smoke.unrelated'), 'utf8'), 'keep');
});

test('smoke cleanup preserves unrelated files even when their names match allocation patterns', (t) => {
  const root = mkdtempSync('/tmp/lhs-sentinel-');
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'shared scratch');
  const home = join(root, 'home');
  const hook = join(root, 'hook.sh');
  mkdirSync(scratch);
  mkdirSync(home);
  const sentinels = ['keep', 'locus-hub-proj.A1b2C3', 'locus-hub-smoke-err.A1b2C3', 'locus-hub-smoke.A1b2C3'];
  for (const name of sentinels) {
    writeFileSync(join(scratch, name), `sentinel for ${name}\n`);
  }

  // Stub only external CLI calls. The script uses real mktemp and rm.
  writeFileSync(hook, `cargo() { return 0; }
jq() { cat >/dev/null; printf '%s\\n' grant; }
locus() {
  if [[ "$*" == 'status --oneline' ]]; then
    [[ -d "$LOCUS_HOME" && -f .mcp.json && -f "$SMOKE_ERR" ]] || return 90
    printf '%s\\n' personal:tenant
  else
    printf '%s\\n' '{}'
  fi
}
`);
  const result = spawnSync('/bin/bash', [script], {
    env: { PATH: '/usr/bin:/bin', HOME: home, BASH_ENV: hook, TMPDIR: scratch },
    encoding: 'utf8',
    timeout: 15_000,
  });

  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /^== hub-smoke OK ==$/m);
  assert.doesNotMatch(result.stdout, /^skip\s/m);
  assert.deepEqual(readdirSync(scratch).sort(), sentinels.sort(), 'only unrelated files should remain');
  for (const name of sentinels) {
    assert.equal(readFileSync(join(scratch, name), 'utf8'), `sentinel for ${name}\n`);
  }
});

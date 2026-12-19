// Run: node --test scripts/hub-smoke-spaced-tmpdir-cleanup-argv.test.mjs
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const script = join(dirname(fileURLToPath(import.meta.url)), 'hub-smoke.sh');

function decodeFrames(path) {
  const content = readFileSync(path, 'utf8');
  assert.ok(content.endsWith('\0\0'), `${path} must end with a complete frame`);
  return content.slice(0, -2).split('\0\0').map((frame) => frame.split('\0'));
}

test('offline smoke keeps spaced TMPDIR allocations and cleanup paths as single arguments', (t) => {
  const root = mkdtempSync('/tmp/locus-hub-smoke-spaces-');
  t.after(() => rmSync(root, { recursive: true, force: true }));

  const scratch = join(root, 'tmp dir with spaces');
  const hook = join(root, 'hook.sh');
  const mktempArgs = join(root, 'mktemp-args.bin');
  const mktempPaths = join(root, 'mktemp-paths');
  const rmArgs = join(root, 'rm-args.bin');
  const marker = join(root, 'resources-used');

  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'sentinel');

  writeFileSync(hook, `record_frame() {
  local file="$1"
  shift
  { printf '%s\\0' "$@"; printf '\\0'; } >> "$file"
}
mktemp() {
  record_frame "$MKTEMP_ARGV" "$@"
  local path
  path="$(command mktemp "$@")" || return
  printf '%s\\n' "$path" >> "$MKTEMP_PATHS"
  printf '%s\\n' "$path"
}
rm() {
  record_frame "$RM_ARGV" "$@"
  command rm "$@"
}
cargo() { return 0; }
jq() { cat >/dev/null; printf '%s\\n' grant; }
locus() {
  case "$*" in
    'init --with-samples')
      [[ -d "$SMOKE_HOME" && "$SMOKE_HOME" == "$TMPDIR"/locus-hub-smoke.* ]] || return 74
      [[ -d "$SMOKE_PROJ" && "$SMOKE_PROJ" == "$TMPDIR"/locus-hub-proj.* ]] || return 74
      [[ -f "$SMOKE_ERR" && "$SMOKE_ERR" == "$TMPDIR"/locus-hub-smoke-err.* ]] || return 74
      mkdir -p "$SMOKE_HOME/nested" "$SMOKE_PROJ/nested" || return 75
      printf 'home payload\n' > "$SMOKE_HOME/nested/file" || return 75
      printf 'project payload\n' > "$SMOKE_PROJ/nested/file" || return 75
      printf 'captured stderr fixture\n' > "$SMOKE_ERR" || return 75
      ;;
    'agent report --json')
      [[ "$PWD" -ef "$SMOKE_PROJ" && -f .mcp.json ]] || return 76
      : > "$SMOKE_MARKER"
      ;;
    'status --oneline')
      printf '%s\n' personal:tenant
      return 0
      ;;
  esac
  printf '%s\n' '{}'
}
`, { mode: 0o755 });

  const result = spawnSync('bash', [script], {
    env: {
      PATH: '/usr/bin:/bin',
      HOME: root,
      BASH_ENV: hook,
      TMPDIR: scratch,
      MKTEMP_ARGV: mktempArgs,
      MKTEMP_PATHS: mktempPaths,
      RM_ARGV: rmArgs,
      SMOKE_MARKER: marker,
    },
    encoding: 'utf8',
    timeout: 15_000,
  });

  assert.equal(result.error, undefined);
  assert.equal(result.signal, null);
  assert.equal(result.status, 0, `${result.stdout}${result.stderr}`);
  assert.match(result.stdout, /^== hub-smoke OK ==$/m);
  assert.doesNotMatch(result.stdout, /^skip\s/m, 'all offline smoke checks must run');
  assert.equal(existsSync(marker), true, 'offline smoke must reach the probe phase');

  const mktempCallArgs = decodeFrames(mktempArgs);
  assert.deepEqual(mktempCallArgs, [
    ['-d', `${scratch}/locus-hub-smoke.XXXXXX`],
    ['-d', `${scratch}/locus-hub-proj.XXXXXX`],
    [`${scratch}/locus-hub-smoke-err.XXXXXX`],
  ]);

  const paths = readFileSync(mktempPaths, 'utf8').trim().split('\n');
  assert.deepEqual(decodeFrames(rmArgs), [
    ['-rf', '--', ...paths],
  ], 'cleanup must remove the exact mktemp results as single rm arguments');

  for (const [index, prefix] of ['locus-hub-smoke.', 'locus-hub-proj.', 'locus-hub-smoke-err.'].entries()) {
    assert.equal(dirname(paths[index]), scratch, `allocation ${index} must stay beneath TMPDIR`);
    assert.ok(paths[index].slice(scratch.length + 1).startsWith(prefix),
      `allocation ${index} must use the expected template prefix`);
    assert.equal(existsSync(paths[index]), false, `allocation ${index} must be removed`);
  }

  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'sentinel');
});

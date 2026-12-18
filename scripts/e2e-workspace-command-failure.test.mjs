// Run: node --test scripts/e2e-workspace-command-failure.test.mjs
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const script = join(dirname(fileURLToPath(import.meta.url)), 'e2e.sh');
const source = readFileSync(script, 'utf8');

function functionSource(name) {
  const match = source.match(new RegExp(`^${name}\\(\\) \\{[\\s\\S]*?^\\}`, 'm'));
  assert.ok(match, `missing ${name} function`);
  return match[0];
}

test('offline failed workspace command removes the allocated workspace', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-ws-command-failure-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'scratch with spaces');
  const record = join(root, 'workspace-used');
  const cleaned = join(root, 'workspace-cleaned');
  const homeRecord = join(root, 'home-used');
  const sibling = join(scratch, 'locus-ws.unrelated');
  mkdirSync(scratch, { recursive: true });
  mkdirSync(sibling, { recursive: true });
  writeFileSync(join(sibling, 'keep'), 'unrelated');

  const startup = source.indexOf('\ncreate_locus_home() {');
  const startupEnd = source.indexOf('\n# A supplied TMPDIR is the containment boundary', startup);
  const workspace = source.indexOf('\nlog "4. workspace allowlist');
  const workspaceEnd = source.indexOf('\n# leave force-pin;', workspace);
  assert.ok(startup >= 0 && startupEnd > startup, 'missing cleanup setup');
  assert.ok(workspace >= 0 && workspaceEnd > workspace, 'missing main workspace block');

  const result = spawnSync('/bin/bash', ['-c', `set -euo pipefail
log() { :; }
ok() { :; }
die() { printf '%s\\n' "$*" >&2; exit 1; }
rm() {
  local workspace="" arg matched=0
  if [[ -f "$WORKSPACE_RECORD" ]]; then
    workspace="$(cat "$WORKSPACE_RECORD")"
    for arg in "$@"; do
      if [[ "$arg" == "$workspace" ]]; then
        [[ -s "$workspace/.locus.toml" && -f "$workspace/cleanup-sentinel" ]] || return 76
        matched=1
      fi
    done
  fi
  command rm "$@" || return $?
  if [[ "$matched" == 1 ]]; then
    [[ ! -e "$workspace" && ! -L "$workspace" ]] || return 77
    printf '%s' "$workspace" > "$WORKSPACE_CLEANED"
  fi
}
locus() {
  case "$*" in
    'workspace --default acme --allow acme,acme-ro --require-pin --force')
      [[ -d "$WS_DIR" && "$PWD" -ef "$WS_DIR" ]] || return 74
      printf 'fixture\n' > .locus.toml || return 74
      touch cleanup-sentinel || return 74
      printf '%s' "$WS_DIR" > "$WORKSPACE_RECORD" || return 74
      return 73 ;;
    'pin personal') printf 'not allowed\n' >&2; return 1 ;;
    'pin personal --force') return 0 ;;
    *) return 75 ;;
  esac
}
${source.slice(startup, startupEnd)}
${functionSource('create_workspace')}
printf '%s' "$LOCUS_HOME" > "$HOME_RECORD"
${source.slice(workspace, workspaceEnd)}
`], {
    env: {
      HOME: root,
      PATH: '/usr/bin:/bin',
      TMPDIR: scratch,
      HOME_RECORD: homeRecord,
      WORKSPACE_RECORD: record,
      WORKSPACE_CLEANED: cleaned,
    },
    encoding: 'utf8',
    timeout: 5_000,
  });

  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 73, result.stderr);

  const home = readFileSync(homeRecord, 'utf8');
  const used = readFileSync(record, 'utf8');
  assert.equal(dirname(home), scratch);
  assert.equal(dirname(used), scratch);
  assert.equal(readFileSync(cleaned, 'utf8'), used,
    'cleanup must remove the populated workspace after the failed workspace command');
  assert.equal(existsSync(used), false, 'workspace survived shell exit');
  assert.equal(existsSync(home), false, 'home survived shell exit');
  assert.deepEqual(readdirSync(scratch), ['locus-ws.unrelated']);
  assert.equal(readFileSync(join(sibling, 'keep'), 'utf8'), 'unrelated');
});

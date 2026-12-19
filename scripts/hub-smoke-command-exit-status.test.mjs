// Run: node --test scripts/hub-smoke-command-exit-status.test.mjs
// Exercise ordinary and signal-induced exits offline with real temporary paths.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const script = join(dirname(fileURLToPath(import.meta.url)), 'hub-smoke.sh');
const EXIT_CODE = 37; // distinct from 1, so a swallowed or remapped status is visible

for (const outcome of [0, EXIT_CODE, 'SIGTERM']) {
  const description = outcome === 'SIGTERM' ? 'terminated by SIGTERM' : `exiting ${outcome}`;
  test(`a smoke command ${description} propagates its status and removes every temporary path`, (t) => {
    const root = mkdtempSync('/tmp/lhs-exit-');
    t.after(() => rmSync(root, { recursive: true, force: true }));
    const scratch = join(root, 'temporary files with spaces');
    const record = join(root, 'allocations');
    const statusRecord = join(root, 'command-status');
    const hook = join(root, 'hook.sh');
    mkdirSync(scratch);
    writeFileSync(join(scratch, 'keep'), 'sentinel');
    writeFileSync(hook, `mktemp() {
  local path
  path="$(command mktemp "$@")" || return
  printf '%s\\n' "$path" >> "$ALLOCATIONS"
  printf '%s\\n' "$path"
}
jq() { cat >/dev/null; }
cargo() { return 0; }
sleep() { :; }
locus() {
  case "\${1:-} \${2:-}" in
    "init "*) printf 'seeded\\n' > "$LOCUS_HOME/store.txt"; return 0 ;;
    "pin personal") printf 'synthetic pin diagnostic\\n' >&2; return 0 ;;
    "status --oneline")
      [[ -f "$LOCUS_HOME/store.txt" && -f .mcp.json && -f "$SMOKE_ERR" ]] || return 91
      [[ $(<"$SMOKE_ERR") == 'synthetic pin diagnostic' ]] || return 92
      printf '%s\\n' "$SMOKE_OUTCOME" >> "$STATUS_RECORD"
      if [[ "$SMOKE_OUTCOME" == SIGTERM ]]; then
        # Replace the command-substitution shell with a genuinely signaled process.
        exec /bin/bash -c 'kill -TERM "$$"; exit 93'
      fi
      if [[ "$SMOKE_OUTCOME" == 0 ]]; then
        printf '%s\\n' personal:tenant
      else
        printf 'synthetic status failure\\n' >&2
      fi
      return "$SMOKE_OUTCOME" ;;
  esac
  printf '%s\\n' '{}'
}
`);

    const result = spawnSync('/bin/bash', [script], {
      env: { HOME: root, PATH: '/usr/bin:/bin', BASH_ENV: hook, TMPDIR: scratch,
        ALLOCATIONS: record, STATUS_RECORD: statusRecord, SMOKE_OUTCOME: String(outcome) },
      encoding: 'utf8',
      timeout: 15_000,
    });

    assert.equal(result.error, undefined);
    assert.equal(result.signal, null);
    assert.equal(result.status, outcome === 'SIGTERM' ? 143 : outcome, `${result.stdout}${result.stderr}`);
    assert.equal(readFileSync(statusRecord, 'utf8'), `${outcome}\n`, 'the stubbed smoke command must run once');
    assert.ok(result.stdout.includes('ok    agent report --json'), 'checks before status must have run');
    if (outcome === 0) {
      assert.match(result.stdout, /^ok    status --oneline \(personal:tenant\)$/m);
      assert.match(result.stdout, /^== hub-smoke OK ==$/m);
      assert.doesNotMatch(result.stdout, /^skip\s/m, 'all smoke checks must run');
      assert.equal(result.stderr, '');
    } else {
      if (outcome === EXIT_CODE) assert.match(result.stderr, /synthetic status failure/);
      assert.doesNotMatch(result.stdout, /== hub-smoke (OK|FAILED) ==/);
    }

    const paths = readFileSync(record, 'utf8').trim().split('\n');
    assert.equal(paths.length, 3);
    for (const [index, prefix] of ['locus-hub-smoke.', 'locus-hub-proj.', 'locus-hub-smoke-err.'].entries()) {
      assert.equal(dirname(paths[index]), scratch);
      assert.ok(paths[index].slice(scratch.length + 1).startsWith(prefix));
      assert.equal(existsSync(paths[index]), false, `${prefix} must be removed`);
    }
    assert.deepEqual(readdirSync(scratch), ['keep']);
    assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'sentinel');
  });
}

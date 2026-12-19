// Run: node --test scripts/hub-smoke-concurrent.test.mjs
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import {
  existsSync, lstatSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync,
} from 'node:fs';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';

const script = join(dirname(fileURLToPath(import.meta.url)), 'hub-smoke.sh');

// Use real mktemp and cleanup, but no CLI build, broker or external service.
// Pause at status --oneline, when all three resources have been used.
const hook = `
mktemp() {
  local path
  path="$(command mktemp "$@")" || return
  printf '%s\\n' "$path" >> "$RUN_DIR/allocated"
  printf '%s\\n' "$path"
}
cargo() { :; }
jq() { cat >/dev/null; printf '%s\\n' grant; }
locus() {
  case "$1 \${2:-}" in
    'init --with-samples')
      [[ "$LOCUS_HOME" == "$TMPDIR"/* && -d "$LOCUS_HOME" ]] || return 90
      printf '%s\\n' "$RUN_DIR" > "$LOCUS_HOME/owner" ;;
    'pin personal') printf '%s\\n' "$RUN_DIR" >&2 ;;
    'status --oneline')
      [[ -f .mcp.json ]] || return 91
      printf '%s\\n' "$LOCUS_HOME" "$PWD" "$SMOKE_ERR" > "$RUN_DIR/observed"
      mv "$RUN_DIR/observed" "$RUN_DIR/ready"
      local deadline=$((SECONDS + 20))
      while [[ ! -f "$RUN_DIR/release" ]]; do
        (( SECONDS < deadline )) || return 92
        sleep 0.05
      done
      printf '%s\\n' personal:tenant ;;
    *) printf '%s\\n' '{}' ;;
  esac
}
`;

test('two overlapping hub-smoke runs isolate all temporary resources and clean up independently', async (t) => {
  const root = mkdtempSync('/tmp/locus-hub-concurrent-');
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'shared scratch');
  const home = join(root, 'home');
  const hookPath = join(root, 'hook.sh');
  mkdirSync(scratch);
  mkdirSync(home);
  writeFileSync(hookPath, hook);
  const sentinel = join(scratch, 'keep');
  writeFileSync(sentinel, 'unrelated');

  const runs = [0, 1].map((index) => {
    const dir = join(root, `run-${index}`);
    mkdirSync(dir);
    const finished = new Promise((resolve) => {
      execFile('bash', [script], {
        env: {
          PATH: process.env.PATH, HOME: home, TMPDIR: scratch, BASH_ENV: hookPath,
          RUN_DIR: dir, LOCUS_CONTROL_CAPABILITY: 'synthetic-test-capability',
        },
        timeout: 30_000,
      }, (error, stdout, stderr) => resolve({ error, stdout, stderr }));
    });
    return { dir, finished };
  });

  const ready = (run) => existsSync(join(run.dir, 'ready'));
  const release = (run) => writeFileSync(join(run.dir, 'release'), '');
  const paths = (run, file) => readFileSync(join(run.dir, file), 'utf8').trimEnd().split('\n');
  const assertFinished = async (run) => {
    const result = await run.finished;
    assert.ifError(result.error);
    assert.equal(result.stderr, '');
    assert.match(result.stdout, /^== hub-smoke OK ==$/m);
    assert.doesNotMatch(result.stdout, /^(skip|FAIL)\s/m);
  };
  const assertLive = (run, resources) => {
    const [runHome, project, errorFile] = resources;
    assert.ok(lstatSync(runHome).isDirectory());
    assert.ok(lstatSync(project).isDirectory());
    assert.ok(lstatSync(errorFile).isFile());
    assert.equal(readFileSync(join(runHome, 'owner'), 'utf8').trim(), run.dir);
    assert.deepEqual(JSON.parse(readFileSync(join(project, '.mcp.json'), 'utf8')), {
      mcpServers: { locus: { command: 'locus-mcp', args: [] } },
    });
    assert.equal(readFileSync(errorFile, 'utf8').trim(), run.dir);
  };

  try {
    const deadline = Date.now() + 10_000;
    while (!runs.every(ready) && Date.now() < deadline) await delay(25);
    assert.ok(runs.every(ready), 'both runs must reach the barrier before either can finish');

    const allocations = runs.map((run) => paths(run, 'allocated'));
    for (const [index, run] of runs.entries()) {
      const resources = allocations[index];
      assert.equal(resources.length, 3);
      assert.deepEqual(paths(run, 'ready'), resources, 'each run uses its own allocations');
      const prefixes = ['locus-hub-smoke', 'locus-hub-proj', 'locus-hub-smoke-err'];
      for (const [i, path] of resources.entries()) {
        assert.equal(dirname(path), scratch);
        assert.match(basename(path), new RegExp(`^${prefixes[i]}\\.[A-Za-z0-9]{6}$`));
      }
      assertLive(run, resources);
    }
    assert.equal(new Set(allocations.flat()).size, 6, 'all six live paths must be distinct');

    // Complete one run while its peer is still blocked. Its EXIT trap must
    // remove only its own paths and leave the peer's contents intact.
    release(runs[0]);
    await assertFinished(runs[0]);
    for (const path of allocations[0]) assert.equal(existsSync(path), false, path);
    assertLive(runs[1], allocations[1]);

    release(runs[1]);
    await assertFinished(runs[1]);
    for (const path of allocations[1]) assert.equal(existsSync(path), false, path);
    assert.deepEqual(readdirSync(scratch), ['keep']);
    assert.equal(readFileSync(sentinel, 'utf8'), 'unrelated');
  } finally {
    // Unblock and reap both children even when an assertion fails.
    for (const run of runs) release(run);
    await Promise.all(runs.map((run) => run.finished));
  }
});

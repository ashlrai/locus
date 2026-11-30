// Run offline: node --test scripts/e2e-home-failure.test.mjs
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

test('e2e.sh stops before running the suite when LOCUS_HOME creation fails', (t) => {
  const fixture = mkdtempSync(join(tmpdir(), 'locus-e2e-home-failure-'));
  t.after(() => rmSync(fixture, { recursive: true, force: true }));
  const home = join(fixture, 'home');
  const scratch = join(fixture, 'tmp with spaces');
  const bin = join(fixture, 'bin');
  const calls = join(fixture, 'calls');
  mkdirSync(home);
  mkdirSync(scratch);
  mkdirSync(bin);

  // Satisfy the build preflight without Cargo or compiled binaries.
  writeFileSync(join(bin, 'cargo'), '#!/bin/bash\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'mktemp'), `#!/bin/bash
if [[ $# == 2 && "$1" == -d && "$2" == "$TMPDIR/locus-e2e.XXXXXX" ]]; then
  printf 'home allocation failed\\n' >> "$CALLS"
  exit 73
fi
printf 'unexpected allocation\\n' >> "$CALLS"
exit 1
`, { mode: 0o755 });
  // Catch suite commands and prevent writes if startup continues with an empty home.
  for (const name of ['mkdir', 'locus', 'locus-mcp']) {
    writeFileSync(join(bin, name), `#!/bin/bash
printf '%s\\n' "${name}" >> "$CALLS"
exit 1
`, { mode: 0o755 });
  }

  const script = fileURLToPath(new URL('./e2e.sh', import.meta.url));
  const result = spawnSync('/bin/bash', [script], {
    env: {
      HOME: home, TMPDIR: scratch, PATH: `${bin}:/usr/bin:/bin`, CALLS: calls,
      LOCUS_BIN: join(bin, 'locus'), MCP_BIN: join(bin, 'locus-mcp'),
    },
    encoding: 'utf8',
    timeout: 5_000,
  });

  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 73, 'e2e.sh must propagate the allocation failure');
  assert.match(result.stderr, /FAIL could not create LOCUS_HOME/);
  assert.doesNotMatch(result.stdout, /^==> 2\. |^e2e PASS/m);
  assert.equal(readFileSync(calls, 'utf8'), 'home allocation failed\n');
  assert.deepEqual(readdirSync(scratch), [], 'failed startup must leave TMPDIR empty');
});

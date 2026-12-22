// Run: node --test scripts/dogfood.test.mjs
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';
import { writeSuccessFixture } from './tests/dogfood-success-fixture.mjs';

const script = join(dirname(fileURLToPath(import.meta.url)), 'dogfood.sh');
const scriptsDir = dirname(script);

// Original #482: one combined guide must name every mktemp template of both
// scripts. Exact per-script equality is asserted by the current owner tests below
// and in hub-smoke.test.mjs; this keeps the original superset/non-empty contract.
test('temporary resource guide covers each dogfood and Hub mktemp template', () => {
  const guide = readFileSync(join(scriptsDir, '../docs/dogfood-temporary-resources.md'), 'utf8');
  for (const name of ['dogfood.sh', 'hub-smoke.sh']) {
    const source = readFileSync(join(scriptsDir, name), 'utf8');
    const templates = [...source.matchAll(/\bmktemp\s+(?:-d\s+)?"\$\{TMPDIR:-\/tmp\}\/([^"/]+\.XXXXXX)"/g)]
      .map((match) => match[1]);
    assert.ok(templates.length > 0, `no temporary resource templates found in ${name}`);
    for (const template of templates) {
      assert.ok(guide.includes(`\`${template}`), `${name}: guide missing ${template}`);
    }
  }
});

test('temporary resource guide documents every dogfood script template exactly', () => {
  const source = readFileSync(script, 'utf8');
  const reference = readFileSync(join(dirname(script), '..', 'docs', 'dogfood-temporary-resources.md'), 'utf8');
  const templates = [...source.matchAll(/mktemp -d "\$\{TMPDIR:-\/tmp\}\/([^"/]+)"/g)]
    .map((match) => match[1]).sort();
  const documented = [...reference.matchAll(/\| `(locus-[\w.-]+\.XXXXXX)` \|/g)]
    .map((match) => match[1]).sort();
  assert.deepEqual(templates, [
    'locus-dogfood.XXXXXX',
    'locus-mt-dogfood.XXXXXX',
    'locus-sandbox-dogfood.XXXXXX',
  ]);
  assert.deepEqual(documented, templates);
});

test('probe guide tracks each allocation and its readiness contract', () => {
  const source = readFileSync(script, 'utf8');
  const guide = readFileSync(join(dirname(script), '..', 'docs', 'dogfood-probe-isolation.md'), 'utf8');
  const templates = [...source.matchAll(/mktemp -d "\$\{TMPDIR:-\/tmp\}\/([^"/]+)"/g)]
    .map((match) => match[1]).sort();
  const rows = [...guide.matchAll(/^\| `(locus-[\w.-]+\.XXXXXX)` \| [^|\n]+ \| [^|\n]+ \|$/gm)]
    .map((match) => match[1]).sort();
  assert.deepEqual(rows, templates);
  for (const [template, facts] of [
    ['locus-dogfood.XXXXXX', ['quickstart', 'agent setup', 'doctor', 'forensics', 'session', 'readiness']],
    ['locus-sandbox-dogfood.XXXXXX', ['fixture', 'sandbox-exec', 'unsupported-backend', 'blocks readiness']],
    ['locus-mt-dogfood.XXXXXX', ['DOGFOOD_MT=1', 'mints', '401', '200', 'revokes']],
  ]) {
    const row = guide.split('\n').find((line) => line.startsWith(`| \`${template}\` |`));
    for (const fact of facts) assert.ok(row.includes(fact), `${template}: missing ${fact}`);
  }
  for (const fact of ['DOGFOOD_USE_REAL_HOME=1', 'DOGFOOD_HOME', 'DOGFOOD_PACK',
    'DOGFOOD_SKIP_HUB_SMOKE=1', 'hub-smoke.sh', 'uncatchable']) {
    assert.ok(guide.includes(fact), `guide missing ${fact}`);
  }
});

test('probe guide covers both traps and the grant lifecycle', () => {
  const source = readFileSync(script, 'utf8');
  const guide = readFileSync(join(dirname(script), '..', 'docs', 'dogfood-probe-isolation.md'), 'utf8');
  const sandbox = source.slice(source.indexOf('sandbox_attestation() {'), source.indexOf('mt_grant_probe() {'));
  const multiTenant = source.slice(source.indexOf('mt_grant_probe() {'), source.indexOf('# Allow the probe functions'));
  assert.match(sandbox, /sandbox_cleanup_root="\$probe_root"[\s\S]*trap 'rm -rf "\$sandbox_cleanup_root"' EXIT/);
  assert.match(multiTenant, /kill "\$mt_pid"[\s\S]*wait "\$mt_pid"[\s\S]*cd \/[\s\S]*rm -rf "\$probe_root"[\s\S]*trap 'mt_cleanup' EXIT/);
  for (const fact of ['locus-sandbox-dogfood.XXXXXX', 'locus-mt-dogfood.XXXXXX',
    'before entering its subshell', 'inside its subshell', 'not** in its exit trap',
    'uncatchable termination', 'failed removal']) {
    assert.ok(guide.includes(fact), `cleanup guide missing ${fact}`);
  }
});

test('probe isolation guide cites the probe functions and their root lifecycle', () => {
  const source = readFileSync(script, 'utf8');
  const guide = readFileSync(join(dirname(script), '..', 'docs', 'dogfood-probe-isolation.md'), 'utf8');
  const probeTemplates = [...source.matchAll(/mktemp -d "\$\{TMPDIR:-\/tmp\}\/(locus-(?:sandbox|mt)-dogfood\.XXXXXX)"/g)]
    .map((match) => match[1]).sort();
  assert.deepEqual(probeTemplates, ['locus-mt-dogfood.XXXXXX', 'locus-sandbox-dogfood.XXXXXX']);
  for (const fact of ['sandbox_attestation()', 'mt_grant_probe()', 'mt_cleanup()',
    'sandbox_cleanup_root', ...probeTemplates, 'LOCUS_HOME', 'LOCUS_SESSION_ID',
    'subshell', 'EXIT', 'mktemp', 'DOGFOOD_MT=1', 'DOGFOOD READY']) {
    assert.ok(guide.includes(fact), `isolation guide missing ${fact}`);
  }
});

test('sandbox probe removes its root after a missing binding failure', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-sandbox-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'temporary directory with spaces and $metacharacters');
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'preserve');
  const probe = join(root, 'probe');
  const harness = String.raw`
source "$1"
locus() {
  if [[ "$1" == init ]]; then
    printf '%s\n' "$PWD" > "$PROBE_FILE"
    mkdir -p "$LOCUS_HOME"
    touch "$LOCUS_HOME/sentinel"
  fi
}
sandbox_attestation
`;
  const result = spawnSync('bash', ['-c', harness, 'dogfood-test', script], {
    cwd: root,
    env: { ...process.env, TMPDIR: scratch, PROBE_FILE: probe },
    encoding: 'utf8',
  });
  assert.equal(result.signal, null);
  assert.equal(result.status, 1);
  assert.match(result.stderr, /sandbox probe binding missing/);
  const probeRoot = dirname(readFileSync(probe, 'utf8').trim());
  assert.match(probeRoot, /\/locus-sandbox-dogfood\.[^/]+$/);
  assert.equal(dirname(probeRoot), scratch);
  assert.equal(existsSync(probeRoot), false);
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
});

// The mktemp shim records the template sandbox_attestation passes and redirects
// anything outside $CONTROLLED into it, so the fallback case never touches /tmp.
function sandboxRootSelection(t, tmpdirEnv) {
  const root = mkdtempSync(join(tmpdir(), 'locus-sandbox-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const controlled = join(root, 'controlled');
  mkdirSync(controlled);
  const template = join(root, 'template');
  const created = join(root, 'created');
  // Plain strings, not String.raw: the shim needs bash's ${...} expansions.
  const harness = [
    'source "$1"',
    'mktemp() {',
    '  local last="${!#}" args=("$@") path',
    '  printf \'%s\\n\' "$last" > "$TEMPLATE_FILE"',
    '  [[ "$last" == "$CONTROLLED"/* ]] || args[$(($# - 1))]="$CONTROLLED/${last##*/}"',
    '  path="$(command mktemp "${args[@]}")" || return',
    '  printf \'%s\\n\' "$path" > "$CREATED_FILE"',
    '  printf \'%s\\n\' "$path"',
    '}',
    'locus() { return 0; }',
    'sandbox_attestation',
  ].join('\n');
  const env = { ...process.env, CONTROLLED: controlled, TEMPLATE_FILE: template, CREATED_FILE: created };
  delete env.TMPDIR;
  Object.assign(env, tmpdirEnv(controlled));
  const result = spawnSync('bash', ['-c', harness, 'dogfood-test', script], { cwd: root, env, encoding: 'utf8' });
  assert.equal(result.signal, null);
  assert.equal(result.status, 1, 'stubbed probe stops at the missing binding');
  return {
    controlled,
    template: readFileSync(template, 'utf8').trim(),
    created: readFileSync(created, 'utf8').trim(),
    left: readdirSync(controlled),
  };
}

test('sandbox probe root is created under a dedicated TMPDIR and removed', (t) => {
  const { controlled, template, created, left } = sandboxRootSelection(t, (dir) => ({ TMPDIR: dir }));
  assert.equal(template, `${controlled}/locus-sandbox-dogfood.XXXXXX`);
  assert.equal(dirname(created), controlled);
  assert.match(basename(created), /^locus-sandbox-dogfood\.[A-Za-z0-9]{6}$/);
  assert.deepEqual(left, []);
});

test('successful sandbox probe uses the complete spaced TMPDIR path', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-sandbox-spaces-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'temporary  directory with spaces');
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'preserve');
  const args = join(root, 'args');
  const observed = join(root, 'observed');
  const harness = String.raw`
source "$1"
mktemp() {
  printf '%s\n' "$#" "$@" > "$ARGS_FILE"
  command mktemp "$@"
}
uname() { printf 'Darwin\n'; }
locus() {
  case "$1" in
    init)
      [[ "$LOCUS_HOME" == "$TMPDIR"/locus-sandbox-dogfood.*/home &&
         "$PWD" == "${'$'}{LOCUS_HOME%/home}/project" && -d "$PWD" ]] || return 41
      printf '%s\n' "${'$'}{LOCUS_HOME%/home}" > "$OBSERVED_FILE" ;;
    binding) mkdir -p "$LOCUS_HOME/bindings"; touch "$LOCUS_HOME/bindings/sandbox-probe.toml" ;;
    pin) ;;
    exec) printf '%s\n' '{"id":2,"result":{"tools":[]}}' '{"id":3,"result":{"isError":false,"content":[{"text":"{\"isError\":false,\"content\":[{\"text\":\"sandboxed=1 backend=sandbox-exec\"}]}"}]}}' ;;
    *) return 42 ;;
  esac
}
MCP_BIN=fixture
sandbox_attestation
`;
  const result = spawnSync('bash', ['-c', harness, 'dogfood-test', script], {
    cwd: root,
    env: { ...process.env, TMPDIR: scratch, ARGS_FILE: args, OBSERVED_FILE: observed },
    encoding: 'utf8',
  });
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(readFileSync(args, 'utf8').trim().split('\n'),
    ['2', '-d', `${scratch}/locus-sandbox-dogfood.XXXXXX`]);
  const probeRoot = readFileSync(observed, 'utf8').trim();
  assert.equal(dirname(probeRoot), scratch);
  assert.match(basename(probeRoot), /^locus-sandbox-dogfood\.[A-Za-z0-9]{6}$/);
  assert.equal(existsSync(probeRoot), false);
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
});

test('sandbox probe root stays directly beneath an explicit TMPDIR written with a trailing slash', (t) => {
  const { controlled, template, created, left } = sandboxRootSelection(t, (dir) => ({ TMPDIR: `${dir}/` }));
  assert.equal(template, `${controlled}//locus-sandbox-dogfood.XXXXXX`);
  assert.equal(resolve(dirname(created)), controlled);
  assert.match(basename(created), /^locus-sandbox-dogfood\.[A-Za-z0-9]{6}$/);
  assert.deepEqual(left, []);
});

for (const [label, tmpdirEnv] of [['unset', () => ({})], ['empty', () => ({ TMPDIR: '' })]]) {
  test(`sandbox probe root falls back to /tmp when TMPDIR is ${label}`, (t) => {
    const { template, left } = sandboxRootSelection(t, tmpdirEnv);
    assert.equal(template, '/tmp/locus-sandbox-dogfood.XXXXXX');
    assert.deepEqual(left, []);
  });
}

test('sandbox probe stops when its temporary directory cannot be allocated', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-sandbox-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const probe = join(root, 'probe');
  const harness = String.raw`
source "$1"
locus() { touch "$PROBE_FILE"; }
# Match the production caller, which disables errexit for this probe.
set +e
sandbox_attestation
exit "$?"
`;
  const result = spawnSync('bash', ['-c', harness, 'dogfood-test', script], {
    cwd: root,
    env: { ...process.env, TMPDIR: join(root, 'missing'), PROBE_FILE: probe },
    encoding: 'utf8',
  });
  assert.equal(result.signal, null);
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /mktemp/);
  assert.equal(existsSync(probe), false);
});

test('two concurrent sandbox probes hold distinct live probe_root directories under a spaced TMPDIR', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-sandbox-threads-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'temporary directory with spaces and $metacharacters');
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'preserve');
  const roots = join(root, 'roots');
  const bothAlive = join(root, 'both-alive');
  // Two sandbox probes run concurrently. Each init stub records LOCUS_HOME
  // (whose parent is the probe_root; the sandbox probe does not cd) then
  // parks until RELEASE appears, so the parent can prove both roots exist at
  // the same time before releasing them. Each probe then fails at init and
  // its EXIT trap removes only its own root.
  const harness = String.raw`
source "$1"
locus() {
  [[ "$1" == init ]] || return 1
  [[ "$LOCUS_HOME" == "$TMPDIR"/locus-sandbox-dogfood.*/home ]] || exit 44
  mkdir -p "$LOCUS_HOME"
  [[ -d "$LOCUS_HOME/.." ]] || exit 44
  printf '%s\n' "$LOCUS_HOME" > "$REC_FILE"
  local n=0
  while [[ ! -f "$RELEASE" && $n -lt 400 ]]; do
    sleep 0.05
    n=$((n + 1))
  done
  return 1
}
( REC_FILE="$R1"; sandbox_attestation ) & p1=$!
( REC_FILE="$R2"; sandbox_attestation ) & p2=$!
n=0
while [[ $n -lt 400 ]] && [[ ! -s "$R1" || ! -s "$R2" ]]; do
  sleep 0.05
  n=$((n + 1))
done
r1=""
r2=""
if [[ -s "$R1" ]]; then r1="$(cat "$R1")"; fi
if [[ -s "$R2" ]]; then r2="$(cat "$R2")"; fi
printf '%s\n%s\n' "$r1" "$r2" > "$ROOTS_FILE"
if [[ -n "$r1" && -n "$r2" && -d "$r1/.." && -d "$r2/.." && "$r1" != "$r2" ]]; then
  touch "$BOTH_ALIVE"
fi
touch "$RELEASE"
s1=0
s2=0
wait "$p1" || s1=$?
wait "$p2" || s2=$?
[[ -f "$BOTH_ALIVE" ]] || exit 45
[[ $s1 -eq 1 && $s2 -eq 1 ]] || exit 46
[[ ! -e "$r1/.." && ! -e "$r2/.." ]] || exit 47
`;
  const result = spawnSync('bash', ['-c', harness, 'dogfood-test', script], {
    cwd: root,
    env: { ...process.env, TMPDIR: scratch, R1: join(root, 'rec-1'), R2: join(root, 'rec-2'),
      RELEASE: join(root, 'release'), ROOTS_FILE: roots, BOTH_ALIVE: bothAlive },
    encoding: 'utf8',
    timeout: 30_000,
  });
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 0, `concurrent sandbox probe harness failed: ${result.stderr}`);
  assert.equal(existsSync(bothAlive), true,
    'both sandbox probe roots must exist at the same time and have different paths');
  const [first, second] = readFileSync(roots, 'utf8').trim().split('\n').map((home) => dirname(home));
  assert.notEqual(first, second);
  for (const probeRoot of [first, second]) {
    assert.match(probeRoot, /\/locus-sandbox-dogfood\.[^/]+$/);
    assert.equal(dirname(probeRoot), scratch);
    assert.equal(existsSync(probeRoot), false, `removed on probe exit: ${probeRoot}`);
  }
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
});

test('isolated dogfood home is created under a custom TMPDIR and removed on exit', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'temporary directory with spaces and $metacharacters');
  const fixtureRoot = join(root, 'fixture');
  const bin = join(fixtureRoot, 'target', 'debug');
  mkdirSync(scratch);
  mkdirSync(bin, { recursive: true });
  mkdirSync(join(fixtureRoot, 'scripts'));
  writeFileSync(join(scratch, 'keep'), 'preserve');
  writeFileSync(join(fixtureRoot, 'scripts', 'dogfood.sh'), readFileSync(script));
  writeFileSync(join(bin, 'cargo'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'locus-mcp'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'locus'), `#!/bin/bash
case "$1" in
  init)
    [[ -d "$LOCUS_HOME" && "\${LOCUS_HOME%/*}" == "$TMPDIR" ]] || exit 89
    printf '%s\\n' "$LOCUS_HOME" > "$PROBE_FILE"
    [[ "$PWD" == "$LOCUS_HOME/project" ]] || exit 90
    printf 'usable' > "$LOCUS_HOME/sentinel"
    ;;
  binding)
    [[ "$(cat "$LOCUS_HOME/sentinel")" == usable ]] || exit 91
    ;;
  --version) printf 'fixture\\n' ;;
  quickstart) exit 42 ;;
  *) exit 92 ;;
esac
`, { mode: 0o755 });
  const probe = join(root, 'probe');
  const result = spawnSync('bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
    cwd: root,
    env: {
      ...process.env,
      TMPDIR: scratch,
      PROBE_FILE: probe,
      DOGFOOD_HOME: '',
      DOGFOOD_USE_REAL_HOME: '0',
      DOGFOOD_SELF_TEST: '0',
    },
    encoding: 'utf8',
  });

  assert.equal(result.signal, null);
  assert.equal(result.status, 42, 'dogfood should reach the controlled quickstart failure');
  const home = readFileSync(probe, 'utf8').trim();
  assert.match(home, /\/locus-dogfood\.[^/]+$/);
  assert.equal(dirname(home), scratch);
  assert.equal(existsSync(home), false);
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
});

test('dogfood cleanup treats spaces and shell glob characters in TMPDIR literally', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-literal-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, "temporary * [a] 'quoted' directory");
  const neighbor = join(root, "temporary match a 'quoted' directory");
  const bin = join(root, 'fixture', 'target', 'debug');
  const fixtureScript = join(root, 'fixture', 'scripts', 'dogfood.sh');
  mkdirSync(scratch);
  mkdirSync(neighbor);
  mkdirSync(bin, { recursive: true });
  mkdirSync(dirname(fixtureScript));
  writeFileSync(join(scratch, 'keep'), 'scratch');
  writeFileSync(join(neighbor, 'keep'), 'neighbor');
  writeFileSync(fixtureScript, readFileSync(script));
  writeFileSync(join(bin, 'cargo'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'locus-mcp'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'locus'), `#!/bin/bash
case "$1" in
  init)
    [[ -d "$LOCUS_HOME" && "\${LOCUS_HOME%/*}" == "$TMPDIR" ]] || exit 89
    printf '%s\\n' "$LOCUS_HOME" > "$PROBE_FILE"
    touch "$LOCUS_HOME/sentinel" ;;
  binding) [[ -f "$LOCUS_HOME/sentinel" ]] || exit 90 ;;
  --version) ;;
  quickstart) exit 42 ;;
  *) exit 91 ;;
esac
`, { mode: 0o755 });
  const probe = join(root, 'probe');
  const result = spawnSync('bash', [fixtureScript], {
    cwd: root,
    env: { PATH: process.env.PATH, HOME: process.env.HOME, TMPDIR: scratch, PROBE_FILE: probe },
    encoding: 'utf8',
  });

  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 42, 'dogfood should reach the controlled quickstart failure');
  const home = readFileSync(probe, 'utf8').trim();
  assert.equal(dirname(home), scratch);
  assert.match(home, /\/locus-dogfood\.[^/]+$/);
  assert.equal(existsSync(home), false);
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'scratch');
  assert.equal(readFileSync(join(neighbor, 'keep'), 'utf8'), 'neighbor');
});

// The mktemp stub records the template the script mainline passes and
// redirects anything outside $CONTROLLED into it, so the fallback cases
// never touch /tmp. It lives in the fixture's target/debug, which dogfood.sh
// prepends to PATH.
function dogfoodHomeRootSelection(t, tmpdirEnv) {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-select-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const controlled = join(root, 'controlled');
  const fixtureRoot = join(root, 'fixture');
  const bin = join(fixtureRoot, 'target', 'debug');
  mkdirSync(controlled);
  mkdirSync(bin, { recursive: true });
  mkdirSync(join(fixtureRoot, 'scripts'));
  writeFileSync(join(fixtureRoot, 'scripts', 'dogfood.sh'), readFileSync(script));
  writeFileSync(join(bin, 'cargo'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'locus-mcp'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'mktemp'), `#!/usr/bin/env bash
last="\${!#}"
printf '%s\\n' "$last" >> "$MKTEMP_LOG"
args=("$@")
[[ "$last" == "$CONTROLLED"/* ]] || args[$(($# - 1))]="$CONTROLLED/\${last##*/}"
path="$(PATH=/usr/bin:/bin command mktemp "\${args[@]}")" || exit
printf '%s\\n' "$path" >> "$CREATED_LOG"
printf '%s\\n' "$path"
`, { mode: 0o755 });
  writeFileSync(join(bin, 'locus'), `#!/bin/bash
case "$1" in
  init) printf '%s\\n' "$LOCUS_HOME" > "$PROBE_FILE" ;;
  quickstart) exit 42 ;;
esac
`, { mode: 0o755 });
  const templates = join(root, 'templates');
  const created = join(root, 'created');
  const probe = join(root, 'probe');
  const env = { PATH: process.env.PATH, HOME: process.env.HOME, CONTROLLED: controlled,
    MKTEMP_LOG: templates, CREATED_LOG: created, PROBE_FILE: probe };
  Object.assign(env, tmpdirEnv(controlled));
  const result = spawnSync('bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
    cwd: root, env, encoding: 'utf8',
  });
  assert.equal(result.signal, null);
  assert.equal(result.status, 42, 'dogfood should reach the controlled quickstart failure');
  return {
    controlled,
    templates: readFileSync(templates, 'utf8').trim().split('\n'),
    created: readFileSync(created, 'utf8').trim(),
    home: readFileSync(probe, 'utf8').trim(),
    left: readdirSync(controlled),
  };
}

test('dogfood home root is selected and created under an explicit TMPDIR', (t) => {
  const { controlled, templates, created, home, left } = dogfoodHomeRootSelection(t, (dir) => ({ TMPDIR: dir }));
  assert.deepEqual(templates, [`${controlled}/locus-dogfood.XXXXXX`]);
  assert.equal(dirname(created), controlled);
  assert.match(basename(created), /^locus-dogfood\.[A-Za-z0-9]{6}$/);
  assert.equal(home, created);
  assert.equal(existsSync(created), false);
  assert.deepEqual(left, []);
});

test('dogfood home root stays directly beneath an explicit TMPDIR written with a trailing slash', (t) => {
  const { controlled, templates, created, home, left } = dogfoodHomeRootSelection(t, (dir) => ({ TMPDIR: `${dir}/` }));
  assert.deepEqual(templates, [`${controlled}//locus-dogfood.XXXXXX`]);
  assert.equal(resolve(dirname(created)), controlled);
  assert.match(basename(created), /^locus-dogfood\.[A-Za-z0-9]{6}$/);
  assert.equal(home, created);
  assert.equal(existsSync(created), false);
  assert.deepEqual(left, []);
});

for (const [label, tmpdirEnv] of [['unset', () => ({})], ['empty', () => ({ TMPDIR: '' })]]) {
  test(`dogfood home root falls back to /tmp when TMPDIR is ${label}`, (t) => {
    const { controlled, templates, created, home, left } = dogfoodHomeRootSelection(t, tmpdirEnv);
    assert.deepEqual(templates, ['/tmp/locus-dogfood.XXXXXX']);
    assert.equal(dirname(created), controlled);
    assert.match(basename(created), /^locus-dogfood\.[A-Za-z0-9]{6}$/);
    assert.equal(home, created);
    assert.equal(existsSync(created), false);
    assert.deepEqual(left, []);
  });
}

test('successful dogfood run ignores an inherited DOGFOOD_HOME and leaves it intact', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-inherited-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'tmp');
  const inherited = join(root, 'caller-owned');
  mkdirSync(scratch);
  mkdirSync(inherited);
  writeFileSync(join(inherited, 'keep'), 'preserve');
  const fixtureRoot = writeSuccessFixture(root);

  const probe = join(root, 'probe');
  const result = spawnSync('bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
    cwd: root,
    env: { PATH: process.env.PATH, HOME: process.env.HOME, TMPDIR: scratch, PROBE_FILE: probe,
      FIXTURE_ROOT: root, DOGFOOD_HOME: inherited },
    encoding: 'utf8',
  });
  assert.equal(result.status, 0);
  assert.match(result.stdout, /DOGFOOD READY/);
  const home = readFileSync(probe, 'utf8').trim();
  assert.notEqual(home, inherited);
  assert.equal(dirname(home), scratch);
  assert.deepEqual(readdirSync(scratch), []);
  assert.equal(readFileSync(join(inherited, 'keep'), 'utf8'), 'preserve');
});

test('two dogfood invocations create distinct homes and each removes its own', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-distinct-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'tmp');
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'preserve');
  const fixtureRoot = writeSuccessFixture(root);

  const homes = [1, 2].map((n) => {
    const probe = join(root, `probe-${n}`);
    const result = spawnSync('bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
      cwd: root,
      env: { PATH: process.env.PATH, HOME: process.env.HOME, TMPDIR: scratch, PROBE_FILE: probe,
        FIXTURE_ROOT: root },
      encoding: 'utf8',
    });
    assert.equal(result.signal, null);
    assert.equal(result.status, 0, `run ${n} must succeed`);
    assert.match(result.stdout, /DOGFOOD READY/);
    return readFileSync(probe, 'utf8').trim();
  });

  assert.notEqual(homes[0], homes[1], 'each invocation must get its own DOGFOOD_HOME');
  for (const home of homes) {
    assert.match(home, /\/locus-dogfood\.[^/]+$/);
    assert.equal(dirname(home), scratch);
    assert.equal(existsSync(home), false, `removed on exit: ${home}`);
  }
  assert.deepEqual(readdirSync(scratch), ['keep']);
});

test('dogfood home root is created under a supplied TMPDIR with private permissions', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-perms-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'temporary directory with spaces and $metacharacters');
  const fixtureRoot = join(root, 'fixture');
  const bin = join(fixtureRoot, 'target', 'debug');
  mkdirSync(scratch);
  mkdirSync(bin, { recursive: true });
  mkdirSync(join(fixtureRoot, 'scripts'));
  writeFileSync(join(scratch, 'keep'), 'preserve');
  writeFileSync(join(fixtureRoot, 'scripts', 'dogfood.sh'), readFileSync(script));
  writeFileSync(join(bin, 'cargo'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'locus-mcp'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'locus'), `#!/bin/bash
case "$1" in
  init)
    [[ -d "$LOCUS_HOME" && "\${LOCUS_HOME%/*}" == "$TMPDIR" ]] || exit 89
    [[ "$PWD" == "$LOCUS_HOME/project" ]] || exit 90
    printf '%s\\n' "$LOCUS_HOME" > "$PROBE_FILE"
    if [[ "$(uname -s)" == Darwin ]]; then
      stat -f %Lp "$LOCUS_HOME" > "$MODE_FILE"
    else
      stat -c %a "$LOCUS_HOME" > "$MODE_FILE"
    fi
    printf 'usable' > "$LOCUS_HOME/sentinel"
    ;;
  binding)
    [[ "$(cat "$LOCUS_HOME/sentinel")" == usable ]] || exit 91
    ;;
  --version) ;;
  quickstart) exit 42 ;;
  *) exit 92 ;;
esac
`, { mode: 0o755 });
  const probe = join(root, 'probe');
  const modeFile = join(root, 'mode');
  const result = spawnSync('bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
    cwd: root,
    env: { PATH: process.env.PATH, HOME: process.env.HOME, TMPDIR: scratch,
      PROBE_FILE: probe, MODE_FILE: modeFile },
    encoding: 'utf8',
  });

  assert.equal(result.signal, null);
  assert.equal(result.status, 42, 'dogfood should reach the controlled quickstart failure');
  const home = readFileSync(probe, 'utf8').trim();
  assert.match(home, /\/locus-dogfood\.[^/]+$/);
  assert.equal(dirname(home), scratch);
  assert.equal(readFileSync(modeFile, 'utf8').trim(), '700',
    'mktemp -d must allocate the dogfood home with owner-only permissions');
  assert.equal(existsSync(home), false);
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
});

test('real-home mode selects no temporary root and preserves the supplied DOGFOOD_HOME', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-real-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'temporary directory with spaces and $metacharacters');
  const callerHome = join(root, 'caller home');
  mkdirSync(scratch);
  mkdirSync(callerHome);
  writeFileSync(join(scratch, 'keep'), 'preserve');
  writeFileSync(join(callerHome, 'keep'), 'preserve');
  const fixtureRoot = writeSuccessFixture(root);
  const locusBin = join(fixtureRoot, 'target', 'debug', 'locus');
  const stub = readFileSync(locusBin, 'utf8').replace(
    "'forensics export') printf '{}\\n' > \"$4\" ;;",
    "'forensics export') printf '%s\\n' \"$LOCUS_HOME\" > \"$HOME_RECORD\"; printf '{}\\n' > \"$4\" ;;");
  assert.notEqual(stub, readFileSync(locusBin, 'utf8'), 'fixture must be patched');
  writeFileSync(locusBin, stub, { mode: 0o755 });

  const probe = join(root, 'probe');
  const record = join(root, 'home-record');
  const result = spawnSync('bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
    cwd: root,
    env: { PATH: process.env.PATH, HOME: process.env.HOME, TMPDIR: scratch,
      PROBE_FILE: probe, FIXTURE_ROOT: root, HOME_RECORD: record,
      DOGFOOD_USE_REAL_HOME: '1', DOGFOOD_HOME: callerHome, DOGFOOD_PACK: join(root, 'pack.json') },
    encoding: 'utf8',
  });

  assert.equal(result.signal, null);
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /using real LOCUS_HOME/);
  assert.match(result.stdout, /DOGFOOD READY/);
  assert.equal(readFileSync(record, 'utf8').trim(), callerHome,
    'real mode must run against the supplied DOGFOOD_HOME, not an allocated root');
  assert.equal(existsSync(probe), false, 'isolated-home probe path never ran');
  assert.deepEqual(readdirSync(scratch), ['keep'],
    'no locus-dogfood.* root is allocated under TMPDIR in real-home mode');
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
  assert.equal(readFileSync(join(callerHome, 'keep'), 'utf8'), 'preserve',
    'caller-owned home must survive the exit trap');
});

test('project setup failure removes the allocated dogfood home before initialization', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-setup-failure-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'isolated temporary parent');
  const fixtureRoot = join(root, 'fixture');
  const bin = join(fixtureRoot, 'target', 'debug');
  mkdirSync(scratch);
  mkdirSync(bin, { recursive: true });
  mkdirSync(join(fixtureRoot, 'scripts'));
  writeFileSync(join(scratch, 'keep'), 'preserve');
  writeFileSync(join(fixtureRoot, 'scripts', 'dogfood.sh'), readFileSync(script));
  writeFileSync(join(bin, 'cargo'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'locus-mcp'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'locus'), '#!/bin/sh\ntouch "$LOCUS_CALLED"\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'mkdir'), `#!/bin/bash
[[ "$1" == -p && "$2" == "$TMPDIR"/locus-dogfood.*/project ]] || exit 89
home="${'$'}{2%/project}"
[[ -d "$home" ]] || exit 90
printf '%s\\n' "$home" > "$PROBE_FILE"
touch "$home/sentinel"
exit 42
`, { mode: 0o755 });
  const probe = join(root, 'probe');
  const locusCalled = join(root, 'locus-called');
  const result = spawnSync('bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
    cwd: root,
    env: { PATH: process.env.PATH, HOME: process.env.HOME, TMPDIR: scratch, PROBE_FILE: probe, LOCUS_CALLED: locusCalled },
    encoding: 'utf8',
  });

  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 42, 'dogfood should propagate the injected project setup failure');
  const home = readFileSync(probe, 'utf8').trim();
  assert.match(home, /\/locus-dogfood\.[^/]+$/);
  assert.equal(dirname(home), scratch);
  assert.equal(existsSync(home), false);
  assert.equal(existsSync(locusCalled), false, 'Locus must not run after project setup fails');
  assert.doesNotMatch(result.stdout, /DOGFOOD READY/);
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
});

test('initialization failure removes only the allocated dogfood home', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'temporary directory with spaces and $metacharacters');
  const existingHome = join(root, 'existing home');
  const fixtureRoot = join(root, 'fixture');
  const bin = join(fixtureRoot, 'target', 'debug');
  mkdirSync(scratch);
  mkdirSync(existingHome);
  mkdirSync(bin, { recursive: true });
  mkdirSync(join(fixtureRoot, 'scripts'));
  writeFileSync(join(existingHome, 'keep'), 'preserve');
  writeFileSync(join(scratch, 'keep'), 'preserve');
  writeFileSync(join(fixtureRoot, 'scripts', 'dogfood.sh'), readFileSync(script));
  writeFileSync(join(bin, 'cargo'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'locus-mcp'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'locus'), `#!/bin/bash
[[ "$1" == init && -d "$LOCUS_HOME" && "\${LOCUS_HOME%/*}" == "$TMPDIR" ]] || exit 89
[[ "$PWD" == "$LOCUS_HOME/project" ]] || exit 90
printf '%s\\n' "$LOCUS_HOME" > "$PROBE_FILE"
touch "$LOCUS_HOME/sentinel"
exit 42
`, { mode: 0o755 });
  const probe = join(root, 'probe');
  const result = spawnSync('bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
    cwd: root,
    env: {
      PATH: process.env.PATH,
      HOME: process.env.HOME,
      TMPDIR: scratch,
      PROBE_FILE: probe,
      DOGFOOD_HOME: existingHome,
      DOGFOOD_USE_REAL_HOME: '0',
    },
    encoding: 'utf8',
  });

  assert.equal(result.signal, null);
  assert.equal(result.status, 42, 'dogfood should reach the controlled initialization failure');
  const home = readFileSync(probe, 'utf8').trim();
  assert.match(home, /\/locus-dogfood\.[^/]+$/);
  assert.equal(dirname(home), scratch);
  assert.equal(existsSync(home), false);
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
  assert.equal(readFileSync(join(existingHome, 'keep'), 'utf8'), 'preserve');
});

for (const [prerequisite, expectedCalls] of [
  ['init', ['init']],
  ['binding', ['init', 'binding']],
  ['quickstart', ['init', 'binding', '--version', 'quickstart']],
]) {
  test(`dogfood reports a failing ${prerequisite} prerequisite and cleans up offline`, (t) => {
    const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-prerequisite-'));
    t.after(() => rmSync(root, { recursive: true, force: true }));
    const scratch = join(root, 'temporary parent with spaces');
    const home = join(root, 'home');
    const fixtureRoot = join(root, 'fixture');
    const bin = join(fixtureRoot, 'target', 'debug');
    const fixtureScript = join(fixtureRoot, 'scripts', 'dogfood.sh');
    mkdirSync(scratch);
    mkdirSync(home);
    mkdirSync(bin, { recursive: true });
    mkdirSync(dirname(fixtureScript));
    writeFileSync(join(scratch, 'keep'), 'preserve');
    writeFileSync(fixtureScript, readFileSync(script));
    writeFileSync(join(bin, 'cargo'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
    // jq is only checked for existence before these prerequisites. Any actual
    // invocation or MCP execution here is unexpected; no installed tools run.
    for (const command of ['jq', 'locus-mcp']) {
      writeFileSync(join(bin, command), '#!/bin/sh\nexit 91\n', { mode: 0o755 });
    }
    writeFileSync(join(bin, 'locus'), `#!/bin/bash
printf '%s\\n' "$1" >> "$CALLS_FILE"
case "$1" in
  init)
    [[ -d "$LOCUS_HOME/project" && "$PWD" == "$LOCUS_HOME/project" ]] || exit 89
    printf '%s\\n' "$LOCUS_HOME" > "$PROBE_FILE"
    touch "$LOCUS_HOME/sentinel" ;;
  binding) [[ "$2 $3" == 'add dogfood' ]] || exit 90 ;;
  --version|quickstart) ;;
  *) exit 91 ;;
esac
if [[ "$1" == "$FAIL_COMMAND" ]]; then
  printf 'injected %s prerequisite failure\\n' "$1" >&2
  exit 42
fi
`, { mode: 0o755 });
    const probe = join(root, 'probe');
    const calls = join(root, 'calls');
    const result = spawnSync('bash', [fixtureScript], {
      cwd: root,
      env: { PATH: '/usr/bin:/bin', HOME: home, TMPDIR: scratch,
        FAIL_COMMAND: prerequisite, PROBE_FILE: probe, CALLS_FILE: calls },
      encoding: 'utf8',
      timeout: 10_000,
    });

    assert.ifError(result.error);
    assert.equal(result.signal, null);
    assert.equal(result.status, 42, 'the prerequisite failure must propagate');
    assert.match(result.stderr, new RegExp(`injected ${prerequisite} prerequisite failure`));
    assert.doesNotMatch(result.stdout, /DOGFOOD READY/);
    assert.deepEqual(readFileSync(calls, 'utf8').trim().split('\n'), expectedCalls,
      'the script must stop at the failing prerequisite');
    const allocated = readFileSync(probe, 'utf8').trim();
    assert.equal(dirname(allocated), scratch);
    assert.match(basename(allocated), /^locus-dogfood\.[A-Za-z0-9]{6}$/);
    assert.equal(existsSync(allocated), false, 'cleanup must remove the populated home');
    assert.deepEqual(readdirSync(scratch), ['keep']);
    assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
  });
}

test('sandbox probe failure exits nonzero and removes both temporary roots offline', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-sandbox-failure-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'temporary parent with spaces');
  const home = join(root, 'home');
  const fixtureRoot = join(root, 'fixture');
  const bin = join(fixtureRoot, 'target', 'debug');
  const fixtureScript = join(fixtureRoot, 'scripts', 'dogfood.sh');
  mkdirSync(scratch);
  mkdirSync(home);
  mkdirSync(bin, { recursive: true });
  mkdirSync(dirname(fixtureScript));
  writeFileSync(join(scratch, 'keep'), 'preserve');
  writeFileSync(fixtureScript, readFileSync(script));
  writeFileSync(join(bin, 'cargo'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  // A failed sandbox probe in step 1b must stop before jq parsing or MCP exec.
  for (const command of ['jq', 'locus-mcp']) {
    writeFileSync(join(bin, command), '#!/bin/sh\nexit 91\n', { mode: 0o755 });
  }
  writeFileSync(join(bin, 'locus'), `#!/bin/bash
printf '%s%s\\n' "$1" "${'$'}{2:+ ${'$'}2}" >> "$CALLS_FILE"
case "$1 ${'$'}{2:-}" in
  'init ')
    if [[ "$LOCUS_HOME" == "$TMPDIR"/locus-dogfood.* ]]; then
      [[ -d "$LOCUS_HOME/project" && "$PWD" == "$LOCUS_HOME/project" ]] || exit 89
      printf '%s\\n' "$LOCUS_HOME" > "$PROBE_FILE"
      touch "$LOCUS_HOME/sentinel"
    elif [[ "$LOCUS_HOME" == "$TMPDIR"/locus-sandbox-dogfood.*/home ]]; then
      [[ "$PWD" == "${'$'}{LOCUS_HOME%/home}/project" ]] || exit 90
      printf '%s\\n' "${'$'}{LOCUS_HOME%/home}" > "$SANDBOX_PROBE_FILE"
      mkdir -p "$LOCUS_HOME"
    else
      exit 91
    fi ;;
  'binding add')
    case "$3" in
      dogfood)
        mkdir -p "$LOCUS_HOME/bindings"
        touch "$LOCUS_HOME/bindings/dogfood.toml" ;;
      sandbox-probe)
        [[ "$LOCUS_HOME" == "$TMPDIR"/locus-sandbox-dogfood.*/home ]] || exit 92
        # Leave bindings/sandbox-probe.toml absent so the probe fails closed.
        ;;
      *) exit 93 ;;
    esac ;;
  '--version '|'quickstart ') ;;
  *) exit 94 ;;
esac
`, { mode: 0o755 });
  const probe = join(root, 'probe');
  const sandboxProbe = join(root, 'sandbox-probe');
  const calls = join(root, 'calls');
  const result = spawnSync('bash', [fixtureScript], {
    cwd: root,
    env: { PATH: '/usr/bin:/bin', HOME: home, TMPDIR: scratch,
      PROBE_FILE: probe, SANDBOX_PROBE_FILE: sandboxProbe, CALLS_FILE: calls },
    encoding: 'utf8',
    timeout: 10_000,
  });

  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 1, 'a failed sandbox probe must stop dogfood with a nonzero exit');
  assert.match(result.stderr, /sandbox probe binding missing/);
  assert.match(result.stderr, /upstream sandbox attestation failed/);
  assert.doesNotMatch(result.stdout, /DOGFOOD READY/);
  assert.deepEqual(readFileSync(calls, 'utf8').trim().split('\n'), [
    'init',
    'binding add',
    '--version',
    'quickstart',
    'init',
    'binding add',
  ], 'dogfood must stop as soon as the sandbox probe fails');
  const allocated = readFileSync(probe, 'utf8').trim();
  assert.equal(dirname(allocated), scratch);
  assert.match(basename(allocated), /^locus-dogfood\.[A-Za-z0-9]{6}$/);
  const sandboxRoot = readFileSync(sandboxProbe, 'utf8').trim();
  assert.equal(dirname(sandboxRoot), scratch);
  assert.match(basename(sandboxRoot), /^locus-sandbox-dogfood\.[A-Za-z0-9]{6}$/);
  assert.equal(existsSync(sandboxRoot), false, 'failed sandbox probe must remove its root');
  assert.equal(existsSync(allocated), false, 'cleanup must remove the populated dogfood home');
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
});

test('SIGTERM removes the isolated dogfood home under a custom TMPDIR', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-signal-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'temporary directory with spaces and $metacharacters');
  const fixtureRoot = join(root, 'fixture');
  const bin = join(fixtureRoot, 'target', 'debug');
  mkdirSync(scratch);
  mkdirSync(bin, { recursive: true });
  mkdirSync(join(fixtureRoot, 'scripts'));
  writeFileSync(join(scratch, 'keep'), 'preserve');
  writeFileSync(join(fixtureRoot, 'scripts', 'dogfood.sh'), readFileSync(script));
  writeFileSync(join(bin, 'cargo'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'locus-mcp'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'locus'), `#!/bin/bash
[[ "$1" == init && -d "$LOCUS_HOME" && "\${LOCUS_HOME%/*}" == "$TMPDIR" ]] || exit 89
[[ "$PWD" == "$LOCUS_HOME/project" ]] || exit 90
printf '%s\\n' "$LOCUS_HOME" > "$PROBE_FILE"
touch "$LOCUS_HOME/sentinel"
kill -TERM "$PPID"
`, { mode: 0o755 });
  const probe = join(root, 'probe');
  const result = spawnSync('bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
    cwd: root,
    env: { PATH: process.env.PATH, HOME: process.env.HOME, TMPDIR: scratch, PROBE_FILE: probe },
    encoding: 'utf8',
    timeout: 30_000,
  });

  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 143, 'the TERM trap must exit nonzero');
  const home = readFileSync(probe, 'utf8').trim();
  assert.match(home, /\/locus-dogfood\.[^/]+$/);
  assert.equal(dirname(home), scratch);
  assert.equal(existsSync(home), false);
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
});

test('a nonexistent TMPDIR fails before initializing the dogfood home', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const existingHome = join(root, 'existing home');
  mkdirSync(existingHome);
  writeFileSync(join(existingHome, 'keep'), 'preserve');
  const fixtureRoot = join(root, 'fixture');
  const bin = join(fixtureRoot, 'target', 'debug');
  mkdirSync(bin, { recursive: true });
  mkdirSync(join(fixtureRoot, 'scripts'));
  writeFileSync(join(fixtureRoot, 'scripts', 'dogfood.sh'), readFileSync(script));
  writeFileSync(join(bin, 'cargo'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'locus-mcp'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'locus'), '#!/bin/sh\ntouch "$PROBE_FILE"\nexit 0\n', { mode: 0o755 });
  const probe = join(root, 'probe');
  const scratch = join(root, 'missing directory');
  const result = spawnSync('bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
    cwd: root,
    env: {
      ...process.env,
      TMPDIR: scratch,
      PROBE_FILE: probe,
      DOGFOOD_HOME: existingHome,
      DOGFOOD_USE_REAL_HOME: '0',
      DOGFOOD_SELF_TEST: '0',
    },
    encoding: 'utf8',
  });

  assert.equal(result.signal, null);
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /mktemp/);
  assert.equal(existsSync(probe), false, 'Locus must not run after allocation fails');
  assert.equal(existsSync(scratch), false);
  assert.equal(readFileSync(join(existingHome, 'keep'), 'utf8'), 'preserve');
});

const harness = String.raw`
source "$1"
locus() {
  local stage="$1"
  [[ "$stage" != mcp ]] || stage="$2"
  printf '%s\n' "$stage" >> "$TRACE_FILE"
  if [[ "$stage" == init ]]; then
    printf '%s\n' "$PWD" > "$PROBE_FILE"
    mkdir -p "$LOCUS_HOME"
    touch "$LOCUS_HOME/sentinel"
  fi
  [[ "$stage" != "$FAIL_STAGE" ]] || return 1
  case "$stage" in
    mint) printf '%s\n' '{"grant_id":"grant_fixture","token":"lmt_fixture"}' ;;
    list)
      if [[ "$FAIL_STAGE" == http || "$FAIL_STAGE" == interrupt ]]; then
        printf '%s\n' '[{"grant_id":"grant_fixture","revoked":false,"expired":false}]'
      else
        printf '%s\n' '[]'
      fi ;;
  esac
}
curl() {
  if [[ "$*" == */health ]]; then
    for _ in {1..100}; do
      if [[ -f "$PID_FILE" ]]; then
        if [[ "$FAIL_STAGE" == interrupt ]]; then
          [[ -f "$LOCUS_HOME/sentinel" ]] && kill -0 "$(cat "$PID_FILE")" || return 1
          touch "$INTERRUPT_FILE"
          # The child targets its parent (the probe subshell), including on Bash 3.2.
          sh -c 'kill -TERM "$PPID"'
          return 1
        fi
        return 0
      fi
      /bin/sleep 0.01
    done
    return 1
  fi
  printf '500'
}
# Match the production caller: errexit is disabled within the function.
mt_grant_probe || exit 42
exit 0
`;

test('successful multi-tenant probe removes its temporary directory and stops its server', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-mt-success-test-'));
  const pidFile = join(root, 'server-pid');
  let serverStopped = false;
  t.after(() => {
    if (!serverStopped && existsSync(pidFile)) {
      try {
        process.kill(Number(readFileSync(pidFile, 'utf8').trim()));
      } catch (error) {
        if (error.code !== 'ESRCH') throw error;
      }
    }
    rmSync(root, { recursive: true, force: true });
  });
  const scratch = join(root, 'temporary directory with spaces and $metacharacters');
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'preserve');
  const trace = join(root, 'trace');
  const probe = join(root, 'probe');
  const server = join(root, 'server');
  writeFileSync(server, `#!/usr/bin/env bash
printf '%s\n' "$$" > "$PID_FILE"
while :; do sleep 1; done
`, { mode: 0o755 });
  const successHarness = String.raw`
source "$1"
locus() {
  local stage="$1"
  [[ "$stage" != mcp ]] || stage="$2"
  printf '%s\n' "$stage" >> "$TRACE_FILE"
  case "$stage" in
    init)
      printf '%s\n' "$PWD" > "$PROBE_FILE"
      mkdir -p "$LOCUS_HOME"
      touch "$LOCUS_HOME/sentinel" ;;
    binding) [[ -f "$LOCUS_HOME/sentinel" ]] || return 1 ;;
    mint) printf '%s\n' '{"grant_id":"grant_fixture","token":"lmt_fixture"}' ;;
    list)
      [[ -f "$LOCUS_HOME/sentinel" && "$LOCUS_HOME" == "$PWD/home" ]] || return 1
      if [[ -f "$STATE_DIR/revoked" ]]; then
        printf '%s\n' '[]'
      else
        printf '%s\n' '[{"grant_id":"grant_fixture","revoked":false,"expired":false}]'
      fi ;;
    revoke) [[ "$3" == grant_fixture ]] || return 1; touch "$STATE_DIR/revoked" ;;
    *) return 1 ;;
  esac
}
curl() {
  local output='' code_mode=0 url='' token=''
  while [[ $# -gt 0 ]]; do
    case "$1" in
      -o) output="$2"; shift 2 ;;
      -w) code_mode=1; shift 2 ;;
      -H)
        [[ "$2" == X-Locus-Tenant-Token:* ]] && token="\${2#X-Locus-Tenant-Token: }"
        shift 2 ;;
      --max-time|-X|-d) shift 2 ;;
      -s|-S|-f|-fsS) shift ;;
      http://*) url="$1"; shift ;;
      *) shift ;;
    esac
  done
  if [[ "$url" == */health ]]; then
    for _ in {1..100}; do
      [[ -f "$PID_FILE" ]] && return 0
      /bin/sleep 0.01
    done
    return 1
  fi
  local stage body code
  if [[ -z "$token" ]]; then
    stage='tenantless'
    body='invalid_grant'
    code='401'
  elif [[ -f "$STATE_DIR/revoked" ]]; then
    stage='revoked'
    body='invalid_grant'
    code='401'
  else
    stage='granted'
    body='{}'
    code='200'
  fi
  printf '%s\n' "$stage" >> "$TRACE_FILE"
  [[ -n "$output" ]] && printf '%s' "$body" > "$output"
  [[ "$code_mode" -eq 1 ]] && printf '%s' "$code"
}
caller_pwd="$PWD"
caller_home="$LOCUS_HOME"
caller_session="$LOCUS_SESSION_ID"
mt_grant_probe || exit 42
[[ ! -e "$(cat "$PROBE_FILE")" ]] || exit 43
[[ "$PWD" == "$caller_pwd" && "$LOCUS_HOME" == "$caller_home" && "$LOCUS_SESSION_ID" == "$caller_session" ]] || exit 44
printf 'probe returned after cleanup\n'
`;
  const result = spawnSync('bash', ['-c', successHarness, 'dogfood-test', script], {
    cwd: root,
    env: { ...process.env, TMPDIR: scratch, TRACE_FILE: trace, PROBE_FILE: probe, STATE_DIR: root, MCP_BIN: server, PID_FILE: pidFile,
      LOCUS_HOME: join(root, 'caller-home'), LOCUS_SESSION_ID: 'caller-session' },
    encoding: 'utf8',
    timeout: 30_000,
  });

  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.stdout, 'probe returned after cleanup\n');
  assert.deepEqual(readFileSync(trace, 'utf8').trim().split('\n'),
    ['init', 'binding', 'mint', 'list', 'tenantless', 'granted', 'revoke', 'revoked', 'list']);
  const probeRoot = readFileSync(probe, 'utf8').trim();
  assert.match(probeRoot, /\/locus-mt-dogfood\.[^/]+$/);
  assert.equal(dirname(probeRoot), scratch);
  assert.equal(existsSync(probeRoot), false);
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
  const pid = Number(readFileSync(pidFile, 'utf8').trim());
  assert.ok(Number.isInteger(pid) && pid > 0);
  assert.throws(() => process.kill(pid, 0), { code: 'ESRCH' });
  serverStopped = true;
});

for (const [failure, expectedStages] of [
  ['init', ['init']],
  ['binding', ['init', 'binding']],
  ['mint', ['init', 'binding', 'mint']],
  ['roster', ['init', 'binding', 'mint', 'list']],
  ['http', ['init', 'binding', 'mint', 'list']],
]) {
  test(`multi-tenant probe cleans its temporary directory after ${failure} failure`, (t) => {
    const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-test-'));
    const pidFile = join(root, 'server-pid');
    let serverStopped = false;
    t.after(() => {
      if (!serverStopped && existsSync(pidFile)) {
        try {
          process.kill(Number(readFileSync(pidFile, 'utf8').trim()));
        } catch (error) {
          if (error.code !== 'ESRCH') throw error;
        }
      }
      rmSync(root, { recursive: true, force: true });
    });
    const scratch = join(root, 'scratch');
    mkdirSync(scratch);
    writeFileSync(join(scratch, 'keep'), 'preserve');
    const trace = join(root, 'trace');
    const probe = join(root, 'probe');
    const server = join(root, 'server');
    writeFileSync(server, '#!/usr/bin/env bash\nprintf "%s\\n" "$$" > "$PID_FILE"\nexec sleep 120\n', { mode: 0o755 });
    const result = spawnSync('bash', ['-c', harness, 'dogfood-test', script], {
      cwd: root,
      env: { ...process.env, TMPDIR: scratch, TRACE_FILE: trace, PROBE_FILE: probe, FAIL_STAGE: failure, MCP_BIN: server, PID_FILE: pidFile },
      encoding: 'utf8',
    });

    assert.equal(result.signal, null);
    assert.equal(result.status, 42, result.stderr);
    assert.equal(result.stdout, '');
    assert.deepEqual(readFileSync(trace, 'utf8').trim().split('\n'), expectedStages);
    const probeRoot = readFileSync(probe, 'utf8').trim();
    assert.match(probeRoot, /\/locus-mt-dogfood\.[^/]+$/);
    assert.equal(dirname(probeRoot), scratch);
    assert.equal(existsSync(probeRoot), false);
    assert.deepEqual(readdirSync(scratch), ['keep']);
    assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
    if (failure === 'http') {
      const pid = Number(readFileSync(pidFile, 'utf8').trim());
      assert.ok(Number.isInteger(pid) && pid > 0);
      assert.throws(() => process.kill(pid, 0), { code: 'ESRCH' });
      serverStopped = true;
    }
  });
}

test('multi-tenant probe cleans up after interruption with a running server', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-mt-interrupt-test-'));
  const pidFile = join(root, 'server-pid');
  let serverStopped = false;
  t.after(() => {
    if (!serverStopped && existsSync(pidFile)) {
      try {
        process.kill(Number(readFileSync(pidFile, 'utf8').trim()));
      } catch (error) {
        if (error.code !== 'ESRCH') throw error;
      }
    }
    rmSync(root, { recursive: true, force: true });
  });
  const scratch = join(root, 'temporary directory with spaces and $metacharacters');
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'preserve');
  const trace = join(root, 'trace');
  const probe = join(root, 'probe');
  const interrupted = join(root, 'interrupted');
  const server = join(root, 'server');
  writeFileSync(server, '#!/usr/bin/env bash\nprintf "%s\\n" "$$" > "$PID_FILE"\nexec sleep 120\n', { mode: 0o755 });
  const result = spawnSync('bash', ['-c', harness, 'dogfood-test', script], {
    cwd: root,
    env: { ...process.env, TMPDIR: scratch, TRACE_FILE: trace, PROBE_FILE: probe, FAIL_STAGE: 'interrupt', MCP_BIN: server, PID_FILE: pidFile, INTERRUPT_FILE: interrupted },
    encoding: 'utf8',
    timeout: 30_000,
  });

  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 42);
  assert.equal(existsSync(interrupted), true, 'signal must be sent after the server and probe home exist');
  assert.deepEqual(readFileSync(trace, 'utf8').trim().split('\n'), ['init', 'binding', 'mint', 'list']);
  const probeRoot = readFileSync(probe, 'utf8').trim();
  assert.match(probeRoot, /\/locus-mt-dogfood\.[^/]+$/);
  assert.equal(dirname(probeRoot), scratch);
  assert.equal(existsSync(probeRoot), false);
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
  const pid = Number(readFileSync(pidFile, 'utf8').trim());
  assert.ok(Number.isInteger(pid) && pid > 0);
  assert.throws(() => process.kill(pid, 0), { code: 'ESRCH' });
  serverStopped = true;
});


test('multi-tenant allocation failure stops before probe setup', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-mt-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const trace = join(root, 'trace');
  const missing = join(root, 'missing');
  const result = spawnSync('bash', ['-c', String.raw`
source "$1"
locus() { touch "$TRACE_FILE"; }
mt_grant_probe || { [[ "$?" == 1 ]] || exit 43; exit 42; }
exit 0
`, 'dogfood-test', script], {
    cwd: root,
    env: { ...process.env, TMPDIR: missing, TRACE_FILE: trace },
    encoding: 'utf8',
  });
  assert.equal(result.signal, null);
  assert.equal(result.status, 42);
  assert.match(result.stderr, /mktemp/);
  assert.equal(existsSync(trace), false);
  assert.equal(existsSync(missing), false);
});

test('allocation failure table covers all allocation templates', () => {
  const source = readFileSync(script, 'utf8');
  const guide = readFileSync(join(dirname(script), '..', 'docs', 'dogfood-temporary-resources.md'), 'utf8');
  const failures = guide.slice(guide.indexOf('## Allocation failures'), guide.indexOf('## Tests'));
  assert.match(failures, /^\| Template \| When creation fails \|$/m);
  const templates = [...source.matchAll(/mktemp -d "\$\{TMPDIR:-\/tmp\}\/([^"/]+)"/g)]
    .map((match) => match[1]).sort();
  const rows = [...failures.matchAll(/^\| `(locus-[\w.-]+\.XXXXXX)` \|/gm)]
    .map((match) => match[1]).sort();
  assert.deepEqual(rows, templates);
});

test('multi-tenant probe root is created under the supplied TMPDIR and removed on failure', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-mt-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'temporary directory with spaces and $metacharacters');
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'preserve');
  const probe = join(root, 'probe');
  // Stub locus: record where the probe root was chosen, then fail init so the
  // probe stops before it starts any server.
  const harness = String.raw`
source "$1"
locus() {
  if [[ "$1" == init ]]; then
    printf '%s\n%s\n' "$LOCUS_HOME" "$PWD" > "$PROBE_FILE"
    mkdir -p "$LOCUS_HOME"
    touch "$LOCUS_HOME/sentinel"
    return 1
  fi
}
set +e
mt_grant_probe
exit "$?"
`;
  const result = spawnSync('bash', ['-c', harness, 'dogfood-test', script], {
    cwd: root,
    env: { ...process.env, TMPDIR: scratch, PROBE_FILE: probe },
    encoding: 'utf8',
  });
  assert.equal(result.signal, null);
  assert.equal(result.status, 1);
  const [home, cwd] = readFileSync(probe, 'utf8').trim().split('\n');
  const probeRoot = dirname(home);
  assert.match(probeRoot, /\/locus-mt-dogfood\.[^/]+$/);
  assert.equal(dirname(probeRoot), scratch);
  assert.equal(basename(cwd), basename(probeRoot));
  assert.equal(existsSync(probeRoot), false);
  assert.deepEqual(readdirSync(scratch), ['keep']);
});

test('two concurrent multi-tenant probes hold distinct live probe_root directories', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-mt-distinct-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'temporary directory with spaces and $metacharacters');
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'preserve');
  const roots = join(root, 'roots');
  const bothAlive = join(root, 'both-alive');
  // Two probes run concurrently. Each init stub records its probe_root (the
  // cwd once the probe has cd'd into it) then parks until RELEASE appears, so
  // the parent can prove both roots exist at the same time before releasing
  // them. Each probe then fails at init and its EXIT trap removes only its
  // own root.
  const harness = String.raw`
source "$1"
locus() {
  [[ "$1" == init ]] || return 1
  printf '%s\n' "$PWD" > "$REC_FILE"
  local n=0
  while [[ ! -f "$RELEASE" && $n -lt 400 ]]; do
    sleep 0.05
    n=$((n + 1))
  done
  return 1
}
( REC_FILE="$R1"; mt_grant_probe ) & p1=$!
( REC_FILE="$R2"; mt_grant_probe ) & p2=$!
n=0
while [[ $n -lt 400 ]] && [[ ! -s "$R1" || ! -s "$R2" ]]; do
  sleep 0.05
  n=$((n + 1))
done
r1=""
r2=""
if [[ -s "$R1" ]]; then r1="$(cat "$R1")"; fi
if [[ -s "$R2" ]]; then r2="$(cat "$R2")"; fi
printf '%s\n%s\n' "$r1" "$r2" > "$ROOTS_FILE"
if [[ -n "$r1" && -n "$r2" && -d "$r1" && -d "$r2" && "$r1" != "$r2" ]]; then
  touch "$BOTH_ALIVE"
fi
touch "$RELEASE"
s1=0
s2=0
wait "$p1" || s1=$?
wait "$p2" || s2=$?
[[ -f "$BOTH_ALIVE" ]] || exit 43
[[ $s1 -eq 1 && $s2 -eq 1 ]] || exit 44
[[ ! -e "$r1" && ! -e "$r2" ]] || exit 45
`;
  const result = spawnSync('bash', ['-c', harness, 'dogfood-test', script], {
    cwd: root,
    env: { ...process.env, TMPDIR: scratch, R1: join(root, 'rec-1'), R2: join(root, 'rec-2'),
      RELEASE: join(root, 'release'), ROOTS_FILE: roots, BOTH_ALIVE: bothAlive },
    encoding: 'utf8',
    timeout: 30_000,
  });
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 0, `concurrent probe harness failed: ${result.stderr}`);
  assert.equal(existsSync(bothAlive), true,
    'both probe roots must exist at the same time and have different paths');
  const [first, second] = readFileSync(roots, 'utf8').trim().split('\n');
  assert.notEqual(first, second);
  for (const probeRoot of [first, second]) {
    assert.match(probeRoot, /\/locus-mt-dogfood\.[^/]+$/);
    assert.equal(dirname(probeRoot), scratch);
    assert.equal(existsSync(probeRoot), false, `removed on probe exit: ${probeRoot}`);
  }
  assert.deepEqual(readdirSync(scratch), ['keep']);
});

test('two concurrent multi-tenant probes with live servers each remove their own probe_root', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-mt-servers-test-'));
  const pidFiles = [join(root, 'server-pid-1'), join(root, 'server-pid-2')];
  let serversStopped = false;
  t.after(() => {
    if (!serversStopped) {
      for (const pidFile of pidFiles) {
        if (existsSync(pidFile)) {
          try {
            process.kill(Number(readFileSync(pidFile, 'utf8').trim()));
          } catch (error) {
            if (error.code !== 'ESRCH') throw error;
          }
        }
      }
    }
    rmSync(root, { recursive: true, force: true });
  });
  const scratch = join(root, 'temporary directory with spaces and $metacharacters');
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'preserve');
  const server = join(root, 'server');
  writeFileSync(server, '#!/usr/bin/env bash\nprintf "%s\\n" "$$" > "$PID_FILE"\nexec sleep 120\n', { mode: 0o755 });
  const recs = [join(root, 'rec-1'), join(root, 'rec-2')];
  const traces = [join(root, 'trace-1'), join(root, 'trace-2')];
  const roots = join(root, 'roots');
  const bothUp = join(root, 'both-up');
  const release = join(root, 'release');
  // Two probes run concurrently, each with a stubbed locus/curl and a stub
  // MCP server. Each init stub records its probe_root (the cwd once the
  // probe has cd'd into it); the probe then mints, spawns its server, and
  // parks inside the tenantless request until the other probe's server is
  // also live — proving both probe roots and both servers exist at the same
  // time under the spaced TMPDIR. RELEASE then fails each request; each EXIT
  // trap kills only its own server and removes only its own probe_root.
  const harness = String.raw`
source "$1"
locus() {
  local stage="$1"
  [[ "$stage" != mcp ]] || stage="$2"
  printf '%s\n' "$stage" >> "$TRACE_FILE"
  case "$stage" in
    init)
      [[ -d "$PWD" && "${'$'}{PWD%/*}" == "$TMPDIR" && "$PWD" == "$TMPDIR"/locus-mt-dogfood.* && "$LOCUS_HOME" == "$PWD/home" ]] || exit 44
      printf '%s\n' "$PWD" > "$REC_FILE"
      mkdir -p "$LOCUS_HOME"
      touch "$LOCUS_HOME/sentinel" ;;
    binding) [[ -f "$LOCUS_HOME/sentinel" ]] || return 1 ;;
    mint) printf '%s\n' '{"grant_id":"grant_fixture","token":"lmt_fixture"}' ;;
    list) printf '%s\n' '[{"grant_id":"grant_fixture","revoked":false,"expired":false}]' ;;
    *) return 1 ;;
  esac
}
curl() {
  if [[ "$*" == */health ]]; then
    local n=0
    while [[ ! -f "$PID_FILE" && $n -lt 400 ]]; do
      sleep 0.05
      n=$((n + 1))
    done
    [[ -f "$PID_FILE" ]]
    return
  fi
  local marked=0 n=0
  while [[ ! -f "$RELEASE" && $n -lt 400 ]]; do
    if [[ "$marked" -eq 0 && -f "$PID1_FILE" && -f "$PID2_FILE" ]] \
      && kill -0 "$(cat "$PID1_FILE" 2>/dev/null)" 2>/dev/null \
      && kill -0 "$(cat "$PID2_FILE" 2>/dev/null)" 2>/dev/null; then
      printf '%s\n' "$TAG" >> "$BOTH_UP"
      marked=1
    fi
    sleep 0.05
    n=$((n + 1))
  done
  printf '500'
}
run_probe() {
  export TRACE_FILE="$1" REC_FILE="$2" PID_FILE="$3" TAG="$4"
  mt_grant_probe
}
run_probe "$T1" "$R1" "$PID1_FILE" 1 & p1=$!
run_probe "$T2" "$R2" "$PID2_FILE" 2 & p2=$!
n=0
lines=0
while [[ $n -lt 400 ]]; do
  if [[ -f "$BOTH_UP" ]]; then
    lines="$(wc -l < "$BOTH_UP" | tr -d ' ')"
  fi
  if [[ "$lines" -ge 2 ]]; then break; fi
  if ! kill -0 "$p1" 2>/dev/null; then break; fi
  if ! kill -0 "$p2" 2>/dev/null; then break; fi
  sleep 0.05
  n=$((n + 1))
done
r1=""
r2=""
if [[ -s "$R1" ]]; then r1="$(cat "$R1")"; fi
if [[ -s "$R2" ]]; then r2="$(cat "$R2")"; fi
printf '%s\n%s\n' "$r1" "$r2" > "$ROOTS_FILE"
touch "$RELEASE"
s1=0
s2=0
wait "$p1" || s1=$?
wait "$p2" || s2=$?
[[ $s1 -eq 1 && $s2 -eq 1 ]] || exit 45
[[ "$lines" -ge 2 ]] || exit 46
[[ -n "$r1" && -n "$r2" && "$r1" != "$r2" ]] || exit 47
[[ ! -e "$r1" && ! -e "$r2" ]] || exit 48
`;
  const result = spawnSync('bash', ['-c', harness, 'dogfood-test', script], {
    cwd: root,
    env: { ...process.env, TMPDIR: scratch, MCP_BIN: server,
      T1: traces[0], T2: traces[1], R1: recs[0], R2: recs[1],
      PID1_FILE: pidFiles[0], PID2_FILE: pidFiles[1],
      BOTH_UP: bothUp, RELEASE: release, ROOTS_FILE: roots,
      LOCUS_HOME: join(root, 'caller-home'), LOCUS_SESSION_ID: 'caller-session' },
    encoding: 'utf8',
    timeout: 30_000,
  });
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 0, `concurrent probe harness failed: ${result.stderr}`);
  const [first, second] = readFileSync(roots, 'utf8').trim().split('\n');
  assert.notEqual(first, second);
  for (const probeRoot of [first, second]) {
    assert.match(probeRoot, /\/locus-mt-dogfood\.[^/]+$/);
    assert.equal(dirname(probeRoot), scratch);
    assert.equal(existsSync(probeRoot), false, `removed on probe exit: ${probeRoot}`);
  }
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
  assert.deepEqual(readFileSync(bothUp, 'utf8').trim().split('\n').sort(), ['1', '2'],
    'each probe must observe both servers alive before release');
  for (const trace of traces) {
    assert.deepEqual(readFileSync(trace, 'utf8').trim().split('\n'),
      ['init', 'binding', 'mint', 'list']);
  }
  for (const pidFile of pidFiles) {
    const pid = Number(readFileSync(pidFile, 'utf8').trim());
    assert.ok(Number.isInteger(pid) && pid > 0);
    assert.throws(() => process.kill(pid, 0), { code: 'ESRCH' });
  }
  serversStopped = true;
});

test('multi-tenant probe directory is created beneath the configured TMPDIR', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-mt-live-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'temporary directory with spaces and $metacharacters');
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'preserve');
  const probe = join(root, 'probe');
  const release = join(root, 'release');
  const modeFile = join(root, 'mode');
  const homeFile = join(root, 'home');
  // The init stub records the probe root (its cwd once the probe has cd'd into
  // it) then parks until RELEASE appears, so the parent can observe the live
  // directory before releasing the probe. Returning 1 stops the probe before
  // any grant or server work; its EXIT trap removes only the probe root.
  const harness = String.raw`
source "$1"
locus() {
  if [[ "$1" == init ]]; then
    printf '%s\n' "$PWD" > "$PROBE_FILE"
    printf '%s\n' "$LOCUS_HOME" > "$HOME_FILE"
    local tries=0
    while [[ ! -f "$RELEASE" && $tries -lt 400 ]]; do
      sleep 0.05
      tries=$((tries + 1))
    done
    return 1
  fi
  return 1
}
( mt_grant_probe ) & pid=$!
tries=0
while [[ ! -s "$PROBE_FILE" && $tries -lt 400 ]]; do
  sleep 0.05
  tries=$((tries + 1))
done
probe_root=""
if [[ -s "$PROBE_FILE" ]]; then
  probe_root="$(cat "$PROBE_FILE")"
fi
if [[ -z "$probe_root" ]]; then
  printf 'probe root was never recorded\n' >&2
  touch "$RELEASE"
  exit 43
fi
if [[ ! -d "$probe_root" || "${'$'}{probe_root%/*}" != "$TMPDIR" || "$probe_root" != "$TMPDIR"/locus-mt-dogfood.* ]]; then
  printf 'probe root is not a live directory beneath TMPDIR: %s\n' "$probe_root" >&2
  touch "$RELEASE"
  exit 44
fi
if ! kill -0 "$pid" 2>/dev/null; then
  printf 'probe exited before its root was observed\n' >&2
  touch "$RELEASE"
  exit 45
fi
if [[ "$(uname -s)" == Darwin ]]; then
  stat -f %Lp "$probe_root" > "$MODE_FILE"
else
  stat -c %a "$probe_root" > "$MODE_FILE"
fi
touch "$RELEASE"
status=0
wait "$pid" || status=$?
[[ "$status" -eq 1 ]] || exit 46
[[ ! -e "$probe_root" ]] || exit 47
`;
  const result = spawnSync('bash', ['-c', harness, 'dogfood-test', script], {
    cwd: root,
    env: { ...process.env, TMPDIR: scratch, PROBE_FILE: probe, MODE_FILE: modeFile, HOME_FILE: homeFile, RELEASE: release },
    encoding: 'utf8',
    timeout: 30_000,
  });
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 0, result.stderr);
  const probeRoot = readFileSync(probe, 'utf8').trim();
  assert.match(basename(probeRoot), /^locus-mt-dogfood\.[^/]+$/);
  assert.equal(dirname(probeRoot), scratch);
  assert.equal(readFileSync(homeFile, 'utf8').trim(), join(probeRoot, 'home'),
    'the probe must use a home inside its isolated root');
  assert.equal(readFileSync(modeFile, 'utf8').trim(), '700',
    'mktemp -d must allocate the probe root with owner-only permissions');
  assert.equal(existsSync(probeRoot), false);
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
});

test('successful dogfood run passes a spaced TMPDIR as one mktemp template and cleans up', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-spaces-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'temporary  directory with spaces');
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'preserve');
  const fixtureRoot = writeSuccessFixture(root);
  const record = join(root, 'mktemp-args');
  const probe = join(root, 'probe');
  writeFileSync(join(fixtureRoot, 'target', 'debug', 'mktemp'), `#!/bin/bash
if [[ ! -e "$MKTEMP_RECORD" ]]; then
  printf '%s\\n' "$#" "$@" > "$MKTEMP_RECORD"
fi
exec /usr/bin/mktemp "$@"
`, { mode: 0o755 });

  const result = spawnSync('bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
    cwd: root,
    env: { PATH: process.env.PATH, HOME: process.env.HOME, TMPDIR: scratch,
      PROBE_FILE: probe, FIXTURE_ROOT: root, MKTEMP_RECORD: record },
    encoding: 'utf8',
  });
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /DOGFOOD READY/);
  assert.deepEqual(readFileSync(record, 'utf8').trim().split('\n'),
    ['2', '-d', `${scratch}/locus-dogfood.XXXXXX`]);
  const home = readFileSync(probe, 'utf8').trim();
  assert.equal(dirname(home), scratch);
  assert.match(basename(home), /^locus-dogfood\.[A-Za-z0-9]{6}$/);
  assert.equal(existsSync(home), false);
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
});

test('default pack path and project dir stay one argument under a space-containing TMPDIR', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-pack-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'tmp with  spaces');
  mkdirSync(scratch);
  const fixtureRoot = writeSuccessFixture(root);
  const locusBin = join(fixtureRoot, 'target', 'debug', 'locus');
  const stub = readFileSync(locusBin, 'utf8').replace(
    "'forensics export') printf '{}\\n' > \"$4\" ;;",
    "'forensics export') printf '%s\\n' \"$#\" \"$3\" \"$4\" > \"$PACK_RECORD\"; printf '{}\\n' > \"$4\" ;;");
  assert.notEqual(stub, readFileSync(locusBin, 'utf8'), 'fixture must be patched');
  writeFileSync(locusBin, stub, { mode: 0o755 });

  const probe = join(root, 'probe');
  const record = join(root, 'pack-record');
  const result = spawnSync('bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
    cwd: root,
    env: { PATH: process.env.PATH, HOME: process.env.HOME, TMPDIR: scratch, PROBE_FILE: probe,
      FIXTURE_ROOT: root, PACK_RECORD: record },
    encoding: 'utf8',
  });
  assert.equal(result.status, 0, result.stderr);
  const home = readFileSync(probe, 'utf8').trim();
  assert.equal(dirname(home), scratch);
  assert.deepEqual(readFileSync(record, 'utf8').trim().split('\n'),
    ['4', '--out', join(home, 'pack.json')]);
  assert.ok(result.stdout.includes(`isolated LOCUS_HOME=${home}`));
  assert.deepEqual(readdirSync(scratch), []);
});

test('DOGFOOD_MT=1 stops with a nonzero exit when mktemp fails for locus-mt-dogfood and never starts probe setup', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-mt-mktemp-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, 'tmp with spaces');
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'preserve');
  const fixtureRoot = writeSuccessFixture(root);
  const bin = join(fixtureRoot, 'target', 'debug');
  const locusBin = join(bin, 'locus');
  const mcpBin = join(bin, 'locus-mcp');
  const mktempBin = join(bin, 'mktemp');
  const probe = join(root, 'probe');
  const mktempTrace = join(root, 'mktemp-trace');
  const mtTrace = join(root, 'mt-trace');
  const mcpTrace = join(root, 'mcp-trace');

  writeFileSync(locusBin, `#!/bin/bash
if [[ "$LOCUS_HOME" == "$TMPDIR"/locus-mt-dogfood.*/home ]]; then
  printf '%s\\n' "$1 ${'${2:-}'}" >> "$MT_TRACE"
fi
case "$1 $2" in
  'init ')
    if [[ "$LOCUS_HOME" == "$TMPDIR"/locus-dogfood.* ]]; then
      [[ "$PWD" == "$LOCUS_HOME/project" && -d "$LOCUS_HOME" ]] || exit 89
      printf '%s\\n' "$LOCUS_HOME" > "$PROBE_FILE"
      touch "$LOCUS_HOME/sentinel"
    fi ;;
  'binding add') mkdir -p "$LOCUS_HOME/bindings"; touch "$LOCUS_HOME/bindings/$3.toml" ;;
  'exec --no-resolve') printf '%s\\n' '{"id":2,"result":{"tools":[]}}' '{"id":3,"result":{"isError":false,"content":[{"text":"{\\"isError\\":false,\\"content\\":[{\\"text\\":\\"sandboxed=1 backend=sandbox-exec\\"}]}"}]}}' ;;
  'agent report') cat "$FIXTURE_ROOT/report.json" ;;
  'verify session') [[ "${'${3:-}'}" == --help ]] || cat "$FIXTURE_ROOT/verify.json" ;;
  'forensics export') printf '{}\\n' > "$4" ;;
  'goal status') exit 1 ;;
  'mcp mint') [[ "${'${3:-}'}" == --help ]] || exit 91 ;;
  'mcp list'|'mcp revoke') exit 91 ;;
  '--version '|'quickstart '|'pin sandbox-probe'|'agent setup'|'doctor ') ;;
  *) exit 90 ;;
esac
`, { mode: 0o755 });
  writeFileSync(mcpBin, `#!/bin/bash
if [[ "${'${1:-}'}" == --help ]]; then
  printf '%s\\n' 'Usage: locus-mcp --multi-tenant'
  exit 0
fi
printf '%s\\n' "$*" >> "$MCP_TRACE"
exit 92
`, { mode: 0o755 });
  writeFileSync(mktempBin, `#!/usr/bin/env bash
last="${'${!#}'}"
printf '%s\\n' "$last" >> "$MKTEMP_TRACE"
if [[ "$last" == "$TMPDIR"/locus-mt-dogfood.XXXXXX ]]; then
  printf 'stubbed mktemp failure for %s\\n' "$last" >&2
  exit 55
fi
exec /usr/bin/mktemp "$@"
`, { mode: 0o755 });

  const result = spawnSync('bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
    cwd: root,
    env: { PATH: process.env.PATH, HOME: process.env.HOME, TMPDIR: scratch, DOGFOOD_MT: '1', PROBE_FILE: probe,
      FIXTURE_ROOT: root, MKTEMP_TRACE: mktempTrace, MT_TRACE: mtTrace, MCP_TRACE: mcpTrace },
    encoding: 'utf8',
  });

  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.notEqual(result.status, 0, 'mktemp failure in the multi-tenant root must fail the dogfood run');
  assert.match(result.stderr, /stubbed mktemp failure/);
  assert.match(result.stderr, /multi-tenant probe failed/);
  assert.doesNotMatch(result.stdout, /DOGFOOD READY/);
  assert.deepEqual(readFileSync(mktempTrace, 'utf8').trim().split('\n'), [
    `${scratch}/locus-dogfood.XXXXXX`,
    `${scratch}/locus-sandbox-dogfood.XXXXXX`,
    `${scratch}/locus-mt-dogfood.XXXXXX`,
  ]);
  assert.equal(existsSync(mtTrace), false, 'multi-tenant probe setup must not call locus after allocation fails');
  assert.equal(existsSync(mcpTrace), false, 'multi-tenant probe server must never start after allocation fails');
  const home = readFileSync(probe, 'utf8').trim();
  assert.equal(dirname(home), scratch);
  assert.equal(existsSync(home), false, 'cleanup must still remove the dogfood home on probe failure');
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'preserve');
});

for (const setting of ['unset', 'empty']) {
  test(`multi-tenant probe root falls back to /tmp when TMPDIR is ${setting}`, (t) => {
    const root = mkdtempSync(join(tmpdir(), 'locus-mt-fallback-test-'));
    t.after(() => rmSync(root, { recursive: true, force: true }));
    const probe = join(root, 'probe');
    const harness = String.raw`
source "$1"
locus() {
  if [[ "$1" == init ]]; then
    printf '%s\n' "$LOCUS_HOME" > "$PROBE_FILE"
    return 1
  fi
}
set +e
mt_grant_probe
exit "$?"
`;
    const env = { ...process.env, PROBE_FILE: probe };
    if (setting === 'empty') env.TMPDIR = '';
    else delete env.TMPDIR;
    const result = spawnSync('bash', ['-c', harness, 'dogfood-test', script], {
      cwd: root, env, encoding: 'utf8',
    });
    assert.equal(result.signal, null);
    assert.equal(result.status, 1);
    const probeRoot = dirname(readFileSync(probe, 'utf8').trim());
    assert.match(probeRoot, /^\/tmp\/locus-mt-dogfood\.[^/]+$/);
    assert.equal(existsSync(probeRoot), false);
  });
}

// The mktemp shim records the template mt_grant_probe passes and redirects
// anything outside $CONTROLLED into it, so the fallback case never touches /tmp.
function mtRootSelection(t, tmpdirEnv) {
  const root = mkdtempSync(join(tmpdir(), 'locus-mt-select-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const controlled = join(root, 'controlled');
  mkdirSync(controlled);
  const template = join(root, 'template');
  const created = join(root, 'created');
  // Plain strings, not String.raw: the shim needs bash's ${...} expansions.
  const harness = [
    'source "$1"',
    'mktemp() {',
    '  local last="${!#}" args=("$@") path',
    '  printf \'%s\\n\' "$last" > "$TEMPLATE_FILE"',
    '  [[ "$last" == "$CONTROLLED"/* ]] || args[$(($# - 1))]="$CONTROLLED/${last##*/}"',
    '  path="$(command mktemp "${args[@]}")" || return',
    '  printf \'%s\\n\' "$path" > "$CREATED_FILE"',
    '  printf \'%s\\n\' "$path"',
    '}',
    'locus() { return 1; }',
    // Match the production caller, which disables errexit for this probe.
    'set +e',
    'mt_grant_probe',
    'exit "$?"',
  ].join('\n');
  const env = { ...process.env, CONTROLLED: controlled, TEMPLATE_FILE: template, CREATED_FILE: created };
  delete env.TMPDIR;
  Object.assign(env, tmpdirEnv(controlled));
  const result = spawnSync('bash', ['-c', harness, 'dogfood-test', script], { cwd: root, env, encoding: 'utf8' });
  assert.equal(result.signal, null);
  assert.equal(result.status, 1, 'stubbed probe stops at the init failure');
  return {
    controlled,
    template: readFileSync(template, 'utf8').trim(),
    created: readFileSync(created, 'utf8').trim(),
    left: readdirSync(controlled),
  };
}

test('multi-tenant probe root is selected and created under an explicit TMPDIR', (t) => {
  const { controlled, template, created, left } = mtRootSelection(t, (dir) => ({ TMPDIR: dir }));
  assert.equal(template, `${controlled}/locus-mt-dogfood.XXXXXX`);
  assert.equal(dirname(created), controlled);
  assert.match(basename(created), /^locus-mt-dogfood\.[A-Za-z0-9]{6}$/);
  assert.equal(existsSync(created), false);
  assert.deepEqual(left, []);
});

test('multi-tenant probe root stays directly beneath an explicit TMPDIR written with a trailing slash', (t) => {
  const { controlled, template, created, left } = mtRootSelection(t, (dir) => ({ TMPDIR: `${dir}/` }));
  assert.equal(template, `${controlled}//locus-mt-dogfood.XXXXXX`);
  assert.equal(resolve(dirname(created)), controlled);
  assert.match(basename(created), /^locus-mt-dogfood\.[A-Za-z0-9]{6}$/);
  assert.equal(existsSync(created), false);
  assert.deepEqual(left, []);
});

for (const [label, tmpdirEnv] of [['unset', () => ({})], ['empty', () => ({ TMPDIR: '' })]]) {
  test(`multi-tenant probe root template falls back to /tmp when TMPDIR is ${label}`, (t) => {
    const { controlled, template, created, left } = mtRootSelection(t, tmpdirEnv);
    assert.equal(template, '/tmp/locus-mt-dogfood.XXXXXX');
    assert.equal(dirname(created), controlled);
    assert.equal(existsSync(created), false);
    assert.deepEqual(left, []);
  });
}

test('multi-tenant probe directory is created literally under a glob-character TMPDIR', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-mt-literal-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, "temporary * [a] 'quoted' directory");
  const neighbor = join(root, "temporary match a 'quoted' directory");
  mkdirSync(scratch);
  mkdirSync(neighbor);
  writeFileSync(join(scratch, 'keep'), 'scratch');
  writeFileSync(join(neighbor, 'keep'), 'neighbor');
  const probe = join(root, 'probe');
  // The probe cds into its root before init, so the stub observes the live
  // directory at creation time: it must sit directly under the literal TMPDIR
  // (exit 43 when it does not), record it, then stop the probe before any
  // grant or server work.
  const harness = String.raw`
source "$1"
locus() {
  if [[ "$1" == init ]]; then
    [[ -d "$PWD" && "${'$'}{PWD%/*}" == "$TMPDIR" && "$PWD" == "$TMPDIR"/locus-mt-dogfood.* && "$LOCUS_HOME" == "$PWD/home" ]] || exit 43
    printf '%s\n' "$PWD" > "$PROBE_FILE"
    return 1
  fi
  return 1
}
set +e
mt_grant_probe
exit "$?"
`;
  const result = spawnSync('bash', ['-c', harness, 'dogfood-test', script], {
    cwd: root,
    env: { ...process.env, TMPDIR: scratch, PROBE_FILE: probe },
    encoding: 'utf8',
  });
  assert.equal(result.signal, null);
  assert.equal(result.status, 1, 'probe must reach init under the supplied TMPDIR and stop on the injected failure');
  const probeRoot = readFileSync(probe, 'utf8').trim();
  assert.match(basename(probeRoot), /^locus-mt-dogfood\.[^/]+$/);
  assert.equal(dirname(probeRoot), scratch);
  assert.equal(existsSync(probeRoot), false);
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'scratch');
  assert.equal(readFileSync(join(neighbor, 'keep'), 'utf8'), 'neighbor',
    'a glob-expanded TMPDIR match must not be mistaken for the probe parent');
});

for (const sig of ['HUP']) {
  test(`dogfood home under TMPDIR is removed when the run receives SIG${sig}`, (t) => {
    const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-signal-'));
    t.after(() => rmSync(root, { recursive: true, force: true }));
    const scratch = join(root, 'temporary directory');
    const fixtureRoot = join(root, 'fixture');
    const bin = join(fixtureRoot, 'target', 'debug');
    mkdirSync(scratch);
    mkdirSync(bin, { recursive: true });
    mkdirSync(join(fixtureRoot, 'scripts'));
    writeFileSync(join(scratch, 'keep'), 'preserve');
    writeFileSync(join(fixtureRoot, 'scripts', 'dogfood.sh'), readFileSync(script));
    writeFileSync(join(bin, 'cargo'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
    writeFileSync(join(bin, 'locus-mcp'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
    // quickstart signals the parent script while the home exists, then lets it unwind.
    writeFileSync(join(bin, 'locus'), `#!/bin/bash
case "$1" in
  init) printf '%s\\n' "$LOCUS_HOME" > "$PROBE_FILE" ;;
  quickstart) kill -${sig} "$PPID"; sleep 1; exit 0 ;;
esac
`, { mode: 0o755 });
    const probe = join(root, 'probe');
    const result = spawnSync('bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
      cwd: root,
      env: { PATH: process.env.PATH, HOME: process.env.HOME, TMPDIR: scratch, PROBE_FILE: probe },
      encoding: 'utf8',
      timeout: 30_000,
    });

    assert.ifError(result.error);
    const home = readFileSync(probe, 'utf8').trim();
    assert.equal(dirname(home), scratch);
    assert.match(basename(home), /^locus-dogfood\./);
    assert.equal(existsSync(home), false, 'signal must not leave the dogfood home behind');
    assert.deepEqual(readdirSync(scratch), ['keep']);
  });
}

// Unlike the stubbed fallback cases above, nothing is redirected here: the
// real mktemp runs, so the directory the script creates is the one checked.
test('dogfood home is really created beneath /tmp when TMPDIR is unset', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-real-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const fixtureRoot = join(root, 'fixture');
  const bin = join(fixtureRoot, 'target', 'debug');
  mkdirSync(join(fixtureRoot, 'scripts'), { recursive: true });
  mkdirSync(bin, { recursive: true });
  writeFileSync(join(fixtureRoot, 'scripts', 'dogfood.sh'), readFileSync(script));
  writeFileSync(join(bin, 'cargo'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'locus-mcp'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  const probe = join(root, 'probe');
  writeFileSync(join(bin, 'locus'), `#!/bin/bash
case "$1" in
  init) printf '%s\\n' "$LOCUS_HOME" > "$PROBE_FILE"; [[ -d "$LOCUS_HOME" ]] || exit 88 ;;
  quickstart) exit 42 ;;
esac
`, { mode: 0o755 });
  const env = { PATH: process.env.PATH, HOME: process.env.HOME, PROBE_FILE: probe };
  const result = spawnSync('bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
    cwd: root, env, encoding: 'utf8',
  });
  const home = readFileSync(probe, 'utf8').trim();
  t.after(() => rmSync(home, { recursive: true, force: true }));
  assert.equal(result.status, 42);
  assert.equal(dirname(home), '/tmp');
  assert.match(basename(home), /^locus-dogfood\.[A-Za-z0-9]{6}$/);
  assert.equal(existsSync(home), false, 'cleanup trap removes the home');
});

test('multi-tenant probe directory is created as one path under a TMPDIR containing spaces', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-mt-space-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  // Double and trailing spaces would each split into extra mktemp arguments if
  // the template were ever unquoted.
  const scratch = join(root, 'tmp  with   spaces ');
  mkdirSync(scratch);
  const probe = join(root, 'probe');
  // Observe the live directory from inside init: it must exist, be a single
  // child of the exact TMPDIR, and hold LOCUS_HOME.
  const harness = String.raw`
source "$1"
locus() {
  if [[ "$1" == init ]]; then
    [[ -d "$PWD" && "${'$'}{PWD%/*}" == "$TMPDIR" && "$PWD" == "$TMPDIR"/locus-mt-dogfood.* && "$LOCUS_HOME" == "$PWD/home" ]] || exit 43
    printf '%s\n' "$PWD" > "$PROBE_FILE"
  fi
  return 1
}
set +e
mt_grant_probe
exit "$?"
`;
  const result = spawnSync('bash', ['-c', harness, 'dogfood-test', script], {
    cwd: root,
    env: { ...process.env, TMPDIR: scratch, PROBE_FILE: probe },
    encoding: 'utf8',
  });
  assert.equal(result.signal, null);
  assert.equal(result.status, 1, 'probe must reach init under the spaced TMPDIR');
  const probeRoot = readFileSync(probe, 'utf8').trim();
  assert.equal(dirname(probeRoot), scratch);
  assert.match(basename(probeRoot), /^locus-mt-dogfood\.[A-Za-z0-9]{6}$/);
  assert.equal(existsSync(probeRoot), false, 'failure path removes the probe root');
  assert.deepEqual(readdirSync(scratch), []);
  assert.deepEqual(readdirSync(root).sort(), ['probe', 'tmp  with   spaces ']);
});

test('multi-tenant probe keeps LOCUS_HOME inside its root under a relative TMPDIR containing spaces', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-mt-relative-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const relativeParent = 'relative tmp  directory';
  mkdirSync(join(root, relativeParent));
  const probe = join(root, 'probe');
  // The probe cds into its root before init, so a relative TMPDIR would make a
  // relative LOCUS_HOME resolve under the root a second time.
  const harness = String.raw`
source "$1"
locus() {
  if [[ "$1" == init ]]; then
    printf '%s\n' "$PWD" > "$PROBE_FILE"
    [[ "$LOCUS_HOME" == "$PWD/home" ]] || exit 43
  fi
  return 1
}
set +e
mt_grant_probe
exit "$?"
`;
  const result = spawnSync('bash', ['-c', harness, 'dogfood-test', script], {
    cwd: root,
    env: { ...process.env, TMPDIR: relativeParent, PROBE_FILE: probe },
    encoding: 'utf8',
  });
  assert.equal(result.signal, null);
  assert.equal(result.status, 1, result.stderr);
  const probeRoot = readFileSync(probe, 'utf8').trim();
  assert.equal(realpathSync(dirname(probeRoot)), realpathSync(join(root, relativeParent)));
  assert.match(basename(probeRoot), /^locus-mt-dogfood\.[A-Za-z0-9]{6}$/);
  assert.equal(existsSync(probeRoot), false);
  assert.deepEqual(readdirSync(join(root, relativeParent)), []);
});

test('dogfood home stays absolute under a relative TMPDIR', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'locus-dogfood-relative-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const fixtureRoot = join(root, 'fixture');
  const bin = join(fixtureRoot, 'target', 'debug');
  mkdirSync(join(root, 'rel'));
  mkdirSync(bin, { recursive: true });
  mkdirSync(join(fixtureRoot, 'scripts'));
  writeFileSync(join(fixtureRoot, 'scripts', 'dogfood.sh'), readFileSync(script));
  writeFileSync(join(bin, 'cargo'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(bin, 'locus-mcp'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  // The script cds into $LOCUS_HOME/project before init, so a relative TMPDIR
  // would leave LOCUS_HOME resolving under the project a second time.
  writeFileSync(join(bin, 'locus'), `#!/bin/bash
case "$1" in
  init)
    printf '%s\\n' "$LOCUS_HOME" > "$PROBE_FILE"
    [[ "$LOCUS_HOME" == /* && -d "$LOCUS_HOME" && "$PWD" == "$LOCUS_HOME/project" ]] || exit 89
    ;;
  quickstart) exit 42 ;;
esac
`, { mode: 0o755 });
  const probe = join(root, 'probe');
  const result = spawnSync('bash', [join(fixtureRoot, 'scripts', 'dogfood.sh')], {
    cwd: root,
    env: { PATH: process.env.PATH, HOME: process.env.HOME, TMPDIR: 'rel', PROBE_FILE: probe },
    encoding: 'utf8',
  });
  assert.equal(result.signal, null);
  assert.equal(result.status, 42, result.stderr);
  const home = readFileSync(probe, 'utf8').trim();
  assert.equal(realpathSync(dirname(home)), realpathSync(join(root, 'rel')));
  assert.equal(existsSync(home), false);
  assert.deepEqual(readdirSync(join(root, 'rel')), []);
});

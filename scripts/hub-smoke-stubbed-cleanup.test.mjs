// Run: node --test scripts/hub-smoke-stubbed-cleanup.test.mjs
// Hermetic: runs a copy of hub-smoke.sh against a stub `locus`, so no build or broker is needed.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import {
  chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync,
} from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const script = join(dirname(fileURLToPath(import.meta.url)), 'hub-smoke.sh');

test('a second mktemp allocation failure exits nonzero and removes the first directory offline', (t) => {
  const root = mkdtempSync('/tmp/locus-mktemp-second-fail-');
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const fakeRoot = join(root, 'repo');
  const bin = join(root, 'bin');
  const home = join(root, 'home');
  const scratch = join(root, 'scratch with spaces');
  const calls = join(root, 'mktemp-calls');
  const created = join(root, 'created-home');
  const reached = join(root, 'smoke-reached');
  const hook = join(root, 'hook.sh');
  mkdirSync(join(fakeRoot, 'scripts'), { recursive: true });
  mkdirSync(bin);
  mkdirSync(home);
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'sentinel');
  copyFileSync(script, join(fakeRoot, 'scripts', 'hub-smoke.sh'));

  const lookup = spawnSync('which', ['mktemp'], { encoding: 'utf8' });
  assert.equal(lookup.status, 0);
  writeFileSync(join(bin, 'mktemp'), `#!/usr/bin/env bash
printf '%s\n' "\${!#}" >> "$MKTEMP_CALLS"
if [[ $(wc -l < "$MKTEMP_CALLS" | tr -d ' ') -eq 2 ]]; then
  exit 1
fi
path="$($REAL_MKTEMP "$@")" || exit 1
mkdir "$path/nested"
printf 'payload\n' > "$path/nested/file"
printf '%s\n' "$path" > "$CREATED_HOME"
printf '%s\n' "$path"
`, { mode: 0o755 });
  writeFileSync(hook, `od() { : > "$SMOKE_REACHED"; return 97; }
jq() { : > "$SMOKE_REACHED"; return 98; }
cargo() { : > "$SMOKE_REACHED"; return 99; }
locus() { : > "$SMOKE_REACHED"; return 96; }
`);

  const result = spawnSync('bash', [join(fakeRoot, 'scripts', 'hub-smoke.sh')], {
    env: {
      ...process.env,
      HOME: home,
      TMPDIR: scratch,
      PATH: `${bin}:${process.env.PATH}`,
      BASH_ENV: hook,
      MKTEMP_CALLS: calls,
      CREATED_HOME: created,
      SMOKE_REACHED: reached,
      REAL_MKTEMP: lookup.stdout.trim(),
    },
    encoding: 'utf8',
    timeout: 15_000,
  });

  assert.equal(result.error, undefined);
  assert.equal(result.signal, null);
  assert.equal(result.status, 1);
  assert.equal(result.stdout, '');
  assert.equal(result.stderr.trim(), 'error: hub-smoke could not create temporary project directory');
  assert.equal(existsSync(reached), false, 'smoke setup must stop before external commands run');
  assert.deepEqual(readFileSync(calls, 'utf8').trim().split('\n'), [
    `${scratch}/locus-hub-smoke.XXXXXX`,
    `${scratch}/locus-hub-proj.XXXXXX`,
  ]);
  const firstHome = readFileSync(created, 'utf8').trim();
  assert.equal(firstHome.startsWith(`${scratch}/locus-hub-smoke.`), true);
  assert.equal(existsSync(firstHome), false, 'cleanup must remove the first allocated directory');
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'sentinel');
});

test('mktemp receives distinct directory and error-file templates under TMPDIR offline', (t) => {
  const root = mkdtempSync('/tmp/locus-mktemp-argv-');
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scratch = join(root, "scratch with spaces [*] 'quoted'");
  const record = join(root, 'mktemp-argv');
  const hook = join(root, 'hook.sh');
  mkdirSync(scratch);
  // NUL-delimited arguments and empty records preserve argument boundaries.
  // Exit at the first CLI probe, after allocation, before any build or broker.
  writeFileSync(hook, `mktemp() {
  { printf '%s\\0' "$@"; printf '\\0'; } >> "$MKTEMP_ARGV"
  command mktemp "$@"
}
jq() { exit 74; }
cargo() { exit 75; }
locus() { exit 73; }
`);
  const result = spawnSync('bash', [script], {
    env: {
      PATH: process.env.PATH, HOME: root, TMPDIR: scratch,
      BASH_ENV: hook, MKTEMP_ARGV: record,
      LOCUS_CONTROL_CAPABILITY: 'synthetic-test-capability',
    },
    encoding: 'utf8',
    timeout: 15_000,
  });

  assert.equal(result.error, undefined);
  assert.equal(result.signal, null);
  assert.equal(result.status, 73, 'must reach the offline CLI probe after allocating');
  assert.equal(result.stdout, '');
  assert.equal(result.stderr, '');
  const recorded = readFileSync(record, 'utf8');
  assert.ok(recorded.endsWith('\0\0'), 'every call must have a complete record');
  const calls = recorded.slice(0, -2).split('\0\0').map((call) => call.split('\0'));
  assert.deepEqual(calls, [
    ['-d', `${scratch}/locus-hub-smoke.XXXXXX`],
    ['-d', `${scratch}/locus-hub-proj.XXXXXX`],
    [`${scratch}/locus-hub-smoke-err.XXXXXX`],
  ]);
  assert.equal(new Set(calls.map((args) => args.at(-1))).size, 3,
    'all three resources must use distinct templates');
  assert.deepEqual(readdirSync(scratch), [], 'the EXIT trap must remove the allocations');
});

test('stubbed mktemp records TMPDIR-scoped templates and created paths offline', (t) => {
  const root = mkdtempSync('/tmp/locus-mktemp-stub-');
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const fakeRoot = join(root, 'repo');
  const bin = join(root, 'bin');
  const scratch = join(root, "scratch with spaces [*] 'quoted'");
  const templates = join(root, 'mktemp-templates');
  const created = join(root, 'mktemp-created');
  const resources = join(root, 'resources');
  mkdirSync(join(fakeRoot, 'scripts'), { recursive: true });
  mkdirSync(join(fakeRoot, 'target', 'debug'), { recursive: true });
  mkdirSync(join(fakeRoot, 'schema'));
  mkdirSync(join(fakeRoot, 'docs'));
  mkdirSync(join(fakeRoot, 'integrations', 'phantom'), { recursive: true });
  mkdirSync(bin);
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'sentinel');
  copyFileSync(script, join(fakeRoot, 'scripts', 'hub-smoke.sh'));

  const lookup = spawnSync('which', ['mktemp'], { encoding: 'utf8' });
  assert.equal(lookup.status, 0);
  writeFileSync(join(bin, 'mktemp'), `#!/usr/bin/env bash
printf '%s\\0' "$@" >> "$MKTEMP_TEMPLATES"
printf '\\0' >> "$MKTEMP_TEMPLATES"
path="$($REAL_MKTEMP "$@")" || exit 1
printf '%s\\n' "$path" >> "$MKTEMP_CREATED"
printf '%s\\n' "$path"
`, { mode: 0o755 });
  writeFileSync(join(fakeRoot, 'target', 'debug', 'locus'), stub, { mode: 0o755 });
  for (const f of ['agent-report', 'doctor', 'hub-gate', 'mcp-grant']) {
    writeFileSync(join(fakeRoot, 'schema', `${f}.schema.json`), '{}');
  }
  for (const f of ['docs/hub-integration.md', 'integrations/phantom/README.md',
    'integrations/phantom/fleet-preflight.md']) {
    writeFileSync(join(fakeRoot, f), '');
  }

  const result = spawnSync('bash', [join(fakeRoot, 'scripts', 'hub-smoke.sh')], {
    env: {
      ...process.env,
      PATH: `${bin}:${process.env.PATH}`,
      HOME: root,
      TMPDIR: scratch,
      REAL_MKTEMP: lookup.stdout.trim(),
      MKTEMP_TEMPLATES: templates,
      MKTEMP_CREATED: created,
      RESOURCE_LOG: resources,
    },
    encoding: 'utf8',
    timeout: 15_000,
  });

  assert.equal(result.error, undefined);
  assert.equal(result.signal, null);
  assert.equal(result.status, 0, `${result.stdout}${result.stderr}`);
  assert.ok(result.stdout.includes('== hub-smoke OK =='));

  const recordedTemplates = readFileSync(templates, 'utf8');
  assert.ok(recordedTemplates.endsWith('\0\0'), 'every mktemp call must record a complete argv frame');
  const templateCalls = recordedTemplates.slice(0, -2).split('\0\0').map((call) => call.split('\0'));
  assert.deepEqual(templateCalls, [
    ['-d', `${scratch}/locus-hub-smoke.XXXXXX`],
    ['-d', `${scratch}/locus-hub-proj.XXXXXX`],
    [`${scratch}/locus-hub-smoke-err.XXXXXX`],
  ]);

  const createdPaths = readFileSync(created, 'utf8').trim().split('\n');
  const observedPaths = readFileSync(resources, 'utf8').trim().split('\n');
  assert.deepEqual(createdPaths, observedPaths,
    'hub-smoke must use the exact temporary paths returned by mktemp');
  for (const [index, prefix] of ['locus-hub-smoke.', 'locus-hub-proj.', 'locus-hub-smoke-err.'].entries()) {
    assert.equal(dirname(createdPaths[index]), scratch, `allocation ${index} must stay beneath TMPDIR`);
    assert.ok(createdPaths[index].slice(scratch.length + 1).startsWith(prefix),
      `allocation ${index} must use the expected template prefix`);
    assert.equal(existsSync(createdPaths[index]), false, `allocation ${index} must be removed by the EXIT trap`);
  }
  assert.deepEqual(readdirSync(scratch), ['keep'], 'the EXIT trap must remove only the offline allocations');
});

const stub = `#!/usr/bin/env bash
case "$1 $2" in
  "agent report")
    [[ "\${3:-}" == "--json" ]] || exit 0
    if [[ -f "$LOCUS_HOME/pinned" ]]; then
      echo '{"status":"ready","ready":true,"exit_code":0,"status_oneline":"personal:t","mcp_command":"locus-mcp","required_servers":["locus","phantom"],"mcp_registered":true,"doctor":{"home":"h","verdict":"SAFE"},"commands":[],"home":"h"}'
    else
      echo '{"status":"protected","ready":false,"exit_code":1,"status_oneline":"unpinned","mcp_command":"locus-mcp","required_servers":["locus","phantom"],"mcp_registered":true,"doctor":{"home":"h","verdict":"SAFE"},"commands":[],"home":"h"}'
    fi ;;
  "pin personal") touch "$LOCUS_HOME/pinned" ;;
  "leave "*|"leave ") rm -f "$LOCUS_HOME/pinned" ;;
  "doctor --json") echo '{"version":"x","home":"h","seal_ok":true,"bindings":[],"runtime":{},"approvals":{},"pending_approvals":0,"dual_control_waiting":0,"phantom_on_path":false,"unresolved_phm":[],"autopin":{},"workspace":{},"audit":{},"findings":[],"issues":[],"verdict":"SAFE","ok":true}' ;;
  "whoami --json") echo '{"session_id":"s","binding_alias":"personal","tenant":"t","providers":[],"seal_ok":true,"mode":"m"}' ;;
  "status --json") echo '{"pinned":true,"binding":"personal","tenant":"t","session_id":"s"}' ;;
  "status --oneline")
    errors=("$TMPDIR"/locus-hub-smoke-err.*)
    [[ -d "$LOCUS_HOME" && -f .mcp.json && \${#errors[@]} -eq 1 && -f "\${errors[0]}" ]] || exit 1
    mkdir -p "$LOCUS_HOME/nested" nested
    touch "$LOCUS_HOME/nested/content" nested/content
    printf 'synthetic captured error\\n' > "\${errors[0]}"
    printf '%s\\n' "$LOCUS_HOME" "$PWD" "\${errors[0]}" > "$RESOURCE_LOG"
    echo 'personal:t' ;;
  "mcp mint") exit 1 ;;
esac
exit 0
`;

test('stubbed successful run preserves spaced temporary paths and removes only its resources', (t) => {
  // Short path: keeps any socket path small and the listing below easy to read.
  const tmp = mkdtempSync('/tmp/locus-stub-test-');
  t.after(() => rmSync(tmp, { recursive: true, force: true }));
  const fakeRoot = join(tmp, 'repo');
  const scratch = join(tmp, 'scratch with spaces');
  const hook = join(tmp, 'hook');
  const calls = join(tmp, 'calls');
  mkdirSync(join(fakeRoot, 'scripts'), { recursive: true });
  mkdirSync(join(fakeRoot, 'target', 'debug'), { recursive: true });
  mkdirSync(join(fakeRoot, 'schema'));
  mkdirSync(join(fakeRoot, 'docs'));
  mkdirSync(join(fakeRoot, 'integrations', 'phantom'), { recursive: true });
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'unrelated'), 'keep');
  writeFileSync(hook, `
mktemp() {
  case "$1" in
    -d) [[ $# -eq 2 && "\${2%/*}" == "$TMPDIR" ]] || return 91 ;;
    *)  [[ $# -eq 1 && "\${1%/*}" == "$TMPDIR" ]] || return 91 ;;
  esac
  printf 'mktemp\\n' >> "$CALLS"
  command mktemp "$@"
}
rm() {
  if [[ "\${1:-}" == -rf ]]; then
    [[ $# -eq 5 && "$2" == -- && "\${3%/*}" == "$TMPDIR" &&
       "\${4%/*}" == "$TMPDIR" && "\${5%/*}" == "$TMPDIR" ]] || return 92
    printf 'cleanup\\n' >> "$CALLS"
  fi
  command rm "$@"
}
`);
  copyFileSync(script, join(fakeRoot, 'scripts', 'hub-smoke.sh'));
  const bin = join(fakeRoot, 'target', 'debug', 'locus');
  writeFileSync(bin, stub);
  chmodSync(bin, 0o755);
  for (const f of ['agent-report', 'doctor', 'hub-gate', 'mcp-grant']) {
    writeFileSync(join(fakeRoot, 'schema', `${f}.schema.json`), '{}');
  }
  for (const f of ['docs/hub-integration.md', 'integrations/phantom/README.md',
    'integrations/phantom/fleet-preflight.md']) {
    writeFileSync(join(fakeRoot, f), '');
  }

  const result = spawnSync('bash', [join(fakeRoot, 'scripts', 'hub-smoke.sh')], {
    env: { ...process.env, BASH_ENV: hook, TMPDIR: scratch, CALLS: calls,
      RESOURCE_LOG: join(tmp, 'resources') }, encoding: 'utf8',
  });

  assert.equal(result.status, 0, `${result.stdout}${result.stderr}`);
  assert.ok(result.stdout.includes('== hub-smoke OK =='));
  assert.equal(readFileSync(calls, 'utf8'), 'mktemp\nmktemp\nmktemp\ncleanup\n');
  const resources = readFileSync(join(tmp, 'resources'), 'utf8').trimEnd().split('\n');
  assert.equal(resources.length, 3);
  assert.equal(new Set(resources).size, 3, 'temporary resources must have distinct paths');
  for (const [index, prefix] of ['locus-hub-smoke.', 'locus-hub-proj.', 'locus-hub-smoke-err.'].entries()) {
    assert.equal(dirname(resources[index]), scratch);
    assert.ok(resources[index].slice(scratch.length + 1).startsWith(prefix));
    assert.equal(existsSync(resources[index]), false, `${prefix} resource must be removed`);
  }
  assert.deepEqual(readdirSync(scratch), ['unrelated']);
  assert.equal(readFileSync(join(scratch, 'unrelated'), 'utf8'), 'keep');
  assert.equal(existsSync(scratch), true);
});


test('a failing stubbed smoke command exits nonzero and removes every temporary path offline', (t) => {
  const tmp = mkdtempSync('/tmp/locus-stub-command-failure-');
  t.after(() => rmSync(tmp, { recursive: true, force: true }));
  const fakeRoot = join(tmp, 'repo');
  const scratch = join(tmp, 'scratch with spaces');
  const hook = join(tmp, 'hook');
  const calls = join(tmp, 'calls');
  const failureLog = join(tmp, 'failed-resources');
  mkdirSync(join(fakeRoot, 'scripts'), { recursive: true });
  mkdirSync(join(fakeRoot, 'target', 'debug'), { recursive: true });
  mkdirSync(join(fakeRoot, 'schema'));
  mkdirSync(join(fakeRoot, 'docs'));
  mkdirSync(join(fakeRoot, 'integrations', 'phantom'), { recursive: true });
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'unrelated'), 'keep');
  writeFileSync(hook, `
mktemp() {
  case "$1" in
    -d) [[ $# -eq 2 && "\${2%/*}" == "$TMPDIR" ]] || return 91 ;;
    *)  [[ $# -eq 1 && "\${1%/*}" == "$TMPDIR" ]] || return 91 ;;
  esac
  printf 'mktemp\n' >> "$CALLS"
  command mktemp "$@"
}
rm() {
  if [[ "\${1:-}" == -rf ]]; then
    [[ $# -eq 5 && "$2" == -- && "\${3%/*}" == "$TMPDIR" &&
       "\${4%/*}" == "$TMPDIR" && "\${5%/*}" == "$TMPDIR" ]] || return 92
    printf 'cleanup\n' >> "$CALLS"
  fi
  command rm "$@"
}
`);
  copyFileSync(script, join(fakeRoot, 'scripts', 'hub-smoke.sh'));
  const bin = join(fakeRoot, 'target', 'debug', 'locus');
  writeFileSync(bin, `#!/usr/bin/env bash
case "$1 $2" in
  "agent report")
    [[ "\${3:-}" == "--json" ]] || exit 0
    if [[ -f "$LOCUS_HOME/pinned" ]]; then
      echo '{"status":"ready","ready":true,"exit_code":0,"status_oneline":"personal:t","mcp_command":"locus-mcp","required_servers":["locus","phantom"],"mcp_registered":true,"doctor":{"home":"h","verdict":"SAFE"},"commands":[],"home":"h"}'
    else
      echo '{"status":"protected","ready":false,"exit_code":1,"status_oneline":"unpinned","mcp_command":"locus-mcp","required_servers":["locus","phantom"],"mcp_registered":true,"doctor":{"home":"h","verdict":"SAFE"},"commands":[],"home":"h"}'
    fi ;;
  "pin personal") touch "$LOCUS_HOME/pinned" ;;
  "leave "*|"leave ") rm -f "$LOCUS_HOME/pinned" ;;
  "doctor --json") echo '{"version":"x","home":"h","seal_ok":true,"bindings":[],"runtime":{},"approvals":{},"pending_approvals":0,"dual_control_waiting":0,"phantom_on_path":false,"unresolved_phm":[],"autopin":{},"workspace":{},"audit":{},"findings":[],"issues":[],"verdict":"SAFE","ok":true}' ;;
  "whoami --json") echo '{"session_id":"s","binding_alias":"personal","tenant":"t","providers":[],"seal_ok":true,"mode":"m"}' ;;
  "status --json") echo '{"pinned":true,"binding":"personal","tenant":"t","session_id":"s"}' ;;
  "status --oneline")
    errors=("$TMPDIR"/locus-hub-smoke-err.*)
    [[ -d "$LOCUS_HOME" && -f .mcp.json && \${#errors[@]} -eq 1 && -f "\${errors[0]}" ]] || exit 1
    mkdir -p "$LOCUS_HOME/nested" nested
    touch "$LOCUS_HOME/nested/content" nested/content
    printf 'synthetic captured error\n' > "\${errors[0]}"
    printf '%s\n' "$LOCUS_HOME" "$PWD" "\${errors[0]}" > "$FAILED_RESOURCES"
    printf 'synthetic status failure\n' >&2
    exit 37 ;;
  "mcp mint") exit 1 ;;
esac
exit 0
`);
  chmodSync(bin, 0o755);
  for (const f of ['agent-report', 'doctor', 'hub-gate', 'mcp-grant']) {
    writeFileSync(join(fakeRoot, 'schema', `${f}.schema.json`), '{}');
  }
  for (const f of ['docs/hub-integration.md', 'integrations/phantom/README.md',
    'integrations/phantom/fleet-preflight.md']) {
    writeFileSync(join(fakeRoot, f), '');
  }

  const result = spawnSync('bash', [join(fakeRoot, 'scripts', 'hub-smoke.sh')], {
    env: { ...process.env, BASH_ENV: hook, TMPDIR: scratch, CALLS: calls,
      FAILED_RESOURCES: failureLog }, encoding: 'utf8',
  });

  assert.equal(result.status, 37, `${result.stdout}${result.stderr}`);
  assert.match(result.stderr, /synthetic status failure/);
  assert.ok(result.stdout.includes('ok    status --json'));
  assert.doesNotMatch(result.stdout, /== hub-smoke (OK|FAILED) ==/);
  assert.equal(readFileSync(calls, 'utf8'), 'mktemp\nmktemp\nmktemp\ncleanup\n');
  const resources = readFileSync(failureLog, 'utf8').trimEnd().split('\n');
  assert.equal(resources.length, 3);
  assert.equal(new Set(resources).size, 3, 'temporary resources must have distinct paths');
  for (const [index, prefix] of ['locus-hub-smoke.', 'locus-hub-proj.', 'locus-hub-smoke-err.'].entries()) {
    assert.equal(dirname(resources[index]), scratch);
    assert.ok(resources[index].slice(scratch.length + 1).startsWith(prefix));
    assert.equal(existsSync(resources[index]), false, `${prefix} resource must be removed`);
  }
  assert.deepEqual(readdirSync(scratch), ['unrelated']);
  assert.equal(readFileSync(join(scratch, 'unrelated'), 'utf8'), 'keep');
  assert.equal(existsSync(scratch), true);
});

test('a failing build prerequisite reports its error and removes every temporary path offline', (t) => {
  const tmp = mkdtempSync('/tmp/locus-stub-failure-');
  t.after(() => rmSync(tmp, { recursive: true, force: true }));
  const fakeRoot = join(tmp, 'repo');
  const scratch = join(tmp, 'scratch with spaces');
  const bin = join(tmp, 'bin');
  const home = join(tmp, 'home');
  const record = join(tmp, 'allocations');
  mkdirSync(join(fakeRoot, 'scripts'), { recursive: true });
  mkdirSync(bin);
  // Throwaway HOME keeps the real ~/.cargo/bin off the script's PATH prepend,
  // so the cargo stub below is the one the script finds.
  mkdirSync(home);
  mkdirSync(scratch);
  mkdirSync(join(fakeRoot, 'target', 'debug'), { recursive: true });
  copyFileSync(script, join(fakeRoot, 'scripts', 'hub-smoke.sh'));
  writeFileSync(join(fakeRoot, 'target', 'debug', 'locus'), '#!/usr/bin/env bash\nexit 1\n', { mode: 0o755 });
  writeFileSync(join(scratch, 'keep'), 'sentinel');

  const lookup = spawnSync('which', ['mktemp'], { encoding: 'utf8' });
  assert.equal(lookup.status, 0);
  writeFileSync(join(bin, 'mktemp'), `#!/usr/bin/env bash
path="$("$REAL_MKTEMP" "$@")" || exit 1
printf '%s\\n' "$path" >> "$ALLOCATIONS"
printf '%s\\n' "$path"
`, { mode: 0o755 });
  // Only jq discovery precedes the failed build; never depend on an installed jq.
  writeFileSync(join(bin, 'jq'), '#!/usr/bin/env bash\nexit 99\n', { mode: 0o755 });
  // A failed help probe triggers this build, after all allocations.
  writeFileSync(join(bin, 'cargo'), `#!/usr/bin/env bash
[[ "$*" == 'build -q -p locus-cli' ]] || exit 98
[[ $(wc -l < "$ALLOCATIONS") -eq 3 ]] || exit 98
while IFS= read -r path; do [[ -e "$path" ]] || exit 98; done < "$ALLOCATIONS"
printf 'synthetic cargo build prerequisite failure\\n' >&2
exit 42
`, { mode: 0o755 });

  const env = { HOME: home, TMPDIR: scratch,
    PATH: `${bin}:${process.env.PATH}`, REAL_MKTEMP: lookup.stdout.trim(), ALLOCATIONS: record,
    LOCUS_CONTROL_CAPABILITY: 'synthetic-test-capability' };
  const result = spawnSync('bash', [join(fakeRoot, 'scripts', 'hub-smoke.sh')], {
    env, encoding: 'utf8', timeout: 15_000,
  });

  assert.equal(result.error, undefined);
  assert.equal(result.status, 42);
  assert.equal(result.signal, null);
  assert.match(result.stdout, /building locus with agent report/);
  assert.equal(result.stderr, 'synthetic cargo build prerequisite failure\n');
  assert.doesNotMatch(result.stdout, /== hub-smoke (OK|FAILED) ==/);
  const paths = readFileSync(record, 'utf8').trim().split('\n');
  assert.equal(paths.length, 3);
  assert.equal(new Set(paths).size, 3, 'temporary allocations must have distinct paths');
  for (const [index, prefix] of ['locus-hub-smoke.', 'locus-hub-proj.', 'locus-hub-smoke-err.'].entries()) {
    assert.equal(dirname(paths[index]), scratch);
    assert.ok(paths[index].slice(scratch.length + 1).startsWith(prefix));
    assert.equal(existsSync(paths[index]), false, `allocation ${index} must be removed`);
  }
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'sentinel');
});

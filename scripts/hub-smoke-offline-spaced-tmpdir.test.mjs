// Run: node --test scripts/hub-smoke-offline-spaced-tmpdir.test.mjs
// Offline regression: a TMPDIR containing spaces must survive allocation,
// smoke setup, and cleanup as intact single arguments when every external
// command used by the script is stubbed.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import {
  chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync,
} from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const script = join(dirname(fileURLToPath(import.meta.url)), 'hub-smoke.sh');

function readNulRecords(path) {
  const data = readFileSync(path, 'utf8');
  assert.ok(data.endsWith('\0\0'), `${path} must end with a complete NUL-delimited record`);
  return data.slice(0, -2).split('\0\0').map((record) => record.split('\0'));
}

test('offline smoke keeps a spaced TMPDIR intact across stubs and cleans up its resources', (t) => {
  const root = mkdtempSync('/tmp/locus-hub-smoke-offline-');
  t.after(() => rmSync(root, { recursive: true, force: true }));

  const fakeRoot = join(root, 'repo');
  const scratch = join(root, 'tmp dir with spaces');
  const hook = join(root, 'hook.sh');
  const mktempArgv = join(root, 'mktemp-argv');
  const rmArgv = join(root, 'rm-argv');
  const resourceLog = join(root, 'resources');
  const locus = join(fakeRoot, 'target', 'debug', 'locus');

  mkdirSync(join(fakeRoot, 'scripts'), { recursive: true });
  mkdirSync(join(fakeRoot, 'target', 'debug'), { recursive: true });
  mkdirSync(join(fakeRoot, 'schema'));
  mkdirSync(join(fakeRoot, 'docs'));
  mkdirSync(join(fakeRoot, 'integrations', 'phantom'), { recursive: true });
  mkdirSync(scratch);
  writeFileSync(join(scratch, 'keep'), 'sentinel');

  copyFileSync(script, join(fakeRoot, 'scripts', 'hub-smoke.sh'));
  for (const file of ['agent-report.schema.json', 'doctor.schema.json', 'hub-gate.schema.json', 'mcp-grant.schema.json']) {
    writeFileSync(join(fakeRoot, 'schema', file), '{}');
  }
  for (const file of ['hub-integration.md', 'hub-smoke-output.md']) {
    writeFileSync(join(fakeRoot, 'docs', file), '');
  }
  for (const file of ['README.md', 'fleet-preflight.md']) {
    writeFileSync(join(fakeRoot, 'integrations', 'phantom', file), '');
  }

  writeFileSync(locus, `#!/usr/bin/env bash
set -euo pipefail
if [[ "$#" -eq 1 && "$1" == --version ]]; then
  printf '%s\n' 'locus-test 0.0.0'
  exit 0
fi
if [[ "$#" -eq 1 && "$1" == --help ]]; then
  exit 0
fi
if [[ "$#" -eq 3 && "$1 $2 $3" == 'agent report --help' ]]; then
  exit 0
fi
if [[ "$#" -eq 2 && "$1 $2" == 'init --with-samples' ]]; then
  [[ -d "$LOCUS_HOME" && "\${LOCUS_HOME%/*}" == "$TMPDIR" ]] || exit 71
  touch "$LOCUS_HOME/init-ran"
  exit 0
fi
if [[ "$#" -eq 2 && "$1 $2" == 'pin personal' ]]; then
  touch "$LOCUS_HOME/pinned"
  touch "$LOCUS_HOME/grant-state"
  exit 0
fi
if [[ "$#" -eq 1 && "$1" == leave ]]; then
  rm -f -- "$LOCUS_HOME/pinned" "$LOCUS_HOME/grant-state"
  exit 0
fi
if [[ "$#" -eq 3 && "$1 $2 $3" == 'agent report --json' ]]; then
  if [[ -f "$LOCUS_HOME/pinned" ]]; then
    printf '%s\n' '{"status":"ready","ready":true,"exit_code":0,"status_oneline":"personal:tenant","mcp_command":"locus-mcp","required_servers":["locus","phantom"],"mcp_registered":true,"doctor":{"home":"h","verdict":"SAFE"},"commands":[],"home":"h"}'
  else
    printf '%s\n' '{"status":"protected","ready":false,"exit_code":1,"status_oneline":"unpinned","mcp_command":"locus-mcp","required_servers":["locus","phantom"],"mcp_registered":true,"doctor":{"home":"h","verdict":"SAFE"},"commands":[],"home":"h"}'
  fi
  exit 0
fi
if [[ "$#" -eq 2 && "$1 $2" == 'doctor --json' ]]; then
  printf '%s\n' '{"version":"x","home":"h","seal_ok":true,"bindings":[],"runtime":{},"approvals":{},"pending_approvals":0,"dual_control_waiting":0,"phantom_on_path":false,"unresolved_phm":[],"autopin":{},"workspace":{},"audit":{},"findings":[],"issues":[],"verdict":"SAFE","ok":true}'
  exit 0
fi
if [[ "$#" -eq 2 && "$1 $2" == 'whoami --json' ]]; then
  printf '%s\n' '{"session_id":"ses_123","binding_alias":"personal","tenant":"tenant","providers":[],"seal_ok":true,"mode":"cli"}'
  exit 0
fi
if [[ "$#" -eq 2 && "$1 $2" == 'status --json' ]]; then
  printf '%s\n' '{"pinned":true,"binding":"personal","tenant":"tenant","session_id":"ses_123"}'
  exit 0
fi
if [[ "$#" -eq 2 && "$1 $2" == 'status --oneline' ]]; then
  proj=("$TMPDIR"/locus-hub-proj.*)
  err=("$TMPDIR"/locus-hub-smoke-err.*)
  [[ \${#proj[@]} -eq 1 && -d "\${proj[0]}" ]] || exit 72
  [[ \${#err[@]} -eq 1 && -f "\${err[0]}" ]] || exit 73
  [[ "$PWD" == "\${proj[0]}" ]] || exit 74
  [[ -f .mcp.json ]] || exit 75
  mkdir -p -- "$LOCUS_HOME/nested" "\${proj[0]}/nested"
  printf '%s\n' payload > "$LOCUS_HOME/nested/file"
  printf '%s\n' payload > "\${proj[0]}/nested/file"
  printf '%s\n' payload > "\${err[0]}"
  printf '%s\n' "$LOCUS_HOME" "$PWD" "\${err[0]}" > "$RESOURCE_LOG"
  printf '%s\n' 'personal:tenant'
  exit 0
fi
if [[ "$#" -eq 3 && "$1 $2 $3" == 'mcp mint --help' ]]; then
  exit 0
fi
if [[ "$#" -eq 8 && "$1 $2 $3 $4 $5 $6 $7 $8" == 'mcp mint --binding personal --ttl 5m --label hub-smoke --json' ]]; then
  printf '%s\n' '{"grant_id":"abc123","token":"lmt_abc123.def456","session_id":"ses_123","binding":"personal","expires_at":"2030-01-01T00:00:00Z"}'
  exit 0
fi
if [[ "$#" -eq 3 && "$1 $2 $3" == 'mcp list --json' ]]; then
  if [[ -f "$LOCUS_HOME/grant-state" ]]; then
    printf '%s\n' '[{"grant_id":"abc123","binding":"personal","revoked":false,"live_http_sessions":0}]'
  else
    printf '%s\n' '[]'
  fi
  exit 0
fi
if [[ "$#" -eq 3 && "$1 $2" == 'mcp revoke' ]]; then
  rm -f -- "$LOCUS_HOME/grant-state"
  exit 0
fi
exit 0
`, { mode: 0o755 });
  chmodSync(locus, 0o755);

  writeFileSync(hook, `mktemp() {
  { printf '%s\\0' "$@"; printf '\\0'; } >> "$MKTEMP_ARGV"
  local template="\${!#}" suffix path
  case "$template" in
    "$TMPDIR"/locus-hub-smoke.XXXXXX) suffix='A1B2C3' ;;
    "$TMPDIR"/locus-hub-proj.XXXXXX) suffix='D4E5F6' ;;
    "$TMPDIR"/locus-hub-smoke-err.XXXXXX) suffix='G7H8I9' ;;
    *) return 91 ;;
  esac
  path="\${template/XXXXXX/$suffix}"
  if [[ "\${1:-}" == -d ]]; then
    mkdir -p -- "$path"
  else
    : > "$path"
  fi
  printf '%s\\n' "$path"
}
rm() {
  { printf '%s\\0' "$@"; printf '\\0'; } >> "$RM_ARGV"
  command rm "$@"
}
jq() {
  case "\${1:-}" in
    -e)
      cat >/dev/null
      return 0
      ;;
    -r)
      cat >/dev/null
      printf '%s\\n' 'abc123'
      return 0
      ;;
    .)
      cat >/dev/null
      return 0
      ;;
  esac
  cat >/dev/null
  return 0
}
cargo() { return 97; }
`);

  const result = spawnSync('bash', [join(fakeRoot, 'scripts', 'hub-smoke.sh')], {
    cwd: fakeRoot,
    env: {
      ...process.env,
      BASH_ENV: hook,
      TMPDIR: scratch,
      LOCUS_CONTROL_CAPABILITY: 'synthetic-test-capability',
      MKTEMP_ARGV: mktempArgv,
      RM_ARGV: rmArgv,
      RESOURCE_LOG: resourceLog,
    },
    encoding: 'utf8',
    timeout: 15_000,
  });

  assert.equal(result.error, undefined);
  assert.equal(result.signal, null);
  assert.equal(result.status, 0, `${result.stdout}${result.stderr}`);
  assert.match(result.stdout, /^== hub-smoke OK ==$/m);
  assert.doesNotMatch(result.stdout, /^skip\s/m);
  assert.equal(result.stderr, '');

  const mktempCalls = readNulRecords(mktempArgv);
  assert.deepEqual(mktempCalls, [
    ['-d', `${scratch}/locus-hub-smoke.XXXXXX`],
    ['-d', `${scratch}/locus-hub-proj.XXXXXX`],
    [`${scratch}/locus-hub-smoke-err.XXXXXX`],
  ], 'mktemp must receive each TMPDIR-based template as one intact argument');

  const resources = readFileSync(resourceLog, 'utf8').trimEnd().split('\n');
  assert.deepEqual(resources, [
    `${scratch}/locus-hub-smoke.A1B2C3`,
    `${scratch}/locus-hub-proj.D4E5F6`,
    `${scratch}/locus-hub-smoke-err.G7H8I9`,
  ]);

  const rmCalls = readNulRecords(rmArgv);
  assert.ok(rmCalls.some((args) => JSON.stringify(args) === JSON.stringify([
    '-rf', '--',
    `${scratch}/locus-hub-smoke.A1B2C3`,
    `${scratch}/locus-hub-proj.D4E5F6`,
    `${scratch}/locus-hub-smoke-err.G7H8I9`,
  ])), 'cleanup must remove the three allocated paths in one rm -rf -- call');

  for (const path of resources) {
    assert.equal(existsSync(path), false, `${path} must be removed by cleanup`);
  }
  assert.deepEqual(readdirSync(scratch), ['keep']);
  assert.equal(readFileSync(join(scratch, 'keep'), 'utf8'), 'sentinel');
}
);
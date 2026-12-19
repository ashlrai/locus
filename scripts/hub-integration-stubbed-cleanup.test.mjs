// Run: node --test scripts/hub-integration-stubbed-cleanup.test.mjs
// Hermetic: runs hub-integration-test.sh against stub locus/node/jq/cargo
// and curl functions, so no build, broker or network is needed.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const script = join(dirname(fileURLToPath(import.meta.url)), 'hub-integration-test.sh');

for (const [missing, diagnostic] of [
  ['jq', 'error: jq is required'],
  ['node', 'error: node is required for pure helper checks'],
]) {
  test(`missing ${missing} exits nonzero before starting integration commands`, (t) => {
    const root = mkdtempSync(join(tmpdir(), 'locus-hub-int-prerequisite-'));
    t.after(() => rmSync(root, { recursive: true, force: true }));
    const bin = join(root, 'bin');
    const home = join(root, 'home');
    const scratch = join(root, 'tmp');
    const scripts = join(root, 'scripts');
    const calls = join(root, 'unexpected-calls');
    for (const path of [bin, home, scratch, scripts]) mkdirSync(path);

    // The script prepends its own target directories and HOME's Cargo bin to
    // PATH. Run an unchanged copy under a fresh root to isolate all lookups.
    const isolatedScript = join(scripts, 'hub-integration-test.sh');
    copyFileSync(script, isolatedScript);
    for (const tool of ['dirname', 'od', 'tr']) {
      symlinkSync(`/usr/bin/${tool}`, join(bin, tool));
    }
    // Only the other prerequisite is available. Any attempted workload or
    // allocation is recorded and fails locally, without running real tools.
    for (const tool of [missing === 'jq' ? 'node' : 'jq', 'mktemp', 'cargo', 'locus', 'locus-mcp', 'curl']) {
      writeFileSync(join(bin, tool), '#!/bin/bash\nprintf "%s\\n" "$0" >> "$CALLS"\nexit 99\n', { mode: 0o755 });
    }

    const result = spawnSync('/bin/bash', [isolatedScript], {
      cwd: root,
      env: { PATH: bin, HOME: home, TMPDIR: scratch, CALLS: calls },
      encoding: 'utf8',
      timeout: 5_000,
    });

    assert.ifError(result.error);
    assert.equal(result.signal, null);
    assert.equal(result.status, 1, 'missing prerequisite must cause a failure exit');
    assert.equal(result.stderr, `${diagnostic}\n`);
    assert.equal(result.stdout, '');
    assert.equal(existsSync(calls), false, 'no integration commands or allocations must run');
    assert.deepEqual(readdirSync(home), []);
    assert.deepEqual(readdirSync(scratch), []);
  });
}

test('first temporary directory allocation failure stops integration commands', () => {
  const result = spawnSync('bash', [join(dirname(script), 'tests/hub-integration-first-mktemp.sh')]);
  assert.equal(result.error, undefined);
  assert.equal(result.signal, null);
  assert.equal(result.status, 0, 'shell regression test must pass');
});

test('stubbed mktemp records distinct expected templates for home and project', (t) => {
  const scratch = mkdtempSync(join(tmpdir(), 'locus-hub-int-templates-'));
  t.after(() => rmSync(scratch, { recursive: true, force: true }));
  const tmp = join(scratch, 'tmp with spaces');
  const home = join(scratch, 'home');
  const templates = join(scratch, 'templates');
  const observed = join(scratch, 'observed');
  mkdirSync(tmp);
  mkdirSync(home);

  const stub = `
node() { :; }
jq() { :; }
cargo() { :; }
mktemp() {
  local template="\${!#}" path
  printf '%s\\n' "$template" >> "$TEMPLATES"
  path="$(command mktemp "$@")" || return
  printf '%s\\n' "$path"
}
locus() {
  if [[ "\${1:-}" == agent && "\${2:-}" == report && "\${3:-}" == --help ]]; then
    return 0
  fi
  if [[ "\${1:-}" == --version ]]; then
    printf 'locus-stub\\n'
    return 0
  fi
  if [[ "\${1:-}" == init ]]; then
    [[ -d "$SMOKE_HOME" && -d "$SMOKE_PROJ" && "$SMOKE_HOME" != "$SMOKE_PROJ" ]] || return 74
    printf '%s\\n' "$SMOKE_HOME" "$SMOKE_PROJ" > "$OBSERVED"
    return 73
  fi
  return 0
}
export -f node jq cargo mktemp locus
exec bash "$1"
`;

  const result = spawnSync('bash', ['-c', stub, 'mktemp-templates', script], {
    env: {
      PATH: process.env.PATH,
      HOME: home,
      TMPDIR: tmp,
      TEMPLATES: templates,
      OBSERVED: observed,
      LOCUS_CONTROL_CAPABILITY: 'synthetic',
    },
    encoding: 'utf8',
  });

  assert.equal(result.error, undefined);
  assert.equal(result.signal, null);
  assert.equal(result.status, 73, 'the injected init stop must propagate after recording the templates');
  const seen = readFileSync(templates, 'utf8').trim().split('\n');
  assert.deepEqual(seen, [
    `${tmp}/locus-hub-int.XXXXXX`,
    `${tmp}/locus-hub-int-proj.XXXXXX`,
  ], 'mktemp must receive the distinct expected home and project templates');
  const [smokeHome, smokeProj] = readFileSync(observed, 'utf8').trim().split('\n');
  assert.notEqual(smokeHome, smokeProj, 'home and project must allocate different directories');
  assert.match(basename(smokeHome), /^locus-hub-int\.[^/]+$/,
    'SMOKE_HOME must use the home prefix');
  assert.match(basename(smokeProj), /^locus-hub-int-proj\.[^/]+$/,
    'SMOKE_PROJ must use the project prefix');
  assert.equal(existsSync(smokeHome), false, 'cleanup must remove the temporary home');
  assert.equal(existsSync(smokeProj), false, 'cleanup must remove the temporary project');
});

for (const tmpdirKind of ['absolute', 'relative']) {
  test(`second mktemp failure cleans the populated home with ${tmpdirKind} TMPDIR`, (t) => {
    const scratch = mkdtempSync(join(tmpdir(), 'locus-hub-int-project-failure-'));
    t.after(() => rmSync(scratch, { recursive: true, force: true }));
    const tmp = join(scratch, 'temporary directory');
    const record = join(scratch, 'home.record');
    const calls = join(scratch, 'calls');
    const home = join(scratch, 'home');
    const caller = join(scratch, 'caller project');
    const callerConfig = join(caller, '.mcp.json');
    const originalConfig = '{"mcpServers":{}}\n';
    mkdirSync(tmp);
    mkdirSync(home);
    mkdirSync(caller);
    writeFileSync(callerConfig, originalConfig);
    const sibling = join(tmp, 'keep');
    writeFileSync(sibling, 'untouched');

    const stub = `
  mktemp() {
    # Command substitutions run in subshells; persist the count on disk.
    printf 'mktemp\\n' >> "$CALLS"
    case "$(wc -l < "$CALLS" | tr -d ' ')" in
      1)
        [[ "$#" == 2 && "$1" == -d && "$2" == "$TMPDIR/locus-hub-int.XXXXXX" ]] || return 74
        local created
        created="$(command mktemp "$@")" || return
        printf 'allocated\\n' > "$created/sentinel"
        printf '%s\\n' "$created" > "$RECORD"
        printf '%s\\n' "$created"
        ;;
      2)
        [[ "$#" == 2 && "$1" == -d && "$2" == "$TMPDIR/locus-hub-int-proj.XXXXXX" ]] || return 74
        [[ -d "$(cat "$RECORD")" && -f "$(cat "$RECORD")/sentinel" ]] || return 75
        printf 'injected second mktemp failure\\n' >&2
        return 73
        ;;
      *) return 74 ;;
    esac
  }
  node() { printf 'node\\n' >> "$CALLS"; }
  jq() { printf 'jq\\n' >> "$CALLS"; }
  cargo() { printf 'cargo\\n' >> "$CALLS"; }
  locus() { printf 'locus\\n' >> "$CALLS"; }
  locus-mcp() { printf 'locus-mcp\\n' >> "$CALLS"; }
  export -f mktemp node jq cargo locus locus-mcp
  exec bash "$1"
  `;
    const result = spawnSync('bash', ['-c', stub, 'project-failure', script], {
      cwd: caller,
      env: {
        PATH: process.env.PATH,
        HOME: home,
        TMPDIR: tmpdirKind === 'relative' ? '../temporary directory' : tmp,
        RECORD: record,
        CALLS: calls,
        LOCUS_CONTROL_CAPABILITY: 'synthetic',
      },
      encoding: 'utf8',
    });

    assert.equal(result.error, undefined);
    assert.equal(result.signal, null);
    assert.equal(result.status, 73, 'project allocation failure must propagate');
    assert.match(result.stderr, /injected second mktemp failure/);
    assert.equal(result.stdout, '', 'integration output must not start');
    assert.equal(readFileSync(calls, 'utf8'), 'mktemp\nmktemp\n', 'exactly two allocations and no integration commands must run');
    const allocatedHome = readFileSync(record, 'utf8').trim();
    assert.equal(realpathSync(dirname(allocatedHome)), realpathSync(tmp));
    assert.equal(existsSync(allocatedHome), false, 'the successfully allocated populated home must be removed');
    assert.deepEqual(readdirSync(home), [], 'the isolated user home must remain untouched');
    assert.deepEqual(readdirSync(caller), ['.mcp.json'], 'the caller project must have no new files');
    assert.equal(readFileSync(callerConfig, 'utf8'), originalConfig, 'the caller MCP config must remain untouched');
    assert.deepEqual(readdirSync(tmp), ['keep'], 'cleanup must preserve unrelated files');
    assert.equal(readFileSync(sibling, 'utf8'), 'untouched');
  });
}

for (const prerequisite of ['readme', 'mcp-config']) {
  test(`failure of the ${prerequisite} Node prerequisite removes both populated temporary directories`, (t) => {
    const scratch = mkdtempSync(join(tmpdir(), 'locus-hub-int-prerequisite-failure-'));
    t.after(() => rmSync(scratch, { recursive: true, force: true }));
    const tmp = join(scratch, 'temporary directory');
    const home = join(scratch, 'user-home');
    const record = join(scratch, 'allocated');
    const calls = join(scratch, 'calls');
    mkdirSync(tmp);
    mkdirSync(home);
    writeFileSync(join(tmp, 'keep'), 'untouched');

    const stub = `
node() {
  [[ -d "$SMOKE_HOME" && -d "$SMOKE_PROJ" && "$SMOKE_HOME" != "$SMOKE_PROJ" ]] || return 74
  local prerequisite
  if [[ "$#" == 2 && "$1" == --test && "$2" == "$ROOT/integrations/phantom/readme.test.mjs" ]]; then
    prerequisite=readme
  elif [[ "$1" == --experimental-strip-types && "$2" == --test && "$3" == "$ROOT/integrations/phantom/mcp-config.test.mjs" ]]; then
    prerequisite=mcp-config
  else
    return 74
  fi
  printf '%s\\n' "$prerequisite" >> "$CALLS"
  [[ "$prerequisite" == "$FAIL_PREREQUISITE" ]] || return 0
  mkdir -p "$SMOKE_HOME/nested directory" "$SMOKE_PROJ/nested directory" || return 75
  touch "$SMOKE_HOME/nested directory/fixture" "$SMOKE_PROJ/nested directory/fixture" || return 75
  printf '%s\\n' "$SMOKE_HOME" "$SMOKE_PROJ" > "$RECORD"
  printf 'injected Node prerequisite failure\\n' >&2
  return 73
}
jq() { printf 'jq\\n' >> "$CALLS"; return 76; }
cargo() { printf 'cargo\\n' >> "$CALLS"; return 76; }
locus() { printf 'locus\\n' >> "$CALLS"; return 76; }
locus-mcp() { printf 'locus-mcp\\n' >> "$CALLS"; return 76; }
curl() { printf 'curl\\n' >> "$CALLS"; return 76; }
export -f node jq cargo locus locus-mcp curl
exec bash "$1"
`;
    const result = spawnSync('bash', ['-c', stub, 'prerequisite-failure', script], {
      cwd: scratch,
      env: {
        PATH: process.env.PATH, HOME: home, TMPDIR: tmp, RECORD: record,
        CALLS: calls, FAIL_PREREQUISITE: prerequisite, LOCUS_CONTROL_CAPABILITY: 'synthetic',
      },
      encoding: 'utf8',
      timeout: 10_000,
    });

    assert.ifError(result.error);
    assert.equal(result.signal, null);
    assert.equal(result.status, 73, 'the injected prerequisite failure must propagate');
    assert.match(result.stderr, /injected Node prerequisite failure/);
    assert.equal(result.stdout, '', 'integration output must not start');
    const expectedCalls = prerequisite === 'readme' ? 'readme\n' : 'readme\nmcp-config\n';
    assert.equal(readFileSync(calls, 'utf8'), expectedCalls, 'later integration commands must not run');
    const paths = readFileSync(record, 'utf8').trim().split('\n');
    assert.equal(paths.length, 2);
    assert.notEqual(paths[0], paths[1]);
    for (const path of paths) {
      assert.equal(dirname(path), tmp);
      assert.equal(existsSync(path), false, 'both populated temporary directories must be removed');
    }
    assert.deepEqual(readdirSync(tmp), ['keep']);
    assert.equal(readFileSync(join(tmp, 'keep'), 'utf8'), 'untouched');
    assert.deepEqual(readdirSync(home), [], 'the isolated caller home must remain untouched');
  });
}

// Exported bash functions shadow the real commands in the child script. The
// canned answers exercise the full successful path, including multi-tenant
// MCP, without opening a socket. Filesystem operations remain real.
const harness = `
mktemp() {
  local created
  created="$(command mktemp "$@")" || return
  printf '%s\\n' "$created" >> "$ALLOCATION_RECORD" || return
  printf '%s\\n' "$created"
}
node() {
  cat >/dev/null || return
  [[ "\${HUB_MINT_JSON:-}" == EXPIRED ]] && return 1
  if [[ -n "\${HUB_INT_MCP_OUT:-}" ]]; then
    [[ "$HUB_INT_MCP_OUT" == "$SMOKE_PROJ/hub-merged.mcp.json" ]] || return 76
    printf '{}\\n' > "$HUB_INT_MCP_OUT" || return
  fi
  if [[ -n "\${HUB_MT_MINT_JSON:-}" ]]; then
    [[ -f "$SMOKE_HOME/nested directory/store.txt" &&
       -f "$SMOKE_PROJ/.mcp.json" && -f "$SMOKE_PROJ/hub-merged.mcp.json" &&
       -f "$SMOKE_PROJ/mt-body.json" && -f "$SMOKE_PROJ/mt-init.headers" ]] || return 76
  fi
  return 0
}
jq() {
  case "$*" in
    '-r .token'|'-r .grant_id') cat ;;
    *)
      # Drain the pipe before returning, so pipefail cannot observe SIGPIPE
      # if the producer is scheduled after this stub.
      cat >/dev/null || return
      [[ "$*" != *'has("credential_ref")'* && "$*" != *dogfood-ready.jq* ]]
      ;;
  esac
}
cargo() { :; }
locus-mcp() { :; }
sleep() { :; }
curl() {
  # Only the expected local HTTP requests are simulated. No real curl runs.
  local status body='' headers='' arg
  # Inspect the actual argv boundaries and use the supplied destinations.
  # Recording only paths also keeps the authorization headers out of fixtures.
  local previous=''
  for arg in "$@"; do
    case "$previous" in
      -o) body="$arg" ;;
      -D) headers="$arg" ;;
    esac
    previous="$arg"
  done
  case "$*" in
    *'/health') return 0 ;;
    *'"id":1,'*)
      [[ "$headers" == "$SMOKE_PROJ/mt-init.headers" ]] || return 76
      printf 'Mcp-Session-Id: fixture-session\\r\\n' > "$headers" || return
      status=200 ;;
    *'"id":2,'*) status=200 ;;
    *'"id":3,'*) status=403 ;;
    *'"id":4,'*) status=400 ;;
    *'"id":5,'*) status=401 ;;
    *'X-Locus-Tenant-Token: grant-exp '*) status=401 ;;
    *'X-Locus-Tenant-Token: grant-a '*) status=200 ;;
    *'Authorization: Bearer '*'/mcp') status=401 ;;
    *) return 76 ;;
  esac
  [[ "$body" == "$SMOKE_PROJ/mt-body.json" ]] || return 76
  printf '{}\\n' > "$body" || return
  printf '%s\\0%s\\0' "$body" "$headers" >> "$CURL_PATH_RECORD" || return
  printf '%s' "$status"
}
find() (
  [[ "$#" == 4 && "$2" == -type && "$3" == f && "$4" == -print0 ]] || return 76
  shopt -s nullglob
  local listings=("$TMPDIR"/.locus-hub-int-scan.$$.[0-9]*)
  [[ "\${#listings[@]}" == 1 && -f "\${listings[0]}" ]] || return 76
  printf '%s\\0' "$1" "\${listings[0]}" >> "$FIND_RECORD" || return
  command find "$@"
)
locus() {
  case " $* " in
    *" mcp mint --help "*|*" mcp revoke "*) return 0 ;;
    *" mcp mint "*" --label hub-int-a "*) echo grant-a ;;
    *" mcp mint "*" --label hub-int-b "*) echo grant-b ;;
    *" mcp mint "*" --label hub-int-exp "*) echo grant-exp ;;
    *" mcp list "*) echo '[]' ;;
    *" mcp "*) return 76 ;;
    *" status --oneline "*) [[ -f "$LOCUS_HOME/unpinned" ]] && echo unpinned || echo personal:t ;;
    *" leave "*) : > "$LOCUS_HOME/unpinned" ;;
    *" pin "*) rm -f "$LOCUS_HOME/unpinned" ;;
    *" --ttl 1s "*) echo EXPIRED ;;
    *" init "*)
      [[ -d "$SMOKE_HOME" && -d "$SMOKE_PROJ" && "$LOCUS_HOME" == "$SMOKE_HOME" ]] || return 74
      mkdir -p "$LOCUS_HOME/nested directory" || return 75
      echo seeded > "$LOCUS_HOME/nested directory/store.txt" || return 75
      echo seeded > "$SMOKE_PROJ/fixture.txt"
      printf '%s\\n' "$SMOKE_HOME" "$SMOKE_PROJ" > "$RECORD"
      # Model a scan listing left behind by an interrupted scan; the EXIT trap
      # must remove it even when the rest of the smoke run succeeds.
      : > "$TMPDIR/.locus-hub-int-scan.$$.fixture"
      printf '%s\\n' "$TMPDIR/.locus-hub-int-scan.$$.fixture" > "$SCAN_RECORD"
      if [[ -n "$NEIGHBOR" ]]; then
        # Matching names outside the literal parent must survive even the
        # PID-specific cleanup glob in the EXIT trap.
        mkdir "$NEIGHBOR/\${SMOKE_HOME##*/}" "$NEIGHBOR/\${SMOKE_PROJ##*/}" || return 75
        printf 'neighbor\\n' > "$NEIGHBOR/.locus-hub-int-scan.$$.fixture" || return 75
      fi
      ;;
  esac
  return 0
}
export -f mktemp node jq cargo locus-mcp sleep curl find locus
exec bash "$1"
`;

function runStubbedSmoke(scratch, tmp, record, scanRecord, neighbor = '') {
  const home = join(scratch, 'user-home');
  mkdirSync(home);
  const result = spawnSync('bash', ['-c', harness, 'stub-cleanup', script], {
    cwd: scratch,
    env: {
      PATH: process.env.PATH, HOME: home, TMPDIR: tmp, RECORD: record,
      SCAN_RECORD: scanRecord, FIND_RECORD: join(scratch, 'find.record'),
      ALLOCATION_RECORD: join(scratch, 'allocations.record'), NEIGHBOR: neighbor,
      CURL_PATH_RECORD: join(scratch, 'curl-paths.record'),
      UNEXPECTED_COMMAND: join(scratch, 'injected'),
    },
    encoding: 'utf8',
    timeout: 15_000,
    maxBuffer: 4 * 1024 * 1024,
  });
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status, 0, `${result.stdout}${result.stderr}`);
  assert.doesNotMatch(result.stdout, /^skip\s/m);
  assert.match(result.stdout, /^ok\s+mt: live drop-in slice /m);
  assert.match(result.stdout, /^== hub-integration-test OK ==$/m);
  assert.deepEqual(readdirSync(home), [], 'the isolated caller home must remain untouched');
}

test('stubbed successful run removes both temporary directories', (t) => {
  const scratch = mkdtempSync(join(tmpdir(), 'locus-hub-int-stub-'));
  t.after(() => rmSync(scratch, { recursive: true, force: true }));
  const record = join(scratch, 'home.record');
  const scanRecord = join(scratch, 'scan.record');
  const tmp = join(scratch, 'tmp');
  mkdirSync(tmp);

  runStubbedSmoke(scratch, tmp, record, scanRecord);
  const paths = readFileSync(record, 'utf8').trim().split('\n');
  assert.equal(paths.length, 2, 'both directories must be recorded during the run');
  const [home, project] = paths;
  assert.notEqual(home, project);
  assert.equal(dirname(home), tmp, 'SMOKE_HOME must be allocated beneath TMPDIR');
  assert.equal(existsSync(home), false, 'SMOKE_HOME must be removed on exit');
  assert.equal(dirname(project), tmp, 'SMOKE_PROJ must be allocated beneath TMPDIR');
  assert.equal(existsSync(project), false, 'SMOKE_PROJ must be removed on exit');
  const listing = readFileSync(scanRecord, 'utf8').trim();
  assert.equal(dirname(listing), tmp);
  assert.equal(existsSync(listing), false, 'an outstanding scan listing must be removed on exit');
  assert.deepEqual(readdirSync(tmp), [], 'no temporary file or directory may remain');
});

test('successful run removes both directories under a relative TMPDIR after changing directories', (t) => {
  const scratch = mkdtempSync(join(tmpdir(), 'locus-hub-int-relative-'));
  t.after(() => rmSync(scratch, { recursive: true, force: true }));
  const tmpName = 'relative tmp';
  const tmp = join(scratch, tmpName);
  const record = join(scratch, 'home.record');
  mkdirSync(tmp);

  runStubbedSmoke(scratch, tmpName, record, join(scratch, 'scan.record'));
  const paths = readFileSync(record, 'utf8').trim().split('\n');
  assert.equal(paths.length, 2);
  assert.notEqual(paths[0], paths[1]);
  for (const path of paths) {
    assert.equal(realpathSync(dirname(path)), realpathSync(tmp));
    assert.equal(existsSync(path), false, 'temporary directory must be removed after the successful run');
  }
  assert.deepEqual(readdirSync(tmp), [], 'no temporary file or directory may remain');
});

for (const [label, parent, neighborName] of [
  ['spaced', 'temporary directory with spaces', 'temporary'],
  ['shell metacharacter', 'tmp[ab]*;$(touch "$UNEXPECTED_COMMAND")', 'tmpa-neighbor;$(touch "$UNEXPECTED_COMMAND")'],
]) test(`${label} TMPDIR paths reach find and curl intact and cleanup preserves siblings`, (t) => {
  const scratch = mkdtempSync(join(tmpdir(), 'locus-hub-int-spaced-'));
  t.after(() => rmSync(scratch, { recursive: true, force: true }));
  const tmp = join(scratch, parent);
  const neighbor = join(scratch, neighborName);
  const record = join(scratch, 'home.record');
  const scanRecord = join(scratch, 'scan.record');
  mkdirSync(tmp);
  mkdirSync(neighbor);
  const sibling = join(tmp, 'existing sibling.txt');
  writeFileSync(sibling, 'keep this file\n');

  runStubbedSmoke(scratch, tmp, record, scanRecord, neighbor);
  const paths = readFileSync(record, 'utf8').trim().split('\n');
  assert.equal(paths.length, 2, 'both directories must be recorded during the run');
  const [home, project] = paths;
  assert.notEqual(home, project);
  for (const path of [home, project]) {
    assert.equal(dirname(path), tmp, 'temporary directory must be directly beneath TMPDIR');
    assert.equal(existsSync(path), false, 'temporary directory must be removed on exit');
  }
  const allocations = readFileSync(join(scratch, 'allocations.record'), 'utf8').trim().split('\n');
  assert.equal(allocations.length, 3, 'both smoke directories and the spaced-home probe must be allocated');
  assert.deepEqual(allocations.slice(0, 2), paths);
  assert.equal(dirname(allocations[2]), join(project, 'tmp with spaces'));
  assert.equal(existsSync(allocations[2]), false, 'the spaced-home probe must be removed');
  const curlPaths = readFileSync(join(scratch, 'curl-paths.record'), 'utf8').split('\0');
  assert.equal(curlPaths.pop(), '', 'every curl record must end with NUL');
  const body = join(project, 'mt-body.json');
  const headers = join(project, 'mt-init.headers');
  assert.deepEqual(curlPaths.filter((_, index) => index % 2 === 0), Array(8).fill(body),
    'all eight response body destinations must reach curl as single arguments');
  assert.deepEqual(curlPaths.filter((_, index) => index % 2 === 1), ['', '', headers, '', '', '', '', ''],
    'only initialize must supply the complete header destination');
  for (const path of [body, headers, join(project, 'hub-merged.mcp.json')]) {
    assert.equal(existsSync(path), false, 'generated output must be removed on exit');
  }
  // Each record has the single root argument followed by the listing that
  // existed while find ran. NUL delimiters preserve whitespace in both paths.
  const scans = readFileSync(join(scratch, 'find.record'), 'utf8').split('\0');
  assert.equal(scans.pop(), '', 'every scan record must end with NUL');
  const probe = join(project, 'canary scan');
  assert.deepEqual(scans.filter((_, index) => index % 2 === 0), [probe, probe, home, project]);
  for (const listing of scans.filter((_, index) => index % 2 === 1)) {
    assert.equal(dirname(listing), tmp, 'scan listing must be directly beneath TMPDIR');
    assert.equal(existsSync(listing), false, 'scan listing must be removed');
  }
  assert.deepEqual(readdirSync(tmp), ['existing sibling.txt']);
  const listing = readFileSync(scanRecord, 'utf8').trim();
  assert.equal(dirname(listing), tmp);
  assert.equal(existsSync(listing), false, 'an outstanding scan listing must be removed from TMPDIR');
  assert.equal(readFileSync(sibling, 'utf8'), 'keep this file\n');
  assert.deepEqual(readdirSync(neighbor).sort(), [basename(home), basename(project), basename(listing)].sort(),
    'cleanup must preserve matching directories and scan files outside the literal parent');
  assert.equal(readFileSync(join(neighbor, basename(listing)), 'utf8'), 'neighbor\n');
  assert.equal(existsSync(join(scratch, 'injected')), false, 'path contents must never execute as shell commands');
});

import test from 'node:test';
import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { mkdtemp, readFile, writeFile, rm, chmod } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { spawnSync } from 'node:child_process';
import { anchorsOf, checkMarkdown, collectTargets, repository, slugify } from './check-readme-links.mjs';

const README = join(repository, 'README.md');
const CLI = join(repository, 'scripts/check-readme-links.mjs');

test('repository README: every link resolves', async () => {
  assert.deepEqual(await checkMarkdown(README), { failures: [], warnings: [] });
});

test('README lists the shell installer among the current install options', async () => {
  const readme = await readFile(README, 'utf8');
  const install = readme.split('## Install options\n')[1].split('\n## ', 1)[0];
  // The installer ships: it must not be described as a proposal again.
  assert.doesNotMatch(install, /Proposed shell installer|proposes a/);
  assert.match(install, /scripts\/install\.sh \| bash/);
  assert.match(install, /brew install ashlrai\/tap\/locus/);
  assert.match(install, /npm install -g locus-cli @ashlrai\/locus-mcp/);
  const installer = install.split('### Shell installer\n')[1].split('\n### ', 1)[0];
  assert.match(installer, /locus-<target>\.tar\.gz/);
  assert.match(installer, /\.sha256/);
  assert.match(installer, /missing or mismatched checksum stops/);
  assert.match(installer, /macOS \(Apple Silicon and Intel\)\s+and Linux x86_64 with glibc/);
  assert.match(installer, /not\s+publisher authenticity/);
  assert.match(installer, /\(\.\/docs\/installer\.md\)/);
  assert.match(install, /### Install from source/);
});

test('contributor install investigation reports only core artifacts', async () => {
  const contributing = await readFile(join(repository, 'CONTRIBUTING.md'), 'utf8');
  const script = contributing.match(/python3 - "\$investigation_dir\/artifacts\.jsonl" <<'PY'\n([\s\S]*?)\nPY/);
  assert.ok(script, 'CONTRIBUTING investigation Python command is missing');
  const dir = await mkdtemp(join(tmpdir(), 'locus-artifacts-'));
  try {
    const path = join(dir, 'artifacts.jsonl');
    const artifact = (name, fresh, filename) => ({
      reason: 'compiler-artifact', package_id: 'locus-core 0.5.2',
      target: { name, kind: ['lib'] }, profile: { opt_level: '3' },
      features: [], filenames: [filename], fresh,
    });
    await writeFile(path, [
      { reason: 'build-finished' },
      artifact('other', false, '/tmp/other.rlib'),
      artifact('locus_core', false, '/tmp/liblocus_core-first.rlib'),
      artifact('locus_core', true, '/tmp/liblocus_core-second.rlib'),
    ].map(JSON.stringify).join('\n') + '\n');
    const run = spawnSync('python3', ['-c', script[1], path], { encoding: 'utf8' });
    assert.equal(run.status, 0, run.stderr);
    const lines = run.stdout.trim().split('\n');
    assert.equal(lines.length, 2);
    assert.match(lines[0], /liblocus_core-first\.rlib.*'fresh': False/);
    assert.match(lines[1], /liblocus_core-second\.rlib.*'fresh': True/);
    assert.doesNotMatch(run.stdout, /other\.rlib/);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test('contributor install investigation recipe records cargo args and stops when cargo fails', async () => {
  const contributing = await readFile(join(repository, 'CONTRIBUTING.md'), 'utf8');
  const section = contributing.split('### Investigating repeated compilation during install')[1];
  const recipe = section?.match(/```bash\n([\s\S]*?)\n```/)?.[1];
  assert.ok(recipe, 'CONTRIBUTING investigation recipe is missing');
  const dir = await mkdtemp(join(tmpdir(), 'locus-recipe-'));
  try {
    const cargo = join(dir, 'cargo');
    await writeFile(cargo, `#!/bin/sh
if [ "$1" = "--version" ]; then printf 'cargo test fixture\n'; exit 0; fi
printf '%s\n' "$@" > "$CALL_LOG"
if [ "\${FAIL_INSTALL:-}" = 1 ]; then echo 'fixture failure' >&2; exit 7; fi
printf '%s\n' '{"reason":"compiler-artifact","package_id":"locus-core fixture","target":{"name":"locus_core","kind":["lib"]},"profile":{},"features":[],"filenames":["/tmp/core.rlib"],"fresh":false}'
printf 'Compiling locus-core\nFinished \`release\`\n' >&2
`);
    await chmod(cargo, 0o755);
    // macOS mktemp resolves a bare `mktemp -d` under the per-user Darwin temp
    // directory and ignores TMPDIR, so pin the recipe's investigation dir under
    // `dir` with a shim instead of relying on TMPDIR alone.
    const bashEnv = join(dir, 'env.sh');
    await writeFile(bashEnv, `mktemp() {
  if [[ "$*" == -d ]]; then
    command mktemp -d "$RECIPE_WATCH/mktemp.XXXXXX"
  else
    command mktemp "$@"
  fi
}
`);
    const env = { ...process.env, PATH: `${dir}:${process.env.PATH}`, TMPDIR: dir,
      BASH_ENV: bashEnv, RECIPE_WATCH: dir, CALL_LOG: join(dir, 'args') };
    const run = (extra = {}) => spawnSync('bash', ['-c', recipe], {
      cwd: repository, env: { ...env, ...extra }, encoding: 'utf8',
    });
    const filesUnder = (root) => {
      const out = [];
      const stack = [root];
      while (stack.length) {
        const current = stack.pop();
        for (const ent of readdirSync(current, { withFileTypes: true })) {
          const path = join(current, ent.name);
          if (ent.isDirectory()) stack.push(path);
          else out.push(path);
        }
      }
      return out;
    };
    const success = run();
    assert.equal(success.status, 0, `${success.stderr}\n${success.stdout}`);
    const args = (await readFile(env.CALL_LOG, 'utf8')).trim().split('\n');
    for (const arg of ['--git', '--locked', '--target-dir', '--root', '--message-format=json', 'locus-cli']) {
      assert.ok(args.includes(arg), `missing ${arg} in ${args.join(' ')}`);
    }
    assert.match(args[args.indexOf('--git') + 1], /^file:\/\//);
    const written = filesUnder(dir);
    const artifacts = written.find((path) => path.endsWith('artifacts.jsonl'));
    const log = written.find((path) => path.endsWith('cargo.log'));
    assert.ok(artifacts && log, `recipe outputs missing: ${written.join(', ')}`);
    assert.match(readFileSync(artifacts, 'utf8'), /locus_core/);
    assert.match(readFileSync(log, 'utf8'), /Compiling locus-core/);
    const failed = run({ FAIL_INSTALL: '1' });
    assert.equal(failed.status, 7, failed.stderr);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test('contributor guide: every link resolves', async () => {
  assert.deepEqual(await checkMarkdown(join(repository, 'CONTRIBUTING.md')), { failures: [], warnings: [] });
});

test('GOALS, SECURITY, and integration READMEs: every link resolves', async () => {
  for (const rel of [
    'GOALS.md',
    'SECURITY.md',
    'integrations/phantom/README.md',
    'integrations/ashlr-hub/README.md',
  ]) {
    assert.deepEqual(await checkMarkdown(join(repository, rel)), { failures: [], warnings: [] }, rel);
  }
});

test('CLI exits 0 on the repository README', () => {
  const run = spawnSync(process.execPath, [CLI], { encoding: 'utf8' });
  assert.equal(run.status, 0, run.stderr);
  assert.match(run.stdout, /ok /);
});

test('slugify matches GitHub heading anchors', () => {
  assert.equal(slugify('30-second start'), '30-second-start');
  assert.equal(slugify('MCP (Claude Code / Cursor)'), 'mcp-claude-code--cursor');
  assert.equal(slugify('Supervised launch (provider tools)'), 'supervised-launch-provider-tools');
  assert.equal(anchorsOf('# A\n# A\n# B!').has('a-1'), true);
});

test('collectTargets covers markdown links, html attrs and fenced bare URLs', () => {
  const md = [
    '[a](./x.md) ![i](./i.png) <img src="./og.png">',
    '```bash',
    'curl https://example.com/install.sh | sh',
    '```',
  ].join('\n');
  const targets = collectTargets(md);
  for (const t of ['./x.md', './i.png', './og.png', 'https://example.com/install.sh']) {
    assert.ok(targets.includes(t), `missing ${t}`);
  }
});

test('missing files, missing anchors and malformed URLs fail closed', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'locus-links-'));
  try {
    await writeFile(join(dir, 'exists.md'), '# Target\n\n## Section One\n');
    const cases = [
      ['[x](./nope.md)', /missing file/],
      ['[x](#no-such-heading)', /missing anchor #no-such-heading/],
      ['[x](./exists.md#other-section)', /missing anchor #other-section/],
      ['[x](./exists.md)#section-one', /dangling anchor #section-one outside link destination/],
      ['[x](http://[)', /malformed URL/],
      ['<img src="./missing.png">', /missing file/],
    ];
    for (const [line, pattern] of cases) {
      const path = join(dir, 'case.md');
      await writeFile(path, `# Case\n\n${line}\n`);
      const { failures } = await checkMarkdown(path);
      assert.equal(failures.length, 1, `${line}: ${failures}`);
      assert.match(failures[0], pattern);
    }
    // Anchor into a sibling file does resolve.
    const path = join(dir, 'ok.md');
    await writeFile(path, '[x](./exists.md#section-one)\n');
    assert.deepEqual(await checkMarkdown(path), { failures: [], warnings: [] });
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test('CLI reports each failure and exits 1', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'locus-links-cli-'));
  try {
    const path = join(dir, 'bad.md');
    await writeFile(path, '[x](./nope.md)\n[y](#gone)\n');
    const run = spawnSync(process.execPath, [CLI, path], { encoding: 'utf8' });
    assert.equal(run.status, 1);
    assert.match(run.stderr, /missing file: \.\/nope\.md/);
    assert.match(run.stderr, /missing anchor #gone/);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

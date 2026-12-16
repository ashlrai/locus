import assert from 'node:assert/strict';
import { copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { spawnSync } from 'node:child_process';
import { test } from 'node:test';

function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), 'locus-fast-check-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const home = join(root, 'home');
  mkdirSync(home);
  const env = { ...process.env, HOME: home,
    // The assertions match plain Cargo diagnostics, even when CI forces color.
    CARGO_TERM_COLOR: 'never',
    CARGO_HOME: process.env.CARGO_HOME || join(process.env.HOME, '.cargo'),
    RUSTUP_HOME: process.env.RUSTUP_HOME || join(process.env.HOME, '.rustup') };
  function run(command, args, extraEnv = {}) {
    return spawnSync(command, args, { cwd: root, env: { ...env, ...extraEnv }, encoding: 'utf8' });
  }
  function git(...args) {
    const result = run('git', args);
    assert.equal(result.status, 0, result.stderr);
  }
  copyFileSync(new URL('../rust-toolchain.toml', import.meta.url), join(root, 'rust-toolchain.toml'));
  mkdirSync(join(root, 'scripts'));
  copyFileSync(new URL('./fast-check.mjs', import.meta.url), join(root, 'scripts/fast-check.mjs'));
  copyFileSync(new URL('./fast-check.sh', import.meta.url), join(root, 'scripts/fast-check.sh'));
  writeFileSync(join(root, '.gitignore'), '/home/\n/target/\n');
  writeFileSync(join(root, 'Cargo.toml'), '[workspace]\nmembers = ["crates/alpha", "crates/beta"]\nresolver = "2"\n');
  for (const name of ['alpha', 'beta']) {
    mkdirSync(join(root, `crates/${name}/src`), { recursive: true });
    writeFileSync(join(root, `crates/${name}/Cargo.toml`), `[package]\nname = "${name}"\nversion = "0.1.0"\nedition = "2021"\n`);
    writeFileSync(join(root, `crates/${name}/src/lib.rs`), 'pub fn value() -> u8 {\n    1\n}\n');
  }
  const lock = run('cargo', ['generate-lockfile']);
  assert.equal(lock.status, 0, lock.stderr);
  git('init', '-q');
  git('add', '.');
  git('-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid', 'commit', '-qm', 'fixture');
  git('update-ref', 'refs/remotes/origin/main', 'HEAD');
  return {
    root,
    run,
    git,
    checkMjs: (extraEnv) => run(process.execPath, ['scripts/fast-check.mjs'], extraEnv),
    checkSh: (extraEnv) => run('bash', ['scripts/fast-check.sh'], extraEnv),
  };
}

test('fast-check.mjs: clean temp copy passes formatting and avoids crate builds', (t) => {
  const { checkMjs } = fixture(t);
  const result = checkMjs();
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /PASS fmt\nPASS clippy \(no changed crates\)\nPASS tests \(no changed crates\)\nTotal: \d+s/);
});

test('fast-check.mjs: seeded format error fails before clippy and tests', (t) => {
  const { root, checkMjs } = fixture(t);
  writeFileSync(join(root, 'crates/alpha/src/lib.rs'), 'pub fn value()->u8{1}\n');
  const result = checkMjs();
  assert.equal(result.status, 1);
  assert.match(result.stdout, /FAIL fmt\nTotal: \d+s/);
  assert.doesNotMatch(result.stdout, /PASS fmt|(?:PASS|FAIL) (?:clippy|tests)/);
});

test('fast-check.mjs: changed crate is checked and a failing test blocks the gate', (t) => {
  const { root, checkMjs } = fixture(t);
  writeFileSync(join(root, 'crates/alpha/src/lib.rs'), '#[test]\nfn fails() {\n    assert_eq!(1, 2);\n}\n');
  const result = checkMjs();
  assert.notEqual(result.status, 0, result.stderr);
  assert.match(result.stdout, /PASS fmt\nPASS clippy/);
  assert.match(result.stdout, /FAIL tests\nTotal: \d+s/);
  assert.doesNotMatch(result.stderr, /Checking beta|Compiling beta/);
});

test('fast-check.mjs: untracked crate source is included', (t) => {
  const { root, checkMjs } = fixture(t);
  writeFileSync(join(root, 'crates/beta/build.rs'), 'fn main() {\n    panic!("untracked build script");\n}\n');
  const result = checkMjs();
  assert.notEqual(result.status, 0);
  assert.match(result.stdout, /PASS fmt\nFAIL clippy\nTotal: \d+s/);
});

test('fast-check.mjs: workspace changes check every crate', (t) => {
  const { root, checkMjs } = fixture(t);
  writeFileSync(join(root, 'Cargo.toml'), '[workspace]\nmembers = ["crates/alpha", "crates/beta"]\nresolver = "2"\n# shared change\n');
  const result = checkMjs();
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stderr, /Checking alpha/);
  assert.match(result.stderr, /Checking beta/);
  assert.match(result.stdout, /PASS tests\nTotal: \d+s/);
});

test('fast-check.mjs: missing origin/main fails closed', (t) => {
  const { git, checkMjs } = fixture(t);
  git('update-ref', '-d', 'refs/remotes/origin/main');
  const result = checkMjs();
  assert.equal(result.status, 1);
  assert.match(result.stdout, /FAIL changed-crates\nTotal: \d+s/);
});

test('fast-check.sh: skips tests by default and runs them with LOCUS_FAST_CHECK_TESTS=1', (t) => {
  const { root, checkSh } = fixture(t);
  const clean = checkSh({ LOCUS_FAST_CHECK_TESTS: '' });
  assert.equal(clean.status, 0, clean.stderr);
  assert.match(
    clean.stdout,
    /PASS fmt\nPASS clippy \(no changed crates\)\nPASS tests \(opt-in; hosted CI runs affected tests\)\nTotal: \d+s/,
  );

  writeFileSync(join(root, 'crates/alpha/src/lib.rs'), '#[test]\nfn fails() {\n    assert_eq!(1, 2);\n}\n');
  const skipped = checkSh({ LOCUS_FAST_CHECK_TESTS: '' });
  assert.equal(skipped.status, 0, skipped.stderr);
  assert.match(skipped.stdout, /PASS fmt\nPASS clippy\nPASS tests \(opt-in; hosted CI runs affected tests\)\nTotal: \d+s/);

  const optIn = checkSh({ LOCUS_FAST_CHECK_TESTS: '1' });
  assert.equal(optIn.status, 1, optIn.stderr);
  assert.match(optIn.stdout, /PASS fmt\nPASS clippy/);
  assert.match(optIn.stdout, /FAIL tests\nTotal: \d+s/);
});

test('fast-check.sh: missing origin/main fails closed', (t) => {
  const { git, checkSh } = fixture(t);
  git('update-ref', '-d', 'refs/remotes/origin/main');
  const result = checkSh();
  assert.equal(result.status, 1);
  assert.match(result.stdout, /FAIL changed-crates\nTotal: \d+s/);
});

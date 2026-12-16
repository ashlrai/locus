import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { spawnSync } from 'node:child_process';
import { repository } from './check-readme-links.mjs';

function read(path) {
  return readFileSync(join(repository, path), 'utf8');
}

function gitTracked(...args) {
  const run = spawnSync('git', ['ls-files', '--', ...args], {
    cwd: repository,
    encoding: 'utf8',
  });
  assert.equal(run.status, 0, run.stderr);
  return run.stdout.trim().split('\n').filter(Boolean);
}

test('root hygiene stays contributor-friendly', () => {
  const tracked = new Set(gitTracked());
  for (const path of ['RESULT.md', 'notes.md', 'task_plan.md', 'BRIDGE_NOTES.md', 'target']) {
    assert.ok(!tracked.has(path), `unexpected tracked root artifact: ${path}`);
  }

  const gitignore = read('.gitignore');
  assert.match(gitignore, /^\/target$/m, 'root target/ should stay ignored');
  for (const ignored of ['/RESULT.md', '/notes.md', '/task_plan.md', '/.bridge-evidence/']) {
    assert.match(gitignore, new RegExp(`^${ignored.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}$`, 'm'), `${ignored} should stay ignored`);
  }
});

test('LICENSE stays consistent across published packages', () => {
  const root = read('LICENSE');
  assert.equal(read('npm/LICENSE'), root, 'npm/LICENSE should match the repository LICENSE');
  assert.equal(read('npm-mcp/LICENSE'), root, 'npm-mcp/LICENSE should match the repository LICENSE');
});

test('issue templates steer reporters to the right path', () => {
  const config = read('.github/ISSUE_TEMPLATE/config.yml');
  assert.match(config, /^blank_issues_enabled:\s*false$/m, 'blank issues should stay disabled in favor of templates');
  assert.match(config, /Security vulnerability/, 'security contact link should stay visible');
  assert.match(config, /GitHub Discussions/, 'usage questions should route to Discussions');
  assert.match(config, /CONTRIBUTING\.md#contribute-with-an-agent/, 'contributors should be linked to the agent-friendly flow');

  const bug = read('.github/ISSUE_TEMPLATE/bug_report.yml');
  assert.match(bug, /SECURITY\.md/, 'bug template should keep the private security-report path');
  assert.match(bug, /throwaway `LOCUS_HOME`/, 'bug template should suggest safe reproduction steps');
  assert.match(bug, /Redact tokens and account names\./, 'bug template should remind reporters to redact sensitive details');

  const feature = read('.github/ISSUE_TEMPLATE/feature_request.yml');
  assert.match(feature, /Never paste credentials, tokens, or account secrets into an issue\./, 'feature template should block secret sharing');
  assert.match(feature, /docs\/adapters\.md/, 'feature template should point adapter requests to the adapter docs');
});

test('pull request template keeps contributor expectations visible', () => {
  const pr = read('.github/PULL_REQUEST_TEMPLATE.md');
  assert.match(pr, /What this changes/, 'PR template should ask for a short summary');
  assert.match(pr, /Isolation property/, 'PR template should ask which isolation property changes');
  assert.match(pr, /throwaway `LOCUS_HOME`/, 'PR template should keep the safe local smoke reminder');
  assert.match(pr, /No agent scratch notes, job evidence, or build outputs committed/, 'PR template should forbid scratch artifacts in commits');
  assert.match(pr, /Agent used \(optional\)/, 'PR template should keep the optional agent disclosure');
});

test('contributor guide documents the metadata checks', () => {
  const contributing = read('CONTRIBUTING.md');
  assert.match(contributing, /contributor-metadata\.test\.mjs/, 'CONTRIBUTING.md should list the contributor metadata check');
  assert.match(contributing, /issue and PR templates/, 'CONTRIBUTING.md should mention contributor-facing templates');
});

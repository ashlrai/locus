import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

const rootLicense = readFileSync(new URL('../LICENSE', import.meta.url));
const packages = ['crates/locus-core', 'crates/locus-cli', 'crates/locus-mcp', 'npm', 'npm-mcp'];

for (const directory of packages) {
  test(`${directory} ships the root MIT notice`, () => {
    const notice = readFileSync(new URL(`../${directory}/LICENSE`, import.meta.url));
    assert.deepEqual(notice, rootLicense);
  });
}

import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { firstFailure } from "./fail-report.mjs";
import { parseSha256Sidecar, releaseFromApiBody, releaseShipsArchive, sha256File, verifyBeforeExecute } from "./install-smoke.mjs";
import { gateProblems } from "./os-gate.mjs";
import { cargoArgs, cargoVerbs, runCargo, selectPackages } from "./os-cargo.mjs";
import { isInstallerPath, plan } from "./os-path-gate.mjs";

test("docs-only diffs skip windows and macos", () => {
  const files = ["README.md", "docs/architecture.md"];
  assert.equal(files.some(isInstallerPath), false);
  const decided = plan({ event: "pull_request", schedule: "", smokeCron: "23 16 * * *", files });
  assert.equal(decided.fast_windows, false);
  assert.equal(decided.smoke_windows, false);
  assert.equal(decided.smoke_linux, false);
});

test("pull requests and the merge queue select no windows or macos leg", () => {
  for (const event of ["pull_request", "merge_group"]) {
    for (const files of [["scripts/install.sh"], ["crates/locus-core/src/lib.rs"], ["Cargo.lock"]]) {
      const decided = plan({ event, schedule: "", smokeCron: "23 16 * * *", files });
      assert.equal(decided.fast_windows, false);
      assert.equal(decided.fast_macos, false);
      assert.equal(decided.smoke_windows, false);
      assert.equal(decided.smoke_macos, false);
    }
  }
  const installer = plan({ event: "merge_group", schedule: "", smokeCron: "23 16 * * *", files: ["scripts/install.sh"] });
  assert.equal(installer.smoke_linux, true);
  const code = plan({ event: "pull_request", schedule: "", smokeCron: "23 16 * * *", files: ["crates/locus-core/src/lib.rs"] });
  assert.equal(code.smoke_linux, false);
});

test("the full-suite schedule and dispatch run the fast legs, the smoke schedule runs the smokes", () => {
  const full = plan({ event: "schedule", schedule: "0 10 * * *", smokeCron: "23 16 * * *", files: [] });
  assert.equal(full.fast_windows && full.fast_macos, true);
  assert.equal(full.smoke_windows || full.smoke_macos || full.smoke_linux, false);
  const manual = plan({ event: "workflow_dispatch", schedule: "", smokeCron: "23 16 * * *", files: [] });
  assert.equal(manual.fast_windows && manual.fast_macos && manual.smoke_windows && manual.smoke_macos && manual.smoke_linux, true);
});

test("a path-gate skip passes the OS gate and a failure does not", () => {
  assert.deepEqual(gateProblems({ smoke: { result: "skipped" }, fast: { result: "success" } }), []);
  assert.deepEqual(gateProblems({ smoke: { result: "failure" } }), ["smoke=failure"]);
  assert.deepEqual(gateProblems({ smoke: { result: "cancelled" } }), ["smoke=cancelled"]);
});

test("the first panic becomes file:line", () => {
  const found = firstFailure("thread 'tests::boot' panicked at crates/locus-core/src/lib.rs:12:5:\nnope\n");
  assert.equal(found.file, "crates/locus-core/src/lib.rs");
  assert.equal(found.line, "12");
});

test("a manifest warning is not reported ahead of a later error", () => {
  const found = firstFailure([
    "warning: unused field `homepage`",
    "  --> Cargo.toml:16:1",
    "error: linking with link.exe failed: exit code: 1",
    "  --> crates/locus-cli/src/main.rs:1:1",
  ].join("\n"));
  assert.equal(found.file, "crates/locus-cli/src/main.rs");
  assert.equal(found.line, "1");
});

test("checksum verification fails closed before a caller could execute", () => {
  const dir = mkdtempSync(join(tmpdir(), "locus-sum-"));
  const file = join(dir, "locus");
  writeFileSync(file, "#!/bin/sh\necho ok\n");
  assert.equal(verifyBeforeExecute(file), sha256File(file));
  assert.throws(() => parseSha256Sidecar("not a sidecar", "locus"), /invalid checksum sidecar/);
  assert.throws(() => parseSha256Sidecar("abcd  other\nffff  locus\n", "locus"), /exactly one record/);
});

test("release tag parsing rejects a missing tag", () => {
  assert.equal(releaseFromApiBody({ tag_name: "v0.7.2" }).version, "0.7.2");
  assert.throws(() => releaseFromApiBody({}), /unexpected release tag/);
});

test("a release that lists no archive for this host skips only the archive check", () => {
  const win = "locus-x86_64-pc-windows-msvc.zip";
  const v070 = releaseFromApiBody({
    tag_name: "v0.7.0",
    assets: [{ name: "locus-x86_64-unknown-linux-gnu.tar.gz" }, { name: "locus-x86_64-unknown-linux-gnu.tar.gz.sha256" }],
  });
  assert.equal(releaseShipsArchive(v070, win), false);
  assert.equal(releaseShipsArchive(v070, "locus-x86_64-unknown-linux-gnu.tar.gz"), true);
  assert.equal(releaseShipsArchive(releaseFromApiBody({ tag_name: "v0.7.2", assets: [{ name: `${win}.sha256` }] }), win), true);
  assert.equal(releaseShipsArchive(releaseFromApiBody({ tag_name: "v0.7.2" }), win), true);
});

test("macOS skips cargo test and ubuntu runs only test", () => {
  assert.deepEqual(cargoVerbs("check,build"), ["check", "build"]);
  assert.deepEqual(cargoVerbs("test"), ["test"]);
  assert.deepEqual(cargoVerbs(""), ["check", "build", "test"]);
  assert.throws(() => cargoVerbs("bench"), /unknown cargo verb/);
});

test("the affected test command uses Cargo's default fail-fast behavior", () => {
  const packages = ["locus-cli", "locus-core", "locus-mcp"];
  const metadata = { packages: packages.map((name) => ({ name })) };
  assert.deepEqual(cargoArgs("test", ["locus-cli", "locus-mcp"], metadata), [
    "test", "-p", "locus-cli", "-p", "locus-mcp", "--locked",
  ]);
  assert.deepEqual(cargoArgs("test", packages, metadata), ["test", "--workspace", "--locked"]);
  for (const verb of ["check", "build"]) {
    assert.deepEqual(cargoArgs(verb, packages, metadata), [verb, "--workspace", "--locked", "--all-targets"]);
  }
});

test("affected crates follow the diff and include dependents", () => {
  const metadata = {
    workspace_root: "/src",
    packages: [
      {
        name: "locus-core",
        manifest_path: "/src/crates/locus-core/Cargo.toml",
        dependencies: [],
      },
      {
        name: "locus-cli",
        manifest_path: "/src/crates/locus-cli/Cargo.toml",
        dependencies: [{ name: "locus-core" }],
      },
    ],
  };
  assert.deepEqual(selectPackages(["README.md"], metadata), []);
  assert.deepEqual(selectPackages(["crates/locus-core/src/lib.rs"], metadata), ["locus-cli", "locus-core"]);
  assert.deepEqual(selectPackages(["Cargo.lock"], metadata), ["locus-cli", "locus-core"]);
});

test("workflow schedule strings match the smoke cron env", () => {
  const yml = readFileSync(new URL("../../.github/workflows/ci.yml", import.meta.url), "utf8");
  const crons = [...yml.matchAll(/- cron: "([^"]+)"/g)].map((match) => match[1]);
  assert.ok(crons.includes("0 10 * * *"));
  assert.ok(crons.includes("23 16 * * *"));
  assert.match(yml, /INSTALL_SMOKE_CRON: "23 16 \* \* \*"/);
  assert.match(yml, /FULL_SUITE_CRON: "0 10 \* \* \*"/);
  const smoke = "23 16 * * *";
  const [minute, hour] = smoke.split(" ");
  assert.equal(["0", "57", "59"].includes(minute), false);
  assert.equal(["10", "22"].includes(hour), false);
});

const ciWorkflow = readFileSync(new URL("../../.github/workflows/ci.yml", import.meta.url), "utf8");

function ciJob(id) {
  const job = ciWorkflow.match(new RegExp(`^  ${id}:\\n(?:^ {4}.*\\n|^\\n)*`, "m"));
  assert.ok(job, `missing CI job ${id}`);
  return job[0];
}

test("affected Linux tests run beside Clippy on both pre-merge events", () => {
  const fast = ciJob("fast");
  const wrappers = ciJob("wrappers");
  assert.doesNotMatch(fast + wrappers, /^    (needs|if):/m);
  assert.match(fast, /run: cargo clippy --workspace --all-targets -- -D warnings/);
  assert.doesNotMatch(fast, /scripts\/ci\/os-cargo\.mjs/);
  assert.match(wrappers, /fetch-depth: 0/);
  assert.match(wrappers, /name: Affected tests\n +if: github\.event_name == 'pull_request' \|\| github\.event_name == 'merge_group'/);
  assert.match(wrappers, /CARGO_VERBS: test\n +run: node scripts\/ci\/os-cargo\.mjs/);
});

test("the required fast and wrapper jobs cover checks shared with the Linux full job", () => {
  const full = ciJob("check");
  const fast = ciJob("fast");
  const wrappers = ciJob("wrappers");
  assert.match(ciJob("gate"), /needs: \[fast, wrappers, sandbox, secret-scan, check, msrv, secret-shape\]/);
  for (const command of ["cargo fmt --all -- --check", "cargo clippy --workspace --all-targets -- -D warnings"]) {
    assert.ok(fast.includes(command));
    assert.ok(!full.includes(command));
  }
  for (const command of [
    "node scripts/check-crypto.mjs",
    "node --test scripts/e2e-workspace-selection.test.mjs",
    "node --test scripts/e2e-workspace-spaced-tmpdir.test.mjs",
    "node --test scripts/e2e-workspace-success-cleanup.test.mjs",
    "node --test scripts/e2e-graph-isolation.test.mjs",
  ]) {
    assert.ok(wrappers.includes(command));
    assert.ok(!full.includes(command));
  }
  assert.match(full, /cargo nextest run --workspace --no-fail-fast/);
  assert.match(full, /cargo test --workspace --doc/);
});

test("only the default-branch Linux full job writes the shared test cache", () => {
  const restore = ciJob("wrappers").match(/name: Restore Rust test dependencies[\s\S]*?(?=^      - name:)/m)?.[0];
  const save = ciJob("check").match(/name: Cache Rust test dependencies[\s\S]*?(?=^      - name:)/m)?.[0];
  assert.ok(restore && save);
  const cacheConfig = /uses: Swatinem\/rust-cache@[0-9a-f]{40}[^\n]*\n +with:\n +shared-key: linux-tests\n +cache-bin: false/;
  assert.match(restore, cacheConfig);
  assert.match(save, cacheConfig);
  assert.equal(restore.match(cacheConfig)[0], save.match(cacheConfig)[0]);
  assert.match(restore, /save-if: false/);
  assert.ok(save.includes("save-if: ${{ github.ref == format('refs/heads/{0}', github.event.repository.default_branch) }}"));
  assert.doesNotMatch(ciJob("fast"), /shared-key: linux-tests/);
});

test("runCargo streams output live and resolves after exit even if a descendant holds stdio open", async () => {
  const out = [];
  const err = [];
  const started = Date.now();
  const result = await runCargo(
    [
      "--input-type=commonjs",
      "-e",
      [
        'const { spawn } = require("node:child_process");',
        'console.log("Running unit-tests");',
        'console.error("warning: sample");',
        'const holder = spawn(process.execPath, ["-e", "setTimeout(() => {}, 3000)"], { stdio: ["ignore", 1, 2], detached: true });',
        'holder.unref();',
      ].join(" "),
    ],
    {
      command: process.execPath,
      stdout: { write: (chunk) => out.push(chunk.toString("utf8")) },
      stderr: { write: (chunk) => err.push(chunk.toString("utf8")) },
      drainMs: 100,
    },
  );
  const elapsedMs = Date.now() - started;
  assert.equal(result.status, 0, result.output);
  assert.equal(result.error, undefined);
  assert.ok(elapsedMs < 2000, `expected exit-driven resolution before descendant exited, took ${elapsedMs}ms`);
  assert.match(out.join(""), /Running unit-tests/);
  assert.match(err.join(""), /warning: sample/);
  assert.match(result.output, /Running unit-tests/);
  assert.match(result.output, /warning: sample/);
});

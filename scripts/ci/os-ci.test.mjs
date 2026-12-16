import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { firstFailure } from "./fail-report.mjs";
import {
  parseSha256Sidecar,
  releaseFromApiBody,
  releaseInstallArgs,
  releaseShipsArchive,
  sha256File,
  verifyBeforeExecute,
} from "./install-smoke.mjs";
import {
  cargoArgs,
  cargoVerbs,
  doctestArgs,
  filterScope,
  selectPackages,
  workspaceMetadataFromDisk,
} from "./os-cargo.mjs";
import { isInstallerPath, isPlatformPath, plan } from "./os-path-gate.mjs";

const workflowsDir = new URL("../../.github/workflows/", import.meta.url);
const ciWorkflow = readFileSync(new URL("ci.yml", workflowsDir), "utf8");
const conformanceWorkflow = readFileSync(new URL("conformance.yml", workflowsDir), "utf8");
const coverageWorkflow = readFileSync(new URL("coverage.yml", workflowsDir), "utf8");
const integrationWorkflow = readFileSync(new URL("integration.yml", workflowsDir), "utf8");

function workflowJob(text, id) {
  const job = text.match(new RegExp(`^  ${id}:\\n(?:^ {4}.*\\n|^\\n)*`, "m"));
  assert.ok(job, `missing workflow job ${id}`);
  return job[0];
}

function stepScript(jobText, stepName) {
  const block = jobText.split("      - name: ").find((s) => s.startsWith(stepName + "\n"));
  assert.ok(block, `missing step ${stepName}`);
  const afterRun = block.split("        run: |\n")[1];
  assert.ok(afterRun, `missing shell body for ${stepName}`);
  const lines = [];
  for (const line of afterRun.split("\n")) {
    if (line.trim() && !line.startsWith("          ")) break;
    lines.push(line.slice(10));
  }
  return lines.join("\n");
}

test("docs-only diffs skip windows and macos", () => {
  const files = ["README.md", "docs/architecture.md"];
  assert.equal(files.some(isPlatformPath), false);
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

test("inline OS gates pass on success/skipped and fail closed on failure, cancellation, or empty needs", () => {
  const script = stepScript(workflowJob(ciWorkflow, "gate-linux"), "Require this OS");
  const runGate = (needs) =>
    spawnSync("/bin/bash", ["-c", script], {
      encoding: "utf8",
      env: { ...process.env, NEEDS: needs, GATE_NAME: "Gate (linux)" },
    });
  assert.equal(runGate(JSON.stringify({ smoke: { result: "skipped" }, fast: { result: "success" } })).status, 0);
  assert.notEqual(runGate(JSON.stringify({ smoke: { result: "failure" } })).status, 0);
  assert.notEqual(runGate(JSON.stringify({ smoke: { result: "cancelled" } })).status, 0);
  assert.notEqual(runGate("{}").status, 0);
  assert.notEqual(runGate("").status, 0);
});

test("CI Gate enforces sharded tests on PR/merge_group/full and allows skip only on smoke schedule", () => {
  const script = stepScript(workflowJob(ciWorkflow, "gate"), "Require every needed job");
  const baseNeeds = (overrides = {}) =>
    JSON.stringify({
      check: { result: "skipped" },
      fast: { result: "success" },
      msrv: { result: "skipped" },
      sandbox: { result: "success" },
      "secret-scan": { result: "success" },
      "secret-shape": { result: "success" },
      tests: { result: "success" },
      wrappers: { result: "success" },
      ...overrides,
    });
  const runGate = (event, schedule, needs) =>
    spawnSync("/bin/bash", ["-c", script], {
      encoding: "utf8",
      env: {
        ...process.env,
        EVENT: event,
        SCHEDULE: schedule,
        FULL_SUITE_CRON: "0 10 * * *",
        INSTALL_SMOKE_CRON: "23 16 * * *",
        NEEDS: needs,
      },
    });

  // PR / merge_group: tests must succeed (never skipped).
  assert.equal(runGate("pull_request", "", baseNeeds()).status, 0);
  assert.equal(runGate("merge_group", "", baseNeeds()).status, 0);
  assert.notEqual(runGate("pull_request", "", baseNeeds({ tests: { result: "skipped" } })).status, 0);
  assert.notEqual(runGate("merge_group", "", baseNeeds({ tests: { result: "failure" } })).status, 0);

  // Full schedule / dispatch: check, msrv, and tests must all succeed.
  const fullOk = baseNeeds({ check: { result: "success" }, msrv: { result: "success" } });
  assert.equal(runGate("workflow_dispatch", "", fullOk).status, 0);
  assert.equal(runGate("schedule", "0 10 * * *", fullOk).status, 0);
  assert.notEqual(runGate("schedule", "0 10 * * *", baseNeeds()).status, 0);
  assert.notEqual(runGate("workflow_dispatch", "", baseNeeds({ check: { result: "success" }, msrv: { result: "success" }, tests: { result: "skipped" } })).status, 0);

  // Smoke schedule: check, msrv, and tests may be skipped; security floors cannot.
  assert.equal(runGate("schedule", "23 16 * * *", baseNeeds({ tests: { result: "skipped" } })).status, 0);
  assert.notEqual(runGate("schedule", "23 16 * * *", baseNeeds({ tests: { result: "skipped" }, "secret-scan": { result: "skipped" } })).status, 0);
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

test("release install smoke reuses the workspace target dir for cached dependencies", () => {
  const args = releaseInstallArgs("ashlrai/locus", "v0.7.2", "/work");
  assert.deepEqual(args, [
    "install",
    "--git",
    "https://github.com/ashlrai/locus",
    "--tag",
    "v0.7.2",
    "locus-cli",
    "--locked",
    "--target-dir",
    join("/work", "target"),
    "--root",
    join("/work", ".smoke-release"),
  ]);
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

test("cargo verbs omit redundant check by default and support nextest", () => {
  assert.deepEqual(cargoVerbs("build"), ["build"]);
  assert.deepEqual(cargoVerbs("build,test"), ["build", "test"]);
  assert.deepEqual(cargoVerbs("nextest"), ["nextest"]);
  assert.deepEqual(cargoVerbs(""), ["build", "test"]);
  assert.throws(() => cargoVerbs("bench"), /unknown cargo verb/);
});

test("cargoArgs formats nextest partitions, test, and build cleanly", () => {
  const packages = ["locus-cli", "locus-core", "locus-mcp"];
  const metadata = {
    packages: [
      { name: "locus-cli", targets: [{ kind: ["bin"] }] },
      { name: "locus-core", targets: [{ kind: ["lib"] }] },
      { name: "locus-mcp", targets: [{ kind: ["lib"] }, { kind: ["bin"] }] },
    ],
  };
  assert.deepEqual(
    cargoArgs("nextest", ["locus-core", "locus-mcp"], metadata, { partition: "count:1/2", noFailFast: false }),
    ["nextest", "run", "-p", "locus-core", "-p", "locus-mcp", "--locked", "--partition", "count:1/2"],
  );
  assert.deepEqual(
    cargoArgs("nextest", ["locus-cli"], metadata, { partition: "count:2/2", noFailFast: true }),
    ["nextest", "run", "-p", "locus-cli", "--locked", "--no-fail-fast", "--partition", "count:2/2"],
  );
  assert.deepEqual(cargoArgs("test", ["locus-cli", "locus-mcp"], metadata), [
    "test", "-p", "locus-cli", "-p", "locus-mcp", "--locked",
  ]);
  assert.deepEqual(cargoArgs("test", packages, metadata), ["test", "--workspace", "--locked"]);
  assert.deepEqual(cargoArgs("build", packages, metadata), ["build", "--workspace", "--locked", "--all-targets"]);
  assert.deepEqual(doctestArgs(["locus-core", "locus-mcp"], metadata), [
    "test", "-p", "locus-core", "-p", "locus-mcp", "--doc", "--locked",
  ]);
  assert.equal(doctestArgs(["locus-cli"], metadata), null);
});

test("affected crates follow the diff, include dependents, and filter by shard scope", () => {
  const metadata = {
    workspace_root: "/src",
    packages: [
      {
        name: "locus-core",
        manifest_path: "/src/crates/locus-core/Cargo.toml",
        dependencies: [],
      },
      {
        name: "locus-mcp",
        manifest_path: "/src/crates/locus-mcp/Cargo.toml",
        dependencies: [{ name: "locus-core" }],
      },
      {
        name: "locus-cli",
        manifest_path: "/src/crates/locus-cli/Cargo.toml",
        dependencies: [{ name: "locus-core" }, { name: "locus-mcp" }],
      },
    ],
  };
  assert.deepEqual(selectPackages(["README.md"], metadata), []);
  assert.deepEqual(selectPackages(["crates/locus-cli/src/main.rs"], metadata), ["locus-cli"]);
  assert.deepEqual(selectPackages(["crates/locus-core/src/lib.rs"], metadata), ["locus-cli", "locus-core", "locus-mcp"]);
  assert.deepEqual(selectPackages(["Cargo.lock"], metadata), ["locus-cli", "locus-core", "locus-mcp"]);
  assert.deepEqual(selectPackages([".github/workflows/ci.yml"], metadata), ["locus-cli", "locus-core", "locus-mcp"]);
  assert.deepEqual(selectPackages(["server.json"], metadata), ["locus-cli", "locus-core", "locus-mcp"]);
  assert.deepEqual(filterScope(["locus-cli", "locus-core", "locus-mcp"], "locus-core,locus-mcp"), ["locus-core", "locus-mcp"]);
  assert.deepEqual(filterScope(["locus-cli"], "locus-core,locus-mcp"), []);
  assert.deepEqual(filterScope(["locus-cli"], "locus-cli"), ["locus-cli"]);
});

test("pure-Node workspace metadata reader matches the real Cargo workspace graph", () => {
  const root = new URL("../../", import.meta.url).pathname;
  const meta = workspaceMetadataFromDisk(root);
  const byName = new Map(meta.packages.map((p) => [p.name, p]));
  assert.deepEqual([...byName.keys()].sort(), ["locus-cli", "locus-core", "locus-mcp"]);
  assert.deepEqual(byName.get("locus-core").dependencies.map((d) => d.name), []);
  assert.deepEqual(byName.get("locus-mcp").dependencies.map((d) => d.name), ["locus-core"]);
  assert.deepEqual(byName.get("locus-cli").dependencies.map((d) => d.name), ["locus-core", "locus-mcp"]);
  assert.deepEqual(selectPackages(["crates/locus-core/src/lib.rs"], meta), ["locus-cli", "locus-core", "locus-mcp"]);
  assert.deepEqual(selectPackages(["crates/locus-cli/src/main.rs"], meta), ["locus-cli"]);
});

test("workflow schedule strings match the smoke cron env", () => {
  const crons = [...ciWorkflow.matchAll(/- cron: "([^"]+)"/g)].map((match) => match[1]);
  assert.ok(crons.includes("0 10 * * *"));
  assert.ok(crons.includes("23 16 * * *"));
  assert.match(ciWorkflow, /INSTALL_SMOKE_CRON: "23 16 \* \* \*"/);
  assert.match(ciWorkflow, /FULL_SUITE_CRON: "0 10 \* \* \*"/);
  const smoke = "23 16 * * *";
  const [minute, hour] = smoke.split(" ");
  assert.equal(["0", "57", "59"].includes(minute), false);
  assert.equal(["10", "22"].includes(hour), false);
});

test("sharded Rust tests run in parallel with fast and wrappers on pre-merge and full events", () => {
  const fast = workflowJob(ciWorkflow, "fast");
  const wrappers = workflowJob(ciWorkflow, "wrappers");
  const tests = workflowJob(ciWorkflow, "tests");
  const full = workflowJob(ciWorkflow, "check");

  assert.doesNotMatch(fast + wrappers, /^    (needs|if):/m);
  assert.match(fast, /run: cargo clippy --workspace --all-targets -- -D warnings/);
  assert.doesNotMatch(fast, /scripts\/ci\/os-cargo\.mjs/);
  // Wrappers stays Node/Ruby-only and batches node:test files in parallel.
  assert.doesNotMatch(wrappers, /rust-toolchain|rust-cache|os-cargo\.mjs/);
  assert.match(wrappers, /node --test --test-concurrency=4/);
  assert.match(wrappers, /scripts\/check-crypto\.mjs/);
  assert.match(wrappers, /scripts\/e2e-workspace-selection\.test\.mjs/);
  assert.match(wrappers, /scripts\/e2e-workspace-success-cleanup\.test\.mjs/);
  assert.ok(!full.includes("cargo fmt --all -- --check"));
  assert.ok(!full.includes("cargo clippy --workspace --all-targets -- -D warnings"));

  // Sharded tests select affected crates before installing Rust or restoring caches.
  assert.ok(tests.indexOf("os-cargo.mjs select") < tests.indexOf("dtolnay/rust-toolchain"));
  assert.ok(tests.indexOf("os-cargo.mjs select") < tests.indexOf("Swatinem/rust-cache"));
  assert.match(tests, /crates: locus-core,locus-mcp/);
  assert.match(tests, /crates: locus-cli/);
  assert.match(tests, /partition: count:1\/2/);
  assert.match(tests, /partition: count:2\/2/);
  assert.match(tests, /CARGO_VERBS: nextest/);
  assert.match(workflowJob(ciWorkflow, "gate"), /needs: \[fast, wrappers, sandbox, tests, secret-scan, check, msrv, secret-shape\]/);
});

test("shared caches are written only on default-branch schedule/dispatch and split by profile/scope", () => {
  const tests = workflowJob(ciWorkflow, "tests");
  const sandbox = workflowJob(ciWorkflow, "sandbox");
  const check = workflowJob(ciWorkflow, "check");
  assert.match(tests, /shared-key: \$\{\{ matrix\.cache_key \}\}/);
  assert.match(tests, /cache_key: linux-tests-core/);
  assert.match(tests, /cache_key: linux-tests-cli/);
  assert.match(tests, /save-if: \$\{\{ matrix\.save_cache && \(github\.event_name == 'schedule' \|\| github\.event_name == 'workflow_dispatch'\) && github\.ref == format\('refs\/heads\/\{0\}', github\.event\.repository\.default_branch\) \}\}/);
  assert.match(sandbox, /shared-key: linux-tests-core[\s\S]*save-if: false/);
  assert.match(check, /shared-key: linux-release[\s\S]*save-if: \$\{\{ github\.ref == format\('refs\/heads\/\{0\}', github\.event\.repository\.default_branch\) \}\}/);
  assert.doesNotMatch(workflowJob(ciWorkflow, "fast"), /shared-key: linux-tests/);

  // Every schedule/dispatch OS & install-smoke job saves its cache on default-branch runs.
  for (const jobId of ["windows-fast", "macos-fast", "install-smoke-linux", "install-smoke-windows", "install-smoke-macos"]) {
    const body = workflowJob(ciWorkflow, jobId);
    assert.match(
      body,
      /save-if: \$\{\{ github\.ref == format\('refs\/heads\/\{0\}', github\.event\.repository\.default_branch\) && \(github\.event_name == 'schedule' \|\| github\.event_name == 'workflow_dispatch'\) \}\}/,
      `${jobId} must save its cargo cache on default-branch schedule/dispatch runs`,
    );
  }
  assert.match(workflowJob(ciWorkflow, "windows-fast"), /CARGO_VERBS: build,test/);
  assert.match(workflowJob(ciWorkflow, "macos-fast"), /CARGO_VERBS: build\n/);
});

test("conformance, coverage, and integration workflows avoid redundant jobs and misconfigured caches", () => {
  // Conformance shards into 3 parallel jobs sharing warm caches, with no dead pull_request branch.
  assert.doesNotMatch(conformanceWorkflow, /github\.event_name != 'pull_request'|Classify changes/);
  for (const [id, key] of [["rust-conformance", "linux-tests-core"], ["hub-smoke", "linux-tests-cli"], ["e2e", "linux-release"]]) {
    assert.match(workflowJob(conformanceWorkflow, id), new RegExp(`shared-key: ${key}[\\s\\S]*save-if: false`));
  }

  // Coverage caches target/llvm-cov-target, shards 2 ways, installs both tools in one step.
  assert.match(coverageWorkflow, /workspaces: "\. -> target\/llvm-cov-target"/);
  assert.match(coverageWorkflow, /shard: \[1, 2\]/);
  assert.match(coverageWorkflow, /tool: cargo-nextest,cargo-llvm-cov/);
  assert.doesNotMatch(coverageWorkflow, /components:.*(rustfmt|clippy)/);
  assert.match(coverageWorkflow, /files: coverage\/lcov-1\.info,coverage\/lcov-2\.info/);

  // Integration drops the no-op changes job and matches ci.yml RUSTFLAGS for cache reuse.
  assert.doesNotMatch(integrationWorkflow, /^  changes:/m);
  assert.match(integrationWorkflow, /RUSTFLAGS: -D warnings/);
  assert.match(integrationWorkflow, /shared-key: linux-tests-cli[\s\S]*save-if: false/);
});

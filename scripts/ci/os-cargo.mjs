// Affected-only cargo check, build, test, and nextest runner for CI legs.
// Stops at the first failure (unless NO_FAIL_FAST=1) and prints that failure
// instead of the whole log. Also supports a fast pure-Node `select` mode so
// unaffected shards skip Rust toolchain and cache setup completely.

import { spawnSync } from "node:child_process";
import { appendFileSync, existsSync, readFileSync } from "node:fs";
import { dirname, join, relative, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";
import { failureTail, reportFailure, stripAnsi } from "./fail-report.mjs";

const DOCS = /\.(md|markdown|svg|png|gif|webp|jpg|jpeg)$/i;

function posix(path) {
  return path.split(sep).join("/");
}

function stripTomlComment(line) {
  let inSingle = false;
  let inDouble = false;
  let escaped = false;
  for (let i = 0; i < line.length; i += 1) {
    const ch = line[i];
    if (escaped) {
      escaped = false;
      continue;
    }
    if (inDouble && ch === "\\") {
      escaped = true;
      continue;
    }
    if (!inSingle && ch === '"') inDouble = !inDouble;
    else if (!inDouble && ch === "'") inSingle = !inSingle;
    else if (!inSingle && !inDouble && ch === "#") return line.slice(0, i);
  }
  return line;
}

// Lightweight Cargo workspace reader for pre-toolchain shard selection.
// Produces the subset of `cargo metadata --no-deps --format-version 1` needed
// by `selectPackages` without requiring `cargo` to be installed yet.
export function workspaceMetadataFromDisk(root = process.cwd()) {
  const workspaceRoot = resolve(root);
  const rootToml = readFileSync(join(workspaceRoot, "Cargo.toml"), "utf8");
  const cleanRoot = rootToml.split(/\r?\n/).map(stripTomlComment).join("\n");
  const membersMatch = cleanRoot.match(/\[workspace\][\s\S]*?\bmembers\s*=\s*\[([\s\S]*?)\]/);
  if (!membersMatch) {
    throw new Error(`could not parse [workspace].members from ${join(workspaceRoot, "Cargo.toml")}`);
  }
  const memberDirs = [...membersMatch[1].matchAll(/"([^"]+)"/g)].map((m) => m[1]);
  const manifests = memberDirs.map((dir) => {
    const manifestPath = join(workspaceRoot, dir, "Cargo.toml");
    const text = readFileSync(manifestPath, "utf8");
    const clean = text.split(/\r?\n/).map(stripTomlComment).join("\n");
    const nameMatch = clean.match(/\[package\][\s\S]*?\bname\s*=\s*"([^"]+)"/);
    if (!nameMatch) throw new Error(`could not parse [package].name from ${manifestPath}`);
    return { dir, name: nameMatch[1], manifestPath, clean };
  });

  const known = new Set(manifests.map((m) => m.name));
  const packages = manifests.map(({ dir, name, manifestPath, clean }) => {
    const deps = new Set();
    let inDeps = false;
    for (const raw of clean.split(/\r?\n/)) {
      const line = raw.trim();
      if (!line) continue;
      if (line.startsWith("[")) {
        inDeps = /^\[(?:target\.[^\]]+\.)?(?:dev-|build-)?dependencies(?:\.([^\]]+))?\]$/.test(line);
        const sub = line.match(/^\[(?:target\.[^\]]+\.)?(?:dev-|build-)?dependencies\.([^\]]+)\]$/);
        if (sub) {
          const depName = sub[1].replace(/^["']|["']$/g, "");
          if (known.has(depName) && depName !== name) deps.add(depName);
        }
        continue;
      }
      if (!inDeps) continue;
      const key = line.match(/^([A-Za-z0-9_-]+)\s*=/)?.[1];
      if (key && known.has(key) && key !== name) deps.add(key);
    }
    const targets = [];
    if (existsSync(join(workspaceRoot, dir, "src", "lib.rs"))) {
      targets.push({ kind: ["lib"] });
    }
    return {
      name,
      manifest_path: manifestPath,
      dependencies: [...deps].sort().map((dep) => ({ name: dep })),
      targets,
    };
  });

  return { workspace_root: workspaceRoot, packages };
}

export function selectPackages(files, metadata) {
  const names = new Set(metadata.packages.map((pkg) => pkg.name));
  const byDir = [];
  const depsOf = new Map();
  for (const pkg of metadata.packages) {
    const dir = posix(relative(metadata.workspace_root, dirname(pkg.manifest_path)));
    byDir.push({ dir: dir === "" ? "." : dir, name: pkg.name });
    depsOf.set(pkg.name, pkg.dependencies.map((dep) => dep.name).filter((name) => names.has(name)));
  }
  const global = files.some(
    (file) =>
      file === "Cargo.toml" ||
      file === "Cargo.lock" ||
      file === "rust-toolchain.toml" ||
      file === "server.json" ||
      file === "npm-mcp/package.json" ||
      file === ".github/workflows/ci.yml" ||
      file.startsWith(".cargo/") ||
      file.startsWith("rust-toolchain"),
  );
  if (global) return [...names].sort();

  const hit = new Set();
  for (const file of files) {
    if (DOCS.test(file)) continue;
    // Workflow files are verified by ci_gate_contract in locus-core.
    if (file.startsWith(".github/workflows/") && names.has("locus-core")) {
      hit.add("locus-core");
      continue;
    }
    let owner = null;
    for (const crate of byDir) {
      if (crate.dir === ".") continue;
      if (file === crate.dir || file.startsWith(`${crate.dir}/`)) {
        if (!owner || crate.dir.length > owner.dir.length) owner = crate;
      }
    }
    if (owner) hit.add(owner.name);
  }
  let grew = true;
  while (grew) {
    grew = false;
    for (const [name, deps] of depsOf) {
      if (hit.has(name)) continue;
      if (deps.some((dep) => hit.has(dep))) {
        hit.add(name);
        grew = true;
      }
    }
  }
  return [...hit].sort();
}

export function filterScope(packages, scopeValue = process.env.CRATE_SCOPE) {
  if (!scopeValue || !scopeValue.trim()) return packages;
  const allowed = new Set(
    scopeValue
      .split(/[,\s]+/)
      .map((item) => item.trim())
      .filter(Boolean),
  );
  return packages.filter((name) => allowed.has(name));
}

export function cargoArgs(verb, packages, metadata, options = {}) {
  const selection = packages.length === metadata.packages.length
    ? ["--workspace"]
    : packages.flatMap((name) => ["-p", name]);
  if (verb === "nextest") {
    const args = ["nextest", "run", ...selection, "--locked"];
    if (options.noFailFast) args.push("--no-fail-fast");
    if (options.partition) args.push("--partition", options.partition);
    return args;
  }
  // Cargo test stops after the first failing test executable by default.
  const targets = verb === "test" ? [] : ["--all-targets"];
  return [verb, ...selection, "--locked", ...targets];
}

export function doctestArgs(packages, metadata) {
  const libPackages = packages.filter((name) => {
    const pkg = metadata.packages.find((item) => item.name === name);
    if (!pkg || !Array.isArray(pkg.targets)) return false;
    return pkg.targets.some((target) => Array.isArray(target.kind) && target.kind.includes("lib"));
  });
  if (libPackages.length === 0) return null;
  const selection = libPackages.flatMap((name) => ["-p", name]);
  return ["test", ...selection, "--doc", "--locked"];
}

function runCargo(args) {
  const result = spawnSync("cargo", args, {
    encoding: "utf8",
    maxBuffer: 32 * 1024 * 1024,
    env: { ...process.env, CARGO_TERM_COLOR: "never" },
  });
  const output = stripAnsi(`${result.stdout ?? ""}${result.stderr ?? ""}`);
  return { status: result.status, output, error: result.error };
}

function fail(output, status) {
  const reported = reportFailure(output, { summaryPath: process.env.GITHUB_STEP_SUMMARY });
  if (reported?.summary && process.env.GITHUB_STEP_SUMMARY) {
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, reported.summary);
  }
  const tail = failureTail(output);
  if (tail) console.log(tail);
  process.exit(status && status > 0 ? status : 1);
}

function changedFiles(event, base, head) {
  if (event !== "pull_request" && event !== "merge_group") return [];
  const baseCommit = spawnSync("git", ["merge-base", base, head], { encoding: "utf8" });
  if (baseCommit.status !== 0) {
    console.log(`::error::git merge-base failed for ${base} ${head}`);
    process.exit(1);
  }
  const diff = spawnSync("git", ["diff", "--name-only", baseCommit.stdout.trim(), head], { encoding: "utf8" });
  if (diff.status !== 0) {
    console.log("::error::git diff failed");
    process.exit(1);
  }
  return diff.stdout.split("\n").map((line) => line.trim()).filter(Boolean);
}

function metadata() {
  const result = spawnSync("cargo", ["metadata", "--no-deps", "--format-version", "1", "--locked"], {
    encoding: "utf8",
    maxBuffer: 32 * 1024 * 1024,
  });
  if (result.status !== 0) {
    fail(`${result.stdout ?? ""}${result.stderr ?? ""}`, result.status);
  }
  return JSON.parse(result.stdout);
}

const ALLOWED_VERBS = ["check", "build", "test", "nextest"];
const DEFAULT_VERBS = ["build", "test"];

export function cargoVerbs(value = process.env.CARGO_VERBS) {
  const verbs = (value && value.trim() ? value : DEFAULT_VERBS.join(","))
    .split(",")
    .map((verb) => verb.trim())
    .filter(Boolean);
  for (const verb of verbs) {
    if (!ALLOWED_VERBS.includes(verb)) throw new Error(`unknown cargo verb: ${verb}`);
  }
  return verbs;
}

function writeOutputs(values) {
  const body = Object.entries(values).map(([key, value]) => `${key}=${value}`).join("\n") + "\n";
  if (process.env.GITHUB_OUTPUT) appendFileSync(process.env.GITHUB_OUTPUT, body);
  else process.stdout.write(body);
}

function resolvePackages(meta) {
  const event = process.env.EVENT ?? "";
  const files = changedFiles(event, process.env.BASE_SHA ?? "", process.env.HEAD_SHA ?? "");
  // Dispatch and schedule runs have no diff: OS_CARGO_ALL=1 selects every crate.
  const all = process.env.OS_CARGO_ALL === "1" && files.length === 0
    ? meta.packages.map((pkg) => pkg.name).sort()
    : selectPackages(files, meta);
  return filterScope(all, process.env.CRATE_SCOPE);
}

function selectOnly() {
  const meta = workspaceMetadataFromDisk();
  const packages = resolvePackages(meta);
  const run = packages.length > 0;
  writeOutputs({ run: run ? "true" : "false", packages: packages.join(" ") });
  console.log(run ? `shard crates: ${packages.join(" ")}` : "no affected crates in scope; skipping");
}

function main() {
  if (process.argv[2] === "select") {
    selectOnly();
    return;
  }
  const verbs = cargoVerbs();
  const meta = metadata();
  const packages = resolvePackages(meta);
  if (packages.length === 0) {
    console.log(`no affected crates; skipping cargo ${verbs.join(", ")}`);
    return;
  }
  console.log(`affected crates: ${packages.join(" ")}`);
  const options = {
    partition: process.env.NEXTEST_PARTITION?.trim() || "",
    noFailFast: process.env.NO_FAIL_FAST === "1" || process.env.OS_CARGO_ALL === "1",
  };
  for (const verb of verbs) {
    const result = runCargo(cargoArgs(verb, packages, meta, options));
    if (result.error || result.status !== 0) fail(result.output, result.status);
    console.log(`cargo ${verb} ok (${packages.length} crate${packages.length === 1 ? "" : "s"})`);
  }
  if (process.env.RUN_DOCTESTS === "1") {
    const docArgs = doctestArgs(packages, meta);
    if (docArgs) {
      const result = runCargo(docArgs);
      if (result.error || result.status !== 0) fail(result.output, result.status);
      console.log("cargo test --doc ok");
    }
  }
}

const isMain = process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1];
if (isMain) main();

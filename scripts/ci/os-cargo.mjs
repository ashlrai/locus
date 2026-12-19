// Affected-only cargo check, build, and test for one OS leg.
// Stops at the first failure and prints that failure instead of the whole log.

import { spawn, spawnSync } from "node:child_process";
import { appendFileSync } from "node:fs";
import { dirname, relative, sep } from "node:path";
import { fileURLToPath } from "node:url";
import { failureTail, reportFailure, stripAnsi } from "./fail-report.mjs";

const DOCS = /\.(md|markdown|svg|png|gif|webp|jpg|jpeg)$/i;

function posix(path) {
  return path.split(sep).join("/");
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
  const global = files.some((file) => file === "Cargo.toml" || file === "Cargo.lock" || file === "rust-toolchain.toml" || file.startsWith(".cargo/") || file.startsWith("rust-toolchain"));
  if (global) return [...names].sort();

  const hit = new Set();
  for (const file of files) {
    if (DOCS.test(file)) continue;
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

export function cargoArgs(verb, packages, metadata) {
  const selection = packages.length === metadata.packages.length
    ? ["--workspace"]
    : packages.flatMap((name) => ["-p", name]);
  // Cargo test stops after the first failing test executable by default.
  const targets = verb === "test" ? [] : ["--all-targets"];
  return [verb, ...selection, "--locked", ...targets];
}

const MAX_CAPTURE_BYTES = 2 * 1024 * 1024;
const EXIT_DRAIN_MS = 250;

export function runCargo(args, options = {}) {
  const cmd = options.command ?? "cargo";
  const env = options.env ?? { ...process.env, CARGO_TERM_COLOR: "never" };
  const stdoutStream = options.stdout ?? process.stdout;
  const stderrStream = options.stderr ?? process.stderr;
  const drainMs = options.drainMs ?? EXIT_DRAIN_MS;

  return new Promise((resolve) => {
    const child = spawn(cmd, args, {
      stdio: ["ignore", "pipe", "pipe"],
      env,
    });
    const chunks = [];
    let capturedBytes = 0;
    let settled = false;
    let drainTimer = null;

    const record = (chunk) => {
      const text = chunk.toString("utf8");
      chunks.push(text);
      capturedBytes += Buffer.byteLength(text, "utf8");
      while (capturedBytes > MAX_CAPTURE_BYTES && chunks.length > 1) {
        const dropped = chunks.shift();
        capturedBytes -= Buffer.byteLength(dropped, "utf8");
      }
    };

    const finish = (status, error) => {
      if (settled) return;
      settled = true;
      if (drainTimer) clearTimeout(drainTimer);
      child.stdout?.destroy();
      child.stderr?.destroy();
      resolve({ status, output: stripAnsi(chunks.join("")), error });
    };

    child.stdout?.on("data", (chunk) => {
      stdoutStream.write(chunk);
      record(chunk);
    });
    child.stderr?.on("data", (chunk) => {
      stderrStream.write(chunk);
      record(chunk);
    });
    child.on("error", (error) => finish(null, error));
    child.on("close", (code) => finish(code, undefined));
    // On Windows, a descendant process that inherits stdout/stderr handles can
    // keep the pipe open after cargo exits. Resolve once buffered chunks drain.
    child.on("exit", (code) => {
      if (settled || drainTimer) return;
      drainTimer = setTimeout(() => finish(code, undefined), drainMs);
      drainTimer.unref?.();
    });
  });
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

const ALLOWED_VERBS = ["check", "build", "test"];

export function cargoVerbs(value = process.env.CARGO_VERBS) {
  const verbs = (value && value.trim() ? value : ALLOWED_VERBS.join(","))
    .split(",")
    .map((verb) => verb.trim())
    .filter(Boolean);
  for (const verb of verbs) {
    if (!ALLOWED_VERBS.includes(verb)) throw new Error(`unknown cargo verb: ${verb}`);
  }
  return verbs;
}

async function main() {
  const event = process.env.EVENT ?? "";
  const verbs = cargoVerbs();
  const files = changedFiles(event, process.env.BASE_SHA ?? "", process.env.HEAD_SHA ?? "");
  const meta = metadata();
  // Dispatch and schedule runs have no diff: OS_CARGO_ALL=1 selects every crate.
  const packages = process.env.OS_CARGO_ALL === "1" && files.length === 0
    ? meta.packages.map((pkg) => pkg.name).sort()
    : selectPackages(files, meta);
  if (packages.length === 0) {
    console.log(`no affected crates; skipping cargo ${verbs.join(", ")}`);
    return;
  }
  console.log(`affected crates: ${packages.join(" ")}`);
  for (const verb of verbs) {
    const result = await runCargo(cargoArgs(verb, packages, meta));
    if (result.error || result.status !== 0) fail(result.output, result.status);
    console.log(`cargo ${verb} ok (${packages.length} crate${packages.length === 1 ? "" : "s"})`);
  }
}

const isMain = process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1];
if (isMain) await main();

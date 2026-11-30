// Tests for the npm wrappers' platform handling (issue #50).
// Run: node --test npm/test
const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } = require("node:fs");
const { tmpdir } = require("node:os");
const { join } = require("node:path");
const test = require("node:test");

const root = join(__dirname, "..", "..");
const wrappers = {
  locus: join(root, "npm", "bin", "locus.js"),
  "locus-mcp": join(root, "npm-mcp", "bin", "locus-mcp.js"),
};

function releaseMatrixTargets() {
  const yml = readFileSync(join(root, ".github", "workflows", "release.yml"), "utf8");
  // Each build job lists its targets space-separated (both macOS targets
  // share one job), so collect every name from every `targets:` line.
  return [...yml.matchAll(/^\s*targets:\s*([\w -]+?)\s*$/gm)]
    .flatMap((m) => m[1].split(/\s+/))
    .sort();
}

for (const [name, file] of Object.entries(wrappers)) {
  const mod = require(file);

  test(`${name}: supported target names are nonempty and unique`, () => {
    const targets = Object.values(mod.SUPPORTED_TARGETS);
    assert.ok(targets.length > 0, "must support at least one target");
    for (const target of targets) {
      assert.equal(typeof target, "string");
      assert.ok(target.trim().length > 0, "target name must not be empty");
    }
    assert.equal(new Set(targets).size, targets.length, "target names must be unique");
  });

  test(`${name}: PREBUILT_TARGETS matches the release.yml matrix`, () => {
    assert.deepEqual([...mod.PREBUILT_TARGETS].sort(), releaseMatrixTargets());
  });

  test(`${name}: every prebuilt target is a supported target`, () => {
    const supported = Object.values(mod.SUPPORTED_TARGETS);
    for (const t of mod.PREBUILT_TARGETS) assert.ok(supported.includes(t), t);
    assert.equal(mod.hasPrebuiltBinary("aarch64-unknown-linux-gnu"), false);
    assert.equal(mod.hasPrebuiltBinary("x86_64-unknown-linux-gnu"), true);
    assert.equal(mod.hasPrebuiltBinary("x86_64-pc-windows-msvc"), false);
    assert.equal(mod.hasPrebuiltBinary("aarch64-pc-windows-msvc"), false);
  });

  test(`${name}: windows maps to an exe inside a zip and still falls back to cargo`, () => {
    const x64 = { platform: "win32", arch: "x64" };
    const arm = { platform: "win32", arch: "arm64" };
    assert.equal(mod.getPlatformTarget(x64), "x86_64-pc-windows-msvc");
    assert.equal(mod.getPlatformTarget(arm), "aarch64-pc-windows-msvc");
    const base = name === "locus" ? "locus" : "locus-mcp";
    const exe = `${base}.exe`;
    assert.equal(mod.binaryFileName(base, x64), exe);
    assert.equal(mod.releaseAssetName("x86_64-pc-windows-msvc", x64), "locus-x86_64-pc-windows-msvc.zip");
    assert.equal(mod.releaseAssetName("aarch64-pc-windows-msvc", arm), "locus-aarch64-pc-windows-msvc.zip");
    assert.equal(mod.releaseAssetName("x86_64-unknown-linux-gnu", { platform: "linux", arch: "x64" }), "locus-x86_64-unknown-linux-gnu.tar.gz");
    const fallback = mod.cargoFallbackMessage(x64);
    assert.match(fallback, /No prebuilt/);
    assert.match(fallback, /win32-x64/);
    assert.match(fallback, /building from source with cargo/);
    assert.throws(
      () => mod.getPlatformTarget({ platform: "win32", arch: "ia32" }),
      /Unsupported platform: win32-ia32/,
    );
  });

  test(`${name}: fallback message names the platform, version and cost`, () => {
    const msg = mod.cargoFallbackMessage({ platform: "linux", arch: "arm64" });
    assert.match(msg, new RegExp(`^No prebuilt ${name} binary for linux-arm64 in v\\d+\\.\\d+\\.\\d+; building from source with cargo`));
    assert.match(msg, /several minutes/);
    assert.match(msg, /rustup\.rs/);
    assert.match(mod.cargoFallbackMessage({ platform: "darwin", arch: "arm64" }, "download-failed"), /^Could not download the prebuilt/);
  });

  test(`${name}: setup preserves a newer installed binary`, () => {
    const home = mkdtempSync(join(tmpdir(), "locus-newer-"));
    try {
      const packageDir = join(root, name === "locus" ? "npm" : "npm-mcp");
      const pkg = join(home, "package");
      mkdirSync(join(pkg, "bin"), { recursive: true });
      copyFileSync(join(packageDir, "install.js"), join(pkg, "install.js"));
      copyFileSync(file, join(pkg, "bin", `${name}.js`));
      const binary = join(home, ".locus", "bin", name);
      mkdirSync(join(home, ".locus", "bin"), { recursive: true });
      const [major, minor, patch] = require(join(packageDir, "package.json")).version.split(".").map(Number);
      const newer = `${major}.${minor}.${patch + 1}`;
      const original = `installed ${name} fixture\n`;
      writeFileSync(binary, original);
      writeFileSync(`${binary}.version`, `${newer}\n`);
      const attempts = join(home, "external-attempt");
      const preload = join(home, "preload.js");
      writeFileSync(preload, `
        const fs = require("node:fs");
        const cp = require("node:child_process");
        Object.defineProperty(process, "platform", { value: "linux" });
        Object.defineProperty(process, "arch", { value: "x64" });
        const block = () => { fs.writeFileSync(${JSON.stringify(attempts)}, "attempted"); throw new Error("unexpected external action"); };
        cp.spawnSync = block;
        require("node:https").get = block;
        cp.execFileSync = (command, args) => {
          if (command !== ${JSON.stringify(binary)}) return block();
          if (args.length === 1 && args[0] === "--version") return Buffer.from(${JSON.stringify(`${name} ${newer}\n`)});
          if (${JSON.stringify(name)} !== "locus-mcp" || args[0] !== "fixture-argument") return block();
          process.stdout.write("ran installed binary\\n");
          return Buffer.alloc(0);
        };
      `);
      const run = (script, args = []) => spawnSync(process.execPath, ["--require", preload, script, ...args], {
        env: { HOME: home, USERPROFILE: home, PATH: "" },
        encoding: "utf8",
        timeout: 10_000,
      });
      const setup = run(join(pkg, "install.js"));
      assert.equal(setup.status, 0, setup.stderr);
      assert.match(setup.stdout, name === "locus" ? /Refusing to replace.*newer/ : /binary already installed/);
      assert.equal(readFileSync(binary, "utf8"), original);
      assert.equal(readFileSync(`${binary}.version`, "utf8"), `${newer}\n`);
      const result = run(join(pkg, "bin", `${name}.js`), ["fixture-argument"]);
      assert.equal(result.status, name === "locus" ? 1 : 0, result.stderr);
      if (name === "locus") assert.match(result.stderr, /Refusing to replace.*newer/);
      else assert.equal(result.stdout, "ran installed binary\n");
      assert.equal(readFileSync(binary, "utf8"), original);
      assert.equal(readFileSync(`${binary}.version`, "utf8"), `${newer}\n`);
      assert.equal(existsSync(attempts), false, "must not download or invoke cargo");
    } finally {
      rmSync(home, { recursive: true, force: true });
    }
  });

  test(`${name}: forwards an argument containing spaces as one value`, () => {
    const home = mkdtempSync(join(tmpdir(), "locus-child-args-"));
    try {
      const packageDir = join(root, name === "locus" ? "npm" : "npm-mcp");
      const version = require(join(packageDir, "package.json")).version;
      const binary = join(home, ".locus", "bin", name);
      mkdirSync(join(home, ".locus", "bin"), { recursive: true });
      writeFileSync(binary, "cached binary fixture\n");
      const preload = join(home, "child-args.js");
      writeFileSync(preload, `
        const assert = require("node:assert/strict");
        const cp = require("node:child_process");
        const execFileSync = cp.execFileSync;
        cp.execFileSync = (command, args, options) => {
          assert.equal(command, ${JSON.stringify(binary)});
          if (args.length === 1 && args[0] === "--version") {
            return Buffer.from(${JSON.stringify(`${name} ${version}\n`)});
          }
          return execFileSync(process.execPath, ["-e", "process.stdout.write(JSON.stringify(process.argv.slice(1)))", ...args], options);
        };
      `);
      const args = ["before", "argument with spaces", "after"];
      const result = spawnSync(process.execPath, ["--require", preload, file, ...args], {
        env: { HOME: home, USERPROFILE: home, PATH: "", LOCUS_NPM_NO_LINK: "1" },
        encoding: "utf8",
        timeout: 10_000,
      });
      assert.equal(result.status, 0, result.stderr);
      assert.deepEqual(JSON.parse(result.stdout), args);
    } finally {
      rmSync(home, { recursive: true, force: true });
    }
  });

  test(`${name}: forwards an empty argument in its original position`, () => {
    const home = mkdtempSync(join(tmpdir(), "locus-empty-arg-"));
    try {
      const packageDir = join(root, name === "locus" ? "npm" : "npm-mcp");
      const version = require(join(packageDir, "package.json")).version;
      const binary = join(home, ".locus", "bin", name);
      mkdirSync(join(home, ".locus", "bin"), { recursive: true });
      writeFileSync(binary, "cached binary fixture\n");
      const preload = join(home, "child-args.js");
      writeFileSync(preload, `
        const assert = require("node:assert/strict");
        const cp = require("node:child_process");
        const execFileSync = cp.execFileSync;
        cp.execFileSync = (command, args, options) => {
          assert.equal(command, ${JSON.stringify(binary)});
          if (args.length === 1 && args[0] === "--version") {
            return Buffer.from(${JSON.stringify(`${name} ${version}\n`)});
          }
          return execFileSync(process.execPath, ["-e", "process.stdout.write(JSON.stringify(process.argv.slice(1)))", "--", ...args], options);
        };
      `);
      const args = ["before", "", "after"];
      const result = spawnSync(process.execPath, ["--require", preload, file, ...args], {
        env: { HOME: home, USERPROFILE: home, PATH: "", LOCUS_NPM_NO_LINK: "1" },
        encoding: "utf8",
        timeout: 10_000,
      });
      assert.equal(result.status, 0, result.stderr);
      assert.equal(result.signal, null);
      assert.deepEqual(JSON.parse(result.stdout), args);
    } finally {
      rmSync(home, { recursive: true, force: true });
    }
  });

  test(`${name}: propagates a nonzero exit status from the child process`, () => {
    const home = mkdtempSync(join(tmpdir(), "locus-child-exit-"));
    try {
      const packageDir = join(root, name === "locus" ? "npm" : "npm-mcp");
      const version = require(join(packageDir, "package.json")).version;
      const binary = join(home, ".locus", "bin", name);
      mkdirSync(join(home, ".locus", "bin"), { recursive: true });
      writeFileSync(binary, "cached binary fixture\n");
      const preload = join(home, "child-exit.js");
      writeFileSync(preload, `
        const assert = require("node:assert/strict");
        const cp = require("node:child_process");
        const execFileSync = cp.execFileSync;
        cp.execFileSync = (command, args, options) => {
          assert.equal(command, ${JSON.stringify(binary)});
          if (args.length === 1 && args[0] === "--version") {
            return Buffer.from(${JSON.stringify(`${name} ${version}\n`)});
          }
          assert.deepEqual(args, ["fixture-argument"]);
          return execFileSync(process.execPath, ["-e", "process.exit(37)"], options);
        };
      `);
      const result = spawnSync(process.execPath, ["--require", preload, file, "fixture-argument"], {
        env: { HOME: home, USERPROFILE: home, PATH: "", LOCUS_NPM_NO_LINK: "1" },
        encoding: "utf8",
        timeout: 10_000,
      });
      assert.equal(result.status, 37, result.stderr);
      assert.equal(result.signal, null);
    } finally {
      rmSync(home, { recursive: true, force: true });
    }
  });

  // Regression: the wrapper must hand arguments to the native binary as an
  // argv array, never through a shell, so metacharacters arrive literally.
  test(`${name}: passes shell metacharacters to the wrapped command literally`, () => {
    if (process.platform === "win32") return;
    const home = mkdtempSync(join(tmpdir(), "locus-metachar-"));
    try {
      const packageDir = join(root, name === "locus" ? "npm" : "npm-mcp");
      const version = require(join(packageDir, "package.json")).version;
      const binary = join(home, ".locus", "bin", name);
      const received = join(home, "received");
      const sentinel = join(home, "injected");
      mkdirSync(join(home, ".locus", "bin"), { recursive: true });
      writeFileSync(`${binary}.version`, `${version}\n`);
      // Real executable fixture: prints its version, else records each argument
      // NUL-terminated so embedded newlines survive.
      writeFileSync(binary, [
        "#!/bin/sh",
        `if [ "$1" = "--version" ]; then echo "${name} ${version}"; exit 0; fi`,
        `for a in "$@"; do printf '%s\\0' "$a" >> "${received}"; done`,
        "",
      ].join("\n"), { mode: 0o755 });
      const args = [
        "$(touch " + sentinel + ")",
        "`touch " + sentinel + "`",
        "; touch " + sentinel,
        "a && b || c | d",
        "> " + sentinel,
        "$HOME ${PATH} ~ *",
        "'single' \"double\" \\back",
        "line1\nline2",
        "a b  c",
        "#comment & bg",
      ];
      const result = spawnSync(process.execPath, [file, ...args], {
        env: { HOME: home, USERPROFILE: home, PATH: "/usr/bin:/bin", LOCUS_NPM_NO_LINK: "1" },
        encoding: "utf8",
        timeout: 10_000,
      });
      assert.equal(result.status, 0, result.stderr);
      assert.deepEqual(readFileSync(received, "utf8").split("\0").slice(0, -1), args);
      assert.equal(existsSync(sentinel), false, "no argument may be executed or redirected by a shell");
    } finally {
      rmSync(home, { recursive: true, force: true });
    }
  });

  test(`${name}: with no installed binary, runs its executable from the release bundle`, () => {
    const home = mkdtempSync(join(tmpdir(), "locus bundle with spaces-"));
    try {
      const binary = join(home, ".locus", "bin", name);
      const preload = join(home, "release-fixture.js");
      writeFileSync(preload, `
        const assert = require("node:assert/strict");
        const crypto = require("node:crypto");
        const fs = require("node:fs");
        const path = require("node:path");
        const cp = require("node:child_process");
        const { EventEmitter } = require("node:events");
        Object.defineProperty(process, "platform", { value: "linux" });
        Object.defineProperty(process, "arch", { value: "x64" });
        const archive = Buffer.from("release archive fixture");
        cp.spawnSync = (command) => {
          assert.equal(command, "which", "must not invoke cargo");
          return { status: 1, stdout: "" };
        };
        cp.execFileSync = (command, args) => {
          if (command === "tar") {
            const directory = path.join(args[args.indexOf("-C") + 1], "locus-x86_64-unknown-linux-gnu");
            fs.mkdirSync(directory);
            fs.writeFileSync(path.join(directory, "locus"), "bundled locus");
            fs.writeFileSync(path.join(directory, "locus-mcp"), "bundled locus-mcp");
            return Buffer.alloc(0);
          }
          assert.equal(command, ${JSON.stringify(binary)});
          assert.deepEqual(args, ["fixture-argument"]);
          assert.equal(fs.readFileSync(command, "utf8"), ${JSON.stringify(`bundled ${name}`)});
          process.stdout.write("selected bundle member\\n");
          return Buffer.alloc(0);
        };
        require("node:https").get = (url, callback) => {
          const request = new EventEmitter();
          process.nextTick(() => {
            const response = new EventEmitter();
            response.statusCode = 200;
            response.headers = {};
            callback(response);
            response.emit("data", url.endsWith(".sha256")
              ? Buffer.from(crypto.createHash("sha256").update(archive).digest("hex") + "  " + path.basename(url.slice(0, -7)) + "\\n")
              : archive);
            response.emit("end");
          });
          return request;
        };
      `);
      const result = spawnSync(process.execPath, ["--require", preload, file, "fixture-argument"], {
        env: { HOME: home, USERPROFILE: home, PATH: "", LOCUS_NPM_NO_LINK: "1" },
        encoding: "utf8",
        timeout: 10_000,
      });
      assert.equal(result.status, 0, result.stderr);
      assert.equal(result.signal, null);
      assert.equal(result.stdout, "selected bundle member\n");
      assert.equal(readFileSync(binary, "utf8"), `bundled ${name}`);
      if (name === "locus") {
        const companion = join(home, ".locus", "bin", "locus-mcp");
        assert.equal(readFileSync(companion, "utf8"), "bundled locus-mcp");
        assert.equal(readFileSync(`${companion}.version`, "utf8").trim(), require(join(root, "npm", "package.json")).version);
      }
    } finally {
      rmSync(home, { recursive: true, force: true });
    }
  });

  test(`${name}: on a platform without a prebuilt binary it explains the cargo fallback before trying it (no network)`, () => {
    const home = mkdtempSync(join(tmpdir(), "locus-wrapper-"));
    try {
      // Pretend to be linux-arm64, which has no release asset. PATH has no
      // locus and no cargo, so the fallback fails fast after the message.
      const preload = join(home, "arm64.js");
      writeFileSync(preload, 'Object.defineProperty(process, "platform", { value: "linux" }); Object.defineProperty(process, "arch", { value: "arm64" });\n');
      const result = spawnSync(process.execPath, ["--require", preload, file, "--help"], {
        env: { HOME: home, USERPROFILE: home, PATH: join(home, "empty-bin") },
        encoding: "utf8",
        timeout: 20_000,
      });
      assert.equal(result.status, 1, result.stderr);
      assert.match(result.stderr, new RegExp(`No prebuilt ${name} binary for linux-arm64`));
      assert.doesNotMatch(result.stderr, /Downloading/, "must not attempt a download that would 404");
      const messageAt = result.stderr.indexOf("No prebuilt");
      const cargoAt = result.stderr.indexOf("Falling back to: cargo install");
      assert.ok(messageAt >= 0 && cargoAt > messageAt, result.stderr);
    } finally {
      rmSync(home, { recursive: true, force: true });
    }
  });

  test(`${name}: getPlatformTarget rejects an unsupported architecture by name`, () => {
    assert.throws(
      () => mod.getPlatformTarget({ platform: "linux", arch: "riscv64" }),
      (err) => /^Unsupported platform: linux-riscv64\. Install from source: cargo install /.test(err.message),
    );
    assert.throws(() => mod.getPlatformTarget({ platform: "darwin", arch: "ia32" }), /Unsupported platform: darwin-ia32/);
  });

  test(`${name}: getPlatformTarget rejects an unknown operating system`, () => {
    assert.throws(
      () => mod.getPlatformTarget({ platform: "plan9", arch: "x64" }),
      /Unsupported platform: plan9-x64\. Install from source: cargo install /,
    );
  });

  for (const [platform, arch] of [
    ["linux", "unknown-arch"],
    ["linux", "riscv64"],
    ["darwin", "ia32"],
    ["freebsd", "x64"],
    ["freebsd", "riscv64"],
    ["plan9", "x64"],
  ]) {
    test(`${name}: on unsupported ${platform}-${arch} it reports the platform and never attempts a download`, () => {
      const home = mkdtempSync(join(tmpdir(), "locus-unsupported-"));
      try {
        const attempts = join(home, "network-attempt");
        const preload = join(home, "unsupported.js");
        writeFileSync(preload, `
          const fs = require("node:fs");
          Object.defineProperty(process, "platform", { value: ${JSON.stringify(platform)} });
          Object.defineProperty(process, "arch", { value: ${JSON.stringify(arch)} });
          const record = (what) => () => { fs.appendFileSync(${JSON.stringify(attempts)}, what + "\\n"); throw new Error("unexpected " + what); };
          for (const mod of ["node:https", "node:http"]) {
            const m = require(mod);
            m.get = record(mod + ".get");
            m.request = record(mod + ".request");
          }
        `);
        const result = spawnSync(process.execPath, ["--require", preload, file, "--help"], {
          env: { HOME: home, USERPROFILE: home, PATH: join(home, "empty-bin") },
          encoding: "utf8",
          timeout: 20_000,
        });
        assert.equal(result.status, 1, result.stderr);
        assert.match(result.stderr, new RegExp(`Failed to download ${name}: Unsupported platform: ${platform}-${arch}\\. Install from source: cargo install `));
        assert.doesNotMatch(result.stderr, /Downloading/, "must not announce a download");
        assert.equal(existsSync(attempts), false, "must not open a network connection");
        assert.equal(existsSync(join(home, ".locus", "bin", name)), false, "must not install a binary");
      } finally {
        rmSync(home, { recursive: true, force: true });
      }
    });
  }
}

test("source-install commands use a positional crate (cargo install has no --package flag)", () => {
  for (const file of Object.values(wrappers)) {
    const mod = require(file);
    assert.doesNotMatch(mod.INSTALL_FROM_SOURCE, /--package/);
    assert.match(mod.INSTALL_FROM_SOURCE, /^cargo install --git https:\/\/github\.com\/ashlrai\/locus locus(-cli|-mcp) --locked$/);
    assert.doesNotMatch(readFileSync(file, "utf8").split("function installViaCargo")[1].split("\n}\n")[0], /"--package"/);
  }
  for (const doc of ["README.md", "npm/README.md", "npm-mcp/README.md", "integrations/homebrew/README.md", "apps/web/public/index.html"]) {
    const text = readFileSync(join(root, doc), "utf8").replace(/\\\n\s*/g, " ");
    assert.doesNotMatch(text, /cargo install [^\n]*--package/, `${doc} still uses cargo install --package`);
  }
});

test("locus rejects a release archive whose checksum does not match", () => {
  const home = mkdtempSync(join(tmpdir(), "locus-checksum-"));
  try {
    const script = `
        const assert = require("node:assert/strict");
        const crypto = require("node:crypto");
        const { EventEmitter } = require("node:events");
        const fs = require("node:fs");
        const path = require("node:path");
        const https = require("node:https");
        const installer = require(${JSON.stringify(wrappers.locus)});
        const archive = Buffer.from("archive with a different digest");
        const incorrectDigest = crypto.createHash("sha256").update("not the archive").digest("hex");
        const requests = [];
        https.get = (url, callback) => {
          requests.push(url);
          const request = new EventEmitter();
          process.nextTick(() => {
            const response = new EventEmitter();
            response.statusCode = 200;
            response.headers = {};
            response.resume = () => {};
            callback(response);
            response.emit("data", Buffer.from(url.endsWith(".sha256")
              ? incorrectDigest + "  " + path.basename(url.slice(0, -7)) + "\\n"
              : archive));
            response.emit("end");
          });
          return request;
        };
        (async () => {
          const binaryPath = path.join(process.env.HOME, ".locus", "bin", "locus");
          await assert.rejects(installer.downloadReleaseBinary(binaryPath), /SHA-256 mismatch/);
          assert.equal(requests.length, 2);
          assert.match(requests[0], /\\.tar\\.gz\\.sha256$/);
          assert.match(requests[1], /\\.tar\\.gz$/);
          assert.equal(fs.existsSync(binaryPath), false, "a checksum mismatch must not install the binary");
          assert.deepEqual(fs.readdirSync(path.dirname(binaryPath)), [], "a checksum mismatch must not leave a cached archive");
        })().catch((error) => {
          console.error(error);
          process.exitCode = 1;
        });
    `;
    const result = spawnSync(process.execPath, ["-e", script], {
      env: {
        HOME: home,
        USERPROFILE: home,
      },
      encoding: "utf8",
      timeout: 10_000,
    });
    assert.equal(result.status, 0, `locus checksum regression failed: ${result.stderr}`);
    assert.equal(result.signal, null, "locus checksum regression was terminated");
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});

// Regression: quickstart then `enter` failed with a stale session authority
// because the Node wrapper, not the shell, was locus's parent process.
test("locus: linkNativeBin resolves a native binary path containing spaces", () => {
  if (process.platform === "win32") return;
  const { linkNativeBin } = require(wrappers.locus);
  const { lstatSync, readlinkSync, realpathSync } = require("node:fs");
  const dir = mkdtempSync(join(tmpdir(), "locus-link-"));
  try {
    const bin = join(dir, "native binaries", "locus native");
    const target = join(dir, "locus.js");
    mkdirSync(join(dir, "native binaries"));
    writeFileSync(bin, "#!/bin/sh\necho native\n", { mode: 0o755 });
    writeFileSync(target, "// wrapper\n");
    assert.equal(linkNativeBin(bin, target), true);
    assert.ok(lstatSync(target).isSymbolicLink());
    assert.equal(readlinkSync(target), bin);
    assert.equal(realpathSync(target), realpathSync(bin));
    const out = spawnSync(target, [], { encoding: "utf8" });
    assert.equal(out.stdout.trim(), "native");
    assert.equal(linkNativeBin(bin, target), false, "idempotent");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("locus: linkNativeBin replaces a stale binary symlink", () => {
  if (process.platform === "win32") return;
  const { linkNativeBin } = require(wrappers.locus);
  const { lstatSync, readlinkSync, symlinkSync } = require("node:fs");
  const dir = mkdtempSync(join(tmpdir(), "locus-stale-link-"));
  try {
    const oldBin = join(dir, "old-native");
    const newBin = join(dir, "new-native");
    const target = join(dir, "locus.js");
    writeFileSync(oldBin, "old binary\n");
    writeFileSync(newBin, "new binary\n");
    symlinkSync(oldBin, target);
    assert.equal(linkNativeBin(newBin, target, 1000), true);
    assert.ok(lstatSync(target).isSymbolicLink());
    assert.equal(readlinkSync(target), newBin);
    assert.equal(readFileSync(target, "utf8"), "new binary\n");
    assert.equal(readFileSync(oldBin, "utf8"), "old binary\n");
    assert.equal(linkNativeBin(newBin, target, 1000), false, "idempotent");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// Regression: a root `npm install -g` linked the shared bin to
// /root/.locus/bin/locus (under a 0700 HOME), so every other user got
// "Permission denied". A world-reachable wrapper must not be linked to a
// binary other users cannot reach.
test("locus: linkNativeBin keeps a root-installed shared wrapper when the binary is in a private dir", () => {
  if (process.platform === "win32") return;
  const { linkNativeBin } = require(wrappers.locus);
  const { chmodSync, lstatSync, mkdirSync, realpathSync, statSync, unlinkSync } = require("node:fs");
  const { dirname } = require("node:path");
  const dir = mkdtempSync(join(tmpdir(), "locus-shared-"));
  try {
    chmodSync(dir, 0o755);
    // Skip when tmpdir itself is private to this user: nothing would be shared.
    for (let d = realpathSync(dir); d !== dirname(d); d = dirname(d)) {
      if ((statSync(dirname(d)).mode & 0o001) === 0) return;
    }
    const shared = join(dir, "lib", "node_modules", "locus-cli", "bin");
    const privateHome = join(dir, "root");
    mkdirSync(shared, { recursive: true, mode: 0o755 });
    mkdirSync(join(privateHome, ".locus", "bin"), { recursive: true, mode: 0o755 });
    chmodSync(privateHome, 0o700);
    const bin = join(privateHome, ".locus", "bin", "locus");
    writeFileSync(bin, "#!/bin/sh\necho native\n", { mode: 0o755 });
    const target = join(shared, "locus.js");
    writeFileSync(target, "// wrapper\n");
    assert.equal(linkNativeBin(bin, target, 0), false);
    assert.equal(lstatSync(target).isSymbolicLink(), false, "shared wrapper must stay in place");
    // A non-root install (the user's own prefix) still links.
    assert.equal(linkNativeBin(bin, target, 1000), true);
    assert.ok(lstatSync(target).isSymbolicLink());
    // As does a root install whose binary other users can reach.
    unlinkSync(target);
    writeFileSync(target, "// wrapper\n");
    chmodSync(privateHome, 0o755);
    assert.equal(linkNativeBin(bin, target, 0), true);
    assert.ok(lstatSync(target).isSymbolicLink());
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// The release archive ships locus-mcp beside locus; npm users must get both.
test("locus: installCompanionBinaries installs locus-mcp next to the cached locus", () => {
  const { installCompanionBinaries } = require(wrappers.locus);
  const { existsSync, mkdirSync } = require("node:fs");
  const dir = mkdtempSync(join(tmpdir(), "locus-companion-"));
  try {
    const staging = join(dir, "staging", "locus-x86_64-unknown-linux-gnu");
    const cache = join(dir, "cache");
    mkdirSync(staging, { recursive: true });
    mkdirSync(cache);
    writeFileSync(join(staging, "locus"), "native");
    writeFileSync(join(staging, "locus-mcp"), "native-mcp");
    const installed = installCompanionBinaries(join(dir, "staging"), join(cache, "locus"), "linux");
    assert.deepEqual(installed, [join(cache, "locus-mcp")]);
    assert.equal(readFileSync(join(cache, "locus-mcp"), "utf8"), "native-mcp");
    assert.ok(existsSync(join(cache, "locus-mcp.version")));
    // An archive without locus-mcp is not an error.
    assert.deepEqual(installCompanionBinaries(join(dir, "empty"), join(cache, "locus"), "linux"), []);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("locus: wrapper drains unread HTTP responses and exits explicitly", () => {
  const src = readFileSync(wrappers.locus, "utf8");
  const download = src.split("function download(")[1].split("\nfunction ")[0];
  assert.equal((download.match(/res\.resume\(\)/g) || []).length, 2, "redirect and non-200 responses must be drained");
  assert.match(src.split("async function main()")[1], /process\.exit\(0\)/);
  assert.match(readFileSync(join(root, "npm", "install.js"), "utf8"), /process\.exit\(process\.exitCode \|\| 0\)/);
});

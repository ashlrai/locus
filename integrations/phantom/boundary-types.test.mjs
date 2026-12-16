import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import * as phantom from "./locus.ts";
import * as legacyHub from "../ashlr-hub/locus.ts";

const phantomPath = fileURLToPath(new URL("./locus.ts", import.meta.url));
const legacyHubPath = fileURLToPath(new URL("../ashlr-hub/locus.ts", import.meta.url));

for (const [name, locus, filePath] of [
  ["phantom", phantom, phantomPath],
  ["ashlr-hub", legacyHub, legacyHubPath],
]) {
  const moduleUrl = new URL(name === "phantom" ? "./locus.ts" : "../ashlr-hub/locus.ts", import.meta.url).href;

  test(`${name}: contains no explicit any, ts-ignore, or unsafe type assertions`, () => {
    const source = readFileSync(filePath, "utf8");
    const codeLines = source
      .split(/\r?\n/)
      .filter((line) => !/^\s*(\/\*|\*|\/\/)/.test(line));
    const joined = codeLines.join("\n");
    assert.doesNotMatch(joined, /@ts-(?:ignore|expect-error|nocheck)/);
    assert.doesNotMatch(joined, /:\s*any\b|<any>|\bas\s+any\b/);
    // Only literal `as const` assertions are permitted.
    const nonConstCasts = codeLines.filter(
      (line) => /\bas\b/.test(line) && !/\bas\s+const\b/.test(line),
    );
    assert.deepEqual(nonConstCasts, []);
  });

  test(`${name}: parseAgentReportJson validates fields fail-closed and preserves additive keys`, () => {
    const valid = locus.parseAgentReportJson(JSON.stringify({
      schema: "locus.agent.report.v1",
      version: "0.10.0",
      ready: true,
      status: "ready",
      status_oneline: "acme:acme-corp",
      home: "/synthetic/locus",
      pin: { alias: "acme", tenant: "acme-corp", seal_ok: true, expired: false, frozen: false },
      mcp_registered: { claude: true, cursor: false, codex: false, grok: true, gemini: false, claude_scope: "project" },
      doctor: { verdict: "SAFE", findings: [] },
      commands: { enter: "locus enter acme", whoami: "locus whoami", ignored: null },
      required_servers: ["locus", "phantom"],
      mcp_command: "locus-mcp",
      exit_code: 0,
      findings: ["ok"],
      next_steps: [],
      env_session_id: null,
    }));
    assert.equal(valid.schema, "locus.agent.report.v1");
    assert.equal(valid.mcp_registered.grok, true);
    assert.equal(valid.mcp_registered.claude_scope, "project");
    assert.deepEqual(valid.commands, { enter: "locus enter acme", whoami: "locus whoami" });
    assert.equal(locus.evaluateFleetGate(valid).allowDispatch, true);
    assert.deepEqual(locus.missingAgentReportKeys(valid), []);

    // Malformed field types must fail closed without throwing TypeError downstream.
    const malformed = locus.parseAgentReportJson(JSON.stringify({
      version: 42,
      ready: "yes",
      status: "degraded",
      status_oneline: 123,
      home: false,
      pin: "not-an-object",
      mcp_registered: null,
      doctor: { findings: ["bad", { code: "credential_migration_incomplete" }] },
      commands: ["not-a-record"],
      required_servers: "locus",
      mcp_command: 999,
      exit_code: "0",
      next_steps: ["step-1", 42],
    }));
    assert.equal(malformed.status, "unsafe");
    assert.equal(malformed.ready, false);
    assert.equal(malformed.status_oneline, "unpinned");
    assert.equal(malformed.pin, null);
    assert.deepEqual(malformed.next_steps, ["step-1"]);
    const gate = locus.evaluateFleetGate(malformed);
    assert.equal(gate.allowDispatch, false);
    assert.ok(gate.blockers.includes("status=unsafe"));
    assert.ok(gate.blockers.includes("credential migration reconciliation incomplete"));

    for (const bad of ["", "   ", "null", "[]", '"str"', "{bad"]) {
      assert.throws(() => locus.parseAgentReportJson(bad));
    }
  });

  test(`${name}: parseSessionVerificationPack normalizes nested objects and preserves extra keys`, () => {
    const ok = locus.parseSessionVerificationPack(JSON.stringify({
      kind: "session",
      version: "0.10.0",
      session_ok: true,
      whoami: { binding_alias: "acme" },
      doctor: { ok: true },
      safe_next: { action: "ready", ready: true, extra: 7 },
      custom_key: "preserved",
    }));
    assert.equal(ok.session_ok, true);
    assert.equal(ok.custom_key, "preserved");
    assert.deepEqual(ok.safe_next, { action: "ready", ready: true, extra: 7 });

    const invalidNested = locus.parseSessionVerificationPack(JSON.stringify({
      version: 9,
      session_ok: 1,
      whoami: "not-a-record",
      doctor: [],
      safe_next: { action: 123, ready: "yes", message: "keep" },
    }));
    assert.equal(invalidNested.version, "");
    assert.equal(invalidNested.session_ok, true);
    assert.equal(invalidNested.whoami, null);
    assert.equal(invalidNested.doctor, null);
    assert.deepEqual(invalidNested.safe_next, { message: "keep" });

    const minimal = locus.parseSessionVerificationPack(JSON.stringify({ version: "1" }));
    assert.equal("whoami" in minimal, false);
    assert.equal("doctor" in minimal, false);
    assert.equal("safe_next" in minimal, false);
    assert.equal(minimal.session_ok, false);
  });

  test(`${name}: firm config helpers validate shapes and read ~/.ashlr safely`, (t) => {
    assert.equal(locus.extractLocusConfigEnforce({ locus: { enforce: "warn" } }), "warn");
    assert.equal(locus.extractLocusConfigEnforce({ locus: { enforce: 1 } }), "1");
    assert.equal(locus.extractLocusConfigEnforce({ locus: { enforce: "" } }), "");
    assert.equal(locus.extractLocusConfigEnforce({ enforce: "enforce" }), "enforce");
    assert.equal(locus.extractLocusConfigEnforce([]), undefined);
    assert.equal(locus.extractLocusConfigEnforce({ locus: [] }), undefined);
    assert.equal(locus.extractLocusConfigFirm({ locus: { firm: true } }), true);
    assert.equal(locus.extractLocusConfigFirm({ locus: { firm: "true" } }), false);
    assert.equal(locus.resolveLocusEnforceMode({}, { locus: { enforce: "", firm: true } }), "off");

    const home = mkdtempSync(join(tmpdir(), "locus-ashlr-cfg-"));
    t.after(() => rmSync(home, { recursive: true, force: true }));
    const ashlrDir = join(home, ".ashlr");
    mkdirSync(ashlrDir, { recursive: true });
    writeFileSync(
      join(ashlrDir, "config.json"),
      JSON.stringify({ locus: { enforce: "warn", firm: true, extra: 1 } }),
      "utf8",
    );
    const runRead = () => spawnSync(
      process.execPath,
      [
        "--experimental-strip-types",
        "--input-type=module",
        "-e",
        `const m = await import(${JSON.stringify(moduleUrl)}); console.log(JSON.stringify(m.readLocusConfigFromAshlr() ?? null));`,
      ],
      { encoding: "utf8", env: { PATH: process.env.PATH, HOME: home, USERPROFILE: home } },
    );
    const validRun = runRead();
    assert.equal(validRun.status, 0);
    assert.deepEqual(JSON.parse(validRun.stdout.trim()), { enforce: "warn", firm: true });

    writeFileSync(join(ashlrDir, "config.json"), "[]", "utf8");
    const arrayRun = runRead();
    assert.equal(arrayRun.status, 0);
    assert.equal(JSON.parse(arrayRun.stdout.trim()), null);
  });

  test(`${name}: locusCiMint and validateExistingLocusSession reject malformed CLI JSON with LocusMintError`, { skip: process.platform === "win32" }, (t) => {
    const dir = mkdtempSync(join(tmpdir(), "locus-boundary-cli-"));
    t.after(() => rmSync(dir, { recursive: true, force: true }));
    const locusHome = join(dir, "locus-home");
    mkdirSync(locusHome, { recursive: true });
    const fakeBin = join(dir, "fake-locus");
    writeFileSync(
      fakeBin,
      "#!/bin/sh\nprintf '%s' \"$FAKE_LOCUS_OUT\"\n",
      "utf8",
    );
    chmodSync(fakeBin, 0o755);

    const execHex = "a".repeat(64);
    const sessionId = "ses_deadbeef";

    for (const badMint of [
      "null",
      "[]",
      JSON.stringify({ session_id: sessionId, env: {} }),
      JSON.stringify({
        session_id: sessionId,
        binding: "acme",
        binding_id: "bnd_1",
        tenant: "acme",
        expires_at: "2099-01-01T00:00:00Z",
        seal: "s",
        path: "/tmp/p",
        worker_home: "/tmp/w",
        secrets_resolved: "false",
        env: { LOCUS_EXECUTOR_CAPABILITY: execHex },
      }),
      JSON.stringify({
        session_id: sessionId,
        binding: 123,
        binding_id: "bnd_1",
        tenant: "acme",
        expires_at: "2099-01-01T00:00:00Z",
        seal: "s",
        path: "/tmp/p",
        worker_home: "/tmp/w",
        secrets_resolved: false,
        env: { LOCUS_EXECUTOR_CAPABILITY: execHex },
      }),
    ]) {
      const res = spawnSync(
        process.execPath,
        [
          "--experimental-strip-types",
          "--input-type=module",
          "-e",
          `const m = await import(${JSON.stringify(moduleUrl)});
           try { m.locusCiMint("acme", { home: ${JSON.stringify(locusHome)} }); process.exit(2); }
           catch (e) { if (!(e instanceof m.LocusMintError)) { console.error(e); process.exit(3); } }`,
        ],
        {
          encoding: "utf8",
          env: { PATH: process.env.PATH, HOME: dir, LOCUS_BIN: fakeBin, FAKE_LOCUS_OUT: badMint },
        },
      );
      assert.equal(res.status, 0, `expected LocusMintError for mint=${badMint}, got stderr=${res.stderr}`);
    }

    for (const badWhoami of [
      "null",
      "[]",
      JSON.stringify({ session_id: sessionId }),
      JSON.stringify({
        session_id: sessionId,
        binding_alias: "acme",
        binding_id: "bnd_1",
        tenant: "acme",
        expires_at: "2099-01-01T00:00:00Z",
        worker_home: join(locusHome, "workers", sessionId),
        seal_ok: true,
        seal: "hmac-sha256:abc",
        authority: "delegated",
        authority_anchor_ok: true,
        backing_type: "ci",
        backing_path: 42,
      }),
      JSON.stringify({
        session_id: sessionId,
        binding_alias: "acme",
        binding_id: "bnd_1",
        tenant: "acme",
        expires_at: "2099-01-01T00:00:00Z",
        worker_home: join(locusHome, "workers", sessionId),
        seal_ok: true,
        seal: "hmac-sha256:abc",
        authority: "delegated",
        authority_anchor_ok: true,
        backing_type: "ci",
        backing_path: join(locusHome, "sessions", "ci-deadbeef.json"),
        providers: [{ provider: "github", account: "acct", orgs: [123] }],
      }),
    ]) {
      const res = spawnSync(
        process.execPath,
        [
          "--experimental-strip-types",
          "--input-type=module",
          "-e",
          `const m = await import(${JSON.stringify(moduleUrl)});
           try {
             m.validateExistingLocusSession({
               LOCUS_HOME: ${JSON.stringify(locusHome)},
               LOCUS_SESSION_ID: ${JSON.stringify(sessionId)},
               LOCUS_EXECUTOR_CAPABILITY: ${JSON.stringify(execHex)},
             });
             process.exit(2);
           } catch (e) {
             if (!(e instanceof m.LocusMintError)) { console.error(e); process.exit(3); }
           }`,
        ],
        {
          encoding: "utf8",
          env: { PATH: process.env.PATH, HOME: dir, LOCUS_BIN: fakeBin, FAKE_LOCUS_OUT: badWhoami },
        },
      );
      assert.equal(res.status, 0, `expected LocusMintError for whoami=${badWhoami}, got stderr=${res.stderr}`);
    }
  });

  test(`${name}: locusMtPreflight falls back cleanly when global fetch is unavailable`, async () => {
    const saved = globalThis.fetch;
    try {
      globalThis.fetch = undefined;
      const result = await locus.locusMtPreflight({ baseUrl: "https://synthetic.invalid" });
      assert.equal(result.reachable, false);
      assert.equal(result.multiTenant, false);
      assert.equal(result.mode, "unknown");
      assert.match(result.error ?? "", /global fetch unavailable/);
    } finally {
      globalThis.fetch = saved;
    }
  });
}

test("phantom and ashlr-hub locus.ts stay in lockstep aside from doc path comments", () => {
  const normalize = (src) =>
    src
      .replaceAll("integrations/ashlr-hub/", "integrations/phantom/")
      .replace("Drop-in Locus probe for ashlr-hub", "Drop-in Locus probe for Phantom");
  assert.equal(
    normalize(readFileSync(legacyHubPath, "utf8")),
    readFileSync(phantomPath, "utf8"),
  );
});

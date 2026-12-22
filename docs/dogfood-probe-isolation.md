# Dogfood probe isolation and cleanup

[`scripts/dogfood.sh`](../scripts/dogfood.sh) runs two self-contained probes,
each under its own temporary root in `${TMPDIR:-/tmp}`: the upstream worker
sandbox attestation (`sandbox_attestation()`, step 1b) and the optional
multi-tenant grant probe (`mt_grant_probe()`, step 8b, `DOGFOOD_MT=1`). The
roots isolate probe state from the main dogfood home, from each other, from
the caller's environment, and from the operator's real `~/.locus`. Neither
probe depends on `DOGFOOD_USE_REAL_HOME`; both always allocate a throwaway
root.

## Roots

`dogfood.sh` allocates three independent directory roles with `mktemp -d`. They
isolate test state from each other; they are not three names for the same
Locus home.

| Template | Role | Probe and readiness effect |
| --- | --- | --- |
| `locus-dogfood.XXXXXX` | Main isolated `LOCUS_HOME`, with a `project` working directory and, by default, `pack.json`. The script creates a synthetic GitHub binding here. | The main flow runs quickstart, agent setup and report, doctor, forensics export, session verification, and goal status. Report, doctor and session evidence must agree at the final readiness gate; the pack is checked for JSON shape and possible secrets or credential locators. |
| `locus-sandbox-dogfood.XXXXXX` | Sandbox probe root, containing a separate `home`, project, local MCP fixture and captured MCP stdout/stderr. | Step 1b pins a synthetic binding and calls the fixture through the upstream worker with secret resolution disabled. On macOS it requires the `sandbox-exec` marker and backend; on other platforms it checks for a fail-closed unsupported-backend refusal, but still cannot declare `DOGFOOD READY`. A failed attestation blocks readiness. |
| `locus-mt-dogfood.XXXXXX` | Optional multi-tenant probe root, with its own `home`, working directory and local MCP server artifacts. | With `DOGFOOD_MT=1`, step 8b mints a grant, checks the roster and HTTP responses (tenantless 401, granted 200), revokes it, and checks for 401 and no live roster entry. It must pass when enabled; by default it does not run. |

Only the main home depends on the run mode. `DOGFOOD_USE_REAL_HOME=1` skips
its allocation and uses `DOGFOOD_HOME` if set, or the default Locus home
otherwise; the probes still allocate their own roots. The required
`hub-smoke.sh` helper creates its own temporary home, project and error file,
and a diagnostic `DOGFOOD_SKIP_HUB_SMOKE=1` cannot reach readiness. Pack
retention (`DOGFOOD_PACK`), real-home mode and the helper's resources are in
[dogfood temporary resources](dogfood-temporary-resources.md); the Hub scripts
are compared in the [Hub resource map](hub-test-temp-comparison.md).

## Creation

- `sandbox_attestation()` assigns `probe_root` with `mktemp -d`
  before entering its subshell. A failed allocation returns 1 before any probe
  state exists; the caller reports `upstream sandbox attestation failed`.
- `mt_grant_probe()` assigns `probe_root` with `mktemp -d` inside its subshell.
  A failed allocation exits the subshell with status 1 before `locus init` or
  server startup; the caller reports `multi-tenant probe failed`.

Both templates honor `TMPDIR`; an unset or empty value selects `/tmp`, and a
nonexistent parent fails the allocation (see
[allocation failures](dogfood-temporary-resources.md#allocation-failures)).

## Use

Each probe root holds a complete, disposable Locus context:

- **Private home** — both functions `export LOCUS_HOME="$probe_root/home"`,
  so `locus init`, `locus binding add`, and the pin write bindings, session
  state, and grant rosters under the probe root only.
- **Cleared session** — both `unset LOCUS_SESSION_ID`, so an inherited
  session id cannot smuggle the probes into someone else's pin.
- **Synthetic bindings** — `sandbox-probe` (credential ref
  `env:LOCUS_DOGFOOD_SANDBOX_UNUSED`, never resolved) and `mt-probe`
  (`env:LOCUS_DOGFOOD_MT_UNUSED`) are distinct from the main flow's `dogfood`
  binding and from any operator binding.
- **Subshell scoping** — each probe body runs in `( … )`, so `LOCUS_HOME`,
  `cd`, and trap changes never propagate back to the caller. The regression
  suite asserts the caller's `PWD`, `LOCUS_HOME`, and `LOCUS_SESSION_ID` are
  unchanged after `mt_grant_probe` returns.
- **Working-directory fence** — `mt_grant_probe()` runs `cd "$probe_root"`
  so a caller's workspace `.locus.toml` allowlist cannot deny the `mt-probe`
  pin at mint time; `sandbox_attestation()` runs `cd "$probe_root/project"`.

Inside its root, `sandbox_attestation()` writes the `sandbox-marker-mcp`
fixture, enables `[binding.providers.upstream]` with `resolve_secrets =
false` and `sandbox = true`, pins `sandbox-probe`, and drives JSON-RPC through
`locus exec --no-resolve -- "$MCP_BIN"`; captured stdout/stderr stay under
the root. The fixture performs no credential lookup or network I/O.
`mt_grant_probe()` starts `"$MCP_BIN" --http 127.0.0.1:<port>
--multi-tenant` with its own `LOCUS_MCP_HTTP_TOKEN`, logs to
`$probe_root/mt-mcp.log`, then walks mint → roster check → tenantless `401
invalid_grant` → granted `200` → `locus mcp revoke` → `401` → roster empty.
After successful RPC transport, the sandbox probe rejects the synthetic
locator name `LOCUS_DOGFOOD_SANDBOX_UNUSED` in either captured stream. The
multi-tenant probe rejects `"credential_ref"`, `phm:`, `env:`, and `test:` in
its mint JSON. Transport failures can print captured sandbox stderr; server
startup failures can print the last 20 log lines.

## Cleanup

| Probe root | Cleanup path |
| --- | --- |
| `locus-sandbox-dogfood.XXXXXX` | The subshell copies the root into `sandbox_cleanup_root` — function locals may be out of scope when an `EXIT` trap runs after exit — then installs `trap 'rm -rf "$sandbox_cleanup_root"' EXIT`. |
| `locus-mt-dogfood.XXXXXX` | `trap 'mt_cleanup' EXIT`; `mt_cleanup()` sends `kill` to the recorded server PID when set, `wait`s for it, runs `cd /` so removal does not delete the process's own working directory, then `rm -rf "$probe_root"`. Kill, wait, and `cd` errors are ignored. |

The sandbox trap has no explicit server-stop or grant-revocation step; that
probe has no grant lifecycle. The multi-tenant probe revokes its grant and
verifies the revoked response and roster as part of the normal probe sequence,
**not** in its exit trap. An early failure can therefore bypass explicit
revocation; cleanup still attempts to remove the isolated home that holds the
grant state. Neither trap touches the main dogfood home (removed by the
caller's own `cleanup()` trap), a custom `DOGFOOD_PACK`, or the neighboring
probe root. Build artifacts in `target/` are outside these traps.

The traps run when their subshells exit normally or through handled failure
paths, including an early `exit` after the trap is installed. The script does
not install signal-specific handlers for these probes. A regression test sends
SIGTERM directly to the multi-tenant probe subshell after its server starts and
checks that the trap stops the server and removes the root. This does not
establish cleanup when only the parent receives a signal. An uncatchable termination,
termination before trap installation, or a failed removal can leave artifacts
behind. Inspect leftovers before deleting them; a trap is not a guarantee that
every child process or file was removed.

## Readiness effect

Step 1b is a hard gate: `SANDBOX_OK` must be 1 for `readiness_gate()` to
print `DOGFOOD READY` (exit 2 — an attested fail-closed refusal on an
unsupported platform — still blocks readiness). Step 8b is hard only when
`DOGFOOD_MT=1`; by default the probe does not run at all.

## Tests

Run `node --test scripts/dogfood.test.mjs` for the probe role, isolation and
cleanup regression checks. The success case uses real local HTTP requests
against a controlled server to exercise mint, tenantless and granted requests,
revocation, and the final roster check. It verifies that the server has
stopped and the temporary root is gone before the probe returns, while
neighboring files remain intact.

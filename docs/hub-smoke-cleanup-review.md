# Hub smoke cleanup review

[`scripts/hub-smoke.sh`](../scripts/hub-smoke.sh) checks local CLI contracts
using sample state. It creates three temporary paths directly under a nonempty
`TMPDIR`, or `/tmp` when `TMPDIR` is unset or empty, plus dependent state
inside them, and removes the assigned paths in one `EXIT` trap. This review
lists each resource, the path that removes it, and the exits that can leave
residue. Run the script from the repository root with `./scripts/hub-smoke.sh`;
see [prerequisites](hub-smoke-prerequisites.md) for tools and environment,
[temporary resources](hub-smoke-temp-resources.md) for the path prefixes and
creation sites, and the [output guide](hub-smoke-output.md) for messages.

## Resources and cleanup paths

Rows follow script order. The script
[initializes the three path variables to empty strings and installs one trap](../scripts/hub-smoke.sh#L22-L39),
`trap cleanup EXIT`, before the first allocation. It installs no `INT`,
`TERM`, or other signal-specific trap. "`EXIT` trap" means `cleanup` runs
`rm -rf --` on the three quoted `SMOKE_*` variables when the shell exits;
variables still empty are passed as empty arguments. The parent directory and
unrelated paths are never targeted.

| Resource | Creation | Use | Cleanup |
| --- | --- | --- | --- |
| `SMOKE_HOME` (`locus-hub-smoke.XXXXXX` directory) | First `mktemp -d`; exported as `LOCUS_HOME` before initialization. | Isolates Locus state from the caller's home. | `cleanup` removes it recursively in the `EXIT` trap, including remaining contents. |
| `SMOKE_PROJ` (`locus-hub-proj.XXXXXX` directory) | Second `mktemp -d`. | Working directory for report, status and grant checks. | `cleanup` removes it recursively in the `EXIT` trap. |
| `SMOKE_ERR` (`locus-hub-smoke-err.XXXXXX` file) | Third `mktemp`, without `-d`. | Truncated for each `smoke_init_and_pin` attempt, and again by each command's redirection; captures init/pin stderr for retry diagnostics. | `cleanup` removes it in the `EXIT` trap. |
| Sample bindings, daemon key, audit and runtime state | `locus init --with-samples` and later Locus commands write under `SMOKE_HOME`. | The `personal` binding supports pin, report, doctor and grant checks; runtime and audit state support control operations. | Remaining state is removed with `SMOKE_HOME`. |
| Authority broker and Unix socket | Init/pin control operations start a supervised broker; its runtime metadata is under `SMOKE_HOME`, and its socket is under `/tmp/locus-authority-<uid>/` on Unix. | Authenticates local control and session authority during the smoke. | The broker notices home removal or supervisor exit and retires its socket asynchronously; socket removal is best effort. The shared per-user socket directory is not removed by the script. |
| Active pin and worker state | `locus pin personal` inside `smoke_init_and_pin`. | Pinned JSON and oneline status checks. | `locus leave` is attempted between retries and before the unpinned report; errors are ignored. Remaining files are removed with `SMOKE_HOME`. |
| `.mcp.json` | Written with `printf` in `SMOKE_PROJ` after pinning and `cd`. | Lets `agent report` detect a Locus MCP registration; it does not start an MCP server. | Removed with `SMOKE_PROJ`. |
| MCP grant, delegated session and bearer token | If the `locus mcp mint` help probe succeeds, `locus mcp mint --binding personal --ttl 5m --label hub-smoke --json` creates a grant and delegated session under `SMOKE_HOME`. | `mcp list` checks the grant roster without tokens. No MCP server is started. The session TTL is at most five minutes. | `locus mcp revoke` attempts to remove the grant and delegated session; any remaining files are removed with `SMOKE_HOME`. |
| `MINT_JSON`, `MINT_GRANT_ID`, `LIST_JSON` | Mint and list output captured in shell variables when the grant block runs. | `jq` validates the mint response, including the token, in memory. | Shell variables disappear at exit; the token is never written to disk or echoed. |
| Control capability | Reuses a nonempty `LOCUS_CONTROL_CAPABILITY` or generates one from `/dev/urandom` in the script environment. | Authorizes local control operations and broker startup. | The script's environment disappears on exit; a caller-supplied value is not revoked or changed in the caller. |
| `target/` build artifacts such as `target/debug/locus` | `cargo build -q -p locus-cli` when a build is needed. | The binaries under test. | Persistent by design; not removed by the trap. |

The optional grant checks are skipped if their help probe fails; a successful
smoke alone does not prove they ran. No real credentials are needed.

## Exits

Every ordinary exit runs the `EXIT` trap on the paths assigned so far: a
failed allocation, a missing prerequisite, a `set -e` abort, or an accumulated
check failure. Each `mktemp` failure prints its own diagnostic to stderr and
exits 1 immediately, before prerequisites, build, init/pin, or smoke checks
and before the startup banner; `mktemp` itself may also print a diagnostic.
The rows below follow the script top to bottom.

| Exit point | Trigger | Cleanup coverage | Residual gap |
| --- | --- | --- | --- |
| `SMOKE_HOME` allocation | `mktemp -d` on `locus-hub-smoke.XXXXXX` fails: `error: hub-smoke could not create temporary home`, exit 1. No later allocation is attempted. | Nothing assigned; the trap runs on empty variables. | None |
| `SMOKE_PROJ` allocation | `mktemp -d` on `locus-hub-proj.XXXXXX` fails: `error: hub-smoke could not create temporary project directory`, exit 1. No later allocation is attempted. | `SMOKE_HOME` removed. | None |
| `SMOKE_ERR` allocation | `mktemp` on `locus-hub-smoke-err.XXXXXX` fails: `error: hub-smoke could not create temporary error file`, exit 1. | `SMOKE_HOME` and `SMOKE_PROJ` removed. | None |
| `jq` probe | `command -v jq` fails: `error: jq is required`, exit 1. | All three paths removed. | None. |
| Cargo builds | `cargo build -q -p locus-cli` fails at either site: `set -e` abort, no final banner. | All three paths removed. | `target/` may hold partial build output (persistent by design). |
| Init/pin retry loop | `smoke_init_and_pin` fails three attempts: `error: hub-smoke init/pin failed after 3 attempts`, exit 1. | All three paths removed, including a populated home. | `locus leave` between retries is best effort; a broker started by a partially successful init retires asynchronously. |
| `cd "$SMOKE_PROJ"`, the `.mcp.json` write, `locus status --oneline`, or another unchecked command | Fails under `set -e`; no final banner. | All three paths removed. | The exit can fall between the pin and the script's own `locus leave`, or between `locus mcp mint` and `locus mcp revoke`; the skipped teardown is covered by home removal. |
| Check failures | `fail=1`: `== hub-smoke FAILED ==`, exit 1. | All three paths removed. | None. |
| Success | `== hub-smoke OK ==`, exit 0. | All three paths removed. | Broker socket retirement is asynchronous. |
| Catchable signal such as `SIGTERM` or `SIGINT` | Bash exits and runs its `EXIT` trap; delivery and timing depend on how Bash is invoked and whether it is waiting on a foreground child, so do not assume Ctrl-C always reaches the script or immediately stops its children. | Assigned paths removed. The trap does not call `locus leave` or `locus mcp revoke` or wait for child processes. | An interruption between `mktemp` creating a path and the assignment leaves an unrecorded path the trap cannot name. |
| `SIGKILL`, a crash, or power loss | An uncatchable termination: no trap can run. | None. | Every path created so far remains, including a populated home. |
| `rm -rf` failure inside the trap | Removal errors; diagnostics come from `rm`. | The other arguments are still attempted. | Leftover paths remain under the temporary parent. |

## Residual gaps and recovery

Cleanup is best effort.

- An uncatchable kill or crash leaves all allocated paths. Once the invocation
  has stopped, inspect its temporary parent for `locus-hub-smoke.*`,
  `locus-hub-proj.*`, and `locus-hub-smoke-err.*` and remove only paths
  confirmed to belong to it; concurrent runs can share the parent. Do not
  remove the temporary parent or unrelated paths.
- An exit between path creation and variable assignment orphans that path;
  it is not in the trap's argument list.
- The shared broker socket directory `/tmp/locus-authority-<uid>/` and Cargo's
  `target/` survive every exit path: socket retirement is asynchronous and
  `target/` is persistent build output.
- Failures before the startup banner never print the temporary home path, so
  recovery must search the temporary parent by prefix.
- Orderly teardown (`locus leave`, `locus mcp revoke`) can be skipped by an
  early exit, but the state it touches lives under `SMOKE_HOME` and is removed
  with it.
- Failure diagnostics can include init/pin stderr excerpts; check them for
  sensitive information before sharing.

Run `node --test scripts/hub-smoke-cleanup-review.test.mjs` to check this
review against the script. `scripts/hub-smoke-temp-failures.test.mjs` and
`scripts/hub-smoke-interruption.test.mjs` exercise allocation failures and
signals; the other `hub-smoke*.test.mjs` suites cover the remaining cleanup
paths. None of them proves cleanup after an uncatchable interruption.

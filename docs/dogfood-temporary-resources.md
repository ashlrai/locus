# Dogfood temporary resources

[`scripts/dogfood.sh`](../scripts/dogfood.sh) builds the checkout's debug
binaries and normally runs with a disposable Locus home. The directories below
are created directly under a nonempty `TMPDIR`, or `/tmp` when it is unset or
empty. `XXXXXX` is replaced by `mktemp` with a unique suffix. Set `TMPDIR` to
an existing writable directory if you need the scratch data elsewhere.

This page covers the dogfood script and the Hub smoke helper it runs: what
each resource is for, what happens when it cannot be created, and what the
scripts clean up or retain. Probe internals are in
[dogfood probe isolation](dogfood-probe-isolation.md); the helper's own detail
is in [Hub smoke temporary resources](hub-smoke-temp-resources.md).

| Resource | Purpose and creation | Cleanup supported by the script |
| --- | --- | --- |
| `locus-dogfood.XXXXXX/` | Default isolated `LOCUS_HOME`; contains the synthetic binding, session and workers, a `project/` working directory, and the default `pack.json`. Created unless `DOGFOOD_USE_REAL_HOME=1`. | The main script's `EXIT` trap removes the entire directory, including the default pack, on normal exit or a handled failure. |
| `locus-sandbox-dogfood.XXXXXX/` | Separate sandbox attestation root, with its own `home/`, `project/`, fixture and MCP output files. | The probe subshell's `EXIT` trap removes the root on exit, including failed attestation. |
| `locus-mt-dogfood.XXXXXX/` | Separate home and working directory for the optional grant lifecycle and its HTTP server log and response file; created only when `DOGFOOD_MT=1` reaches that probe. | The probe subshell's `EXIT` trap stops and waits for its server if started, then removes the root, including on failure. |
| `locus-hub-smoke.XXXXXX/` | Isolated `LOCUS_HOME` for the Hub smoke helper. | [`hub-smoke.sh`](../scripts/hub-smoke.sh) removes it in its `EXIT` trap. |
| `locus-hub-proj.XXXXXX/` | Separate project and MCP registration for the Hub smoke helper. | The helper's `EXIT` trap removes it. |

The Hub helper also creates the temporary **file**
`locus-hub-smoke-err.XXXXXX` for init/pin errors and removes it in the same
trap. The helper runs unless `DOGFOOD_SKIP_HUB_SMOKE=1`; that diagnostic mode
cannot produce `DOGFOOD READY`. The optional client probe
([`dogfood-clients.sh`](../scripts/dogfood-clients.sh)) does not create a
temporary directory of its own.

The forensics export defaults to `pack.json` inside the disposable dogfood
home, so it disappears with that home. `DOGFOOD_PACK` selects another output
path; a pack outside the disposable home is retained and must be removed by
the operator when no longer needed. In real-home mode the default is
`/tmp/pack.json`, also retained. An explicit pack path inside the disposable
home is removed with that home.

With `DOGFOOD_USE_REAL_HOME=1`, the main disposable home is not created or
cleaned. The script unsets `LOCUS_HOME` and uses the normal Locus home unless
`DOGFOOD_HOME` selects another home; that home is retained. Sandbox and Hub
probes still use their own temporary roots, as does the optional multi-tenant
probe. Agent setup defaults to apply in isolated mode and dry-run in real-home
mode, and an explicit `DOGFOOD_APPLY` overrides either default; applying setup
may write client configuration outside these temporary roots. The `target/` build output also persists.

`EXIT` traps are best effort: abrupt termination such as `SIGKILL`, machine
failure, or removal errors can leave resources behind. If necessary, inspect
the exact paths belonging to the completed run and remove only those paths
manually after confirming no probe is still using them. Do not delete the
whole temporary parent or an operator-selected real home. Retained packs and
client configuration require separate operator cleanup.

## Allocation failures

`dogfood.sh` calls `mktemp -d` three times. A nonempty `TMPDIR` must name an
existing, writable directory; a missing parent, for example, makes `mktemp`
report an error on stderr. The script does not create the parent, retry, or
fall back to another directory when creation fails.

| Template | When creation fails |
| --- | --- |
| `locus-dogfood.XXXXXX` | In the default isolated mode, the assignment fails under `set -e` and the script exits with `mktemp`'s nonzero status before initializing Locus or running quickstart. The main `EXIT` trap was installed already, but the failed assignment leaves `DOGFOOD_HOME` empty, so it has no allocated home to remove. The exact workspace build happens before this allocation. `DOGFOOD_USE_REAL_HOME=1` bypasses this allocation. |
| `locus-sandbox-dogfood.XXXXXX` | Step 1b returns status 1 from `sandbox_attestation` before entering the probe subshell or installing its cleanup trap. The caller reports `upstream sandbox attestation failed` and exits; the main exit trap still runs. The later readiness gate is not reached and `DOGFOOD READY` is not printed. |
| `locus-mt-dogfood.XXXXXX` | When `DOGFOOD_MT=1` reaches step 8b, the probe subshell exits with status 1 before installing its cleanup trap, initializing Locus, or starting its server. The caller reports `multi-tenant probe failed` and exits; the main exit trap still runs. The readiness gate is not reached and `DOGFOOD READY` is not printed. The probe is off by default. |

These are failure paths, not automatic recovery. Correct the temporary parent
and start a new run if appropriate.

## Tests

`node --test scripts/dogfood.test.mjs` covers selection, lifecycle and cleanup
for all three roots. `node --test scripts/dogfood-home-tmpdir-containment.test.mjs`
checks that a supplied `TMPDIR` physically contains the isolated dogfood home,
that selection ignores `TMP`, `TEMP`, the working directory and an inherited
`DOGFOOD_HOME`, and that a missing `TMPDIR` fails closed instead of falling
back to another root. `node --test scripts/dogfood-mt-tmpdir-containment.test.mjs`
checks the same containment boundary for the multi-tenant probe root during a
real `DOGFOOD_MT=1` run: it shares the supplied `TMPDIR` with the live dogfood
home, ignores `TMP`, `TEMP` and the working directory, and fails closed on a
missing `TMPDIR` without retrying beneath `/tmp`.
Run `bash scripts/tests/dogfood-tmpdir.sh` for the pure-shell check that the
isolated home is created beneath an explicit `TMPDIR`: it records the only
`mktemp` template the script requests, observes the live home inside the
supplied root, and verifies the exit trap removes it while preserving
unrelated content.

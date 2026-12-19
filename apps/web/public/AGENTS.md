# Locus - AI Agent Instructions

> Identity plane for coding agents. Pin a Binding; every CLI command and MCP tool is hard-scoped to that tenant until a human re-pins. **Wrong account, impossible.**

**Prefer `locus enter` (or `locus pin`) before tool use** - call `locus whoami` / `locus_whoami` if context is unclear. Agents cannot re-pin; ask the human.

Sibling: [Phantom](https://phm.dev) answers *can this secret enter the model?* Locus answers *as whom, against which tenant, right now?*

Ecosystem: Locus is one of the [Ashlr](https://ashlr.ai) tools (Phantom, phantom-secrets, ashlr-plugin, Locus, Lexicon, ashlr-md, ashlr-stack). Together they aim to be a fully autonomous, code-first, agent-native software factory: agents do the work, and the human acts as a passive board member, chasing open-source RSI (recursive self-improvement). Agents working on this repo are part of that loop: follow the rules below and land each change as a pull request that passes the required CI Gate check (see [Build / test / lint](https://github.com/ashlrai/locus/blob/main/AGENTS.md#build--test--lint)). See [README: Part of the Ashlr ecosystem](https://github.com/ashlrai/locus/blob/main/README.md#part-of-the-ashlr-ecosystem).

## Article 1: Full autonomy, always forward

Follow the [Ashlr Fleet Constitution, Article 1](https://github.com/ashlrai/phantom/blob/master/AGENTS.md#article-1-full-autonomy-always-forward). Agents may open, arm auto-merge for and land Locus PRs through the required CI Gate when their standing scope allows. Agents may dispatch the [sanctioned release workflow](https://github.com/ashlrai/locus/blob/main/.github/workflows/release.yml) for an existing release tag after its required verification. Use the fork PR flow and honor Security GATES v3 and the fleet hold list. Preserve GitHub rulesets, required checks and reviews, and Locus human-only tenant pinning. No force-push to default branches, admin overrides, billing changes, secret disclosure, or making private material public.

## Using Locus from an agent

You cannot pin. Ask a person to pin, then use the tools. Indexes: [llms.txt](https://github.com/ashlrai/locus/blob/main/llms.txt), [llms-full.txt](https://github.com/ashlrai/locus/blob/main/llms-full.txt), [docs/copy-paste.md](https://github.com/ashlrai/locus/blob/main/docs/copy-paste.md), [docs/agent-contract.md](https://github.com/ashlrai/locus/blob/main/docs/agent-contract.md).

One command, then a throwaway home. Run it as one shell so the pin's broker stays alive:

```bash
npm install -g locus-cli @ashlrai/locus-mcp
export LOCUS_HOME="$(mktemp -d)"
locus quickstart
eval "$(locus hook bash)"
locus enter personal
locus whoami --json
locus status --json
locus doctor --json
locus exec --expect personal --no-resolve -- echo ok
```

`locus exec --expect acme -- echo ok` exits 1 with `pin_mismatch`. The child does not start.

npm 11 skips install scripts unless the package is allowed. On supported macOS and Linux hosts, `locus-cli`'s `postinstall` downloads the release binary and links it before the first command; `@ashlrai/locus-mcp` and Windows installs download on first use. Install with:

```bash
npm install -g --allow-scripts=@ashlrai/locus-mcp,locus-cli locus-cli @ashlrai/locus-mcp
```

To allow those scripts for later global installs: `npm config set allow-scripts=@ashlrai/locus-mcp,locus-cli --location=user`. On npm 10 and earlier, `npm install -g locus-cli @ashlrai/locus-mcp` still runs the scripts.

Claude Code (`.mcp.json`) and Cursor (`~/.cursor/mcp.json`). Codex uses the TOML below. Provider tools need the supervised command, a live pin, and the control capability in the shell that launches the client. Restart the client after a re-pin.

```json
{ "mcpServers": { "locus": { "command": "locus", "args": ["mcp", "--supervised"] } } }
```

```toml
[mcp_servers.locus]
command = "locus"
args = ["mcp", "--supervised"]
```

`locus setup --client generic` prints the control-tools entry (`locus-mcp`, no provider tools) and writes nothing. `locus setup --client claude --print` does the same for one client.

## What this repo is

Rust workspace (`locus-core`, `locus-cli`, `locus-mcp`) implementing:

- **Bindings** - principal × tenant × providers × CredentialRefs × policy (`~/.locus/bindings/*.toml`)
- **Sealed sessions** - HMAC pin to exactly one binding
- **Isolation** - scrub ambient identity; inject only pinned providers into child env / workers
- **MCP multiplexor** - `locus-mcp` exposes control tools + tools for the active pin only
- **Scope freeze** - model cannot override frozen `project_ref` / `team_id` / org allowlists
- **Policy** - allow/deny + `require_approval` globs; local CLI labels are advisory and external authorization is fail-closed

Early design docs ([DESIGN.md](https://github.com/ashlrai/locus/blob/main/DESIGN.md), [PLAN.md](https://github.com/ashlrai/locus/blob/main/PLAN.md)) use the codename `mmcp`; the product, crates, and binaries are **Locus**.

## Build / test / lint

One-command setup (safe to run again, no prompts): `node scripts/setup.mjs`. On macOS and Linux, `bash scripts/setup.sh` installs Node 20 first when it is missing. On Windows, `powershell -File scripts/setup.ps1` does the same. The setup installs Rust when it is missing, builds `locus`, and runs `locus --version` in a temporary `LOCUS_HOME`. Before pushing, `node scripts/fast-check.mjs` is the cross-platform merge gate (fmt, clippy, and affected tests; `bash scripts/fast-check.sh` on macOS and Linux skips `cargo test` unless `LOCUS_FAST_CHECK_TESTS=1`). Details: [CONTRIBUTING.md](https://github.com/ashlrai/locus/blob/main/CONTRIBUTING.md#start-here).

```bash
export PATH="$HOME/.cargo/bin:$PATH"

cargo build --workspace
cargo build --release -p locus-cli   # builds both ./target/release/locus and ./target/release/locus-mcp
cargo test --workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

Binaries: `./target/release/locus`, `./target/release/locus-mcp`.

New end-to-end steps go in a new `scripts/e2e.d/NN-topic.sh` file (see `scripts/e2e.d/README.md`), not in `scripts/e2e.sh`; `bash scripts/check-e2e-dropin.sh` proves the mechanism.

Local install from this checkout (`locus-cli` installs both binaries):

```bash
cargo install --locked --path crates/locus-cli
```

Before pushing, run the local merge gate: `git fetch origin && node scripts/fast-check.mjs`
(fmt, then clippy `-D warnings` and tests for the crates changed relative to `origin/main`;
`bash scripts/fast-check.sh` on macOS and Linux skips `cargo test` unless `LOCUS_FAST_CHECK_TESTS=1`).
The required PR check, CI Gate (`.github/workflows/ci.yml`), runs fmt, clippy, wrapper,
discoverability and crypto checks, path-selected sandbox tests and diff secret scans;
the full test suite, release build and MSRV run on the daily schedule and on dispatch.
See [CONTRIBUTING.md](https://github.com/ashlrai/locus/blob/main/CONTRIBUTING.md#contribute-with-an-agent).

### Safe local smoke (never touch real `~/.locus` in tests)

The product quickstart is [Using Locus from an agent](https://github.com/ashlrai/locus/blob/main/AGENTS.md#using-locus-from-an-agent). This block is for work on the repo.

Run it as one shell script (one Bash call). The pin's authority broker lives
only as long as the shell that pinned, so a pin made in one tool call is gone
in the next (`no current broker endpoint ... human re-pin required`). In the
new shell, repeat the `export LOCUS_HOME=...` and `eval "$(locus hook bash)"`
lines, then run `locus enter <alias>` (enter replaces a pin whose broker died);
only if enter is refused (expired pin, bad seal), run `locus leave --force` first.

From the repo root, this uses the debug binaries you just built rather than any
installed `locus`:

```bash
cargo build --workspace
export LOCUS_HOME=/tmp/locus-agent-test PATH="$PWD/target/debug:$PATH"
locus init --with-samples
eval "$(locus hook bash)"        # control commands need LOCUS_CONTROL_CAPABILITY
locus pin personal
locus whoami
locus exec --expect personal --no-resolve -- echo ok
```

## Layout

| Path | Role |
|------|------|
| `crates/locus-core` | Binding, session, seal, policy, store, isolation, adapters, workers |
| `crates/locus-cli` | `locus` - enter, pin, leave, whoami, exec, run, binding, onboard, setup, mcp, doctor, … (`locus --help` lists every command by group) |
| `crates/locus-mcp` | Stdio MCP server hard-scoped to active pin |
| `tests/integration/` | Phantom ↔ Locus integration test (a `locus-cli` test target) |
| `adapters/` | Adapter catalog (`manifest.toml`) and upstream MCP worker recipes (`recipes.toml`) |
| `schema/` | JSON Schemas: agent report, doctor, hub gate, events, MCP grants, adapter manifest |
| `docs/` | Operational how-tos (MCP, adapters, workers, architecture, firm mode); index: `docs/README.md` |
| `examples/` | Sample bindings, `.locus.toml`, the agency starter kit and the adapter template |
| `integrations/` | Phantom and ashlr-hub glue, Homebrew formula mirror |
| `npm/`, `npm-mcp/` | npm wrappers `locus-cli` and `@ashlrai/locus-mcp` |
| `apps/web/` | Static landing page and the discoverability generator (`llms.txt`, `apps/web/public/*`) |
| `apps/dashboard/` | Local identity dashboard UI, embedded in the binary (`locus dashboard`) |
| `scripts/` | `setup.mjs`, `setup.ps1`, `install.ps1`, `fast-check.mjs`, plus the bash twins and e2e helpers |
| `DESIGN.md` | Full architecture + threat model |
| `PLAN.md` | Original phased plan (historical; live status is in `GOALS.md`) |
| `SECURITY.md` | Reporting + threat summary |

## Architecture (one screen)

```
Clients (Claude Code / Cursor / CLI / CI)
        │ MCP stdio or locus exec
        ▼
 locus-mcp / locus CLI
        │ verify HMAC session seal
        │ policy + scope freeze
        ▼
 Workers / isolated child env  ── CredentialRef resolve (env:; phm: bridge unavailable)
        │ only pinned binding's providers
        ▼
 Upstream provider APIs / CLIs
```

Identity is resolved **at the gate**, not in the prompt. The agent does not choose an account; the session already *is* an account.

Details: [docs/architecture.md](https://github.com/ashlrai/locus/blob/main/docs/architecture.md), [DESIGN.md](https://github.com/ashlrai/locus/blob/main/DESIGN.md).

## Invariants (do not break)

These are load-bearing. Prefer a failing test over a soft allow.

1. **Sealed pin** - tools/call succeeds only with a valid session seal; seal binds session → one Binding.
2. **Exclusive catalog** - unbound session ⇒ control tools only (`locus_*`); no ambient personal fallthrough.
3. **No cross-binding credentials** - exec/worker env for A must not contain secret material for B.
4. **Scrub ambient identity** - `AWS_PROFILE`, `GH_TOKEN`, `SUPABASE_*`, `VERCEL_*`, etc. do not leak into isolated children.
5. **Private CLI config dirs** - `GH_CONFIG_DIR` / AWS config paths under session worker home; never `gh auth switch` on user home.
6. **Scope freeze** - frozen `project_ref`, `team_id`, orgs/repos cannot be overridden by model args.
7. **Agents cannot pin** - MCP exposes `locus_request_pin` only; pin state changes require human CLI (or audited force).
8. **CredentialRefs only** - bindings store `phm:NAME` / `env:VAR`, never raw tokens; production rejects `test:`.
9. **MCP never returns secrets** - tool results may show scopes and aliases, never resolved credential values.
10. **Fail closed** - invalid seal, unknown binding, scope mismatch, policy deny → error/deny, not soft allow.
11. **MCP stdout is sacred** - `locus-mcp` speaks JSON-RPC on stdout; no logs there (breaks the protocol).
12. **Workspace allowlist** - `.locus.toml` `allowed_bindings` blocks wrong-tenant pins unless `--force` (audited).

Test surface lives primarily in `locus-core` unit tests + `crates/locus-core/tests/isolation.rs` + `crates/locus-mcp/tests/mcp_protocol.rs`.

## Coding rules

- **Adapters only** hold provider-specific knowledge (`crates/locus-core/src/adapters/`). Register each one in `adapter_for()`, `known_providers()` and `adapters/manifest.toml`; the `known_providers_all_dispatch` and `builtin_catalog_matches_dispatchable_providers` tests fail on a missed step.
- Use `freeze_string_arg` (or equivalent) for every account selector the model might smuggle.
- Mark destructive tools `destructive: true`; enforce with policy `require_approval` globs.
- Prefer small modules over control-flow in `main`.
- Errors: `thiserror` in core, `anyhow` in CLI/MCP binaries.
- Secrets: zeroize where held; never log values; digests only in approval/audit records.
- Test isolation uses `LOCUS_HOME`; no environment variable can enable `test:` credentials in production.

See [CONTRIBUTING.md](https://github.com/ashlrai/locus/blob/main/CONTRIBUTING.md) and [docs/adapters.md](https://github.com/ashlrai/locus/blob/main/docs/adapters.md).

## Secrets - never commit

| Safe to commit | Never commit |
|----------------|--------------|
| Binding TOML with `phm:NAME` / `env:VAR` refs | Raw API keys, PATs, service role keys |
| `.locus.toml` (aliases only) | `~/.locus/daemon.key`, seal keys |
| Examples under `examples/` with placeholders | Real `project_ref` + live tokens together as a working secret set in docs |
| Synthetic fixture labels | Persistent `phm_` mappings, proxy bearers, or resolved credential values in CI logs |

- Do **not** paste secrets into chat, commits, issues, or MCP tool args.
- Use explicit `env:VAR` references for supported resolution; values must be supplied outside agent context. `phm:NAME` references remain readable but fail closed until a supported scoped bridge exists. Do not invoke or capture `phantom reveal` to emulate one.
- Locus v0.5.0 and earlier have the incompatible legacy reveal adapter; every release from v0.5.1 onward fails closed for `phm:` credential resolution. See [credential compatibility](https://github.com/ashlrai/locus/blob/main/docs/credential-compatibility.md).
- `test:VALUE` is available only inside compiled unit tests and is rejected by production binaries.
- If a secret lands in git history, rotate it; do not only delete the file.

## Agent / MCP behavior when using Locus as a product

When the **user** has Locus wired (not when hacking this repo):

1. Call `locus_whoami` / `locus whoami` before infrastructure mutations if context is unclear.
2. Treat pin as authoritative - do not invent alternate `project_ref` / teams.
3. If tools are missing or wrong tenant: ask the human to `locus pin <alias>`; do not claim you can re-pin. A pin alone gives control tools plus `locus_providers`; provider tools also need the client to launch `locus mcp --supervised`. If `locus_request_pin` says the binding does not exist, relay `locus binding list` / `locus binding add <alias>`, not `locus enter`.
4. Destructive tools may block on `require_approval`. Only a closed external authorization envelope can release provider execution. Local CLI labels are advisory; do not retry after recording one.

Firm / multi-client workflow: [docs/firm-mode.md](https://github.com/ashlrai/locus/blob/main/docs/firm-mode.md).

## Docs map

| Doc | Topic |
|-----|--------|
| [CLAUDE.md](https://github.com/ashlrai/locus/blob/main/CLAUDE.md) | Short dev quick-reference |
| [CONTRIBUTING.md](https://github.com/ashlrai/locus/blob/main/CONTRIBUTING.md#contribute-with-an-agent) | Contribute with an agent: setup, local merge gate, CI Gate, PR flow |
| [docs/architecture.md](https://github.com/ashlrai/locus/blob/main/docs/architecture.md) | System diagram (DESIGN distilled) |
| [docs/policy.md](https://github.com/ashlrai/locus/blob/main/docs/policy.md) | Policy rules, evaluation order, approval UX |
| [docs/firm-mode.md](https://github.com/ashlrai/locus/blob/main/docs/firm-mode.md) | Agencies: bindings, dual-control, workspaces |
| [docs/agency-starter.md](https://github.com/ashlrai/locus/blob/main/docs/agency-starter.md) | Agency starter kit + doctor single pane |
| [examples/agency-starter/](https://github.com/ashlrai/locus/blob/main/examples/agency-starter/) | Sample multi-client bindings + offboarding |
| [docs/agent-contract.md](https://github.com/ashlrai/locus/blob/main/docs/agent-contract.md) | `--json` schema ids, exit codes, `--dry-run`, non-interactive rules |
| [docs/copy-paste.md](https://github.com/ashlrai/locus/blob/main/docs/copy-paste.md) | Runnable copy-paste examples |
| [docs/mcp.md](https://github.com/ashlrai/locus/blob/main/docs/mcp.md) | Wire `locus-mcp` into clients (provider tools need `locus mcp --supervised`) |
| [docs/onboarding.md](https://github.com/ashlrai/locus/blob/main/docs/onboarding.md) | `locus onboard` wizard + multi-client, multi-tenant walkthrough |
| [docs/adapters.md](https://github.com/ashlrai/locus/blob/main/docs/adapters.md) | Write a provider adapter |
| [docs/adapter-sdk.md](https://github.com/ashlrai/locus/blob/main/docs/adapter-sdk.md) | Adapter SDK: freeze rules, tools, tests, registration |
| [docs/credential-compatibility.md](https://github.com/ashlrai/locus/blob/main/docs/credential-compatibility.md) | `env:` and `phm:` reference support by release |
| [docs/workers.md](https://github.com/ashlrai/locus/blob/main/docs/workers.md) | Synthetic vs MCP stdio workers |
| [docs/hub-integration.md](https://github.com/ashlrai/locus/blob/main/docs/hub-integration.md) | Phantom (hub) contract + agent report |
| [docs/verification-plane.md](https://github.com/ashlrai/locus/blob/main/docs/verification-plane.md) | Claim verify stubs (propose → verify → act) |
| [integrations/phantom/](https://github.com/ashlrai/locus/blob/main/integrations/phantom/) | Phantom hub drop-in TS + gateway/doctor snippets |
| [GOALS.md](https://github.com/ashlrai/locus/blob/main/GOALS.md) | Northstar goal loop (`locus goal status`) |
| [DESIGN.md](https://github.com/ashlrai/locus/blob/main/DESIGN.md) | Full design + threat model |
| [PLAN.md](https://github.com/ashlrai/locus/blob/main/PLAN.md) | Original phased plan (historical) |
| [SECURITY.md](https://github.com/ashlrai/locus/blob/main/SECURITY.md) | Vulnerability reporting |

## Security reports

Do **not** open a public issue for vulnerabilities. See [SECURITY.md](https://github.com/ashlrai/locus/blob/main/SECURITY.md) → `support@ashlr.ai`.

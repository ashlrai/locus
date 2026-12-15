# Contributing to Locus

Pick a [good first issue](https://github.com/ashlrai/locus/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22) or [help wanted issue](https://github.com/ashlrai/locus/issues?q=is%3Aissue+is%3Aopen+label%3A%22help+wanted%22). Report vulnerabilities privately using [SECURITY.md](./SECURITY.md). See the [code of conduct](./CODE_OF_CONDUCT.md) for project participation.

## Start here

Fork Locus, clone your fork, and create a branch from `main`. From the checkout root, run setup with Node and Git on `PATH`.

```bash
node scripts/setup.mjs
```

Setup installs Rust if needed, builds both CLI binaries, and checks `locus --version` in a temporary Locus home. If setup just installed Rust, open a new terminal or add the Cargo bin directory to `PATH` before running tests.

```bash
cargo test --locked --workspace
```

See [Lint and format](#lint-and-format) for the compiler and lint commands and [Test](#test) for the CLI smoke and docs checks.

### Pull request flow

1. Before pushing, sync your fork’s `main` with upstream and run `git fetch origin && node scripts/fast-check.mjs`. The gate checks formatting and runs Clippy and tests for changed crates relative to `origin/main`, including the `locus-cli` tests under `tests/integration/`. Workspace configuration changes select all crates.
2. Open a PR from your fork into `ashlrai/locus:main`. Use the [PR template](./.github/PULL_REQUEST_TEMPLATE.md) to record your changes, the isolation properties they affect, and what you verified.
3. Wait for review and a green CI Gate. Maintainers queue reviewed PRs, and CI Gate runs again on the merged tree. See [CODEOWNERS](./.github/CODEOWNERS) for paths that require code-owner review.

## Contribute with an agent

Point the agent at [AGENTS.md](./AGENTS.md) and give each agent its own worktree. Use temporary `HOME` and `LOCUS_HOME` directories for smoke tests. Put verification results in the PR body and keep scratch files and logs out of the commit.

For changes to the README headings, documentation index, CLI or MCP catalog, run `node apps/web/discoverability.mjs --check`. Regenerate stale files by running it without `--check`. The [generator inputs and outputs](./apps/web/README.md#agent-discoverability) are documented with the site.

**What CI requires.** The one required check is **CI Gate**
([`ci.yml`](./.github/workflows/ci.yml)). On a PR and in the merge queue it
needs: fmt and workspace clippy `-D warnings`, local merge gate and installer
target-selection tests, the [wrapper checks](#wrapper-checks) (npm wrapper
tests, release-version agreement, license notices, contributor links, discoverability `--check`, public-site
`node --test apps/web/*.test.mjs`, installer download/checksum/extract tests, crypto
policy and the Homebrew formula syntax); the sandbox tests (run only when
`locus-core`, `.cargo/`, Cargo files, the toolchain or `ci.yml` change); and
two diff secret scans (Gitleaks and secret-shape). The fast job also runs
`cargo test` for the affected crates on Ubuntu (macOS and Windows run daily, not per PR).
The full test suite, doctests, release build, end-to-end gate, Phantom
contract, recipes and MSRV check run on the daily schedule and on manual
dispatch, not per PR, so run `cargo test` locally for the crates you touch.

Three more checks report beside CI Gate and are not part of its `needs`:
**Gate (linux)**, **Gate (windows)** and **Gate (macos)**. The Windows and
macOS legs never run on a PR or in the merge queue, so a queued macOS or Windows
runner cannot hold a merge. Their fast checks (over the whole workspace) run on
the 10:00 UTC schedule and on dispatch, and their install smokes run on the
16:23 UTC schedule and on dispatch. Each install smoke
verifies a checksum before it executes a download or build, and falls back to
the source install when the latest release ships no archive for that OS. The
path rules live in `scripts/ci/os-path-gate.mjs`. Third-party actions in the
workflows are pinned to full commit SHAs, and Dependabot opens one grouped
weekly PR to keep those pins current.

## Prerequisites

- Rust **stable** (see [`rust-toolchain.toml`](./rust-toolchain.toml))
- Cargo on `PATH` — typically:

  ```bash
  export PATH="$HOME/.cargo/bin:$PATH"
  ```

- Credential resolution uses explicit `env:VAR` references with synthetic values in tests. Stored `phm:` references fail closed until a supported scoped bridge exists; do not capture Phantom reveal output. See [credential compatibility](./docs/credential-compatibility.md).

## Clone and build

```bash
git clone https://github.com/ashlrai/locus.git
cd locus
export PATH="$HOME/.cargo/bin:$PATH"

cargo build --workspace
cargo build --release -p locus-cli -p locus-mcp
```

Binaries land at:

- `./target/release/locus`
- `./target/release/locus-mcp`

Install both binaries from this checkout (`locus-cli` includes both targets):

```bash
cargo install --locked --path crates/locus-cli
```

### Investigating repeated compilation during install

The [first-run investigation](./docs/BENCHMARKS.md) for [issue #168](https://github.com/ashlrai/locus/issues/168) recorded `locus-core` compiling again while installing the two binaries with one `cargo install --git` command. That observation alone does not establish whether the compiler invocations were identical or whether a change would improve the build.

To inspect a current checkout, run this from its root. The current `locus-cli` package installs both binaries; this single-package command measures that path, not the historical two-package install. It uses a fresh build directory and install root, so it neither relies on an existing target cache nor installs binaries into your usual Cargo bin directory:

```bash
investigation_dir=$(mktemp -d "${TMPDIR:-/tmp}/locus-install.XXXXXX")
cargo install --git "file://$(pwd)" locus-cli --locked \
  --root "$investigation_dir/install" --target-dir "$investigation_dir/target" \
  --message-format=json > "$investigation_dir/artifacts.jsonl" 2> "$investigation_dir/cargo.log"
```

This installs from the checkout's committed `HEAD`, not uncommitted changes. To investigate the original remote install, replace the `--git` URL with `https://github.com/ashlrai/locus` and add `--rev <commit>` to fix the revision. Record the commit, Cargo and Rust versions, platform, and command when comparing runs. The first-run report used commit `e969d9c4`; dependency resolution and results can change across revisions and toolchains.

Inspect `cargo.log` for the order of `Compiling locus-core` and `Finished` lines. The JSON stream gives more detail for each core artifact:

```bash
python3 - "$investigation_dir/artifacts.jsonl" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as stream:
    for line in stream:
        message = json.loads(line)
        if message.get("reason") == "compiler-artifact" and message["target"]["name"] == "locus_core":
            print({key: message[key] for key in ("package_id", "target", "profile", "features", "filenames", "fresh")})
PY
```

Compare the package identity, target kind, profile, features and artifact paths; `fresh: true` means Cargo reused an artifact, while `fresh: false` indicates it was built in that invocation. Separate install steps, feature sets, profiles, host/target builds, or dependency versions can produce different compilation units. A repeated name alone does not prove duplicate work. For deeper investigation `-vv` can show rustc commands, but its output can contain environment values and local paths; review and redact it before sharing.

On macOS with commit `7233ae79ceff`, Cargo 1.95.0 and rustc 1.95.0, the then-documented two-package command produced two `locus_core` artifact records, both `fresh: false`. This historical observation is not a result from the single-package command above. Their package identity, target, profile and features matched, but their artifact paths differed. Those fields do not explain the differing artifact identities; compare the compiler invocations before attributing a cause.

## Test

### Minimum supported Rust version

The workspace declares Rust 1.89 as its minimum supported Rust version (MSRV).
When changing Rust code or dependencies, verify the locked workspace, including
test and example targets, with that toolchain:

```bash
rustup toolchain install 1.89.0 --profile minimal
cargo +1.89.0 check --workspace --all-targets --locked
```

This checks the current host and lockfile; repeat on supported target platforms
when changing platform-specific code or dependencies. If the minimum must rise,
update the workspace declaration, installation documentation and npm fallback
messages together. The Rust-version tests check those surfaces for agreement.

Replay the README quickstart against the checkout's debug binary on macOS or
Linux. The script uses a temporary home and runs the commands in one shell so
the authority broker stays alive throughout the smoke test.

```bash
cargo build --locked -p locus-cli
bash scripts/check-readme-quickstart.sh
```

Docs checks (Node 18+, no dependencies):

```bash
node scripts/check-readme-links.mjs README.md CONTRIBUTING.md docs/*.md
node --test scripts/check-readme-links.test.mjs scripts/package-license.test.mjs
bash scripts/check-support-links.sh   # every relative link in SUPPORT.md resolves
node --test scripts/check-support-links.test.mjs
node scripts/freshness/check.mjs      # generated release blocks are in sync
node --test scripts/devin-wiki.test.mjs  # .devin/wiki.json stays valid and its paths resolve
node apps/web/discoverability.mjs --check  # llms.txt, llms-full.txt and apps/web/public are fresh (CI Gate)
node --test apps/web/*.test.mjs            # public-site tests (CI Gate)
```

The `.devin/wiki.json` file steers DeepWiki's auto-generated wiki for this
repository. When adding a crate or a major doc, update it in the same change;
see [DeepWiki auto-docs](./docs/deepwiki.md).

### Wrapper checks

CI Gate also runs these (Node 20 in CI; the Homebrew line needs Ruby and the
installer line Python 3). Run them when you touch `npm/`, `npm-mcp/`, the
installers, version carriers, crypto code or the Homebrew formula:

```bash
node --check npm/install.js && node --check npm/bin/locus.js  # wrapper syntax
node --check npm-mcp/install.js && node --check npm-mcp/bin/locus-mcp.js
node --test npm/test/*.test.js             # npm wrapper tests
node scripts/release-version.mjs check     # every version carrier agrees
node --test scripts/release-version.test.mjs scripts/ci/release-workflow.test.mjs
node --test scripts/install-extract.test.mjs scripts/install-checksum.test.mjs scripts/install-download.test.mjs
node --test scripts/check-crypto.test.mjs  # crypto policy tests
node scripts/check-crypto.mjs              # crypto policy check
ruby -c integrations/homebrew/Formula/locus.rb
python3 -m unittest discover -s scripts/tests -p 'test_installer_target_selection.py'
```

When a PR touches `locus-core`, `.cargo/`, a `Cargo.toml` or `Cargo.lock`,
the toolchain or `ci.yml`, CI Gate also runs the worker sandbox tests and
fails if none are selected:

```bash
cargo test -p locus-core --lib --locked sandbox
```

## Lint and format

Run the compiler check and the same formatting and Clippy checks CI uses:

```bash
cargo check --locked --workspace --all-targets
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
```

Auto-fix format:

```bash
cargo fmt --all
```

## Project layout

| Path | Role |
|------|------|
| `crates/locus-core` | Bindings, sessions, seal, policy, store, adapters |
| `crates/locus-cli` | `locus` binary — pin, exec, binding, setup |
| `crates/locus-mcp` | Stdio MCP multiplexor hard-scoped to the active pin |
| `tests/integration/` | Phantom ↔ Locus integration test (a `locus-cli` test target) |
| `adapters/` | Adapter catalog (`manifest.toml`) and upstream MCP worker recipes (`recipes.toml`) |
| `schema/` | JSON Schemas: agent report, doctor, hub gate, events, MCP grants, adapter manifest |
| `examples/` | Sample bindings, `.locus.toml`, the agency starter kit and the adapter template |
| `integrations/` | Phantom and ashlr-hub glue, Homebrew formula mirror |
| `npm/`, `npm-mcp/` | npm wrappers `locus-cli` and `@ashlrai/locus-mcp` (fetch the release binary, or cargo-install) |
| `apps/web/` | Static landing page and the discoverability generator (`llms.txt`, `apps/web/public/*`) |
| `apps/dashboard/` | Local identity dashboard UI, embedded in the binary and opened by `locus dashboard` |
| `scripts/` | `setup.mjs`, `setup.ps1`, `install.ps1`, `fast-check.mjs`, plus the bash twins and e2e helpers |
| `DESIGN.md` | Architecture, threat model, adapter model |
| `PLAN.md` | Original phased plan (historical; live status is in `GOALS.md`) |
| `docs/` | Contributor-facing how-tos (index: [docs/README.md](./docs/README.md)) |

## Adding a provider adapter

Adapters are the **only** place provider-specific knowledge should live. In-tree adapters expose **safe identity / scope tools** and enforce **scope freeze** (model cannot override frozen `project_ref`, `team_id`, orgs, etc.). To serve a provider's full tool set, prefer wrapping its official MCP server as an upstream worker recipe (`adapters/recipes.toml`, `locus upstream list`; see [docs/workers.md](./docs/workers.md)) over reimplementing its API.

See **[docs/adapter-sdk.md](./docs/adapter-sdk.md)** (preferred) and **[docs/adapters.md](./docs/adapters.md)**. Template: `examples/adapters/_template/`. Catalog: `adapters/manifest.toml`.

Short checklist:

1. Add `crates/locus-core/src/adapters/<provider>.rs` implementing `ProviderAdapter` (or start from the template skeleton).
2. Register in `adapter_for()` in `adapters/mod.rs`.
3. Use `freeze_string_arg` (or equivalent) for every account selector the model might smuggle.
4. Never return secret values from tool results.
5. Mark destructive tools with `destructive: true` and rely on policy `require_approval`.
6. Add unit tests for freeze deny + happy path identity tools.
7. Document hard scope knobs in `docs/adapters.md` / adapter-sdk and update `adapters/manifest.toml`.

## Coding guidelines

- **Fail closed** — invalid seals, unknown providers without a safe path, scope mismatches → deny/error, not soft allow.
- **No ambient identity** — do not read global `gh auth` / default AWS profile as the source of truth for a pin.
- **CredentialRefs only** — bindings store `phm:NAME` / `env:VAR`, never raw tokens; production binaries reject `test:`.
- **MCP stdout is sacred** — `locus-mcp` must not print logs to stdout (protocol is newline-delimited JSON-RPC on stdio).
- Prefer small, tested modules over large control-flow in `main`.

## Pull requests

See the [pull request flow](#pull-request-flow) for submission and review. If your PR develops conflicts, use the [merge conflict tools](./docs/conflict-drivers.md) for generated files and lockfiles. The [queue recut planner](./scripts/queue-recut-plan.md) can show which stacked branches need updating.

## Reporting security issues

Do **not** open a public issue for vulnerabilities. See [SECURITY.md](./SECURITY.md).

## License

By contributing, you agree that your contributions will be licensed under the MIT License (see [LICENSE](./LICENSE)).

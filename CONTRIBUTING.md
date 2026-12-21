# Contributing to Locus

Thanks for helping make wrong-account action mechanically impossible.

## Start here

Talk with other contributors in [Ashlr Engineering Lab](https://discord.gg/rtBcPuDJxG) on Discord. Conduct reports go to the contact in [CODE_OF_CONDUCT.md](./CODE_OF_CONDUCT.md). Security reports stay private: see [SECURITY.md](./SECURITY.md).

One command prepares a checkout. It is safe to run again. It installs Rust and Node 20 when they are missing, builds the CLI, and runs `locus --version` in a temporary home.

### macOS and Linux

```bash
bash scripts/setup.sh
```

`node scripts/setup.mjs` is the same setup when Node is already installed.

### Windows

```powershell
powershell -File scripts/setup.ps1
```

When Node is already installed: `node scripts/setup.mjs`.

Run the tests from the repository root. Before pushing, run `node scripts/fast-check.mjs` on macOS, Linux, or Windows for formatting, clippy, and affected crate tests (`bash scripts/fast-check.sh` on macOS and Linux runs formatting and clippy; set `LOCUS_FAST_CHECK_TESTS=1` to include tests).

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo test --workspace
```

Docs checks, wrapper checks, and the local merge gate are in [Test](#test).

Pick a small task from the open [`good first issue`](https://github.com/ashlrai/locus/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22) list, or from [`help wanted`](https://github.com/ashlrai/locus/issues?q=is%3Aissue+is%3Aopen+label%3A%22help+wanted%22). New issues should go through the bug or feature template instead of a blank issue. Read the issue, then follow the pull request flow below.

### Pull request flow

1. Fork the repository and clone your fork.
2. Branch from `main`.
3. Open a pull request into `main`. Use the [template](./.github/PULL_REQUEST_TEMPLATE.md) and say which isolation property changes, or "none".
4. Wait until the required check, CI Gate, is green. What that check runs is under [Contribute with an agent](#contribute-with-an-agent).
5. Maintainers merge through the merge queue. The queue reruns CI Gate on the merged tree. A maintainer queues a reviewed pull request. Collaborators with write access can arm that with `gh pr merge --auto`.

## Contribute with an agent

Most changes to Locus are written by coding agents (Claude Code, Codex, Cursor
and others), and a human's PR passes the same gate. This path works for both:

1. Point the agent at [AGENTS.md](./AGENTS.md) first. It holds the isolation
   rules, the safe local smoke and what must never be committed.
2. Fork the repo and branch from `main`. Give each parallel agent its own
   worktree (`git worktree add ../locus-<topic> -b <topic>`) so agents never
   share a working tree.
3. Smoke-test with a throwaway `LOCUS_HOME` (see [Test](#test)); never point
   tests at your real `~/.locus`.
4. Before pushing, run the local merge gate:

   ```bash
   git fetch origin && node scripts/fast-check.mjs
   # macOS and Linux can also run: bash scripts/fast-check.sh
   ```

   It runs `cargo fmt --check`, then clippy `-D warnings` for the crates your
   change touches relative to `origin/main` (the whole workspace when
   `Cargo.toml`, `Cargo.lock`, `.cargo/` or the toolchain changes). The shell
   script skips `cargo test` unless you set `LOCUS_FAST_CHECK_TESTS=1`; the
   Node script runs it. Hosted CI runs the affected `cargo test` on Ubuntu. It maps only paths under `crates/`, so a change confined to
   `tests/integration/` (a `locus-cli` test target) reports no changed
   crates; run `cargo test -p locus-cli --test phantom_locus` for it. On a
   fork, keep your `origin/main` in sync with upstream first. CI runs clippy
   on the whole workspace, so if you change a `locus-core` API, also run
   `cargo clippy --workspace --all-targets -- -D warnings`.
5. For docs changes, run the [docs checks](#test). That set includes
   the contributor metadata check for the issue and PR templates, ignored
   root scratch/build outputs, and published `LICENSE` copies. CI also runs
   `node apps/web/discoverability.mjs --check`, which fails when `llms.txt`,
   `llms-full.txt`, `apps/web/public/*` or the `disc:` regions of
   `apps/web/public/index.html` are stale. They are built from `AGENTS.md`;
   the README H1, tagline, `##` headings and "Install options" commands;
   every `docs/*.md` file and its H1-H3 headings; the `SECURITY.md` contact;
   the version (`Cargo.toml`, `CHANGELOG.md`, `apps/web/package.json`) and
   the published version (`scripts/freshness/published.json`); the top-level
   `locus` subcommands; the MCP control tool names; and the `*.html` pages in
   `apps/web/public`. If you touched any of these, run
   `node apps/web/discoverability.mjs` and commit its output. The full map is
   in [apps/web/README.md](./apps/web/README.md#agent-discoverability).
6. Open the PR with the [template](./.github/PULL_REQUEST_TEMPLATE.md) and
   state which isolation property changes, or "none". Put the agent's
   evidence (what it checked, test counts) in the PR body, and keep its
   scratch files (task plans, run notes, job logs) out of the commit.

**What CI requires.** The one required check is **CI Gate**
([`ci.yml`](./.github/workflows/ci.yml)). On a PR and in the merge queue it
needs: fmt and workspace clippy `-D warnings` plus the installer
target-selection test; the [wrapper checks](#wrapper-checks) (npm wrapper
tests, release-version agreement, discoverability `--check`, public-site
`node --test apps/web`, installer download/checksum/extract tests, crypto
policy and the Homebrew formula syntax); the sandbox tests (run only when
`locus-core`, `.cargo/`, Cargo files, the toolchain or `ci.yml` change); and
two diff secret scans (Gitleaks and secret-shape). The wrappers job also runs
`cargo test` for the affected crates on Ubuntu. The daily Windows run checks,
builds and tests the workspace; the daily macOS run checks and builds only.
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

**Merging.** PRs land through the merge queue, which reruns CI Gate on the
merged tree. A maintainer queues reviewed PRs; collaborators with write access
can arm it with `gh pr merge --auto`. Paths listed in
[`.github/CODEOWNERS`](./.github/CODEOWNERS) (workflows and files that make
keyed or network requests) also need a code-owner review.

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
cargo build --release -p locus-cli   # builds both ./target/release/locus and ./target/release/locus-mcp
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

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo test --workspace
```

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

Isolation and adapter behavior live primarily in `locus-core` unit tests. Prefer `LOCUS_HOME` for any local smoke tests so you do not touch `~/.locus`. From the repo root, this uses the debug binaries you just built rather than any installed `locus`:

```bash
cargo build --workspace
export LOCUS_HOME="$(mktemp -d)" PATH="$PWD/target/debug:$PATH"
locus init --with-samples
eval "$(locus hook bash)"   # exports LOCUS_CONTROL_CAPABILITY, which pin needs
locus pin personal
locus whoami
```

Run it as one script in one shell: the pin's authority broker belongs to the
shell that pinned and stops with it. In a non-interactive `bash -c` or subshell
script, end with a shell builtin (for example, `; :`) so the shell does not
`exec` into the final command and replace the supervising process. In a later
shell, from the repo root, repeat the `export` and `eval` lines with the same
`LOCUS_HOME`, then run `locus enter personal`. Only if enter is refused
(expired pin, bad seal), run `locus leave --force` first.

Docs checks (Node 18+, no dependencies):

```bash
git ls-files '*.md' | xargs node scripts/check-readme-links.mjs  # every tracked markdown file's links and anchors resolve
node --test scripts/check-readme-links.test.mjs
bash scripts/check-support-links.sh   # every relative link in SUPPORT.md resolves
node --test scripts/check-support-links.test.mjs
node scripts/freshness/check.mjs      # generated release blocks are in sync
node --test scripts/devin-wiki.test.mjs  # .devin/wiki.json stays valid and its paths resolve
node --test scripts/contributor-metadata.test.mjs  # issue and PR templates, root hygiene, and published LICENSE files stay in sync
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
node --test npm/test                       # npm wrapper tests
node scripts/release-version.mjs check     # every version carrier agrees
node --test scripts/release-version.test.mjs scripts/ci/release-workflow.test.mjs
node --test scripts/install-extract.test.mjs scripts/install-checksum.test.mjs scripts/install-download.test.mjs
node --test scripts/check-crypto.test.mjs  # crypto policy tests
node scripts/check-crypto.mjs              # crypto policy check
ruby -c integrations/homebrew/Formula/locus.rb
python3 -m unittest discover -s scripts/tests -p 'test_installer*.py'
```

When a PR touches `locus-core`, `.cargo/`, a `Cargo.toml` or `Cargo.lock`,
the toolchain or `ci.yml`, CI Gate also runs the worker sandbox tests and
fails if none are selected:

```bash
cargo test -p locus-core --lib --locked sandbox
```

## Lint and format

CI enforces these on every PR:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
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
2. Register in `adapter_for()` and `known_providers()` in `crates/locus-core/src/adapters/mod.rs` (the `known_providers_all_dispatch` and `builtin_catalog_matches_dispatchable_providers` tests catch a missed step).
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

1. Branch from `main`.
2. Keep PRs focused (one adapter, one CLI surface, one isolation fix).
3. Ensure `fmt`, `clippy -D warnings`, and `cargo test` pass; `node scripts/fast-check.mjs` runs those gates for changed crates (`bash scripts/fast-check.sh` on macOS and Linux skips `cargo test` unless `LOCUS_FAST_CHECK_TESTS=1`; see [Contribute with an agent](#contribute-with-an-agent)).
4. Describe **what isolation property** changes (or does not).
5. Link related `DESIGN.md` sections when changing security-sensitive code.
6. Conflict in a high-churn path? `CHANGELOG.md` unions itself via `.gitattributes`; `node scripts/resolve-merge-conflicts.mjs --continue` deterministically resolves `CLAUDE.md`/`README.md` and regenerates `Cargo.lock`/`bun.lock`/`package-lock.json`. Never hand-merge lockfiles. See [docs/conflict-drivers.md](./docs/conflict-drivers.md).
7. Several branches queued against a moving `main`? `node scripts/queue-recut-plan.mjs origin/main BRANCH...` prints read-only JSON marking each branch `clean`, `stale` (recut) or `conflicting` (resolve first). Fetch first; it never edits branches or bypasses required checks. See [scripts/queue-recut-plan.md](./scripts/queue-recut-plan.md).

## Reporting security issues

Do **not** open a public issue for vulnerabilities. See [SECURITY.md](./SECURITY.md).

## License

By contributing, you agree that your contributions will be licensed under the MIT License (see [LICENSE](./LICENSE)).

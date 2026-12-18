# Copy-paste examples

Run each block as written. Blocks that pin share one shell, because the pin's broker dies with that shell. `LOCUS_HOME` keeps the trial off your real `~/.locus`.

Agents cannot pin. These commands are the human control plane. After a pin, an agent calls `locus_whoami` and the other control tools. Provider tools need `locus mcp --supervised`.

## Install

```bash
npm install -g locus-cli @ashlrai/locus-mcp
```

Homebrew and Cargo are in the [README install options](../README.md#install-options). npm tracks the latest release. The Homebrew tap can lag behind it, so check `locus --version` after `brew install`.

## Pin a sample and read JSON

```bash
export LOCUS_HOME="$(mktemp -d)"
locus quickstart
eval "$(locus hook bash)"
locus enter personal
locus whoami --json
locus status --json
locus doctor --json
locus version --json
locus capability status
locus exec --expect personal --no-resolve -- echo ok
```

`locus quickstart` writes sample `personal` and `acme` bindings when no bindings exist and creates a control capability if needed. It may also enter a binding based on the workspace; the explicit `enter` selects `personal`. The hook exports that capability and does not print it. `--no-resolve` skips credential resolution and refuses to start the child if an upstream would resolve credentials. With the sample bindings, the child prints `ok`. Existing bindings are not replaced by quickstart.

`locus doctor --json` can exit 0 with `verdict` `WARN` and `ok` false when the only findings are setup advice (for example Phantom is not installed). That is not a finished setup.

This next command is supposed to fail. It exits 1, says `pin_mismatch`, and does not start the child:

```bash
locus exec --expect acme -- echo ok
```

Schema ids and exit codes: `locus topic agent-contract --json`, or [agent-contract.md](agent-contract.md).

## Pin a sample on Windows

Native named-pipe authority is available in the 0.8.0 source candidate. Use
a native executable built from that source or a release that includes it.
The Windows npm shim runs the executable beneath a short-lived Node process,
so its broker loses the supervisor when the shim exits. Run the native CLI
directly from a fresh, long-lived PowerShell operator session.

After npm installation and a first invocation to fetch the executable, the
normal cache is under `$env:HOME` when set, otherwise `$env:USERPROFILE`.
If the wrapper reused an existing Cargo installation, use that native
executable's path instead. For a source build, use `target\debug\locus.exe`
or the installed Cargo binary. Check the native version before pinning.

```powershell
locus --version
$npmHome = if ($env:HOME) { $env:HOME } else { $env:USERPROFILE }
$native = Join-Path $npmHome '.locus\bin\locus.exe'
& $native --version
```

The shell hooks support Bash, zsh and fish. In PowerShell, a human operator
can load the capability from the trial store directly into the shell's
environment, without displaying its value. Run the sample in an ordinary
directory outside a configured Locus workspace, with no existing capability
or session ID exported in this fresh shell.

```powershell
$env:LOCUS_HOME = Join-Path ([IO.Path]::GetTempPath()) ("locus-trial-" + [guid]::NewGuid())
& $native init --with-samples
$env:LOCUS_CONTROL_CAPABILITY = (Get-Content -Raw -LiteralPath (Join-Path $env:LOCUS_HOME 'control_capability')).Trim()
& $native enter personal
& $native whoami --json
& $native exec --expect personal --no-resolve -- cmd.exe /d /c echo ok
& $native exec --expect acme -- cmd.exe /d /c echo ok
```

The first exec prints `ok`. The final command fails with `pin_mismatch` and
exit code 1 (`$LASTEXITCODE`). Keep PowerShell alive during the pin. If it
exits, see [broker recovery](broker-recovery-q8.md). Use the native executable
when configuring supervised MCP as well.

## Poll fleet observations

These commands always print JSON. Run them from the operator's pinned shell
when checking a live pin; they do not enter a binding or grant authority.

```bash
locus fleet-feed
locus fleet-preflight
locus fleet-denials
locus fleet-outcomes
```

Read `session_ok` from `fleet-feed` and `exec_ready` from `fleet-preflight`;
exit zero only means an observation was emitted. `fleet-preflight` checks local
GitHub CLI launch prerequisites and does not contact GitHub. Its `human_command`
can name a binding. `fleet-outcomes` was added in 0.7.2; older 0.7.0 packages
lack it.

For incremental denial polling, pass the previous result's `next_cursor` as
`locus fleet-denials --cursor <N>` and continue while `has_more` is true. Restart
without a cursor after replacing or truncating the audit log. See the
[fleet observation contract](agent-contract.md#fleet-observations) for fields,
readiness reasons, and missing-data behavior.

## Preview without writing

```bash
locus init --dry-run --json
```

The object uses schema `locus.plan.v1`. It does not create a Locus home. The command list is in [the docs index](README.md#previewing-changes-with---dry-run).

## MCP config, print only

These print an entry and write nothing. For a known client, add `--print` to `locus setup --client <name>`. For any other stdio MCP client, run `locus setup --client generic` and paste the printed block into that client's MCP settings. The entry is `locus-mcp`, which serves control tools only (`locus_whoami`, `locus_request_pin`, and the other `locus_*` control tools).

```bash
locus setup --client claude --print
locus setup --client cursor --print
locus setup --client codex --print
locus setup --client generic
```

To write that entry instead of printing it, run `locus agent setup`. It merges the same control-only `locus-mcp` entry (with `LOCUS_AUTO_PIN=cwd` and `LOCUS_CLIENT`) into the client config and writes an agent guidance file. `--apply` needs the control capability. Preview first with `--dry-run`:

```bash
locus agent setup --dry-run --client claude
locus agent setup --apply --client claude
```

`locus agent setup --client` takes `claude` (project `.mcp.json`), `cursor`, `codex`, `gemini`, `grok` or `generic`. Use `generic` when Locus does not know the client: it prints the entry to paste and writes no client config. The default `--client all` sets up all five known clients, not `generic`. For provider tools, use the supervised entry below instead.

## MCP config, provider tools

Paste this when `locus` is on `PATH`. Launch the client from the shell that ran the hook and `locus enter`. Restart the client after a re-pin.

Claude Code (`.mcp.json`) and Cursor (`~/.cursor/mcp.json`):

```json
{ "mcpServers": { "locus": { "command": "locus", "args": ["mcp", "--supervised"] } } }
```

Codex (`~/.codex/config.toml`):

```toml
[mcp_servers.locus]
command = "locus"
args = ["mcp", "--supervised"]
```

If the client CLIs are installed:

```bash
claude mcp add locus -- locus mcp --supervised
codex mcp add locus -- locus mcp --supervised
```

## Same shell, switch clients

```bash
locus switch acme
locus whoami --json
locus switch personal
locus whoami --json
```

`locus switch` leaves the previous pin and enters the next one. The broker is still this shell.

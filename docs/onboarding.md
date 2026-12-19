# Onboarding — 3 clients × 3 tenants

> `locus onboard` previews metadata hints, guides
> explicit tenant/ref/scope input, saves a refs-only plan, and can provision the
> current directory after operator consent. It accepts `env:VAR` credential
> refs only (`phm:` refs are refused) and refuses to overwrite an existing
> binding that differs from the plan. It never pins, resolves credentials,
> or runs a live isolation demo. `--yes --json` applies only an already reviewed
> saved plan; it never accepts detected candidates automatically.
>
> ```bash
> locus onboard --detect-only --json
> locus onboard
> ```

The end-to-end walkthrough for an agency operator wiring **Codex CLI, Claude
Code, and Grok Build** across three tenants: **personal**, **company
(ashlr.ai)**, and a **client (globex-corp)**. Every command below is
real; run them in order. Identity is resolved at the gate (`locus enter`), not
in the prompt — agents never pin and never see secrets.

## 0. Prerequisites

Install both binaries from the current source checkout and put them on `PATH` (`locus-cli` includes both targets):

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo install --locked --path crates/locus-cli
which locus locus-mcp
```

(Or drop the release binaries `locus` + `locus-mcp` somewhere on `PATH`.)

Then initialize the store:

```bash
locus init
```

`locus init` **auto-mints the operator control
capability** (`LOCUS_CONTROL_CAPABILITY`) when none exists and persists it 0600
under `~/.locus/`, but adopts it only for its own process. Load it into this
shell, and into every new shell, without echoing the value:

```bash
eval "$(locus hook zsh)"    # or: bash | fish
```

Control commands (`init` / `quickstart` / `enter` / `pin` / `switch` /
`leave`, plus `onboard` (except `--detect-only` and `--dry-run`), `workspace`,
`setup`, `agent setup --apply` and `mcp mint` / `list` / `revoke` below)
require that capability; `locus-mcp` deliberately runs without it — agents
never hold control authority. `locus doctor` names the exact fix if it is
missing, invalid, or mismatched.

Use explicitly supplied environment credentials. Bindings carry **CredentialRefs
only** (`env:VAR`), never raw tokens. Current Phantom Secrets does not provide
an agent-readable scoped credential bridge; stored `phm:` pointers are metadata
for compatibility and fail closed at resolution. See
[Phantom-enrolled repos](./phantom-enrolled-repos.md).

## 1. Create the three tenant bindings

One binding per tenant. Alias is positional; everything else is flags:

```bash
# Personal GitHub
locus binding add personal \
  --tenant personal \
  --provider github \
  --account your-github-user \
  --credential-ref env:GH_PERSONAL

# Company — ashlr.ai on Vercel
locus binding add ashlr \
  --tenant ashlr.ai \
  --provider vercel \
  --account you@example.com \
  --team-id team_ashlr \
  --credential-ref env:VERCEL_ASHLR

# Client — Globex Corp on Supabase (frozen to their project, read-only)
locus binding add globex \
  --tenant globex-corp \
  --provider supabase \
  --account globex-ops \
  --project-ref "$GLOBEX_PROJECT_REF" \
  --credential-ref env:SUPABASE_GLOBEX \
  --read-only
```

Set `GLOBEX_PROJECT_REF` to the intended project ref before running the example.
`--project-ref` / `--team-id` / `--org` become **frozen scopes**: agent calls
that try a different selector are denied, not redirected.

Confirm (the active pin, once you have one, is marked in the list):

```bash
locus binding list
locus binding show globex
```

Alternative for client tenants: `locus engagement init globex --tenant
globex-corp --workspace` writes a template binding, a `.locus.toml` (default
and only allowed binding `globex`, `require_pin`) and `.locus/README.md` in one
step. The template is a starting point, not a working binding: its Supabase,
GitHub and Vercel entries use `phm:` credential refs, which fail closed at
resolution today, and its Supabase project ref and Vercel team id are
`*_replace_me` placeholders. Replace the refs with `env:VAR` and the
placeholders with real IDs before `locus enter globex`. The template also
gates deletes, drops and production deploys behind `require_approval` (see
[policy](./policy.md)).

## 2. Pin project directories to tenants

In each project directory, write a `.locus.toml` so the right tenant is the
only one reachable there:

```bash
cd ~/work/globex-project
locus workspace --default globex --allow globex --require-pin
```

Repeat with `--default ashlr --allow ashlr` and `--default personal --allow
personal` in the other trees. `locus enter` with no alias can resolve the
workspace default. MCP auto-pin is advisory and never pins on an agent's behalf.

## 3. Wire the three agent clients

Run from the project directory (it writes/merges MCP config where the client
expects it and sets `LOCUS_AUTO_PIN=cwd` + `LOCUS_CLIENT=<client>`):

### Claude Code and Codex CLI (write + verify)

```bash
locus agent setup --dry-run --client claude    # preview
locus agent setup --apply   --client claude
locus agent setup --apply   --client codex
```

`--apply` re-reads each config after writing and **fails naming the
client + path** if the registration did not stick. Add `--workspace` to also
write a `.locus.toml` stub, and `--mcp-bin /abs/path/locus-mcp` if the GUI
launcher has a minimal `PATH`. Restart the client so the tool catalog
reloads.

These registrations launch `locus-mcp` directly and expose control tools only.
To use provider tools, register `locus mcp --supervised` as described in
[MCP setup](./mcp.md#supervised-launch-provider-tools), and launch the client
from the hooked shell that entered the pin.

### Grok Build and every other client

If Locus knows the client, let it write the file for you:

```bash
locus setup --client grok
locus agent setup --apply --client grok   # grok is included in --client all
```

Grok Build's documented MCP config is `~/.grok/config.toml` (Codex-style
`[mcp_servers.<name>]` TOML). Locus writes it with the same fail-closed merge
used for Codex — an unparseable file aborts untouched, and only the `locus`
entry is upserted.

Restart Grok Build (or use `/mcps` in its TUI) after changes; `grok mcp list`
shows the loaded server. The readiness probe (`mcp_registered.grok`) reads
`~/.grok/config.toml` by default; for a nonstandard location, override it:

```bash
export LOCUS_GROK_MCP_CONFIG=/path/to/config   # JSON mcpServers or TOML [mcp_servers]
```

If Locus does not know the client, use one obvious fallback:

```bash
locus setup --client generic
```

`generic` prints the exact MCP entry to paste into that client's settings. It
writes nothing, and it gives both JSON (`entry`) and TOML (`entry_toml`) forms.
For scripts or agent tooling, the same surface is available as typed JSON:

```bash
locus --json setup --client generic
```

### Verify all three

```bash
locus doctor                 # store, capability, pin, workspace, credential compatibility
locus agent doctor           # human-readable readiness (exit: ready=0, protected=1, unsafe=2)
locus agent report --json    # hub contract: ready / pin / mcp_registered / doctor
```

## 4. Daily rhythm

```bash
eval "$(locus hook zsh)" # new shell: load the capability first
cd ~/work/globex-project
locus enter            # resolves the workspace default (globex)
locus whoami           # confirm tenant + providers + frozen scopes before any work
# ... agents work through locus-mcp ...
locus leave            # clear identity when done
```

Switch tenants with `locus switch <other-alias>`, then restart the supervised
MCP server or client: its executor grant is bound to the original pin.
`locus status --oneline` gives a prompt-friendly
`alias:tenant` marker, and `locus run -b personal -- <cmd>` runs one command
under a temporary pin without touching the global one. Both refuse an alias
the directory's `.locus.toml` does not allow: step 2 locked this tree to
`globex`, so `cd` to the other tenant's project first.

What the agent sees vs. cannot do:

| Surface | Behavior |
|---------|----------|
| Unpinned | Control tools only (`locus_whoami`, `locus_safe_next`, `locus_request_pin`, …) — no ambient fallthrough to personal accounts |
| Pinned and supervised | Control tools + provider tools for **that binding only**; wrong-tenant tools do not appear |
| Pinning | Agents **cannot** pin; `locus_request_pin` returns instructions for the human |
| Scope | Frozen selectors (`project_ref`, `team_id`, `org`) reject alternates |
| Secrets | Never in MCP responses — credentials resolve into worker env only |

## Serving multiple tenants (hub mode)

One `locus-mcp` process can serve several tenants at once over HTTP — each
client presents a per-tenant bearer token instead of relying on the shell pin:

```bash
# Mint one grant per binding (token printed exactly once; only its HMAC is stored)
locus mcp mint --binding ashlr --ttl 1h --label "hub — ashlr agent"
locus mcp mint --binding globex --ttl 15m --label "hub — globex agent"

# Serve with per-request tenant routing (needs LOCUS_CONTROL_CAPABILITY in the
# server env — e.g. eval "$(locus hook zsh)" — or tenant validation fails closed)
export LOCUS_MCP_HTTP_TOKEN="<server token>"
locus-mcp --http 127.0.0.1:8742 --multi-tenant

# Clients send BOTH headers on every request:
#   Authorization: Bearer <LOCUS_MCP_HTTP_TOKEN>
#   X-Locus-Tenant-Token: lmt_<grant_id>.<secret>

# Operate the grant roster (operator-only; deliberately no HTTP enumeration)
locus mcp list
locus mcp revoke <grant_id>     # or: --binding globex, or --all
```

Every request routes to its grant's sealed session: tools are hard-scoped to
that binding, a missing / expired / revoked token is a uniform `401
invalid_grant`, and presenting another tenant's `Mcp-Session-Id` is a `403
tenant_mismatch`. Multi-tenant session records live under
`$LOCUS_HOME/http-sessions-mt/`, partitioned from single-tenant state.
`scripts/e2e.sh` exercises this end-to-end, and `DOGFOOD_MT=1 scripts/dogfood.sh`
runs a mint → verify → revoke probe against a throwaway home.

---

## 5. Troubleshooting

| Symptom | Fix |
|---------|-----|
| Wrong tenant pinned | `locus whoami`, then `locus leave` and `locus enter <alias>`; workspace `allowed_bindings` blocks out-of-scope aliases unless `--force` |
| Session frozen (binding drift) | Binding changed under a live pin — doctor/watch freezes it, fail closed. `locus doctor`, then `locus leave` + `locus enter <alias>` to re-seal |
| Stale / missing client config | Re-run `locus agent setup --apply --client <client>` (post-write verification names the failing client + path) or `locus setup --client <client>`; restart the client |
| Capability missing / mismatched | `eval "$(locus hook zsh)"` in this shell; `locus doctor` prints the exact fix; `locus quickstart` mints one only when none exists |
| Agent only sees `locus_*` tools | Check the pin with `locus whoami`; if valid, register `locus mcp --supervised` and restart the client |
| `binding not found` | Typo — the error lists known aliases with a nearest-match suggestion |
| `mcp_registered.grok` is `false` | Re-run `locus agent setup --apply --client grok` (writes `~/.grok/config.toml`); for a nonstandard path set `LOCUS_GROK_MCP_CONFIG` |
| `phm:` refs unresolved | Unsupported scoped Secrets integration; supply an explicit `env:VAR` reference. Doctor never reveals or probes named secrets |

For unattended fleet launch checks, run `locus fleet-preflight` (JSON by
default; `--json` is also accepted). Schema `locus.fleet_preflight.v1` exposes
`exec_ready`, a fixed `reason`, and a `human_command` when blocked. Exit zero
means the observation succeeded; scripts must inspect `exec_ready`. For an unpinned
home, `locus enter` uses the workspace default or opt-in autopin; without
either, the human must choose an alias from `locus binding list`.
The check reads existing state, verifies seal, live broker, expiry and drift,
and checks credential availability and the local `gh` executable. It never
pins, freezes, grants authority, starts gh, or contacts GitHub. Readiness is a
snapshot of local launch prerequisites; it cannot guarantee upstream token
validity, network access, or the outcome of a particular gh operation.
It requires an operator pin and the presence of every configured provider's
credential, even if the next command only uses GitHub. The recovery hint can
include the binding alias. The [fleet observation contract](agent-contract.md#fleet-observations)
lists every `reason` and compares this check with `fleet-feed`, denial polling
and command outcomes.


## Related

- [docs/mcp.md](./mcp.md) — client wiring details, auto-pin signals, HTTP transport
- [docs/firm-mode.md](./firm-mode.md) — dual-control, multi-client operations
- [docs/agency-starter.md](./agency-starter.md) — starter kit + doctor single pane
- [docs/policy.md](./policy.md) — allow / deny / require_approval

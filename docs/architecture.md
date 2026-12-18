# Architecture

Distilled from [DESIGN.md](../DESIGN.md). Mechanism map for operators and contributors.

## Problem

Agents inherit **ambient identity**: global `gh auth`, one Supabase MCP token, last Vercel team. Multi-client work makes wrong-account action a process bug, not a prompt bug.

| Product | Question |
|---------|----------|
| **Phantom** | Can this secret enter the model? |
| **Locus** | As whom, against which tenant, right now? |

**Invariant:** identity is resolved at the gate, not in the prompt. The session *is* an account.

## System diagram

```
┌─────────────────────────────────────────────────────────────┐
│  Clients: Claude Code · Cursor · Codex · human CLI · CI     │
└────────────────────────────┬────────────────────────────────┘
                             │ policy-gated MCP stdio
┌────────────────────────────▼────────────────────────────────┐
│  DATA PLANE — locus-mcp                                      │
│  · resolve sealed session → one Binding                      │
│  · compose tool catalog (pin only + locus_* controls)        │
│  · policy gate + scope freeze                                │
│  · fan-out to scoped MCP workers                             │
└───┬──────────────────┬───────────────────┬──────────────────┘
    │                  │                   │
┌───▼────────┐  ┌──────▼──────┐  ┌─────────▼─────────┐
│ CONTROL    │  │ POLICY      │  │ AUDIT             │
│ bindings/  │  │ allow/deny  │  │ events.jsonl      │
│ sessions/  │  │ require_    │  │ export / webhook  │
│ seal key   │  │ approval    │  │                   │
└───┬────────┘  └─────────────┘  └───────────────────┘
    │
┌───▼────────────────────────────────────────────────────────┐
│  CREDENTIAL PLANE                                             │
│  CredentialRef → resolve only into policy-gated worker env    │
│  env:VAR resolves · phm:NAME unavailable · test: tests only   │
│  Model never sees resolved values                             │
└───┬────────────────────────────────────────────────────────┘
    │ spawn / inject
┌───▼────────────────────────────────────────────────────────┐
│  WORKERS (Binding × Provider)                                 │
│  Synthetic adapters (Phase 1) or MCP stdio children           │
│  Private GH_CONFIG_DIR / AWS_* under ~/.locus/workers/…     │
└────────────────────────────────────────────────────────────┘
```

## Core types

| Term | Meaning |
|------|---------|
| **Binding** | principal × tenant × providers × CredentialRefs × policy |
| **Session** | Live pin sealed (HMAC) to exactly one Binding |
| **Workspace** | `.locus.toml` — default pin + allowlist for a directory tree |
| **CredentialRef** | Opaque pointer (`phm:…` / `env:…`) — never the secret |
| **Worker** | Process or in-process adapter scoped to one Binding × Provider |
| **Policy** | Ordered `rules` + legacy `require_approval` / `dual_control` globs + `default` (see [policy.md](./policy.md)) |

Store root: `~/.locus/` (override with `LOCUS_HOME`).

```
~/.locus/
  config.toml
  daemon.key             # seal key (0600)
  control_capability     # operator capability that `locus hook` exports (0600)
  bindings/*.toml
  workspaces/*.toml      # workspace templates for graph share
  sessions/active.json   # plus run-*.json / ci-*.json temporary pins
  runtime/authority.json # current authority broker endpoint
  approvals/<id>.json
  workers/<session>/…
  audit/events.jsonl
  engagements/  archives/
  trust/adapter-keys.toml
  budgets/  mcp-grants/  backups/  credential-audit.key
```

The last line appears only when used: `budgets/` with a `[budget]` block in
`config.toml`, `mcp-grants/` after `locus mcp mint`, `backups/` after
`locus doctor --fix --apply`, and `credential-audit.key` when the
[credential audit](./credential-audit.md) is on.

The HMAC seal is checked alongside the live local authority broker. Linux and
macOS use a Unix-domain socket with peer process and user authentication. The
0.8.0 source implements the Windows transport as a local named pipe whose
DACL allows only the current user's SID, rejects remote clients, and verifies
both peers by PID, token SID and executable identity. Supervisor identity is
checked against the recorded process start identity; a dead or replaced
supervisor invalidates the pin. An unavailable transport or failed identity
probe denies authority. See [broker recovery](broker-recovery-q8.md).

## Pin path

```
locus pin acme
      │
      ▼
 Session sealed to binding "acme"
      │
      ├─► locus-mcp
      │     tools/list = locus_* controls; binding provider tools only when the
      │       server holds the pin's executor grant (locus mcp --supervised,
      │       locus exec / run); client-launched locus-mcp = controls only
      │     agents cannot pin
      │     scope freeze: wrong project_ref / team_id → deny
      │
      ├─► locus exec -- <cmd>  /  locus exec --for gh|vercel|supabase|aws
      │     isolated child env with only the pinned binding's env: credentials
      │     (--for: only the routed provider; see cli-routing.md)
      │
      └─► locus exec --no-resolve -- <cmd>  (manual identity diagnostics)
            scrub ambient AWS_PROFILE / GH_TOKEN / SUPABASE_* / …
            validate binding identity + scope fingerprint
            never inject provider credentials; deny CI/Hub/agent sessions
            private CLI config dirs under workers/<session>/
            never inject other bindings' providers
```

## Policy order

```
1. Valid session seal?           else DENY
2. Tool provider ∈ binding?      else DENY
3. Scope allowlist / freeze?     else DENY
4. Closed adapter schema?        undeclared arguments → DENY
5. read_only scope?              destructive tool → DENY (denied_read_only_scope)
6. Session budget left?          only with [budget]; else session_budget_exhausted
7. Policy rules, then legacy     first matching rule, then require_approval /
   globs                         dual_control globs → ALLOW, DENY, or block for
                                 approval (local labels are advisory only)
8. policy.default                ALLOW or DENY (unrecognized → DENY)
9. Audit meta (no secret values)
```

Only step 7 can create a pending approval. Detail: [policy.md](./policy.md).

Unbound = empty provider surface (control tools only). No “fall back to personal.”

## Isolation mechanisms

| # | Mechanism | Blocks |
|---|-----------|--------|
| 1 | HMAC session seal | Prompt-edited “I am personal now” |
| 2 | Exclusive tool catalog | Seeing other tenants’ tools |
| 3 | Per-binding worker / env | Cred A used on request for B |
| 4 | Scrub + private config dirs | `gh` / `aws` global races |
| 5 | Adapter scope freeze | Arg-smuggled `project_ref` |
| 6 | Agent cannot pin | Injection-driven re-pin |
| 7 | Workspace allowlist | Repo-local wrong-tenant pin |
| 8 | Credential opacity | Keys in model context (compose Phantom) |

## Crate map

| Crate | Plane |
|-------|--------|
| `locus-core` | Types, seal, store, policy, isolation, adapters, workers |
| `locus-cli` | Human control plane |
| `locus-mcp` | Agent data plane (stdio) |

Adapters are the **only** place provider knowledge lives. Guide: [adapters.md](./adapters.md). Workers: [workers.md](./workers.md).

## What ships vs roadmap

| Phase | Focus |
|-------|--------|
| **0–1 (now)** | Daemon-less store, pin/whoami/exec, `locus-mcp`, synthetic adapters, scope freeze, workspace, CredentialRefs, require_approval |
| **2** | Real upstream MCP workers, more providers, continuous whoami drift, `locus run` |
| **3** | Team binding graph, dual-control packs, offboard, remote audit |
| **4** | Adapter SDK, CI ephemeral pins, sandbox |

Already shipped from phases 2–4: upstream MCP stdio workers, `locus run`, continuous drift checks (`locus watch` freezes the pin on binding drift), the team binding graph (`locus graph`), `dual_control` policy ([policy.md](./policy.md)), `locus offboard`, audit export to a file or webhook ([observability.md](./observability.md); continuous chain-verified remote append is still later), CI ephemeral pins (`locus ci mint|env|run`), the worker sandbox, and the adapter catalog with optional manifest signing ([registry trust](./registry-trust.md)). Current release attachments are unsigned. Roadmap detail: [PLAN.md](../PLAN.md). Threat model: [DESIGN.md §9](../DESIGN.md), [SECURITY.md](../SECURITY.md).

## Composition

```text
.locus.toml + ~/.locus/bindings
        │
        ▼
   locus-mcp: policy and scope gates
        │
        ▼
   isolated worker with supported env: credential
        │
        ▼
   Provider APIs
```

Stored `phm:` references do not resolve until a supported scoped bridge exists.
See [credential compatibility](credential-compatibility.md).

Optional later: fleet gateway discovers **only** Locus, not raw personal MCP servers.

Manual `locus exec --no-resolve`, `locus run --no-resolve`, and
`locus ci run --no-resolve` sit outside the credential-bearing provider data
plane. They expose frozen identity metadata in a private, allowlisted
environment, never provider credentials. Hub and agent-originated sessions
cannot invoke arbitrary commands through Locus. One shared preflight rejects
any declared upstream (including a recipe default) that resolves credentials
before child, worker, session, or credential effects. Credential-free workers
remain available through the normal isolated launch path.

# Policy & approvals

How Locus decides whether a tool call may proceed, and how humans grant (or deny) gated calls.

Identity is resolved at the gate; policy is the second gate: **before** any adapter or upstream worker runs.

For a provider tool call, the checks run in this order and the first refusal
wins. None of them creates an approval record:

1. Scope freeze: an undeclared provider or a mismatched account selector is an error.
2. Closed adapter schema: undeclared arguments are rejected.
3. `read_only` scope: a destructive tool on a provider pinned `read_only = true`
   is refused with `denied_read_only_scope` (and hidden from `tools/list`).
4. Session budget, only if `[budget]` is set in `config.toml`: see
   [session budget caps](./session-budget.md) (`session_budget_exhausted`).
5. Policy, below. Only this step can create a pending approval.

`tools/list` shows the policy result in advance: a tool that would need approval
gets `[requires human approval under current pin]` in its description, and a
tool refused by an explicit rule gets `[denied by policy under current pin]`.
A `default = "deny"` fallthrough is not marked.

## Binding policy surface

```toml
[binding.policy]
default = "allow"                 # allow | deny
max_ttl = "8h"                    # hard cap on any pin (default 8h)
default_ttl = "2h"                # optional: pin length when no --ttl is passed
parallel_sessions = 4             # parsed, not enforced yet

# Preferred: ordered structured rules (first match wins)
[[binding.policy.rules]]
match = "supabase.*"
action = "allow"

[[binding.policy.rules]]
match = "*.delete*"
action = "require_approval"

[[binding.policy.rules]]
match = "vercel.deploy.prod"
action = "dual_control"

# Legacy globs (still supported; evaluated after rules)
require_approval = ["*.drop*"]
dual_control = []
# dual_control_all_approvals = true   # every require_approval gate needs 2 principals
```

| Field | Role |
|-------|------|
| `rules` | Ordered list of `{ match, action }`. **First matching rule wins.** |
| `require_approval` | Legacy tool-name globs → fail-closed external authority gate |
| `dual_control` | Legacy globs that require two externally authenticated identities |
| `dual_control_all_approvals` | Every `require_approval` match (rule or legacy) needs two externally authenticated identities |
| `default` | When nothing matches: `"allow"` (the default) or `"deny"`; any other value fails closed → deny and the binding refuses to load |
| `max_ttl` | Cap on every pin; default `8h`. See [Session TTL](#session-ttl-auto-leave) |
| `default_ttl` | Pin length when no `--ttl` is passed (min `1m`); capped by `max_ttl` |
| `max_session_lifetime` | Opt-in bound for `locus renew` (`1m` to `30d`); unset disables renew |
| `parallel_sessions` | Integer, default `4`. Parsed and stored, but no code path enforces it yet |

`[binding.policy]` and each rule reject unknown keys, so a typo such as
`require_approvals` makes the binding fail to load instead of silently dropping
a gate. `default` and rule `action` values are compared trimmed and
case-insensitively.

### Rule actions

| `action` | Effect |
|----------|--------|
| `allow` | Proceed (no approval) |
| `deny` | Hard deny (`denied_by_policy`) |
| `require_approval` | Block until independently authenticated external authority exists |
| `dual_control` | Block until **two** distinct externally authenticated identities approve |
| anything else | Fail closed → deny |

### Session TTL (auto-leave)

Every pin expires; expiry is enforced passively and fail-closed by seal
verification on every privileged op (MCP gate, `exec`, `whoami`, `doctor`) —
there is no timer to kill. `locus enter <alias> --ttl 30m` requests a shorter
pin (min `1m`, max `24h`).

Precedence (winner always capped by `max_ttl`):

| Priority | Source | Example |
|----------|--------|---------|
| 1 | `--ttl` flag on `enter` / `pin` (or CI mint TTL) | `locus enter cmp --ttl 30m` |
| 2 | `policy.default_ttl` in the binding TOML | `default_ttl = "2h"` |
| 3 | `policy.max_ttl` (default `8h`) | `max_ttl = "8h"` |

A request above `max_ttl` is silently clamped (the CLI prints a cap warning).
An invalid `default_ttl` fails closed at binding save/load. Editing
`default_ttl` never freezes a live session — it is deliberately outside the
binding fingerprint. Remaining time surfaces in `whoami`
(`expires_in_secs`), `binding list` (`* pinned (… left)`), and `doctor`
emits a `pin_expiring` **Warn** finding in the final 5 minutes.

#### Expired pins

An expired pin grants nothing. The store can clear an authentic expired
local-control session, but refuses replacement until it is cleared. The CLI
refuses `locus enter` for an expired active pin and directs the operator to
`locus leave --force` before entering again. The control capability is still required. See [broker
recovery](broker-recovery-q8.md) for the full procedure.

#### Self-renew (`locus renew`, opt-in)

`locus renew [--json]` extends the live `active.json` pin without a human
re-pin, but only when the binding opts in with `policy.max_session_lifetime`:

```toml
[binding.policy]
max_ttl = "12h"
max_session_lifetime = "24h"   # unset (default) = renew disabled
```

New expiry is `min(now + max_ttl, pinned_at + max_session_lifetime)`, where
`pinned_at` is the original human pin and never moves, so no pin outlives the
lifetime bound without a human `locus enter`. Renew is refused (exit 1) when:
the field is unset; the pin is missing, expired, frozen, tampered or not local
control; its authority generation is stale (`human re-pin required`); the
binding id or fingerprint changed; `LOCUS_SESSION_ID` selects a CI or run
session; or the new expiry would not extend the pin by at least 1m. The
session id, binding, alias and `pinned_at` stay the same; the broker issues
the next generation for the same session and the old record stops validating.
Audited as `session.renew`. `--json` prints `renewed`, `expires_at`,
`previous_expires_at`, `lifetime_ends_at` and `capped_by`. `--dry-run` prints
a `locus.plan.v1` plan. `max_session_lifetime` accepts `1m` to `30d` and is
outside the binding fingerprint.

### Evaluation order

```
1. Structured rules     first matching [[binding.policy.rules]] entry
2. Legacy globs         require_approval, then dual_control
3. policy.default       allow | deny (unrecognized values fail closed → deny)
```

Example: allow Supabase list tools, gate deletes, dual-control prod deploy:

```toml
[binding.policy]
default = "allow"

[[binding.policy.rules]]
match = "supabase.list*"
action = "allow"

[[binding.policy.rules]]
match = "*.delete*"
action = "require_approval"

[[binding.policy.rules]]
match = "vercel.deploy.prod"
action = "dual_control"
```

Because rules are ordered, a more-specific `allow` listed **above** a broader `require_approval` wins for that tool.

### Glob syntax

- `*` — any characters (greedy)
- `?` matches one Unicode scalar value, not one byte or one grapheme cluster. For
  example, `?` matches `é`, while decomposed `e` plus a combining accent
  requires `??`.
- Case-sensitive on the tool name (`supabase.table.delete`, `vercel.deploy.prod`)

## Approval flow

1. Agent hits a gated tool → Locus writes `$LOCUS_HOME/approvals/appr_….json` with `status=pending` and an `args_digest` (raw args **never** stored).
2. Desktop banners are **off by default** (agent sessions create many pending
   approvals and would spam Notification Center). Opt in with:

   ```bash
   locus notify on          # persists [notify] enabled = true
   export LOCUS_NOTIFY=1    # session override
   ```

   Banners are silent (no sound) and rate-limited to one per tool+binding per 60s.
   On the first dual-control advisory label, an opt-in banner reports the local
   review activity and says external broker authority is still required
   (separate rate limit per approval id).
   Disable anytime: `locus notify off` or `LOCUS_NOTIFY=0` / `LOCUS_QUIET=1`.
   Banners never fire when `CI=true` (or `CI=1`), even if enabled. Check the
   current setting with `locus notify status`.
3. A local operator may record advisory evidence:
   ```bash
   locus approve list
   locus approve grant appr_… --as alice
   # another unverified local label (still not dual-control authority)
   locus approve grant appr_… --as bob
   ```
4. The record remains pending and provider execution remains blocked. `approve wait` cannot succeed without a future external authenticated envelope.

Deny:

```bash
locus approve deny appr_…
```

### CLI UX

| Command | Purpose |
|---------|---------|
| `locus approve list [--limit N]` | Pending rows (default 50; alias `approve pending`); shows `grants n/N`, where n counts local advisory labels, not authority (`approve status` shows authoritative `0/N`) |
| `locus approve grant <id> [--as P] [--touchid] [--ttl DUR]` | Records an untrusted local advisory label only; confirmation is not identity authority. `--touchid` is a macOS confirm dialog (not biometric identity) and is refused with `--json`. `--ttl` (1s..24h) is reserved for external authority; local advisory records ignore it |
| `locus approve status <id>` | Full record with explicit trust and disabled authority state |
| `locus approve wait <id> [--timeout 120\|2m] [--interval-ms 500]` | Poll until approved / denied / timeout (exit non-zero on deny/timeout). `--timeout` takes bare seconds or 90s / 2m / 1h (default 120); durations above the signed 64-bit nanosecond limit (about 292 years) or outside the system clock's range are refused. `--interval-ms` sets the poll interval (default 500). |
| `locus approve deny <id>` | Terminal deny |

Label default: `--as` → `LOCUS_PRINCIPAL` → `$USER`. These are caller-controlled strings, not authenticated identities.

### Dual-control

Tools matching `action = "dual_control"`, legacy `dual_control` globs, or `require_approval` when `dual_control_all_approvals = true` need two distinct externally authenticated identities. Local labels never count, so authority remains `0/2`.

Dual control is additive. Once a call is gated, any matching `dual_control`
rule or glob makes it need two identities, even if that rule sits below the
`require_approval` rule that matched first. It never overrides an earlier
`allow` or `deny` rule: first match still decides whether the call is gated.

### Security notes

- Approval files store digests and labels only — never raw args or secrets.
- Approval ids are constrained (`[A-Za-z0-9_-]+`); path traversal is rejected.
- External authority is not implemented; all gated provider calls fail closed.
- See [SECURITY.md](../SECURITY.md) and [docs/firm-mode.md](./firm-mode.md).

## Related

| Doc | Topic |
|-----|--------|
| [firm-mode.md](./firm-mode.md) | Multi-client agencies, dual-control ops |
| [architecture.md](./architecture.md) | System diagram |
| [DESIGN.md](../DESIGN.md) | Full design + threat model |
| [adapters.md](./adapters.md) | Mark destructive tools; scope freeze |

# Model gateway base URLs for `locus exec`

`locus exec` rebuilds the child environment from a runtime allowlist, so a base URL such as `OPENAI_BASE_URL` exported in the parent shell never reaches the agent ([without the block](#without-the-block)). The `[gateway]` block lets you name a model gateway, such as a local LiteLLM proxy, in config instead. It is **off by default**. With the block absent, or `enabled` anything other than `true`, the child environment is exactly what it was before.

```toml
# $LOCUS_HOME/config.toml (default ~/.locus/config.toml)
[gateway]
enabled = true
base_url = "http://127.0.0.1:4000/v1"
child_env = ["OPENAI_BASE_URL"]
# Required for any host other than 127.0.0.1 or [::1]:
# allowed_hosts = ["gw.example.com:443"]
```

## What the child gets
- Each variable listed in `child_env` is set to `base_url`. Nothing else is added.
- The value comes from config only. The parent shell never selects a target, and a parent `OPENAI_BASE_URL` is still dropped and reported as scrubbed.
- Only the URL is passed. Locus never forwards a gateway key, token or header. Keep the provider keys on the gateway side; Locus still injects only the binding's own credential variables.
- A listed variable that Locus already sets is not overwritten.
- It applies to every child built from the isolated environment: `locus exec` (including routed `exec --for` CLIs), `locus run`, `locus ci run`, and MCP stdio provider workers. It does not apply to `locus ci env` exports.

## Rules
These match phantom's governed-client gateway validator (`src/core/run/gateway-target.ts`).
- Schemes: `https` always, `http` only for loopback.
- Loopback means the IP literals `127.0.0.1` and `[::1]` only. `localhost` and `*.localhost` are refused, as is every other IP literal (for example `10.0.0.5`).
- A non-loopback host needs an exact `host:port` entry in `allowed_hosts`, including the port (`gw.example.com:443`). There are no wildcards and no suffix matching.
- Refused: userinfo (`user:pass@`), a query, a fragment, non-canonical hosts (trailing dot, numeric shorthands such as `0x7f.1`, percent-encoding, non-ASCII), dot or empty path segments, backslashes, percent-encoding and whitespace.
- `child_env` names must be upper-case and end in `_BASE_URL` or `_API_BASE`. Names that contain `KEY`, `TOKEN`, `SECRET`, `PASSWORD`, `CREDENTIAL` or `AUTH`, or start with `LOCUS_`, are refused. List 1 to 8 names; an empty list is refused.

## When the block is refused
If `enabled = true` but the block fails a rule (including a missing `base_url`), Locus fails closed. The run gets no gateway URL **and no credentials** (none are resolved), so a real key never reaches an agent that would talk to the provider directly instead of the gateway you configured. The failure is reported as a credential issue with `source=gateway` and a closed code such as `loopback-name-not-allowed`, `host-not-allowlisted` or `child-env-invalid`. The code never contains the URL. `locus exec` warns and still starts the child, without the URL or any credential:

```text
warn unresolved credential, child runs without it (--strict-creds to fail): binding=personal provider=gateway source=gateway code=loopback-name-not-allowed env=-: the [gateway] block in config.toml was refused, so no gateway URL was set and no credential was resolved; fix the block or set enabled = false
```

With `--strict-creds` the run stops (exit 1) before the child starts, and an MCP stdio worker that resolves credentials refuses to launch.

A config file that does not parse at all (for example `allowed_hosts` given as a string) falls back to defaults, which means the gateway is off. `locus doctor` reports that file as `config_unreadable`.

## Without the block
Locus makes no model-provider calls and, by default, sets no endpoint variables: it injects the binding's credential variables only. The child environment is rebuilt from a small runtime allowlist (`PATH`, `LANG`, `TERM`, `COLORTERM`, `NO_COLOR`, `TMPDIR`, `TMP`, `TEMP`, Windows basics and `LC_*`; see `crates/locus-core/src/isolation.rs`), so `OPENAI_BASE_URL`, `ANTHROPIC_BASE_URL` and proxy variables such as `HTTPS_PROXY` exported in the parent shell are dropped. The same holds for `locus run`, `locus ci run` and MCP stdio workers.

There are two other ways to get a URL to the agent. `[exec] inherit_env` passes exact parent variables through ([PHANTOM-USAGE.md](PHANTOM-USAGE.md)). Or set the URL on the command that `locus exec` runs. `PATH` is on the allowlist, so `env` is available to the child:

```sh
# Dropped: the agent never sees it
export OPENAI_BASE_URL=http://127.0.0.1:4000
locus exec -- my-agent

# Set inside the isolated child
locus exec -- env OPENAI_BASE_URL=http://127.0.0.1:4000 my-agent
```

A launcher script that exports the variable and then starts the agent works the same way (`locus exec -- ./run-agent.sh`). Proxy variables follow the same rule. Locus does not validate a URL set this way, so use a loopback or otherwise trusted gateway and keep the provider keys on the gateway side.

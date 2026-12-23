# @ashlrai/locus-mcp

[![Indexed on TensorBlock MCP Index](https://mcp-index.tensorblock.co/v1/servers/github-ashlrai-locus-bac04bdd/badge.svg)](https://www.tensorblock.co/mcp/servers/github-ashlrai-locus-bac04bdd)

<!-- fresh:begin package-install -->
```bash
npm install -g locus-cli @ashlrai/locus-mcp
```
<!-- fresh:end -->

npm 11 skips install scripts unless the package is allowed. When installing
together with `locus-cli`, allow both packages so `locus-cli`'s `postinstall`
links the release binary during install:

```bash
npm install -g --allow-scripts=@ashlrai/locus-mcp,locus-cli locus-cli @ashlrai/locus-mcp
```

Or persist it: `npm config set allow-scripts=@ashlrai/locus-mcp,locus-cli --location=user`.

**Release integrity:** Wrappers from v0.6.1 onward enforce the fail-closed
checksum behavior described below. Earlier v0.6.0 wrappers could install
without verification when a checksum sidecar was missing or unparseable and
could fall back to Cargo on a checksum mismatch during first use.

MCP multiplexor for [Locus](https://github.com/ashlrai/locus) — tools hard-scoped to the active pin so agents cannot act in the wrong tenant.

## Install

```bash
npm install -g @ashlrai/locus-mcp
# or run via npx after pinning with locus:
npx @ashlrai/locus-mcp
```

On first run the wrapper downloads the release binary into `~/.locus/bin` after
verifying its SHA-256 sidecar. If the checksum cannot be retrieved or parsed, or
does not match, installation stops with an error and does not fall back to
Cargo; retry after checking the release sidecar. The sidecar detects corruption,
but is not a publisher signature. For other download or extraction errors, or
when there is no prebuilt release for the platform, the wrapper falls back to:

```bash
cargo install --git https://github.com/ashlrai/locus locus-mcp --locked
```

The Cargo fallback requires Rust 1.89 or newer ([rustup](https://rustup.rs)) —
the workspace's `rust-version`. The wrapper builds in a temporary private
Cargo install root, then compares the built version with the cache before
installing it into `~/.locus/bin`. Existing Cargo-installed binaries are left
untouched.

The wrapper never replaces a newer `~/.locus/bin/locus-mcp` with its older
release. When the cached binary reports (or its sidecar records) a newer
version than this package, the wrapper keeps and runs it; the same applies
when the cached version cannot be determined. To intentionally replace it,
run the wrapper with a leading `--force`, for example `locus-mcp --force`.
npm's own `--force` is not an override.

## Setup (Claude Code / Cursor)

```bash
# Install CLI + MCP
npm install -g locus-cli @ashlrai/locus-mcp
# or from current Git main (locus-cli includes both binaries in this source):
# cargo install --git https://github.com/ashlrai/locus locus-cli --locked
# Other revisions may package the binaries separately; check that revision.

locus quickstart               # sample personal + acme bindings, control capability
eval "$(locus hook bash)"      # exports LOCUS_CONTROL_CAPABILITY
locus enter personal           # pin; agents cannot do this step
locus setup --client claude   # writes/merges .mcp.json
# restart Claude Code from that shell
```

Run these in one shell: the pin's authority broker lives with the shell that
pinned. In a later shell, repeat the `eval` line and `locus enter personal`.
On a machine that already has bindings, skip `quickstart` and enter your own
alias.

`locus setup --client claude` writes this entry (`command` is the absolute
`locus-mcp` path when it sits next to `locus`):

```json
{
  "mcpServers": {
    "locus": {
      "type": "stdio",
      "command": "locus-mcp",
      "args": [],
      "env": { "LOCUS_AUTO_PIN": "cwd", "LOCUS_CLIENT": "claude" }
    }
  }
}
```

That serves control tools only. For the pinned binding's provider tools, set
`"command": "locus"` and `"args": ["mcp", "--supervised"]`, as `setup` prints,
and launch the client from the shell that pinned. See the repo `docs/mcp.md`.

## Related

- CLI: [`locus-cli`](https://www.npmjs.com/package/locus-cli)
- Pairs with `phantom` (Phantom Secrets) as `required_servers`: https://github.com/ashlrai/locus/blob/main/docs/hub-integration.md
- Part of the Ashlr ecosystem (Phantom, Phantom Secrets, Lexicon, Ashlr MD, Ashlr Stack, ashlr-plugin): https://github.com/ashlrai/locus#part-of-the-ashlr-ecosystem
- Docs: https://github.com/ashlrai/locus/blob/main/docs/mcp.md

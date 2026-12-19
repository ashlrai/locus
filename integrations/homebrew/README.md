# Homebrew packaging for Locus

This directory mirrors the Homebrew formula for review alongside the code.
The tap repo is the delivery channel end users install from.

## End-user install (when published)

```bash
brew install ashlrai/tap/locus
```

To install from current Git main instead of the tap (requires Rust 1.89 or
newer), use the current source's `locus-cli` package, which installs both binaries:

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo install --git https://github.com/ashlrai/locus locus-cli --locked
```

The mirrored formula below builds from the tagged release tarball (currently
v0.7.2) via `crates/locus-cli`, which installs both `locus` and `locus-mcp`.
Test it locally with:

```bash
# Test the mirrored formula:
brew install --formula ./integrations/homebrew/Formula/locus.rb
locus --version
brew uninstall locus
```

## Where the formula is published

The live tap is [`ashlrai/homebrew-tap`](https://github.com/ashlrai/homebrew-tap)
(`brew install ashlrai/tap/locus`). Copy `Formula/locus.rb` into that repo under
`Formula/`, with a real `sha256` for the tagged source tarball (or the prebuilt
URL block from the formula comments once `release.yml` assets exist).

## Release checklist

On every tagged release (`vX.Y.Z`):

1. Confirm [`.github/workflows/release.yml`](../../.github/workflows/release.yml) uploaded the `locus-<target>.tar.gz` assets and their `.sha256` sidecars
   (targets: `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`).
2. **Source formula:** update `version` and `sha256` for  
   `https://github.com/ashlrai/locus/archive/refs/tags/vX.Y.Z.tar.gz`:

   ```bash
   curl -sL "https://github.com/ashlrai/locus/archive/refs/tags/vX.Y.Z.tar.gz" | shasum -a 256
   ```

3. **Prebuilt formula (optional):** take each target's sha256 from its `.sha256` sidecar (or recompute it from the asset) and uncomment/switch the prebuilt block in `Formula/locus.rb`.
4. PR the same bump into the live tap (`ashlrai/homebrew-tap`).

npm wrapper versions are not a Homebrew step. They are synchronized before the
tag with `node scripts/release-version.mjs sync X.Y.Z`, CI and `release.yml`
refuse a mismatch, and `release.yml` publishes both npm packages. See
[docs/RELEASE.md](../../docs/RELEASE.md).

## Formula behavior

`crates/locus-cli` packages both `locus` and `locus-mcp`, so the source and
`--HEAD` installs run a single `cargo install` against `crates/locus-cli` and
generate shell completions for bash, zsh, and fish.

| Mode | What it does |
|------|----------------|
| **Source (default)** | `depends_on "rust" => :build`; single `cargo install` of `crates/locus-cli` (installs both `locus` and `locus-mcp`) |
| **HEAD** | `brew install --HEAD` builds from `main` |
| **Prebuilt (optional)** | Downloads release tarballs; installs both binaries |

Both `locus` and `locus-mcp` are installed into `$(brew --prefix)/bin`.

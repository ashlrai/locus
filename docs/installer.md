# Shell installer

[`scripts/install.sh`](../scripts/install.sh) installs `locus` and `locus-mcp`
from a GitHub release archive. It needs no npm, Rust, or sudo, and it never
edits a shell profile. It began as
[issue #169](https://github.com/ashlrai/locus/issues/169). The other install
routes are in the [README](../README.md#install-options).

```bash
curl -fsSL https://raw.githubusercontent.com/ashlrai/locus/main/scripts/install.sh | bash
```

From a checkout, or to pick the release and the destination:

```bash
bash scripts/install.sh --help
bash scripts/install.sh --version v0.7.2 --bin-dir "$HOME/bin"
```

| Option | Default | Meaning |
| --- | --- | --- |
| `--version VERSION` | `latest` | A release such as `v0.7.2` or `0.7.2`. `latest` is resolved once, so the archive and its checksum come from the same release. |
| `--bin-dir DIRECTORY` | `$HOME/.local/bin` | Where both binaries go. Required when `HOME` is unset. |

The installer prints the directory when it is not on `PATH`. Add it yourself.

## Platforms

The installer maps `uname -s` and `uname -m` to one release archive,
`locus-<target>.tar.gz`.

| Host | Release target |
| --- | --- |
| macOS `arm64` / `aarch64` | `aarch64-apple-darwin` |
| macOS `x86_64` / `amd64` | `x86_64-apple-darwin` |
| Linux `x86_64` / `amd64` | `x86_64-unknown-linux-gnu` |

Any other host stops with `unsupported platform` before a download. That
includes Linux arm64 and Windows: use npm or a
[source install](../README.md#install-from-source) there. The installer does
not fall back to Cargo.

The Linux archive is built against glibc. The installer does not check libc,
so on a musl system such as Alpine it installs binaries that will not run.

## Requirements

Bash, and these commands on `PATH`: `curl`, `tar`, `uname`, `mktemp`, `mkdir`,
`chmod`, `mv`, `rm`, `tr`, and one of `sha256sum` or `shasum`. It also needs
HTTPS access to `github.com` and a writable destination.

## What it checks

1. Downloads the archive and its `.sha256` sidecar over HTTPS only, ignoring
   `~/.curlrc`.
2. Requires the sidecar to hold exactly one record naming that archive, then
   compares the SHA-256. The archive is hashed from stdin, so the temporary
   path never changes the digest, and a missing, unreadable, malformed or
   mismatched checksum stops the install.
3. Lists the archive and requires `locus` and `locus-mcp` exactly once each,
   as regular files. Only those two members are unpacked.
4. Refuses a destination that is a symlink or a directory.
5. Stages both binaries inside the destination directory, then renames them
   into place. A running `locus` keeps working during an upgrade.

A checksum detects a corrupt or truncated download. It is not a publisher
signature: someone who can replace the archive can replace the sidecar too.

## Failures

Every failure exits nonzero, prints `locus installer: <reason>` on stderr, and
removes its temporary files. Ctrl-C exits 130.

| Message | Cause |
| --- | --- |
| `required command not found: <tool>` | A command from [Requirements](#requirements) is missing. |
| `checksum verification requires sha256sum or shasum` | Neither checksum tool is installed. |
| `unsupported platform: <os>/<arch>; use a source install` | The host is not in [Platforms](#platforms). |
| `invalid release version` | `--version` is not a release tag. |
| `HOME is unset; specify --bin-dir` | There is no default destination. |
| `could not resolve the latest release` | GitHub was unreachable, or there is no release. |
| `archive download failed; nothing installed` | The release has no archive for this target, or the download failed. |
| `checksum download failed; nothing installed` | The `.sha256` sidecar is missing or the download failed. |
| `invalid checksum sidecar; nothing installed` | The sidecar is malformed or names another file. |
| `checksum sidecar is unreadable; nothing installed` | The downloaded sidecar could not be read. |
| `could not compute the SHA-256 checksum; nothing installed` | `sha256sum` or `shasum` failed or printed something other than a digest. |
| `SHA-256 checksum mismatch; nothing installed` | The archive does not match its sidecar. |
| `archive must contain locus and locus-mcp` | The archive is corrupt or incomplete. |
| `refusing symlink or directory destination: <path>` | `<bin-dir>/locus` or `<bin-dir>/locus-mcp` is not a regular file. |
| `cannot create install directory; choose a writable --bin-dir` | The destination cannot be created. |

Each of these stops before either installed binary is replaced. The two final
renames are separate steps, so an interruption between them can leave a new
`locus` beside an old `locus-mcp`. Run the installer again to finish.

## Tests

These run offline with mocked downloads and platform detection:

```bash
bash scripts/test-install.sh
python3 -m unittest discover -s scripts/tests -p 'test_installer*.py'
```

No CI job downloads a real release through this script. To check one, run the
installer with `--bin-dir "$(mktemp -d)"` and then that directory's
`locus --version`.

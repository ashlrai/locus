# Releasing Locus

Version lives in the workspace root [`Cargo.toml`](../Cargo.toml) under
`[workspace.package] version` (currently **0.8.0** in source). This is not
proof of publication; see `scripts/freshness/published.json` for the last
verified published release. Crates inherit via
`version.workspace = true`. npm packages under `npm/`, `npm-mcp/`, and
`apps/web/` keep a matching `"version"` (wrappers also set `VERSION` in
`npm/bin/locus.js` and `npm-mcp/bin/locus-mcp.js`).

## Qualify and publish through the release workflows

Use the existing release candidate after feature integration lands. Do not open
another version-only PR. The sanctioned publisher is
[auto-tag.yml](../.github/workflows/auto-tag.yml), reconciled from PR #611.
It requires both required GitHub Actions checks and successful manual full-suite
CI on the exact current main commit before minting its repository-scoped App
token or creating a tag. Scheduled or merge-queue CI alone cannot authorize a
tag. Tags are create-only; an existing tag is never moved.

Host/root owns code publication, final CI dispatch and artifact publication.
The host must verify the existing release App installation/configuration and
npm trusted publishers. Missing configuration is a blocker, not permission to
add credentials, change protections or use a raw tag push. The privileged
auto-tag job never checks out or executes candidate code.

1. Reconcile the existing candidate with current main and its useful feature
   integration. Run `node scripts/release-version.mjs sync X.Y.Z` to synchronize
   Cargo versions, local path dependencies, wrapper constants, npm/web package
   manifests and root `server.json`. This local command writes source files;
   it does not publish or update `scripts/freshness/published.json`. Keep new
   Unreleased entries, author the dated changelog and reconcile the doctor
   snapshot separately. Run freshness/discoverability generators and review
   their output before publishing the code through the normal host publisher.
2. After the candidate merges, record its exact main SHA. The authorized host
   dispatches full CI (this starts Actions work):

   ```bash
   release_sha=$(gh api repos/ashlrai/locus/commits/main --jq .sha)
   gh workflow run ci.yml -R ashlrai/locus --ref main
   gh api "repos/ashlrai/locus/actions/workflows/ci.yml/runs?event=workflow_dispatch&head_sha=${release_sha}&per_page=100" --jq '.workflow_runs[] | {id,head_sha,status,conclusion,html_url}'
   ```

   Require completed/success on that exact SHA and inspect the full-suite/e2e
   summaries. If main moved before dispatch, stop and qualify current main.
   No successful release qualification is implied by a local test run.
3. The successful same-repository manual CI completion on main re-evaluates
   auto-tag. For an unchanged manifest or a manual retry, the authorized host
   invokes the same publisher, after verifying the exact green SHA:

   ```bash
   gh workflow run auto-tag.yml -R ashlrai/locus --ref main
   ```

   This creates the absent version tag only after both gates pass. If main
   moves, the workflow refuses to tag. Requalify rather than bypassing the gate.
4. Auto-tag confirms the tag-triggered release started and dispatches it once
   if needed. For a failed release, the host may retry the existing tag:

   ```bash
   gh workflow run release.yml -R ashlrai/locus --ref main -f version=X.Y.Z
   ```

   This publishes artifacts and npm packages. It requires the tag to exist,
   resolves it to a commit, requires the same manual full-suite evidence, and
   checks out that exact SHA in all build/publish jobs. It cannot mint a tag
   from the dispatch branch. On failure, inspect the run and repair through
   normal review; never move a tag to replace already published bytes.
5. Verify archives, checksums, unsigned manifest, both npm versions/integrities
   and gitHead, then clean-home installation/runtime. Only after acceptance
   update the published pin through the normal code publisher. Verify website,
   Homebrew and MCP registry separately. Missing usage data remains unknown.

Read-only source checks:

```bash
node scripts/release-version.mjs check
node scripts/release-version.mjs check --tag vX.Y.Z
node scripts/freshness/check.mjs
node apps/web/discoverability.mjs --check
node --test scripts/release-version.test.mjs scripts/ci/release-workflow.test.mjs
```

The helper and workflow tests originate in PR #731. Its alternate automatic
release gate accepting merge-queue evidence is intentionally excluded. The
release workflow retains tag/manual publication and a PR dry run that builds
and checks Linux and Windows assets without publishing. Registry export
explicitly selects `--bin locus` because `locus-cli` also supplies `locus-mcp`.

## 0.6.0 release candidate — prepared 2026-10-31

This section records the 0.6.0 preparation; a version bump alone is not publication evidence.
After merging the final candidate, run `ci.yml` with `workflow_dispatch` and
verify success on the exact final commit SHA before creating its non-forced tag.
The release workflow requires that evidence. At the time of this candidate,
manual CI ran Linux stable full checks and Linux rustc 1.89 checking. The tag
workflow at that time was configured to build Linux x64 and macOS arm64/x64
archives, check their SHA256 sidecars, export an unsigned adapter manifest,
create the GitHub Release and publish both npm packages through trusted OIDC. Verify every
stage and both registry versions; a GitHub Release alone does not prove npm
publication. Only then update `scripts/freshness/published.json` to the verified
version, run `node scripts/freshness/sync.mjs` and
`node apps/web/discoverability.mjs`, and publish that reviewed docs
update. Until then public install pins and release badges retain the previous
verified release; source manifests describe the candidate. Do not provision credentials or change protections to bypass gates.

Run the focused TypeScript drop-in tests with Node 22.6+ separately from the
Node 20 full-suite job, and record whether `scripts/e2e.sh` below was run rather
than inferring its result from the manual CI job. After updating canonical
versions and the changelog, regenerate and check both `scripts/freshness` and
`apps/web/discoverability.mjs`. Root `server.json` must match the source candidate;
the website `apps/web/public/server.json` separately describes the verified
published package.
Homebrew's live tap, the live website and MCP registry submission are separate
channels; verify them independently and never invent checksums before assets exist.

## Preconditions

The Linux full `ci.yml` job invokes `scripts/e2e.sh` after the release build
on scheduled and manual runs. The shell suite uses isolated Locus homes and
synthetic fixtures; its summary includes feature-detected skips. Inspect that
summary and the exact release SHA before claiming runtime coverage. Adding the
step alone is not evidence that a hosted run passed.

Manual CI also runs workspace-wide Windows check, build and tests, macOS
check and build, and install smokes on Linux, Windows and macOS. Inspect the
separate `Gate (windows)` and `Gate (macos)` jobs for their results. These
checks report separately from `CI Gate`; the macOS job does not run the Rust
test suite. The daily 10:00 UTC schedule runs the OS fast legs, while the
16:23 UTC schedule runs the install smokes. See
[Contributing](../CONTRIBUTING.md#contribute-with-an-agent) for the gate layout.

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
./scripts/e2e.sh   # pin/isolation/MCP + dashboard/forensics/goal (feature-detected)
```

- [ ] `CHANGELOG.md` has a dated `## [X.Y.Z]` section with the full feature list
- [ ] Workspace + npm versions match (Cargo.toml, package.json, bin VERSION)
- [ ] Working tree clean (or intentional release commit)
- [ ] CI green on `main`
- [ ] e2e green locally (`scripts/e2e.sh`)

## Historical checklists

The following checklists record past releases. Their raw tag commands are
historical; use the qualified workflows above for current releases.

### Checklist - v0.5.1 (launch: Oct 20)

1. [x] Bump version → **0.5.1** (Cargo workspace + lock, npm, npm-mcp, apps/web, bin wrapper `VERSION`)
2. [x] `CHANGELOG.md` section for 0.5.1 (npm wrapper hang #64, quickstart → enter #66)
3. [ ] Merge this PR after #66, then tag from clean `main`:
   `git tag -a v0.5.1 -m "Locus v0.5.1" && git push origin v0.5.1`
4. [ ] Release workflow builds the assets; publish `npm/` (`locus-cli`) and `npm-mcp/` (`@ashlrai/locus-mcp`) at 0.5.1
   Each `locus-<target>.tar.gz` ships with a `locus-<target>.tar.gz.sha256`
   sidecar; the workflow fails if any archive's sidecar is missing or wrong.
   Check a download:

   ```bash
   gh release download v0.5.1 -p 'locus-*.tar.gz*' -D /tmp/locus-rel
   (cd /tmp/locus-rel && sha256sum -c locus-*.tar.gz.sha256)   # macOS: shasum -a 256 -c
   ```

   A pull request that changes `release.yml` runs it as a dry run: Linux
   archive, sidecar and checksum verification, no release.
5. [ ] Update `integrations/homebrew/Formula/locus.rb` + the live tap with the v0.5.1 source/asset sha256 (commands below)
6. [ ] Smoke: `npm i -g locus-cli@0.5.1` in a clean HOME → `locus quickstart` → `eval "$(locus hook zsh)"` → `locus enter acme`

### Checklist - v0.5.0

1. [x] Bump version → **0.5.0** (Cargo workspace + npm + bin wrappers)
2. [x] `CHANGELOG.md` section for 0.5.0 (signed adapter-registry release manifests + fail-closed `verify-manifest`, hub MT drop-in `withLocusMcpTenant`, MT conformance e2e, Bearer-only HTTP auth, stdio frame cap, catalog deny annotation, watch heartbeat control-capability findings)
3. [x] Homebrew formula comments: prior source + asset sha256 recorded (see formula)
4. [x] Tag from clean `main` (parent / release owner — **do not force-push tags**):

   ```bash
   git tag -a v0.5.0 -m "Locus v0.5.0"
   git push origin main
   git push origin v0.5.0
   ```

5. [x] Wait for [`.github/workflows/release.yml`](../.github/workflows/release.yml) assets
6. [x] Source tarball sha256 for **v0.5.0** → update formula + live tap:

   ```bash
   curl -sL "https://github.com/ashlrai/locus/archive/refs/tags/v0.5.0.tar.gz" | shasum -a 256
   ```

7. [x] Optional prebuilt digests (after assets land):

   ```bash
   for t in aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-gnu; do
     curl -sL "https://github.com/ashlrai/locus/releases/download/v0.5.0/locus-$t.tar.gz" | shasum -a 256
   done
   ```

8. [ ] npm: publish `npm/` (`locus-cli`) and `npm-mcp/` (`@ashlrai/locus-mcp`, scoped — `locus-mcp` is third-party-owned on npm) at 0.5.0
9. [x] Verify:

   ```bash
   gh release view v0.5.0
   gh release download v0.5.0 -p 'locus-*.tar.gz' -D /tmp/locus-rel
   locus --version   # or extracted binary
   ```

### Checklist - v0.4.0 (shipped)

1. [x] Bump version → **0.4.0** (Cargo workspace + npm + bin wrappers)
2. [x] `CHANGELOG.md` section for 0.4.0 (multi-tenant MCP multiplexor + grants, Anthropic/OpenAI adapters, `locus switch`, leave --force audit fix, worker-home deletion hardening, …)
3. [x] Homebrew formula comments: prior source + asset sha256 recorded (see formula)
4. [x] Tag from clean `main` (parent / release owner — **do not force-push tags**):

   ```bash
   git tag -a v0.4.0 -m "Locus v0.4.0"
   git push origin main
   git push origin v0.4.0
   ```

5. [x] Wait for [`.github/workflows/release.yml`](../.github/workflows/release.yml) assets
6. [x] Source tarball sha256 for **v0.4.0** → update formula + live tap:

   ```bash
   curl -sL "https://github.com/ashlrai/locus/archive/refs/tags/v0.4.0.tar.gz" | shasum -a 256
   ```

7. [x] Optional prebuilt digests (after assets land):

   ```bash
   for t in aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-gnu; do
     curl -sL "https://github.com/ashlrai/locus/releases/download/v0.4.0/locus-$t.tar.gz" | shasum -a 256
   done
   ```

8. [ ] npm: publish `npm/` (`locus-cli`) and `npm-mcp/` (`@ashlrai/locus-mcp`, scoped — `locus-mcp` is third-party-owned on npm) at 0.4.0
9. [x] Verify:

   ```bash
   gh release view v0.4.0
   gh release download v0.4.0 -p 'locus-*.tar.gz' -D /tmp/locus-rel
   locus --version   # or extracted binary
   ```

### Checklist - v0.3.0 (shipped)

1. [x] Bump version → **0.3.0** (Cargo workspace + npm + bin wrappers)
2. [x] `CHANGELOG.md` section for 0.3.0 (TTL auto-leave, client add, MCP session pin-anchoring, Grok/Claude wiring, verify_session, control capability, …)
3. [x] Homebrew formula comments: prior source + asset sha256 recorded (see formula)
4. [x] Tag from clean `main` (parent / release owner — **do not force-push tags**):

   ```bash
   git tag -a v0.3.0 -m "Locus v0.3.0"
   git push origin main
   git push origin v0.3.0
   ```

5. [x] Wait for [`.github/workflows/release.yml`](../.github/workflows/release.yml) assets
6. [x] Source tarball sha256 for **v0.3.0** → update formula + live tap:

   ```bash
   curl -sL "https://github.com/ashlrai/locus/archive/refs/tags/v0.3.0.tar.gz" | shasum -a 256
   ```

7. [x] Optional prebuilt digests (after assets land):

   ```bash
   for t in aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-gnu; do
     curl -sL "https://github.com/ashlrai/locus/releases/download/v0.3.0/locus-$t.tar.gz" | shasum -a 256
   done
   ```

8. [x] npm: publish `npm/` (`locus-cli`) and `npm-mcp/` (`@ashlrai/locus-mcp`, scoped — `locus-mcp` is third-party-owned on npm) at 0.3.0
9. [x] Verify:

   ```bash
   gh release view v0.3.0
   gh release download v0.3.0 -p 'locus-*.tar.gz' -D /tmp/locus-rel
   locus --version   # or extracted binary
   ```

### Checklist - v0.2.0 (shipped)

1. [x] Bump version → **0.2.0** (Cargo workspace + npm + bin wrappers)
2. [x] `CHANGELOG.md` section for 0.2.0 (dashboard, forensics, HTTP MCP, agent, goal, verify, …)
3. [ ] Homebrew formula comments: prior source + asset sha256 recorded (see formula)
4. [ ] Tag from clean `main` (parent / release owner — **do not force-push tags**):

   ```bash
   git tag -a v0.2.0 -m "Locus v0.2.0"
   git push origin main
   git push origin v0.2.0
   ```

5. [ ] Wait for [`.github/workflows/release.yml`](../.github/workflows/release.yml) assets
6. [ ] Source tarball sha256 for **v0.2.0** → update formula + live tap:

   ```bash
   curl -sL "https://github.com/ashlrai/locus/archive/refs/tags/v0.2.0.tar.gz" | shasum -a 256
   ```

7. [ ] Optional prebuilt digests (after assets land):

   ```bash
   for t in aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-gnu; do
     curl -sL "https://github.com/ashlrai/locus/releases/download/v0.2.0/locus-$t.tar.gz" | shasum -a 256
   done
   ```

8. [ ] npm: publish `npm/` (`locus-cli`) and `npm-mcp/` (`locus-mcp`) at 0.2.0
9. [ ] Verify:

   ```bash
   gh release view v0.2.0
   gh release download v0.2.0 -p 'locus-*.tar.gz' -D /tmp/locus-rel
   locus --version   # or extracted binary
   ```

### Prior release (v0.1.0) — reference digests

Published 2026-08-07. Useful when validating the formula or comparing assets:

| Artifact | sha256 |
|----------|--------|
| Source `v0.1.0.tar.gz` (GitHub archive) | `a0a8e9e14bd9b3322faca27d2efe42a2dcc473d84a40aab3497a4296b8d68cce` |
| `locus-aarch64-apple-darwin.tar.gz` | `0f184f8f38257ee6b9a623543400ab9ac5b8bc1eb11a105aaf4dc8fe582c3f83` |
| `locus-x86_64-apple-darwin.tar.gz` | `426695db3469c8fe71798268cde6abb3d2dd30b1ad05212682451063b56b08d3` |
| `locus-x86_64-unknown-linux-gnu.tar.gz` | `16632ae69e1881830644ee411c1cb889986d25e1e24e9d8e8b01728bbf0da7c6` |

```bash
gh release download v0.1.0 -R ashlrai/locus -D /tmp/locus-rel --clobber
curl -sL "https://github.com/ashlrai/locus/archive/refs/tags/v0.1.0.tar.gz" | shasum -a 256
```

## What release.yml publishes

[`release.yml`](../.github/workflows/release.yml) runs on a `v*` tag push (the
tag auto-tag creates), on a manual `workflow_dispatch` retry with
`version=X.Y.Z` for an existing tag, and as a dry run on pull requests that
change the release workflows, `scripts/release-version*.mjs` or
`scripts/ci/release-workflow.test.mjs`. Its jobs:

1. **Full suite green on release sha.** Resolves the release commit (on
   dispatch, the existing tag `vX.Y.Z`; it fails if the tag is missing) and
   requires a successful `workflow_dispatch` run of `ci.yml` on that exact
   SHA. Every later job checks out that SHA, not the dispatch ref. PR dry runs
   skip the evidence check.
2. **Build.** Runs `node scripts/release-version.mjs check --tag vX.Y.Z` (plain
   `check` on a PR), then builds `locus-cli` and `locus-mcp` in release mode for:
   - `aarch64-apple-darwin` and `x86_64-apple-darwin` (one macOS job)
   - `x86_64-unknown-linux-gnu`
   - `x86_64-pc-windows-msvc` (one `windows-latest` job)

   Each target is packed as `locus-<target>.tar.gz` containing
   `locus-<target>/locus`, `locus-<target>/locus-mcp`, and `README.md` and
   `LICENSE` (best-effort), with a `locus-<target>.tar.gz.sha256` sidecar in
   `sha256sum -c` format. The Windows target is a `locus-<target>.zip` with
   `locus.exe` and `locus-mcp.exe` and a `.zip.sha256` sidecar written with LF
   line endings so `sha256sum -c` accepts it. The sidecar is integrity metadata, not a signature.
   The PR dry run builds `x86_64-unknown-linux-gnu` and
   `x86_64-pc-windows-msvc`. The macOS leg runs as a no-op on Ubuntu.
3. **Create GitHub Release.** Requires exactly one matching sidecar per
   archive, exports the built-in adapter catalog **unsigned** as
   `locus-adapters-vX.Y.Z.json` (`locus adapter registry export`; see
   [registry trust](registry-trust.md)), then creates the release with
   `generate_release_notes: true` and attaches the archives, sidecars and
   manifest. The PR dry run stops before creating a release.
4. **Publish npm packages.** After the release exists (the wrappers download
   its assets on first run), publishes `npm/` (`locus-cli`) and `npm-mcp/`
   (`@ashlrai/locus-mcp`), one at a time, through npm trusted publishing
   (OIDC, no `NPM_TOKEN`) with `--provenance`. Each package's version must
   equal the tag; a version already on npm is skipped. Never runs on a PR.

Asset URLs look like:

```text
https://github.com/ashlrai/locus/releases/download/vX.Y.Z/locus-aarch64-apple-darwin.tar.gz
https://github.com/ashlrai/locus/releases/download/vX.Y.Z/locus-aarch64-apple-darwin.tar.gz.sha256
https://github.com/ashlrai/locus/releases/download/vX.Y.Z/locus-x86_64-apple-darwin.tar.gz
https://github.com/ashlrai/locus/releases/download/vX.Y.Z/locus-x86_64-unknown-linux-gnu.tar.gz
https://github.com/ashlrai/locus/releases/download/vX.Y.Z/locus-x86_64-pc-windows-msvc.zip
https://github.com/ashlrai/locus/releases/download/vX.Y.Z/locus-x86_64-pc-windows-msvc.zip.sha256
https://github.com/ashlrai/locus/releases/download/vX.Y.Z/locus-adapters-vX.Y.Z.json
```

Source archive (GitHub auto):

```text
https://github.com/ashlrai/locus/archive/refs/tags/vX.Y.Z.tar.gz
```

## After the tag (Homebrew / npm)

### Homebrew (source formula)

1. Compute source tarball sha256 for the **new** tag (see checklist).
2. Update `integrations/homebrew/Formula/locus.rb`: set `version` and replace the
   placeholder `sha256`.
3. Copy the formula into the live tap (`ashlrai/homebrew-ashlr` or
   `ashlrai/homebrew-locus`) and open a PR. See
   [integrations/homebrew/README.md](../integrations/homebrew/README.md).

### Homebrew (optional prebuilt)

Once release assets exist, switch the formula body to the commented prebuilt
block in `locus.rb` and fill per-target sha256 digests.

### npm wrappers

The qualified `release.yml` workflow publishes both packages through npm
trusted OIDC after the GitHub Release exists. Keep versions synchronized in
the candidate before qualification. For a failed publish, inspect the workflow
and use the existing-tag retry above; do not publish packages separately from
the sanctioned flow. Verify both registry versions, integrity and gitHead.

## Verify a release

```bash
(
  set -euo pipefail
  gh release view vX.Y.Z -R ashlrai/locus
  release_dir=$(mktemp -d)
  gh release download vX.Y.Z -R ashlrai/locus -p 'locus-*.tar.gz*' -p 'locus-*.zip*' -D "$release_dir"
  cd "$release_dir"
  for archive in locus-*.tar.gz locus-*.zip; do
    test -f "$archive.sha256"
    if command -v sha256sum >/dev/null 2>&1; then
      sha256sum "$archive" | cmp -s - "$archive.sha256"
    else
      shasum -a 256 "$archive" | cmp -s - "$archive.sha256"
    fi
    echo "Verified $archive"
  done
  echo "Verified release assets: $release_dir"

  # Local binary (Apple Silicon)
  tar -xzf locus-aarch64-apple-darwin.tar.gz
  ./locus-aarch64-apple-darwin/locus --version
)
```

The example compares each archive's checksum and filename with its sidecar,
then executes the verified Apple Silicon binary. On Windows, run the download
and checksum steps in Git Bash, omitting the Apple Silicon extraction and
execution. Extract the verified zip and run `locus.exe --version` and
`locus-mcp.exe --version` from the extracted directory. Check runtime pin
authority separately using the
[PowerShell walkthrough](copy-paste.md#pin-a-sample-on-windows).

## Hotfix policy

Do **not** move an existing published tag. Prepare a fresh patch candidate with
a changelog through normal review, then qualify and publish it through the
workflows above. Never force a tag that already has release assets.

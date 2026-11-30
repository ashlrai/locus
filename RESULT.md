# Security handoff for RQ-LOCUS7A111822Q8

The job requires an uncommitted handoff and has no PR to enqueue. During the real-binary smoke, the authority client in `crates/locus-core/src/authority_anchor.rs` reported `Operation not permitted (os error 1)` when connecting to its Unix socket. A standalone probe reproduced the error for both Unix and loopback TCP connections. The offline CI cases passed.

The change touches `.github/workflows/ci.yml` and `scripts/hub-smoke-home-exit-cleanup.test.mjs`. Test counts and commands are in [BRIDGE_NOTES.md](BRIDGE_NOTES.md).

# Security handoff for RQ-LOCUS11A111821Q8

There is no PR to enqueue. This job requests an uncommitted worktree change, so the hosted CI Gate has no run for it.

The release-backed suite in `scripts/e2e.test.mjs` failed before reaching its security allocation test. The current release CLI reports `Operation not permitted (os error 1)` on the Unix socket connection in `crates/locus-core/src/authority_anchor.rs`. A standalone socket connect reproduced errno 1 under both temporary roots tested. The offline regression passed and the diff scrub was clean.

Implementation paths are `.github/workflows/ci.yml`, `scripts/e2e-security-cleanup.test.mjs`, and `scripts/e2e-workspace-interruption.test.mjs`. The workflow runs an additional test command. The interruption test changes how its fixture reports readiness.

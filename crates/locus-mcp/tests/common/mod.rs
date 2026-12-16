//! Helpers shared by the MCP integration tests (`mod common;`).
#![allow(dead_code)] // each test binary uses only a subset

use std::path::PathBuf;

/// Path to the `locus-mcp` binary under test. Cargo sets
/// `CARGO_BIN_EXE_locus-mcp` for integration tests in this package; the
/// workspace `target/debug` path is a fallback for odd invocations.
pub fn mcp_bin() -> PathBuf {
    if let Ok(p) = std::env::var("CARGO_BIN_EXE_locus-mcp") {
        return PathBuf::from(p);
    }
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop(); // crates
    p.pop(); // workspace root
    p.push("target");
    p.push("debug");
    p.push("locus-mcp");
    p
}

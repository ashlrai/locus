//! Operator surfaces (`locus mcp list|revoke`) must look in exactly the
//! directories the MCP server writes: `LOCUS_MCP_SESSION_DIR` first, else
//! `$LOCUS_HOME`, with multi-tenant records in a hard-separate `-mt` sibling.
//! Env-driven, so everything runs in one test (one process, no races).

use locus_core::http_sessions::{
    http_session_dir, http_session_dir_mt, http_session_record_expired, DEFAULT_HTTP_SESSION_TTL,
};
use std::path::PathBuf;
use std::time::Duration;

#[test]
fn session_dirs_follow_override_then_home_and_never_overlap() {
    std::env::set_var("LOCUS_HOME", "/tmp/locus-sessions-contract");
    std::env::remove_var("LOCUS_MCP_SESSION_DIR");
    assert_eq!(
        http_session_dir(),
        Some(PathBuf::from("/tmp/locus-sessions-contract/http-sessions"))
    );
    assert_eq!(
        http_session_dir_mt(),
        Some(PathBuf::from(
            "/tmp/locus-sessions-contract/http-sessions-mt"
        ))
    );

    // A blank override is ignored, not treated as the current directory.
    std::env::set_var("LOCUS_MCP_SESSION_DIR", "   ");
    assert_eq!(
        http_session_dir(),
        Some(PathBuf::from("/tmp/locus-sessions-contract/http-sessions"))
    );

    std::env::set_var("LOCUS_MCP_SESSION_DIR", " /var/run/locus-s ");
    assert_eq!(http_session_dir(), Some(PathBuf::from("/var/run/locus-s")));
    assert_eq!(
        http_session_dir_mt(),
        Some(PathBuf::from("/var/run/locus-s-mt"))
    );
    assert_ne!(http_session_dir(), http_session_dir_mt());
}

#[test]
fn idle_ttl_default_and_expiry_edges() {
    assert_eq!(DEFAULT_HTTP_SESSION_TTL, Duration::from_secs(1800));
    let ttl = DEFAULT_HTTP_SESSION_TTL;
    assert!(!http_session_record_expired(0, 1799, ttl));
    assert!(http_session_record_expired(0, 1800, ttl));
    // Clock skew (record from the future) is never expired.
    assert!(!http_session_record_expired(u64::MAX, 0, ttl));
    // A zero TTL expires immediately, even at the same instant.
    assert!(http_session_record_expired(5, 5, Duration::ZERO));
}

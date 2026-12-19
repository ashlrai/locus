//! `locus-mcp --peers` operator-facing contract: the manifest and bind
//! validation errors a firm-mode operator sees when they start the peer
//! relay wrong. Every refusal exits 1, writes a single actionable line to
//! stderr and keeps stdout clean (MCP stdout is sacred). The relay itself
//! is covered by `http_peers.rs`; these tests pin the startup refusals.

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;

use std::io::Write;
use std::process::{Command, Output};

/// One hex byte repeated 32× becomes the test binary's synthetic capability.
const CAP_BYTE: &str = "5a";

/// Spawn `locus-mcp` against a throwaway `LOCUS_HOME` (never the real one:
/// `--peers` opens the store for the local-control check before it reads the
/// manifest).
fn mcp(args: &[String]) -> Output {
    let cap = common::fixed_control_cap(CAP_BYTE);
    let home = tempfile::tempdir().unwrap();
    Command::new(common::mcp_bin())
        .args(args)
        .env("LOCUS_HOME", home.path())
        .env("LOCUS_CONTROL_CAPABILITY", cap)
        .env("NO_COLOR", "1")
        .env_remove("LOCUS_SESSION_ID")
        .output()
        .expect("locus-mcp runs")
}

fn refused(args: &[String]) -> String {
    let out = mcp(args);
    assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
    assert!(
        out.stdout.is_empty(),
        "{args:?}: stdout must stay clean on refusal: {:?}",
        out.stdout
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        err.lines().count(),
        1,
        "{args:?}: one actionable line expected: {err}"
    );
    err.into_owned()
}

fn serve_args(manifest: &std::path::Path) -> Vec<String> {
    vec![
        "--http".into(),
        "127.0.0.1:19999".into(),
        "--multi-tenant".into(),
        "--peers".into(),
        manifest.display().to_string(),
    ]
}

fn engines_file(entries: &[serde_json::Value]) -> tempfile::NamedTempFile {
    let mut f = tempfile::NamedTempFile::new().unwrap();
    let doc = serde_json::json!({ "engines": entries });
    f.write_all(doc.to_string().as_bytes()).unwrap();
    f.flush().unwrap();
    f
}

fn engine(grant_id: &str, pid: u64) -> serde_json::Value {
    serde_json::json!({
        "grant_id": grant_id,
        "engine_id": "eng-1",
        "task": "fixture task",
        "cwd": "/tmp",
        "pid": pid
    })
}

const GRANT: &str = "aaaaaaaabbbbbbbbccccccccdddddddd11111111222222223333333344444444";

// --------------------------------------------------------------- flag shape

#[test]
fn peers_requires_http_multi_tenant_and_a_single_manifest_path() {
    let file = engines_file(&[]);
    let err = refused(&[
        "--http".into(),
        "127.0.0.1:19999".into(),
        "--peers".into(),
        file.path().display().to_string(),
    ]);
    assert!(
        err.contains("--peers requires --http and --multi-tenant"),
        "{err}"
    );
    assert!(
        err.contains("locus-mcp --http --multi-tenant --peers"),
        "{err}"
    );

    let err = refused(&["--peers".into()]);
    assert!(
        err.contains("--peers requires an engine manifest path"),
        "{err}"
    );

    let err = refused(&[
        "--http".into(),
        "127.0.0.1:19999".into(),
        "--multi-tenant".into(),
        "--peers".into(),
        file.path().display().to_string(),
        "--peers".into(),
        file.path().display().to_string(),
    ]);
    assert!(err.contains("--peers may only be supplied once"), "{err}");
}

// ------------------------------------------------------------- manifest I/O

#[test]
fn missing_manifest_names_the_flag_and_the_io_error() {
    let err = refused(&serve_args(std::path::Path::new("/nonexistent-peers.json")));
    assert!(
        err.contains("cannot open peer engine manifest /nonexistent-peers.json"),
        "{err}"
    );
    assert!(err.contains("--peers <engines.json>"), "{err}");
    assert!(err.contains("os error"), "{err}");
}

#[test]
fn oversized_and_overfull_manifests_hit_their_limits() {
    let mut big = tempfile::NamedTempFile::new().unwrap();
    writeln!(big, "{{\"engines\": []}}{}", " ".repeat(300 * 1024)).unwrap();
    let err = refused(&serve_args(big.path()));
    assert!(err.contains("exceeds the 256 KiB limit"), "{err}");

    let many: Vec<_> = (0..300)
        .map(|i| {
            let mut e = engine(GRANT, 1);
            e["engine_id"] = serde_json::json!(format!("eng-{i}"));
            e
        })
        .collect();
    let file = engines_file(&many);
    let err = refused(&serve_args(file.path()));
    assert!(err.contains("too many peer engines"), "{err}");
    assert!(err.contains("at most 256 entries"), "{err}");
}

#[test]
fn malformed_manifest_withholds_parser_detail() {
    let mut bad = tempfile::NamedTempFile::new().unwrap();
    bad.write_all(b"this is not json {").unwrap();
    let err = refused(&serve_args(bad.path()));
    assert!(err.contains("invalid peer engine manifest"), "{err}");
    assert!(err.contains("parser detail withheld"), "{err}");
    assert!(err.contains("docs/peers.md"), "{err}");
    // The malformed bytes must not be echoed back.
    assert!(!err.contains("this is not json"), "{err}");
}

#[test]
fn manifest_with_extra_keys_is_rejected_the_same_way() {
    let mut f = tempfile::NamedTempFile::new().unwrap();
    f.write_all(br#"{"engines": [], "unexpected": 1}"#).unwrap();
    let err = refused(&serve_args(f.path()));
    assert!(err.contains("invalid peer engine manifest"), "{err}");
    assert!(!err.contains("unexpected"), "{err}");
}

// -------------------------------------------------------------- engine rows

#[test]
fn bad_grant_id_is_named_by_entry_number_without_echoing_it() {
    let file = engines_file(&[engine("not-hex!!", std::process::id() as u64)]);
    let err = refused(&serve_args(file.path()));
    assert!(
        err.contains("invalid peer grant id in engine entry 1"),
        "{err}"
    );
    assert!(err.contains("1–128 hex characters"), "{err}");
    assert!(!err.contains("not-hex!!"), "{err}");
}

#[test]
fn a_dead_pid_is_refused_as_an_invalid_registration() {
    // 4_000_000 is far above any live pid on macOS/Linux.
    let file = engines_file(&[engine(GRANT, 4_000_000)]);
    let err = refused(&serve_args(file.path()));
    assert!(
        err.contains("invalid peer engine registration in engine entry 1"),
        "{err}"
    );
    assert!(err.contains("pid a live process"), "{err}");
    assert!(err.contains("docs/peers.md"), "{err}");
}

#[test]
fn duplicate_grant_ids_are_refused_by_the_second_entry() {
    let pid = std::process::id() as u64;
    let file = engines_file(&[engine(GRANT, pid), engine(GRANT, pid)]);
    let err = refused(&serve_args(file.path()));
    assert!(err.contains("duplicate peer grant mapping"), "{err}");
    assert!(err.contains("engine entry 2"), "{err}");
    assert!(!err.contains(GRANT), "{err}");
}

// ---------------------------------------------------------------------- bind

#[test]
fn peers_refuses_a_non_loopback_bind() {
    let file = engines_file(&[]);
    let err = refused(&[
        "--http".into(),
        "0.0.0.0:19999".into(),
        "--multi-tenant".into(),
        "--peers".into(),
        file.path().display().to_string(),
    ]);
    assert!(
        err.contains("peer relay requires a 127.0.0.1 bind"),
        "{err}"
    );
    assert!(err.contains("got 0.0.0.0:19999"), "{err}");
}

// --------------------------------------------------------------- happy path

#[test]
fn a_valid_empty_manifest_starts_the_server() {
    let addr = common::free_addr();
    let file = engines_file(&[]);
    let cap = common::fixed_control_cap(CAP_BYTE);
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(common::mcp_bin())
        .args([
            "--http",
            &addr.to_string(),
            "--multi-tenant",
            "--peers",
            &file.path().display().to_string(),
        ])
        .env("LOCUS_HOME", home.path())
        .env("LOCUS_CONTROL_CAPABILITY", cap)
        .env("LOCUS_MCP_HTTP_TOKEN", "test-token")
        .env("NO_COLOR", "1")
        .env_remove("LOCUS_SESSION_ID")
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn locus-mcp");
    common::wait_until_healthy(&mut child, addr).expect("server did not start");
    let _ = child.kill();
    let _ = child.wait();
}

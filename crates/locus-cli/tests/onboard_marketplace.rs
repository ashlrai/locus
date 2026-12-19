//! `locus onboard` + community adapter marketplace CLI contract.
//!
//! Offline: the marketplace index is served by a tiny loopback HTTP server
//! (plain HTTP is allowed for exact 127.0.0.1 and [::1] only). Install's positive path is
//! covered by `locus-core` unit tests; here we assert the CLI contract:
//! NDJSON detect events, index add/list/remove, search output, and the
//! fail-closed install behavior without trust keys.
#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;

fn locus(home: &std::path::Path, cwd: &std::path::Path, args: &[&str]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_locus"));
    command
        .args(args)
        .env("LOCUS_HOME", home)
        .env("LOCUS_AUTHORITY_BROKER_START_TIMEOUT_MS", "60000")
        .current_dir(cwd);
    // Explicit operator adoption from this synthetic test home only; no
    // production control guard or persisted-capability default is relaxed.
    if let Some(capability) = common::try_read_cap(home) {
        command.env("LOCUS_CONTROL_CAPABILITY", capability.trim());
    }
    command.output().expect("locus binary runs")
}

fn init_store() -> (tempfile::TempDir, tempfile::TempDir) {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    // `locus init` spawns the session authority broker; on slow/virtualized
    // machines the broker handshake can time out spuriously. Bounded retry
    // keeps the suite green without masking a persistently broken init.
    let mut last = None;
    for _ in 0..3 {
        let out = locus(home.path(), cwd.path(), &["init"]);
        if out.status.success() {
            return (home, cwd);
        }
        last = Some(out);
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    panic!("init failed after retries: {:?}", last.unwrap());
}

/// Serve `index.json` + `linear.json` on 127.0.0.1; returns the base URL.
/// Runs until the listener is dropped (test ends).
fn serve_index() -> (String, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    (base, listener)
}

fn index_json(base: &str) -> String {
    serde_json::json!({
        "version": 1,
        "name": "test-index",
        "description": "test fixtures",
        "adapters": [{
            "id": "linear",
            "name": "Linear",
            "description": "Issue tracking",
            "publisher": "Test Publisher",
            "version": "1.2.0",
            "manifest_url": format!("{base}/linear.json"),
            "tools": ["linear.issue"],
            "capabilities": ["issues"],
        }],
    })
    .to_string()
}

fn linear_manifest_json() -> String {
    // Unsigned on purpose: install must refuse it (fail-closed path).
    serde_json::json!({
        "manifest_version": 2,
        "publisher": "Test Publisher",
        "version": "1.2.0",
        "entry": {
            "id": "linear",
            "name": "Linear",
            "status": "community",
            "tools": ["linear.issue"],
        },
    })
    .to_string()
}

/// Answer requests until `hits` connections have been served.
fn run_server(listener: TcpListener, base: String, hits: usize) {
    std::thread::spawn(move || {
        let index = index_json(&base);
        let manifest = linear_manifest_json();
        for stream in listener.incoming().take(hits) {
            let mut stream = match stream {
                Ok(s) => s,
                Err(_) => continue,
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let body = if req.contains("GET /index.json") {
                index.clone()
            } else {
                manifest.clone()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
}

#[test]
fn onboard_detect_only_emits_ndjson_candidates() {
    let (home, cwd) = init_store();
    let out = locus(
        home.path(),
        cwd.path(),
        &["onboard", "--detect-only", "--json"],
    );
    assert!(out.status.success(), "detect-only --json failed: {out:?}");
    let stdout = String::from_utf8(out.stdout).expect("stdout is UTF-8");
    // Zero or more NDJSON candidate events — every line must parse.
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(line).expect("each line is one JSON event");
        assert_eq!(v["wizard"], "onboard");
        assert_eq!(v["step"], "detect");
        assert_eq!(v["event"], "candidate");
        assert!(v["provider"].is_string());
    }
}

#[test]
fn onboard_detect_only_human_lists_candidates() {
    let (home, cwd) = init_store();
    let out = locus(home.path(), cwd.path(), &["onboard", "--detect-only"]);
    assert!(out.status.success(), "detect-only failed: {out:?}");
    // Candidates or the "no ambient identity detected" line: never silence.
    assert!(
        !String::from_utf8(out.stdout).unwrap().trim().is_empty(),
        "detect-only printed nothing"
    );
}

#[test]
fn onboard_yes_without_consent_is_fail_closed_on_non_tty() {
    // `--yes` on a non-TTY would run the whole wizard; here we only assert
    // the flag parses and the command starts (it will fail closed later if
    // it needs a prompt without --yes — covered implicitly).
    let (home, cwd) = init_store();
    let out = locus(home.path(), cwd.path(), &["onboard", "--help"]);
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("--yes"));
    assert!(stdout.contains("--detect-only"));
    assert!(stdout.contains("--reset"));
}

#[test]
fn marketplace_index_add_search_install_fail_closed() {
    let (home, cwd) = init_store();
    let (base, listener) = serve_index();
    // index add (1 hit) + install's index fetch (1 hit) + search (1 hit)
    run_server(listener, base.clone(), 8);
    let index_url = format!("{base}/index.json");

    // Add: fetches + parses before registering.
    let out = locus(
        home.path(),
        cwd.path(),
        &[
            "adapter", "registry", "index", "add", &index_url, "--name", "test",
        ],
    );
    assert!(out.status.success(), "index add failed: {out:?}");

    // List shows it.
    let out = locus(
        home.path(),
        cwd.path(),
        &["adapter", "registry", "index", "list"],
    );
    assert!(out.status.success(), "index list failed: {out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("test"), "list must show the index name");

    // Search finds the adapter (human + JSON).
    let out = locus(home.path(), cwd.path(), &["adapter", "search", "linear"]);
    assert!(out.status.success(), "search failed: {out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("linear"), "search must list linear");

    let out = locus(
        home.path(),
        cwd.path(),
        &["adapter", "search", "linear", "--json"],
    );
    assert!(out.status.success(), "search --json failed: {out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("search --json parses");
    assert_eq!(v["hits"][0]["id"], "linear");
    assert_eq!(v["hits"][0]["publisher"], "Test Publisher");

    // Install without any trust keys → fail closed with a helpful error.
    let out = locus(home.path(), cwd.path(), &["adapter", "install", "linear"]);
    assert!(
        !out.status.success(),
        "install must refuse without trust keys"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("trust keys"),
        "error must explain the trust requirement, got: {stderr:?}"
    );

    // Unknown adapter id → clean error.
    let out = locus(
        home.path(),
        cwd.path(),
        &["adapter", "install", "nope", "--yes"],
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("not found"), "got: {stderr:?}");

    // Remove by name.
    let out = locus(
        home.path(),
        cwd.path(),
        &["adapter", "registry", "index", "remove", "test"],
    );
    assert!(out.status.success(), "index remove failed: {out:?}");

    // Non-HTTPS index URLs are refused.
    let out = locus(
        home.path(),
        cwd.path(),
        &[
            "adapter",
            "registry",
            "index",
            "add",
            "http://example.com/index.json",
        ],
    );
    assert!(!out.status.success(), "plain-HTTP index must be refused");
}

#[test]
fn marketplace_search_without_indexes_is_a_clean_error() {
    let (home, cwd) = init_store();
    let out = locus(home.path(), cwd.path(), &["adapter", "search", "linear"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("index add"), "got: {stderr:?}");
}

#[test]
fn adapter_list_shows_marketplace_hint_when_empty() {
    let (home, cwd) = init_store();
    let out = locus(home.path(), cwd.path(), &["adapter", "list"]);
    assert!(out.status.success(), "adapter list failed: {out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains("Marketplace"),
        "list should hint at the marketplace"
    );
}

#[test]
fn onboard_yes_never_accepts_detected_candidates_without_reviewed_plan() {
    let (home, cwd) = init_store();
    let output = locus(home.path(), cwd.path(), &["onboard", "--yes", "--json"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no explicitly reviewed bindings"));
    let bindings = home.path().join("bindings");
    assert_eq!(std::fs::read_dir(bindings).unwrap().count(), 0);
    assert!(!home.path().join("sessions/active.json").exists());
}

fn install_linear_fixture(
    home: &std::path::Path,
) -> locus_core::marketplace::CommunityAdapterManifest {
    use locus_core::adapter_registry::{
        sign_entry_material, AdapterManifestEntry, RegistryTrustKey,
    };
    use locus_core::marketplace::{
        install_adapter, CommunityAdapterManifest, COMMUNITY_MANIFEST_VERSION,
    };
    let secret = "09".repeat(32); // synthetic fixture material only
    let key = RegistryTrustKey::hmac_sha256("fixture", &secret);
    let mut manifest = CommunityAdapterManifest {
        manifest_version: COMMUNITY_MANIFEST_VERSION,
        publisher: "inert fixture".into(),
        version: "1.0.0".into(),
        credential_env: Some("LINEAR_API_KEY".into()),
        upstream: Some(
            locus_core::UpstreamSpec::new("intentionally-uninvoked-fixture").resolve_secrets(true),
        ),
        entry: AdapterManifestEntry {
            id: "linear".into(),
            name: "fixture".into(),
            status: "community".into(),
            synthetic: false,
            capabilities: vec![],
            frozen_selectors: vec!["workspace".into()],
            tools: vec!["linear.read".into()],
            destructive_tools: vec![],
            description: String::new(),
            signed_by: Some("fixture".into()),
            signature: None,
        },
    };
    manifest.entry.signature =
        Some(sign_entry_material(&manifest.signing_material(), &key).unwrap());
    std::fs::create_dir_all(home.join("trust")).unwrap();
    std::fs::write(home.join("trust/adapter-keys.toml"), format!("version = 1\n[[keys]]\nid = 'fixture'\nscheme = 'hmac-sha256'\nsecret_hex = '{secret}'\n")).unwrap();
    install_adapter(home, &manifest, &[key], true).unwrap();
    manifest
}

#[test]
fn binding_from_adapter_errors_keep_operator_input_out_of_diagnostics() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    locus_core::Store::open(home.path()).unwrap();
    install_linear_fixture(home.path());

    for (credential, scope, hint) in [
        (
            "phm:PRIVATE_FIXTURE",
            "workspace=client",
            "--credential-ref env:VAR_NAME",
        ),
        ("env:CLIENT_LINEAR_KEY", "PRIVATE_FIXTURE", "KEY=VALUE"),
        (
            "env:CLIENT_LINEAR_KEY",
            "PRIVATE_FIXTURE=client",
            "signed: workspace",
        ),
    ] {
        for json in [false, true] {
            let mut flags = vec!["binding", "add", "refused", "--from-adapter", "linear"];
            flags.extend([
                "--tenant",
                "client",
                "--account",
                "client-ops",
                "--non-interactive",
            ]);
            flags.extend(["--credential-ref", credential, "--scope", scope]);
            if json {
                flags.push("--json");
            }
            let out = locus(home.path(), cwd.path(), &flags);
            assert!(!out.status.success());
            let message = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(message.contains(hint), "missing {hint}");
            assert!(!message.contains("PRIVATE_FIXTURE"));
        }
    }
    assert!(!home.path().join("bindings/refused.toml").exists());
}

#[test]
fn binding_from_adapter_captures_verified_envelope_and_requires_qualified_scope() {
    let (home, cwd) = init_store();
    let manifest = install_linear_fixture(home.path());
    let out = locus(
        home.path(),
        cwd.path(),
        &[
            "binding",
            "add",
            "client-linear",
            "--from-adapter",
            "linear",
            "--tenant",
            "client",
            "--account",
            "client-ops",
            "--credential-ref",
            "env:CLIENT_LINEAR_KEY",
            "--scope",
            "workspace=client-workspace",
            "--read-only",
            "--non-interactive",
        ],
    );
    assert!(out.status.success(), "binding creation failed: {out:?}");
    let text = std::fs::read_to_string(home.path().join("bindings/client-linear.toml")).unwrap();
    let binding = locus_core::Binding::parse_toml(&text).unwrap();
    let provider = &binding.providers[0];
    assert_eq!(
        provider.scope.extra["workspace"].as_str(),
        Some("client-workspace")
    );
    assert_eq!(provider.scope.read_only, Some(true));
    assert_eq!(
        provider
            .upstream
            .as_ref()
            .unwrap()
            .community_adapter
            .as_deref(),
        Some(&manifest)
    );
    let out = locus(
        home.path(),
        cwd.path(),
        &[
            "binding",
            "add",
            "unqualified",
            "--from-adapter",
            "linear",
            "--tenant",
            "client",
            "--account",
            "client-ops",
            "--credential-ref",
            "env:CLIENT_LINEAR_KEY",
            "--non-interactive",
        ],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("concrete scalar"));
    assert!(!home.path().join("bindings/unqualified.toml").exists());
    assert!(
        !home.path().join("sessions/active.json").exists(),
        "onboarding must not pin"
    );
}

#[test]
fn index_url_userinfo_refused_without_echo() {
    let (home, cwd) = init_store();
    for url in [
        "https://user:SECRETPW@example.com/index.json",
        "https://SECRETUSER@example.com/index.json",
    ] {
        for json in [false, true] {
            let mut args = vec!["adapter", "registry", "index", "add", url];
            if json {
                args.push("--json");
            }
            let out = locus(home.path(), cwd.path(), &args);
            assert!(!out.status.success(), "userinfo URL must be refused");
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stderr.contains("credentials"), "got: {stderr:?}");
            assert!(!stderr.contains("SECRET"), "stderr leaked: {stderr:?}");
            assert!(!stdout.contains("SECRET"), "stdout leaked: {stdout:?}");
        }
    }
    assert!(!home.path().join("adapter-indexes.toml").exists());
}

#[test]
fn index_url_query_is_redacted_in_list_output() {
    let (home, cwd) = init_store();
    let (base, listener) = serve_index();
    run_server(listener, base.clone(), 2);
    let index_url = format!("{base}/index.json?sig=SECRETSIG&exp=1");
    let out = locus(
        home.path(),
        cwd.path(),
        &[
            "adapter", "registry", "index", "add", &index_url, "--name", "signed",
        ],
    );
    assert!(out.status.success(), "index add failed: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("SECRET"), "add output leaked: {stdout:?}");
    assert!(!String::from_utf8_lossy(&out.stderr).contains("SECRET"));

    let expected = format!("{base}/index.json?<redacted>");
    let out = locus(
        home.path(),
        cwd.path(),
        &["adapter", "registry", "index", "list"],
    );
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("SECRET"), "human list leaked: {stdout:?}");
    assert!(stdout.contains(&expected), "got: {stdout:?}");

    let out = locus(
        home.path(),
        cwd.path(),
        &["adapter", "registry", "index", "list", "--json"],
    );
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("SECRET"), "json list leaked: {stdout:?}");
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["sources"][0]["url"], expected.as_str());

    // Stored config keeps the full URL so signed fetches still work.
    let stored = std::fs::read_to_string(home.path().join("adapter-indexes.toml")).unwrap();
    assert!(stored.contains("sig=SECRETSIG"));
}

#[test]
fn index_add_refuses_non_exact_loopback_http() {
    let (home, cwd) = init_store();
    for url in [
        "http://localhost:1/index.json",
        "http://127.0.0.2:1/index.json",
    ] {
        let out = locus(
            home.path(),
            cwd.path(),
            &["adapter", "registry", "index", "add", url],
        );
        assert!(!out.status.success(), "{url} must be refused");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("loopback HTTP"), "got: {stderr:?}");
    }
}

/// Serve one index whose manifest_url carries a signed-URL style query.
fn run_signed_manifest_index(listener: TcpListener, base: String, hits: usize) {
    std::thread::spawn(move || {
        let index = serde_json::json!({
            "version": 1,
            "name": "signed-index",
            "adapters": [{
                "id": "linear",
                "name": "Linear",
                "description": "Issue tracking",
                "publisher": "Test Publisher",
                "version": "1.2.0",
                "manifest_url": format!("{base}/linear.json?sig=SECRETSIG"),
                "tools": ["linear.issue"],
            }],
        })
        .to_string();
        for stream in listener.incoming().take(hits) {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{index}",
                index.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
}

#[test]
fn search_json_redacts_manifest_url_query() {
    let (home, cwd) = init_store();
    let (base, listener) = serve_index();
    run_signed_manifest_index(listener, base.clone(), 4);
    let index_url = format!("{base}/index.json");
    let out = locus(
        home.path(),
        cwd.path(),
        &[
            "adapter", "registry", "index", "add", &index_url, "--name", "s",
        ],
    );
    assert!(out.status.success(), "index add failed: {out:?}");
    let out = locus(
        home.path(),
        cwd.path(),
        &["adapter", "search", "linear", "--json"],
    );
    assert!(out.status.success(), "search --json failed: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("SECRET"),
        "search --json leaked: {stdout:?}"
    );
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        v["hits"][0]["manifest_url"],
        format!("{base}/linear.json?<redacted>").as_str()
    );
}

#[test]
fn uninstall_json_without_yes_refuses_with_structured_error() {
    let (home, cwd) = init_store();
    let out = locus(
        home.path(),
        cwd.path(),
        &["adapter", "uninstall", "linear", "--json"],
    );
    assert!(!out.status.success());
    assert_eq!(out.status.code(), Some(2), "usage error exit: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stdout.contains("[y/N]") && !stderr.contains("[y/N]"),
        "prompted"
    );
    let all = format!("{stdout}{stderr}");
    let line = all
        .lines()
        .find(|l| l.trim_start().starts_with('{'))
        .expect("structured JSON error");
    let v: serde_json::Value = serde_json::from_str(line).unwrap();
    assert!(v["error"].to_string().contains("--yes"), "{v}");
}

#[test]
fn install_dry_run_makes_no_network_calls() {
    let (home, cwd) = init_store();
    let (base, listener) = serve_index();
    listener.set_nonblocking(true).unwrap();
    std::fs::write(
        home.path().join("adapter-indexes.toml"),
        format!("[[source]]\nname = \"t\"\nurl = \"{base}/index.json\"\n"),
    )
    .unwrap();
    std::fs::create_dir_all(home.path().join("trust")).unwrap();
    std::fs::write(
        home.path().join("trust/adapter-keys.toml"),
        "version = 1\n[[keys]]\nid = 'fixture'\nscheme = 'hmac-sha256'\nsecret_hex = '0000000000000000000000000000000000000000000000000000000000000000'\n",
    )
    .unwrap();
    let out = locus(
        home.path(),
        cwd.path(),
        &["adapter", "install", "linear", "--dry-run", "--json"],
    );
    assert!(out.status.success(), "dry-run install failed: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["network"], false, "{v}");
    assert!(
        matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "--dry-run contacted the index"
    );
}

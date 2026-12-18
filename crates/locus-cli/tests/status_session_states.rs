//! `locus status` on pinned sessions that are not plainly healthy: frozen
//! after binding drift, invalid after session-file tamper, and namespaced
//! multi-binding pins. The `--oneline` tokens are the contract `eval "$(locus
//! hook bash)"` consumes on every prompt (`unpinned | require_pin | frozen |
//! invalid | alias:tenant`), and a not-ok pin must exit `unsafe` (2).

use std::path::Path;
use std::process::{Command, Output};

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;
use common::stdout;

fn locus(home: &Path, cwd: &Path, cap: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_locus"))
        .args(args)
        .env("LOCUS_HOME", home)
        .env("HOME", home)
        .env("LOCUS_CONTROL_CAPABILITY", cap)
        .env("NO_COLOR", "1")
        .env_remove("LOCUS_SESSION_ID")
        .env_remove("LOCUS_EXECUTOR_CAPABILITY")
        .current_dir(cwd)
        .output()
        .expect("locus binary runs")
}

/// Quickstart a temp home; returns (home, cwd, control capability).
fn quickstart() -> (tempfile::TempDir, tempfile::TempDir, String) {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let qs = Command::new(env!("CARGO_BIN_EXE_locus"))
        .args(["quickstart"])
        .env("LOCUS_HOME", home.path())
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env_remove("LOCUS_CONTROL_CAPABILITY")
        .env_remove("LOCUS_SESSION_ID")
        .env_remove("LOCUS_EXECUTOR_CAPABILITY")
        .current_dir(cwd.path())
        .output()
        .expect("locus binary runs");
    assert!(qs.status.success(), "quickstart failed: {qs:?}");
    let cap = std::fs::read_to_string(home.path().join("control_capability"))
        .expect("quickstart persists the control capability")
        .trim()
        .to_string();
    (home, cwd, cap)
}

fn status_json(home: &Path, cwd: &Path, cap: &str) -> (serde_json::Value, Output) {
    let out = locus(home, cwd, cap, &["--json", "status"]);
    let v: serde_json::Value = serde_json::from_str(stdout(&out).trim()).expect("status --json");
    (v, out)
}

#[test]
fn frozen_pin_reports_frozen_everywhere_and_exits_unsafe() {
    let (home, cwd, cap) = quickstart();
    let enter = locus(home.path(), cwd.path(), &cap, &["enter", "personal"]);
    assert!(enter.status.success(), "enter: {enter:?}");

    // Binding drift under the pin freezes the session on the next check.
    let binding_path = home.path().join("bindings/personal.toml");
    let raw = std::fs::read_to_string(&binding_path).unwrap();
    std::fs::write(
        &binding_path,
        raw.replace("tenant = \"personal\"", "tenant = \"drifted\""),
    )
    .unwrap();

    let oneline = locus(home.path(), cwd.path(), &cap, &["status", "--oneline"]);
    assert_eq!(stdout(&oneline).trim(), "frozen");
    assert_eq!(
        oneline.status.code(),
        Some(2),
        "frozen pin must exit unsafe"
    );

    let (v, out) = status_json(home.path(), cwd.path(), &cap);
    assert_eq!(v["schema"], "locus.status.v1");
    assert_eq!(v["pinned"], true);
    assert_eq!(v["frozen"], true);
    assert_eq!(v["seal_ok"], true, "the freeze re-seals the session");
    assert_eq!(v["ok"], false);
    assert!(
        v["frozen_reason"].is_string(),
        "frozen_reason must name the cause: {v}"
    );
    assert_eq!(out.status.code(), Some(2));

    let human = locus(home.path(), cwd.path(), &cap, &["status"]);
    let text = stdout(&human);
    assert!(text.contains("FROZEN"), "{text}");
    assert!(text.contains("session_frozen:"), "{text}");
    assert!(text.contains("re-pin"), "{text}");
    assert_eq!(human.status.code(), Some(2));
}

#[test]
fn tampered_seal_reports_invalid_everywhere_and_exits_unsafe() {
    let (home, cwd, cap) = quickstart();
    let enter = locus(home.path(), cwd.path(), &cap, &["enter", "personal"]);
    assert!(enter.status.success(), "enter: {enter:?}");

    // Corrupt the seal inside the parseable session file: verify must fail
    // closed rather than crash or trust the pin.
    let session_path = home.path().join("sessions/active.json");
    let mut session: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&session_path).unwrap()).unwrap();
    session["seal"] = serde_json::json!("hmac-sha256:tampered");
    std::fs::write(&session_path, serde_json::to_string(&session).unwrap()).unwrap();

    let oneline = locus(home.path(), cwd.path(), &cap, &["status", "--oneline"]);
    assert_eq!(stdout(&oneline).trim(), "invalid");
    assert_eq!(oneline.status.code(), Some(2));

    let (v, out) = status_json(home.path(), cwd.path(), &cap);
    assert_eq!(v["pinned"], true);
    assert_eq!(v["seal_ok"], false);
    assert_eq!(v["ok"], false);
    assert!(
        v["error"].as_str().unwrap_or_default().contains("seal"),
        "invalid pin must name the seal failure: {v}"
    );
    assert!(v["recovery"].is_string(), "invalid pin needs a recovery");
    assert_eq!(out.status.code(), Some(2));

    let human = stdout(&locus(home.path(), cwd.path(), &cap, &["status"]));
    assert!(human.contains("INVALID"), "{human}");
    assert!(human.contains("recover"), "{human}");
}

#[test]
fn namespaced_pin_reports_mode_and_all_aliases() {
    let (home, cwd, cap) = quickstart();
    let pin = locus(
        home.path(),
        cwd.path(),
        &cap,
        &["pin", "--ns", "personal,acme"],
    );
    assert!(pin.status.success(), "pin --ns: {pin:?}");

    // The oneline token is still `primary_alias:tenant` — hook parses stay
    // two-field regardless of namespace count.
    let oneline = locus(home.path(), cwd.path(), &cap, &["status", "--oneline"]);
    assert_eq!(stdout(&oneline).trim(), "personal:personal");
    assert!(oneline.status.success());

    let (v, out) = status_json(home.path(), cwd.path(), &cap);
    assert_eq!(v["pinned"], true);
    assert_eq!(v["mode"], "namespaced");
    assert_eq!(v["binding"], "personal");
    assert_eq!(v["tenant"], "personal");
    assert_eq!(v["namespaces"], serde_json::json!(["personal", "acme"]));
    assert_eq!(v["ok"], true);
    assert!(out.status.success());

    // Human output marks the session and keeps the renewal hint shape.
    let human = stdout(&locus(home.path(), cwd.path(), &cap, &["status"]));
    assert!(human.contains("personal"), "{human}");
    assert!(human.contains("expires"), "{human}");
}

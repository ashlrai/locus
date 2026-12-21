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
    let cap = common::read_cap(home.path()).trim().to_string();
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
    assert!(text.contains("recover  locus enter personal"), "{text}");
    assert_eq!(human.status.code(), Some(2));

    // The JSON names the same fix, and running it verbatim clears the freeze
    // by pinning the binding as it is now (the drifted tenant).
    assert_eq!(v["recovery"], "locus enter personal", "{v}");
    assert_recovery_heals(home.path(), cwd.path(), &cap, &v, "personal:drifted");
}

/// Run the `recovery` command from `status --json` word for word, then expect
/// a healthy pin with the given `--oneline` token.
fn assert_recovery_heals(home: &Path, cwd: &Path, cap: &str, v: &serde_json::Value, token: &str) {
    let recovery = v["recovery"].as_str().expect("recovery command");
    let words: Vec<&str> = recovery.split_whitespace().collect();
    assert_eq!(words[0], "locus", "{recovery}");
    let fixed = locus(home, cwd, cap, &words[1..]);
    assert!(fixed.status.success(), "{recovery}: {fixed:?}");
    let oneline = locus(home, cwd, cap, &["status", "--oneline"]);
    assert_eq!(stdout(&oneline).trim(), token);
    assert!(oneline.status.success());
}

#[test]
fn frozen_namespaced_pin_recovers_by_re_pinning_every_namespace() {
    let (home, cwd, cap) = quickstart();
    let pin = locus(
        home.path(),
        cwd.path(),
        &cap,
        &["pin", "--ns", "personal,acme"],
    );
    assert!(pin.status.success(), "pin --ns: {pin:?}");

    // Drift in a secondary namespace freezes the whole pin.
    let acme = home.path().join("bindings/acme.toml");
    let raw = std::fs::read_to_string(&acme).unwrap();
    assert!(raw.contains("env:LOCUS_GH_TOKEN_ACME"), "{raw}");
    std::fs::write(
        &acme,
        raw.replace("env:LOCUS_GH_TOKEN_ACME", "env:DRIFTED_ACME"),
    )
    .unwrap();

    let (v, out) = status_json(home.path(), cwd.path(), &cap);
    assert_eq!(v["frozen"], true, "{v}");
    assert_eq!(out.status.code(), Some(2));
    // `locus enter personal` would silently drop the acme namespace.
    assert_eq!(v["recovery"], "locus pin --ns personal,acme", "{v}");
    assert_recovery_heals(home.path(), cwd.path(), &cap, &v, "personal:personal");
    let (v, _) = status_json(home.path(), cwd.path(), &cap);
    assert_eq!(v["namespaces"], serde_json::json!(["personal", "acme"]));
}

#[test]
fn unpinned_status_is_a_success_in_every_format_and_names_require_pin() {
    let (home, cwd, cap) = quickstart();
    let leave = locus(home.path(), cwd.path(), &cap, &["leave"]);
    assert!(leave.status.success(), "leave: {leave:?}");

    for (require_pin, token, human) in [
        (false, "unpinned", "no pin — run `locus enter <alias>`"),
        (
            true,
            "require_pin",
            "no pin — workspace requires one: `locus enter <alias>`",
        ),
    ] {
        let policy = cwd.path().join(".locus.toml");
        if require_pin {
            std::fs::write(&policy, "version = 1\nrequire_pin = true\n").unwrap();
        }
        // The hook reads these tokens on every prompt: exactly one line, exit 0.
        let oneline = locus(home.path(), cwd.path(), &cap, &["status", "--oneline"]);
        assert_eq!(stdout(&oneline), format!("{token}\n"));
        assert!(oneline.status.success());

        let (v, out) = status_json(home.path(), cwd.path(), &cap);
        assert_eq!(
            v,
            serde_json::json!({
                "schema": "locus.status.v1",
                "pinned": false,
                "require_pin": require_pin,
            })
        );
        assert!(out.status.success());

        let plain = locus(home.path(), cwd.path(), &cap, &["status"]);
        assert_eq!(stdout(&plain).trim(), human);
        assert!(plain.status.success());

        // A subdirectory inherits the workspace policy.
        let sub = cwd.path().join("nested/deeper");
        std::fs::create_dir_all(&sub).unwrap();
        let nested = locus(home.path(), &sub, &cap, &["status", "--oneline"]);
        assert_eq!(stdout(&nested).trim(), token);
    }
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

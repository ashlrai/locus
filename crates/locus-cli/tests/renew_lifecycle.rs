//! `locus renew`: opt-in via `policy.max_session_lifetime`, extends only the
//! live pin, never past the lifetime cap, and is audited.

use serde_json::Value;
use std::process::{Command, Output};

struct Env {
    home: tempfile::TempDir,
    cwd: tempfile::TempDir,
    cap: String,
}

fn run(e: &Env, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_locus"))
        .args(args)
        .env("LOCUS_HOME", e.home.path())
        .env("LOCUS_CONTROL_CAPABILITY", &e.cap)
        .env("NO_COLOR", "1")
        .current_dir(e.cwd.path())
        .output()
        .expect("locus binary runs")
}

fn setup(max_lifetime: Option<&str>) -> Env {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let qs = Command::new(env!("CARGO_BIN_EXE_locus"))
        .arg("quickstart")
        .env("LOCUS_HOME", home.path())
        .env_remove("LOCUS_CONTROL_CAPABILITY")
        .current_dir(cwd.path())
        .output()
        .unwrap();
    assert!(qs.status.success(), "quickstart failed: {qs:?}");
    let cap = std::fs::read_to_string(home.path().join("control_capability"))
        .unwrap()
        .trim()
        .to_string();
    if let Some(lifetime) = max_lifetime {
        let p = home.path().join("bindings/acme.toml");
        let t = std::fs::read_to_string(&p).unwrap();
        assert!(t.contains("[binding.policy]"));
        let t = t.replace(
            "[binding.policy]",
            &format!("[binding.policy]\nmax_session_lifetime = \"{lifetime}\""),
        );
        std::fs::write(&p, t).unwrap();
    }
    Env { home, cwd, cap }
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn enter(e: &Env, ttl: &str) {
    let o = run(e, &["enter", "acme", "--ttl", ttl]);
    assert!(o.status.success(), "enter failed: {}", text(&o));
}

#[test]
fn renew_is_refused_unless_the_binding_opts_in() {
    let e = setup(None);
    enter(&e, "1h");
    let o = run(&e, &["--json", "renew"]);
    assert!(!o.status.success());
    let msg = text(&o);
    assert!(msg.contains("renew is disabled for 'acme'"), "{msg}");
    assert!(msg.contains("max_session_lifetime"), "{msg}");
}

#[test]
fn renew_without_a_pin_says_how_to_pin() {
    let e = setup(Some("3h"));
    // quickstart leaves a default pin; clear it first.
    assert!(run(&e, &["leave"]).status.success());
    let o = run(&e, &["--json", "renew"]);
    assert!(!o.status.success());
    let msg = text(&o);
    assert!(
        msg.contains("no active pin to renew") && msg.contains("locus enter"),
        "{msg}"
    );
}

#[test]
fn renew_extends_to_the_lifetime_cap_then_refuses_and_audits() {
    let e = setup(Some("3h"));
    enter(&e, "1h");
    let before: Value =
        serde_json::from_slice(&run(&e, &["--json", "status"]).stdout).expect("status json");
    let sid = before["session_id"].clone();

    let o = run(&e, &["--json", "renew"]);
    assert!(o.status.success(), "{}", text(&o));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["renewed"], true);
    assert_eq!(v["binding"], "acme");
    assert_eq!(v["capped_by"], "max_session_lifetime");
    // Same session, longer expiry: renew never changes identity.
    assert_eq!(v["session_id"], sid);
    let secs = v["expires_in_secs"].as_i64().unwrap();
    assert!(
        (3 * 3600 - 120..=3 * 3600).contains(&secs),
        "expires_in_secs={secs}"
    );

    // The status view agrees with what renew reported.
    let after: Value = serde_json::from_slice(&run(&e, &["--json", "status"]).stdout).unwrap();
    assert_eq!(after["session_id"], sid);
    assert_eq!(after["pinned"], true);
    assert_eq!(after["authority_verified"], true);

    // At the cap there is nothing left to extend: fail closed, pin intact.
    let again = run(&e, &["--json", "renew"]);
    assert!(!again.status.success());
    let msg = text(&again);
    assert!(
        msg.contains("human re-pin required") && msg.contains("locus enter acme"),
        "{msg}"
    );
    assert!(
        run(&e, &["whoami"]).status.success(),
        "refused renew must keep the pin"
    );

    let audit = std::fs::read_to_string(e.home.path().join("audit/events.jsonl")).unwrap();
    assert_eq!(audit.matches("session.renew").count(), 1, "{audit}");
}

#[test]
fn renew_dry_run_changes_nothing() {
    let e = setup(Some("3h"));
    enter(&e, "1h");
    let before: Value = serde_json::from_slice(&run(&e, &["--json", "status"]).stdout).unwrap();
    let o = run(&e, &["--dry-run", "renew"]);
    assert!(o.status.success(), "{}", text(&o));
    let after: Value = serde_json::from_slice(&run(&e, &["--json", "status"]).stdout).unwrap();
    assert_eq!(before["expires_at"], after["expires_at"]);
    let audit = std::fs::read_to_string(e.home.path().join("audit/events.jsonl")).unwrap();
    assert!(!audit.contains("session.renew"));
}

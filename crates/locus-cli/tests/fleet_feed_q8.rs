//! End-to-end feed contract with a live, shell-owned authority broker.
#![cfg(unix)]
use serde_json::{json, Value};
use std::process::Command;

fn feed(script: &str) -> Vec<Value> {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let out = Command::new("bash")
        .args(["--noprofile", "--norc", "-e", "-c", script])
        .env("LOCUS_BIN", env!("CARGO_BIN_EXE_locus"))
        .env("LOCUS_HOME", home.path())
        .env("HOME", home.path())
        .env_remove("LOCUS_SESSION_ID")
        .env_remove("LOCUS_CONTROL_CAPABILITY")
        .env_remove("LOCUS_EXECUTOR_CAPABILITY")
        .current_dir(cwd.path())
        .output()
        .unwrap();
    // Do not print captured setup output: it may contain authority material.
    assert!(out.status.success());
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn expected(state: &str) -> Value {
    // Exact allowlist ensures no session seal, capability, credential reference,
    // provider data or arbitrary error string can appear in the feed.
    json!({"schema": "locus.fleet_feed.v1", "kind": "locus_session",
        "state": state, "session_ok": state == "pinned"})
}

#[test]
fn pinned_unpinned_and_tampered_feed_contains_only_health() {
    let values = feed(
        r#"
"$LOCUS_BIN" init --with-samples >/dev/null
"$LOCUS_BIN" fleet-feed
 eval "$("$LOCUS_BIN" hook bash)"
"$LOCUS_BIN" pin personal >/dev/null
"$LOCUS_BIN" fleet-feed --json
(env -u LOCUS_CONTROL_CAPABILITY "$LOCUS_BIN" fleet-feed)
printf '%s' '{"seal":"synthetic-secret-sentinel"}' > "$LOCUS_HOME/sessions/active.json"
"$LOCUS_BIN" fleet-feed
"#,
    );
    assert_eq!(
        values,
        vec![
            expected("unpinned"),
            expected("pinned"),
            expected("unhealthy"),
            expected("unhealthy")
        ]
    );
}

#[test]
fn missing_selected_session_never_falls_back_to_unpinned() {
    let values = feed(
        r#"
"$LOCUS_BIN" init >/dev/null
LOCUS_SESSION_ID=missing "$LOCUS_BIN" fleet-feed
"#,
    );
    assert_eq!(values, vec![expected("unhealthy")]);
}

#[test]
fn expired_pin_is_unhealthy() {
    let values = feed(
        r#"
"$LOCUS_BIN" init --with-samples >/dev/null
 eval "$("$LOCUS_BIN" hook bash)"
sed 's/max_ttl = "12h"/max_ttl = "1s"/' "$LOCUS_HOME/bindings/personal.toml" > "$LOCUS_HOME/short.toml"
mv "$LOCUS_HOME/short.toml" "$LOCUS_HOME/bindings/personal.toml"
"$LOCUS_BIN" pin personal >/dev/null
sleep 2
"$LOCUS_BIN" fleet-feed
"#,
    );
    assert_eq!(values, vec![expected("unhealthy")]);
}

/// Polling is read-only: a home that was never initialized stays empty (no
/// directories, no seal key) and reads as "unpinned", never as a fault.
#[test]
fn uninitialized_observation_creates_nothing() {
    let values = feed(
        r#"
"$LOCUS_BIN" fleet-feed
test -z "$(ls -A "$LOCUS_HOME")"
LOCUS_HOME="$LOCUS_HOME/absent" "$LOCUS_BIN" fleet-feed --dry-run
test ! -e "$LOCUS_HOME/absent"
# A selected session cannot exist in a home that was never initialized.
LOCUS_SESSION_ID=missing "$LOCUS_BIN" fleet-feed
test -z "$(ls -A "$LOCUS_HOME")"
"#,
    );
    assert_eq!(
        values,
        vec![
            expected("unpinned"),
            expected("unpinned"),
            expected("unhealthy")
        ]
    );
}

/// `session_ok` needs the whole chain: the pin, its seal key and its binding.
/// Losing any one is unhealthy, and observing never repairs or rewrites state.
#[test]
fn pin_without_its_binding_or_seal_key_is_unhealthy_and_untouched() {
    let values = feed(
        r#"
"$LOCUS_BIN" init --with-samples >/dev/null
 eval "$("$LOCUS_BIN" hook bash)"
"$LOCUS_BIN" pin personal >/dev/null
cp "$LOCUS_HOME/sessions/active.json" "$HOME/before"
"$LOCUS_BIN" fleet-feed
mv "$LOCUS_HOME/bindings/personal.toml" "$HOME/personal.toml"
"$LOCUS_BIN" fleet-feed
mv "$HOME/personal.toml" "$LOCUS_HOME/bindings/personal.toml"
"$LOCUS_BIN" fleet-feed
mv "$LOCUS_HOME/daemon.key" "$HOME/moved.key"
"$LOCUS_BIN" fleet-feed
# A missing seal key is reported, not replaced with a fresh one.
test ! -e "$LOCUS_HOME/daemon.key"
cmp "$HOME/before" "$LOCUS_HOME/sessions/active.json"
"#,
    );
    assert_eq!(
        values,
        vec![
            expected("pinned"),
            expected("unhealthy"),
            expected("pinned"),
            expected("unhealthy")
        ]
    );
}

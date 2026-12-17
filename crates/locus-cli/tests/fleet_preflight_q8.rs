//! Synthetic credentials and a live shell-owned broker; no upstream calls.
#![cfg(unix)]
use serde_json::{json, Value};
use std::process::Command;

fn observe(script: &str) -> Vec<Value> {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let output = Command::new("bash")
        .args(["--noprofile", "--norc", "-e", "-c", script])
        .env("LOCUS_BIN", env!("CARGO_BIN_EXE_locus"))
        .env("LOCUS_HOME", home.path())
        .env("HOME", home.path())
        .env("SHELL", "/bin/bash")
        .env("LOCUS_GH_TOKEN_PERSONAL", "synthetic-secret-sentinel")
        .env("LOCUS_SUPABASE_PERSONAL", "synthetic-secret-sentinel")
        .env("LOCUS_VERCEL_TOKEN_PERSONAL", "synthetic-secret-sentinel")
        .env_remove("LOCUS_SESSION_ID")
        .env_remove("LOCUS_CONTROL_CAPABILITY")
        .env_remove("LOCUS_EXECUTOR_CAPABILITY")
        .current_dir(cwd.path())
        .output()
        .unwrap();
    assert!(output.status.success()); // Never dump captured authority material.
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("synthetic-secret-sentinel"));
    stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn pinned_unpinned_expired_and_missing_authority() {
    let values = observe(
        r#"
"$LOCUS_BIN" init --with-samples >/dev/null 2>&1
"$LOCUS_BIN" fleet-preflight
 eval "$("$LOCUS_BIN" hook bash)"
mkdir "$HOME/bin"
printf '#!/bin/sh\nexit 99\n' > "$HOME/bin/gh"
chmod +x "$HOME/bin/gh"
export PATH="$HOME/bin:$PATH"
sed 's/max_ttl = "12h"/max_ttl = "3s"/' "$LOCUS_HOME/bindings/personal.toml" > "$HOME/short"
mv "$HOME/short" "$LOCUS_HOME/bindings/personal.toml"
"$LOCUS_BIN" pin personal >/dev/null 2>&1
cp "$LOCUS_HOME/sessions/active.json" "$HOME/before"
"$LOCUS_BIN" fleet-preflight --json
cmp "$HOME/before" "$LOCUS_HOME/sessions/active.json"
env -u LOCUS_CONTROL_CAPABILITY "$LOCUS_BIN" fleet-preflight
env -u LOCUS_GH_TOKEN_PERSONAL "$LOCUS_BIN" fleet-preflight
sleep 4
"$LOCUS_BIN" fleet-preflight
cmp "$HOME/before" "$LOCUS_HOME/sessions/active.json"
"#,
    );
    assert_eq!(values[0]["reason"], "unpinned");
    assert_eq!(
        values[1],
        json!({"schema":"locus.fleet_preflight.v1",
        "exec_ready":true,"reason":"ready","human_command":null})
    );
    assert_eq!(values[2]["exec_ready"], false);
    assert_eq!(values[3]["reason"], "credential_unavailable");
    assert_eq!(values[4]["reason"], "expired");
    assert_eq!(
        values[4]["human_command"],
        "eval \"$(locus hook bash)\"; locus leave --force; locus enter personal"
    );
    for value in values {
        assert_eq!(value.as_object().unwrap().len(), 4);
    }
}

#[test]
fn uninitialized_observation_creates_nothing() {
    let values = observe(
        r#"
"$LOCUS_BIN" fleet-preflight
test ! -e "$LOCUS_HOME/seal.key"
test -z "$(ls -A "$LOCUS_HOME")"
"#,
    );
    assert_eq!(values[0]["reason"], "uninitialized");
    assert_eq!(values[0]["exec_ready"], false);
}

/// Every "not ready" reason past a valid pin names a fix, and the snapshot
/// stays read-only (the sealed session is byte-identical afterwards).
#[test]
fn readiness_gaps_after_a_valid_pin() {
    let values = observe(
        r#"
"$LOCUS_BIN" init --with-samples >/dev/null 2>&1
eval "$("$LOCUS_BIN" hook bash)"
# A selected session id that does not exist is never "unpinned".
LOCUS_SESSION_ID=ses_not_a_real_session "$LOCUS_BIN" fleet-preflight
mkdir "$HOME/bin"
printf '#!/bin/sh\nexit 99\n' > "$HOME/bin/gh"
chmod +x "$HOME/bin/gh"
export PATH="$HOME/bin:$PATH"
"$LOCUS_BIN" pin personal >/dev/null 2>&1
cp "$LOCUS_HOME/sessions/active.json" "$HOME/before"
"$LOCUS_BIN" fleet-preflight
# gh absent from PATH: everything else is ready.
env PATH="$HOME/no-such-dir" "$LOCUS_BIN" fleet-preflight
cmp "$HOME/before" "$LOCUS_HOME/sessions/active.json"
# Binding edited after the pin: runtime no longer matches the seal.
sed 's/personal_ref_replace_me/personal_ref_edited/' "$LOCUS_HOME/bindings/personal.toml" > "$HOME/edited"
cp "$LOCUS_HOME/bindings/personal.toml" "$HOME/original"
mv "$HOME/edited" "$LOCUS_HOME/bindings/personal.toml"
"$LOCUS_BIN" fleet-preflight
mv "$HOME/original" "$LOCUS_HOME/bindings/personal.toml"
# A binding with no gh-backed provider cannot satisfy the exec gate.
"$LOCUS_BIN" leave --force >/dev/null 2>&1
cat > "$LOCUS_HOME/bindings/nogh.toml" <<'TOML'
[binding]
id = "bnd_nogh"
alias = "nogh"
tenant = "personal"

[binding.policy]
default = "allow"
max_ttl = "1h"

[[binding.providers]]
provider = "supabase"
account = "personal"
credential_ref = "env:LOCUS_SUPABASE_PERSONAL"
scope = { project_ref = "nogh_ref", read_only = true }
TOML
"$LOCUS_BIN" pin nogh >/dev/null 2>&1
cp "$LOCUS_HOME/sessions/active.json" "$HOME/before"
"$LOCUS_BIN" fleet-preflight
# Not the last command on purpose: bash would exec it in place of the shell
# that supervises the pin's broker, and the pin would die with that shell.
cmp "$HOME/before" "$LOCUS_HOME/sessions/active.json"
"#,
    );
    let reasons: Vec<&str> = values
        .iter()
        .map(|v| v["reason"].as_str().unwrap())
        .collect();
    assert_eq!(
        reasons,
        [
            "session_invalid",
            "ready",
            "gh_missing",
            "drift",
            "github_missing"
        ]
    );
    assert_eq!(values[2]["human_command"], "locus doctor");
    assert_eq!(values[4]["human_command"], "locus doctor");
    for value in &values {
        assert_eq!(value["schema"], "locus.fleet_preflight.v1");
        assert_eq!(value["exec_ready"], value["reason"] == "ready");
        assert_eq!(value.as_object().unwrap().len(), 4);
        if value["reason"] != "ready" {
            let fix = value["human_command"].as_str().unwrap();
            assert!(
                fix.starts_with("locus ") || fix.starts_with("eval "),
                "{fix}"
            );
        }
    }
    // Recovery for a stale/invalid selection re-pins the named binding.
    let drift_fix = values[3]["human_command"].as_str().unwrap();
    assert!(drift_fix.contains("personal"), "{drift_fix}");
}

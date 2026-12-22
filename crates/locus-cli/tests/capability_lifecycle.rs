//! Real-run contracts for `locus capability status | persist | unpersist`.
//! Only `--dry-run` plans and error text were covered before; these pin the
//! posture matrix, the 0600 file, idempotence and the "never print the
//! value, except the one export line `unpersist` owes the operator" rule.

use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;
use common::{stderr, stdout};

const CAP_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CAP_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Env {
    root: tempfile::TempDir,
    cap: Option<String>,
}

impl Env {
    fn bare() -> Self {
        let env = Self {
            root: tempfile::tempdir().unwrap(),
            cap: None,
        };
        std::fs::create_dir_all(env.cwd()).unwrap();
        env
    }

    /// Quickstart (persists a capability), then pin so control commands pass
    /// the supervised-broker boundary.
    fn pinned() -> Self {
        let mut env = Self::bare();
        let qs = env.run(&["quickstart"]);
        assert!(qs.status.success(), "quickstart: {}", stderr(&qs));
        env.cap = Some(common::read_cap(env.home()).trim().to_string());
        let enter = env.run(&["enter", "personal", "--force"]);
        assert!(enter.status.success(), "enter: {}", stderr(&enter));
        env
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("locus")
    }

    fn cwd(&self) -> PathBuf {
        self.root.path().join("work")
    }

    fn file(&self) -> PathBuf {
        locus_core::control_capability_file(&self.home())
    }

    fn run_with(&self, cap: Option<&str>, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_locus"));
        cmd.args(args)
            .env("LOCUS_HOME", self.home())
            .env("HOME", self.root.path())
            .env("NO_COLOR", "1")
            .env_remove("LOCUS_SESSION_ID")
            .env_remove("LOCUS_CONTROL_CAPABILITY")
            .env_remove("LOCUS_EXECUTOR_CAPABILITY")
            .env_remove("LOCUS_NON_INTERACTIVE")
            .current_dir(self.cwd());
        if let Some(cap) = cap {
            cmd.env("LOCUS_CONTROL_CAPABILITY", cap);
        }
        cmd.output().expect("locus binary runs")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with(self.cap.as_deref(), args)
    }

    fn status(&self, cap: Option<&str>) -> Value {
        let out = self.run_with(cap, &["--json", "capability", "status"]);
        assert!(out.status.success(), "status: {}", stderr(&out));
        serde_json::from_slice(&out.stdout).expect("status is JSON")
    }

    fn write_file(&self, body: &str, mode: u32) {
        std::fs::create_dir_all(self.home()).unwrap();
        std::fs::write(self.file(), body).unwrap();
        std::fs::set_permissions(self.file(), std::fs::Permissions::from_mode(mode)).unwrap();
    }
}

#[test]
fn status_reports_every_posture_and_never_prints_the_value() {
    let env = Env::bare();

    let v = env.status(None);
    assert_eq!(v["schema"], "locus.capability.status.v1");
    assert_eq!(v["posture"], "absent");
    assert_eq!(v["persisted"], false);
    assert_eq!(v["matches_persisted"], Value::Null);

    let v = env.status(Some(CAP_A));
    assert_eq!(v["posture"], "env-only");
    assert_eq!(v["env_valid"], true);

    // A malformed env value is present-but-invalid and grants no posture.
    let v = env.status(Some("not-hex"));
    assert_eq!(v["posture"], "absent");
    assert_eq!(v["env_present"], true);
    assert_eq!(v["env_valid"], false);

    env.write_file(&format!("{CAP_A}\n"), 0o600);
    let v = env.status(None);
    assert_eq!(v["posture"], "persisted");
    assert_eq!(v["persisted_valid"], true);
    assert_eq!(v["persisted_permissions_ok"], true);

    let v = env.status(Some(CAP_A));
    assert_eq!(v["posture"], "env+persisted");
    assert_eq!(v["matches_persisted"], true);

    let v = env.status(Some(CAP_B));
    assert_eq!(v["posture"], "env+persisted");
    assert_eq!(v["matches_persisted"], false);

    env.write_file(&format!("{CAP_A}\n"), 0o644);
    let v = env.status(None);
    assert_eq!(v["persisted_permissions_ok"], false);
    let human = env.run_with(None, &["capability", "status"]);
    assert!(
        stdout(&human).contains("chmod 600"),
        "loose permissions must name the fix: {}",
        stdout(&human)
    );

    // No rendering of status — JSON or human — may carry either value.
    for cap in [None, Some(CAP_A), Some(CAP_B)] {
        for args in [
            &["capability", "status"][..],
            &["--json", "capability", "status"],
        ] {
            let out = env.run_with(cap, args);
            let all = format!("{}{}", stdout(&out), stderr(&out));
            assert!(!all.contains(CAP_A) && !all.contains(CAP_B), "{args:?}");
        }
    }
}

#[test]
fn unpersist_then_persist_round_trips_the_operator_capability() {
    let env = Env::pinned();
    let cap = env.cap.clone().unwrap();
    assert!(env.file().exists(), "quickstart persists the capability");

    // Persisting what is already persisted is an idempotent success.
    let again = env.run(&["--json", "capability", "persist"]);
    assert!(again.status.success(), "{}", stderr(&again));
    assert_eq!(std::fs::read_to_string(env.file()).unwrap().trim(), cap);

    // Unpersist removes the file and hands the value back exactly once, as
    // an export line, because live shells then hold the only copies.
    let out = env.run(&["--json", "capability", "unpersist"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["removed"], true);
    assert_eq!(
        v["export_line"],
        format!("export LOCUS_CONTROL_CAPABILITY=\"{cap}\"")
    );
    assert!(!env.file().exists());
    assert_eq!(env.status(Some(&cap))["posture"], "env-only");

    // A second unpersist is a no-op, not an error, and has nothing to print.
    let out = env.run(&["--json", "capability", "unpersist"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["removed"], false);
    assert_eq!(v["export_line"], Value::Null);
    assert!(!stdout(&out).contains(&cap));

    // Persist writes this shell's capability back, owner-only.
    let out = env.run(&["--json", "capability", "persist"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(std::fs::read_to_string(env.file()).unwrap().trim(), cap);
    let v = env.status(Some(&cap));
    assert_eq!(v["posture"], "env+persisted");
    assert_eq!(v["persisted_permissions_ok"], true);
    assert!(
        !stdout(&out).contains(&cap),
        "persist must not echo the value"
    );
}

#[test]
fn persist_adopts_the_first_capability_and_never_replaces_it() {
    let env = Env::bare();
    // No env capability at all: nothing to persist, nothing written.
    let out = env.run_with(None, &["capability", "persist"]);
    assert!(!out.status.success());
    assert!(!env.file().exists());

    // A store with no capability yet may adopt this shell's, owner-only.
    let out = env.run_with(Some(CAP_A), &["capability", "persist"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        !stdout(&out).contains(CAP_A),
        "persist must not echo the value"
    );
    let mode = std::fs::metadata(env.file()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    // A different capability is refused and the persisted one survives.
    let out = env.run_with(Some(CAP_B), &["capability", "persist"]);
    assert!(!out.status.success());
    let all = format!("{}{}", stdout(&out), stderr(&out));
    assert!(!all.contains(CAP_A) && !all.contains(CAP_B));
    assert_eq!(std::fs::read_to_string(env.file()).unwrap().trim(), CAP_A);
}

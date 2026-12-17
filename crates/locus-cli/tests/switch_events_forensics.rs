//! Behavior contracts for three daily-use commands that had no real-run CLI
//! coverage (only `--dry-run` / help checks):
//!
//! - `locus switch ALIAS` — leave-if-pinned + enter; refusals happen *before*
//!   the current pin is dropped.
//! - `locus events` — read the local audit tail with `--last/--op/--binding`.
//! - `locus forensics export` — shareable pack per docs/observability.md:
//!   output targets, `--binding` / `--last` filters, and no secret material.
//!
//! Every run uses a temporary `LOCUS_HOME` + `HOME`; the control capability is
//! read in-process and never printed (assert messages never echo pack bodies
//! that are checked for it).

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;
use common::{stderr, stdout};

struct Env {
    root: tempfile::TempDir,
    cap: Option<String>,
}

impl Env {
    /// Empty home: no init, no pin (audit-only commands).
    fn bare() -> Self {
        let env = Self {
            root: tempfile::tempdir().unwrap(),
            cap: None,
        };
        std::fs::create_dir_all(env.cwd()).unwrap();
        env
    }

    /// `quickstart` (samples + persisted capability), then `enter personal`.
    /// This test process supervises the pin, so later invocations can verify it.
    fn pinned_personal() -> Self {
        let mut env = Self::bare();
        let qs = env.run(&["quickstart"]);
        assert!(qs.status.success(), "quickstart: {}", stderr(&qs));
        let cap = std::fs::read_to_string(env.home().join("control_capability"))
            .expect("quickstart persists the control capability");
        env.cap = Some(cap.trim().to_string());
        let enter = env.run(&["enter", "personal", "--force"]);
        assert!(enter.status.success(), "enter personal: {}", stderr(&enter));
        env
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("locus")
    }

    fn cwd(&self) -> PathBuf {
        self.root.path().join("work")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(&self.cwd(), args)
    }

    fn run_in(&self, cwd: &Path, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_locus"));
        cmd.args(args)
            .env("LOCUS_HOME", self.home())
            .env("HOME", self.root.path())
            .env("NO_COLOR", "1")
            .env_remove("LOCUS_SESSION_ID")
            .env_remove("LOCUS_CONTROL_CAPABILITY")
            .env_remove("LOCUS_EXECUTOR_CAPABILITY")
            .env_remove("LOCUS_AUDIT_WEBHOOK_URL")
            .env_remove("LOCUS_NON_INTERACTIVE")
            .current_dir(cwd);
        if let Some(cap) = &self.cap {
            cmd.env("LOCUS_CONTROL_CAPABILITY", cap);
        }
        cmd.output().expect("locus binary runs")
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{args:?} stdout is not JSON ({e}): {}", stdout(&out)))
    }

    /// Active pin alias via `whoami --json`, or `None` when unpinned.
    fn pinned_alias(&self) -> Option<String> {
        let out = self.run(&["--json", "whoami"]);
        if !out.status.success() {
            return None;
        }
        let v: Value = serde_json::from_slice(&out.stdout).ok()?;
        v.get("binding")
            .or_else(|| v.get("binding_alias"))
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    fn audit_path(&self) -> PathBuf {
        self.home().join("audit").join("events.jsonl")
    }

    fn append_audit(&self, events: &[Value]) {
        use std::io::Write;
        std::fs::create_dir_all(self.audit_path().parent().unwrap()).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.audit_path())
            .unwrap();
        for e in events {
            writeln!(f, "{e}").unwrap();
        }
    }

    fn audit_ops(&self) -> Vec<String> {
        std::fs::read_to_string(self.audit_path())
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|v| v["op"].as_str().map(str::to_string))
            .collect()
    }
}

fn ev(ts: &str, op: &str, binding: &str, detail: Value) -> Value {
    json!({"ts": ts, "op": op, "binding": binding, "detail": detail})
}

// ─────────────────────────────── switch ───────────────────────────────

#[test]
fn switch_moves_the_pin_and_reports_from_and_to() {
    let env = Env::pinned_personal();
    assert_eq!(env.pinned_alias().as_deref(), Some("personal"));
    let before = env.audit_ops().len();

    let v = env.json(&["--json", "switch", "acme"]);
    assert_eq!(v["switched"], true, "{v}");
    assert_eq!(v["from"], "personal", "{v}");
    assert_eq!(v["binding"], "acme", "{v}");
    let tenant = v["tenant"].as_str().expect("tenant");
    assert_eq!(v["prompt"], format!("[locus:acme:{tenant}]"), "{v}");
    assert!(v["session_id"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(v["expires_in_secs"].as_i64().is_some_and(|s| s > 0), "{v}");
    assert!(v["providers"].as_u64().is_some(), "{v}");
    assert_eq!(env.pinned_alias().as_deref(), Some("acme"));

    // Audits through the normal leave + pin operations, in that order.
    let new_ops = env.audit_ops().split_off(before);
    let leave = new_ops.iter().position(|o| o == "session.leave");
    let pin = new_ops.iter().position(|o| o == "session.pin");
    assert!(
        matches!((leave, pin), (Some(l), Some(p)) if l < p),
        "expected session.leave then session.pin, got {new_ops:?}"
    );
}

#[test]
fn switch_from_unpinned_enters_with_no_previous_pin() {
    let env = Env::pinned_personal();
    let leave = env.run(&["leave"]);
    assert!(leave.status.success(), "leave: {}", stderr(&leave));
    assert_eq!(env.pinned_alias(), None);

    let human = env.run(&["switch", "acme"]);
    assert!(human.status.success(), "switch: {}", stderr(&human));
    let out = stdout(&human);
    assert!(out.contains("no previous pin"), "{out}");
    assert!(out.contains("[locus:acme:"), "{out}");
    assert_eq!(env.pinned_alias().as_deref(), Some("acme"));

    // Switching again names the previous pin, even when it is the same alias.
    let v = env.json(&["--json", "switch", "acme"]);
    assert_eq!(v["from"], "acme", "{v}");
    assert_eq!(v["binding"], "acme", "{v}");
}

#[test]
fn switch_refusals_keep_the_current_pin() {
    let env = Env::pinned_personal();
    let session_before = env.json(&["--json", "whoami"]);

    // Unknown alias: refused with suggestions, pin untouched.
    let unknown = env.run(&["switch", "acmee"]);
    assert!(!unknown.status.success());
    assert!(
        stderr(&unknown).contains("acme"),
        "unknown alias should suggest the near match: {}",
        stderr(&unknown)
    );

    // Bad --ttl: parsed before leaving, so the pin survives.
    let bad_ttl = env.run(&["switch", "acme", "--ttl", "5s"]);
    assert!(!bad_ttl.status.success(), "a 5s ttl is below the 1m floor");

    // Workspace allowlist: a directory that only allows `personal` refuses
    // `acme` without --force.
    let ws = env.root.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        ws.join(".locus.toml"),
        "default_binding = \"personal\"\nallowed_bindings = [\"personal\"]\n",
    )
    .unwrap();
    let outside = env.run_in(&ws, &["switch", "acme"]);
    assert!(
        !outside.status.success(),
        "allowlist must refuse acme: {}",
        stdout(&outside)
    );

    let session_after = env.json(&["--json", "whoami"]);
    assert_eq!(env.pinned_alias().as_deref(), Some("personal"));
    assert_eq!(
        session_before["session_id"], session_after["session_id"],
        "a refused switch must not replace the session"
    );

    // --force is the documented escape hatch for the allowlist.
    let forced = env.run_in(&ws, &["switch", "acme", "--force"]);
    assert!(
        forced.status.success(),
        "switch --force: {}",
        stderr(&forced)
    );
    assert_eq!(env.pinned_alias().as_deref(), Some("acme"));
}

#[test]
fn switch_without_the_control_capability_is_refused() {
    let mut env = Env::pinned_personal();
    let cap = env.cap.take();
    let out = env.run(&["switch", "acme"]);
    assert!(!out.status.success(), "switch must need the capability");
    env.cap = cap;
    assert_eq!(env.pinned_alias().as_deref(), Some("personal"));
}

// ─────────────────────────────── events ───────────────────────────────

fn seeded_events_env() -> Env {
    let env = Env::bare();
    env.append_audit(&[
        ev(
            "2026-08-09T10:00:00Z",
            "session.pin",
            "acme",
            json!({"n": 1}),
        ),
        ev(
            "2026-08-09T11:00:00Z",
            "mcp.scope_freeze",
            "acme",
            json!({"n": 2}),
        ),
        ev("2026-08-09T12:00:00Z", "session.leave", "acme", Value::Null),
        ev(
            "2026-08-09T13:00:00Z",
            "session.pin",
            "personal",
            json!({"n": 4}),
        ),
        ev(
            "2026-08-09T14:00:00Z",
            "binding.save",
            "personal",
            Value::Null,
        ),
    ]);
    env
}

fn tss(v: &Value) -> Vec<&str> {
    v.as_array()
        .expect("events --json is an array")
        .iter()
        .map(|e| e["ts"].as_str().unwrap())
        .collect()
}

#[test]
fn events_json_returns_the_newest_tail_oldest_first() {
    let env = seeded_events_env();
    let all = env.json(&["--json", "events"]);
    assert_eq!(tss(&all).len(), 5);
    assert_eq!(tss(&all)[0], "2026-08-09T10:00:00Z");

    for flag in ["--last", "--limit"] {
        let tail = env.json(&["--json", "events", flag, "2"]);
        assert_eq!(
            tss(&tail),
            ["2026-08-09T13:00:00Z", "2026-08-09T14:00:00Z"],
            "{flag} 2 keeps the newest two in log order"
        );
    }
}

#[test]
fn events_filters_by_op_substring_and_exact_binding() {
    let env = seeded_events_env();

    let pins = env.json(&["--json", "events", "--op", "session.pin"]);
    assert_eq!(tss(&pins), ["2026-08-09T10:00:00Z", "2026-08-09T13:00:00Z"]);
    let freezes = env.json(&["--json", "events", "--op", "scope_freeze"]);
    assert_eq!(tss(&freezes), ["2026-08-09T11:00:00Z"], "substring match");

    let acme = env.json(&["--json", "events", "--binding", "acme"]);
    assert_eq!(tss(&acme).len(), 3);
    let partial = env.json(&["--json", "events", "--binding", "acm"]);
    assert!(tss(&partial).is_empty(), "binding is exact, not substring");

    // Filters compose, then --last applies to the filtered set.
    let both = env.json(&[
        "--json",
        "events",
        "--op",
        "session",
        "--binding",
        "acme",
        "--last",
        "1",
    ]);
    assert_eq!(tss(&both), ["2026-08-09T12:00:00Z"]);
}

#[test]
fn events_with_no_match_names_what_the_log_holds() {
    let env = seeded_events_env();
    let out = env.run(&["events", "--binding", "acmee"]);
    assert!(out.status.success(), "an empty result is not an error");
    let text = stdout(&out);
    assert!(
        text.contains("no audit events matching binding=acmee"),
        "{text}"
    );
    assert!(
        text.contains("bindings in the log: acme, personal"),
        "{text}"
    );

    let out = env.run(&["events", "--op", "pinn"]);
    let text = stdout(&out);
    assert!(text.contains("ops in the log:"), "{text}");
    assert!(text.contains("session.pin"), "{text}");
}

#[test]
fn events_on_an_empty_home_is_an_empty_list() {
    let env = Env::bare();
    let v = env.json(&["--json", "events"]);
    assert_eq!(v, json!([]));
    let out = env.run(&["events"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("no audit events"), "{}", stdout(&out));
}

// ────────────────────────────── forensics ─────────────────────────────

/// Canary planted in audit detail: free-form detail must never survive export.
const CANARY: &str = "LOCUS_TEST_CANARY_value_7f3a9c";

fn forensics_env() -> Env {
    let env = Env::pinned_personal();
    let now = chrono::Utc::now();
    let ts = |mins: i64| (now - chrono::Duration::minutes(mins)).to_rfc3339();
    env.append_audit(&[
        ev(&ts(3), "mcp.scope_freeze", "acme", json!({"arg": CANARY})),
        ev(&ts(2), "tool.call", "acme", json!({"note": CANARY})),
        ev(&ts(1), "tool.call", "personal", json!({CANARY: true})),
    ]);
    env
}

fn assert_no_secrets(env: &Env, body: &str, what: &str) {
    assert!(!body.contains(CANARY), "{what}: audit detail canary leaked");
    let cap = env.cap.as_deref().unwrap();
    assert!(!body.contains(cap), "{what}: control capability leaked");
}

fn assert_details_redacted(events: &Value, what: &str) {
    for e in events.as_array().unwrap() {
        if let Some(d) = e.get("detail").filter(|d| !d.is_null()) {
            assert_eq!(d["redacted"], true, "{what}: detail not redacted");
            assert!(d["bytes"].as_u64().is_some(), "{what}: missing byte count");
            assert_eq!(d.as_object().unwrap().len(), 2, "{what}: extra detail keys");
        }
    }
}

#[test]
fn forensics_json_without_out_prints_the_full_pack_and_writes_nothing() {
    let env = forensics_env();
    let out = env.run(&["--json", "forensics", "export"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let body = stdout(&out);
    assert_no_secrets(&env, &body, "stdout pack");
    let pack: Value = serde_json::from_str(&body).expect("pack JSON");
    for k in [
        "pack_version",
        "locus_version",
        "exported_at",
        "home",
        "bindings",
        "audit_events",
        "audit_event_count",
        "doctor",
        "pending_approvals",
        "near_miss",
        "chain_tip",
    ] {
        assert!(pack.get(k).is_some(), "missing key {k}");
    }

    assert_eq!(pack["pack_version"], 1);
    assert_eq!(pack["pin"]["binding_alias"], "personal");
    assert_eq!(pack["pin"]["seal_ok"], true);
    assert!(pack.get("filter_binding").is_none());
    assert_eq!(
        pack["audit_event_count"].as_u64().unwrap() as usize,
        pack["audit_events"].as_array().unwrap().len()
    );
    assert_details_redacted(&pack["audit_events"], "audit_events");
    assert_details_redacted(&pack["doctor"]["audit"]["last"], "doctor.audit.last");
    // Planted scope_freeze is within 24h: counted as a near miss.
    assert!(pack["near_miss"]["scope_freeze"].as_u64().unwrap() >= 1);
    assert_eq!(pack["chain_tip"]["available"], true);

    assert!(
        !env.cwd().join("pack.json").exists(),
        "--json with no --out must not write pack.json"
    );
}

#[test]
fn forensics_default_writes_pack_json_in_the_working_directory() {
    let env = forensics_env();
    let out = env.run(&["forensics", "export"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("wrote pack.json"), "{}", stdout(&out));

    let body = std::fs::read_to_string(env.cwd().join("pack.json")).expect("pack.json written");
    assert_no_secrets(&env, &body, "pack.json");
    let pack: Value = serde_json::from_str(&body).unwrap();
    for k in [
        "pack_version",
        "locus_version",
        "exported_at",
        "home",
        "bindings",
        "audit_events",
        "audit_event_count",
        "doctor",
        "pending_approvals",
        "near_miss",
        "chain_tip",
    ] {
        assert!(pack.get(k).is_some(), "missing key {k}");
    }
}

#[test]
fn forensics_json_with_out_writes_the_pack_and_prints_a_summary() {
    let env = forensics_env();
    let target = env.root.path().join("nested").join("dir").join("p.json");
    let out = env.run(&[
        "--json",
        "forensics",
        "export",
        "--out",
        target.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let summary: Value = serde_json::from_slice(&out.stdout).expect("one-line summary");
    assert_eq!(summary["ok"], true);
    assert_eq!(summary["path"], target.display().to_string());
    assert_eq!(summary["pack_version"], 1);
    for k in ["near_miss_count", "audit_event_count", "verdict"] {
        assert!(summary.get(k).is_some(), "summary missing {k}: {summary}");
    }

    let pack: Value =
        serde_json::from_str(&std::fs::read_to_string(&target).expect("missing parents created"))
            .unwrap();
    assert_eq!(pack["audit_event_count"], summary["audit_event_count"]);
}

#[test]
fn forensics_binding_and_last_filters_slice_the_pack() {
    let env = forensics_env();
    let pack = env.json(&["--json", "forensics", "export", "--binding", "acme"]);
    assert_eq!(pack["filter_binding"], "acme");

    let aliases: Vec<&str> = pack["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["alias"].as_str().unwrap())
        .collect();
    assert_eq!(aliases, ["acme"]);

    let events = pack["audit_events"].as_array().unwrap();
    assert!(
        events.len() >= 2,
        "both planted acme events: {}",
        events.len()
    );
    assert!(events.iter().all(|e| e["binding"] == "acme"));
    assert!(pack["pending_approvals"]
        .as_array()
        .unwrap()
        .iter()
        .all(|a| a["binding"] == "acme"));
    assert_eq!(pack["near_miss"]["scope_freeze"], 1);

    let last = env.json(&["--json", "forensics", "export", "--last", "1"]);
    let tail = last["audit_events"].as_array().unwrap();
    assert_eq!(tail.len(), 1);
    assert_eq!(last["audit_event_count"], 1);
    // Newest event in the log; the chain tip still covers the whole log.
    assert_eq!(tail[0]["ts"], last["chain_tip"]["last_event_ts"]);
    assert!(last["chain_tip"]["event_count"].as_u64().unwrap() > 1);
}

#[test]
fn forensics_after_leave_has_no_pin() {
    let env = forensics_env();
    let leave = env.run(&["leave"]);
    assert!(leave.status.success(), "leave: {}", stderr(&leave));
    let pack = env.json(&["--json", "forensics", "export"]);
    assert!(pack.get("pin").is_none(), "unpinned pack must omit pin");
}

//! `locus watch --once`: the hub heartbeat, driven through the real binary.
//!
//! Contracts pinned here (help text of `locus watch` + docs/hub-integration.md):
//! - `--json` prints exactly one `locus.watch.v1` NDJSON object per tick;
//! - unpinned `--once` exits 0 (nothing was expected), `--require-ok` fails
//!   closed;
//! - with a pin, the exit status follows `session_ok` exactly;
//! - binding drift freezes the pin, reports `frozen`/`re_pin` and fails;
//! - every tick is audited as `watch.tick`.
//!
//! Assertions never depend on whether Phantom is installed on the host: the
//! doctor verdict may be SAFE or WARN, but the exit status must agree with
//! the `session_ok` the same tick reported.

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;
use common::stderr;
use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Output};

struct Env {
    root: tempfile::TempDir,
    cap: String,
}

impl Env {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("project")).unwrap();
        let mut env = Self {
            root,
            cap: String::new(),
        };
        let out = env.run(&["init", "--with-samples"]);
        assert!(out.status.success(), "{}", stderr(&out));
        env.cap = std::fs::read_to_string(env.home().join("control_capability"))
            .unwrap()
            .trim()
            .to_owned();
        env
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_locus"));
        cmd.args(args)
            .current_dir(self.root.path().join("project"))
            .env("HOME", self.root.path())
            .env("LOCUS_HOME", self.home())
            .env("NO_COLOR", "1")
            .env_remove("LOCUS_SESSION_ID")
            .env_remove("LOCUS_CONTROL_CAPABILITY");
        if !self.cap.is_empty() {
            cmd.env("LOCUS_CONTROL_CAPABILITY", &self.cap);
        }
        cmd.output().expect("locus runs")
    }

    /// One `watch --once --json` tick: (exit success, the tick object).
    fn tick(&self) -> (bool, Value) {
        let out = self.run(&["watch", "--once", "--json"]);
        let text = String::from_utf8(out.stdout).unwrap();
        let mut lines = text.lines();
        let tick: Value = serde_json::from_str(lines.next().expect("one tick")).unwrap();
        assert_eq!(tick["schema"], "locus.watch.v1", "{text}");
        assert_eq!(tick["kind"], "watch", "{text}");
        for key in ["session_ok", "pinned", "frozen"] {
            assert!(tick[key].is_boolean(), "{key}: {text}");
        }
        assert!(tick["doctor_verdict"].is_string() && tick["safe_next"].is_string());
        // A failing tick is followed only by the `locus.error.v1` document.
        if let Some(rest) = lines.next() {
            assert!(!out.status.success(), "extra stdout on success: {text}");
            let err: Value = serde_json::from_str(rest).unwrap();
            assert_eq!(err["schema"], "locus.error.v1");
            assert!(lines.next().is_none(), "{text}");
        }
        (out.status.success(), tick)
    }

    fn watch_ticks(&self) -> usize {
        std::fs::read_to_string(self.home().join("audit/events.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|e| e["op"] == "watch.tick")
            .count()
    }
}

#[test]
fn unpinned_once_succeeds_but_require_ok_fails_closed() {
    let env = Env::new();
    let (ok, tick) = env.tick();
    assert!(ok, "unpinned --once is not a failure: {tick}");
    assert_eq!(tick["pinned"], false);
    assert_eq!(tick["frozen"], false);
    assert_eq!(tick["session_ok"], false);
    assert_eq!(tick["safe_next"], "enter");
    assert!(tick.get("whoami").is_none(), "{tick}");

    let out = env.run(&["watch", "--once", "--require-ok"]);
    assert!(!out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("not_ok"), "{text}");
    assert!(text.contains("next  enter"), "{text}");
    assert!(
        stderr(&out).contains("session_ok=false"),
        "{}",
        stderr(&out)
    );
    // `--require-ok` without `--once` must still stop on the first bad tick
    // (a hung loop here would time the test out).
    let out = env.run(&["watch", "--require-ok", "--interval", "1s", "--json"]);
    assert!(!out.status.success());
    assert_eq!(env.watch_ticks(), 3, "every tick is audited");
}

#[test]
fn pinned_tick_reports_identity_and_exit_follows_session_ok() {
    let env = Env::new();
    let pin = env.run(&["pin", "personal"]);
    assert!(pin.status.success(), "{}", stderr(&pin));

    let (ok, tick) = env.tick();
    assert_eq!(tick["pinned"], true, "{tick}");
    assert_eq!(tick["frozen"], false, "{tick}");
    assert_eq!(tick["whoami"], "personal", "{tick}");
    assert_eq!(tick["safe_next"], "ready", "{tick}");
    assert_eq!(
        ok,
        tick["session_ok"] == true,
        "a pinned --once tick exits 0 exactly when session_ok: {tick}"
    );
    if !ok {
        // Not ok with a ready pin can only come from doctor; the human
        // heartbeat must say which findings, not just "not ok".
        let out = env.run(&["watch", "--once"]);
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("why   doctor="), "{text}");
    }
}

#[test]
fn binding_drift_freezes_the_pin_and_fails_the_tick() {
    let env = Env::new();
    assert!(env.run(&["pin", "personal"]).status.success());
    let path = env.home().join("bindings/personal.toml");
    let original = std::fs::read_to_string(&path).unwrap();
    let drifted = original.replacen("account = \"", "account = \"drifted-", 1);
    assert_ne!(original, drifted, "fixture must change a scoped field");
    std::fs::write(&path, drifted).unwrap();

    let (ok, tick) = env.tick();
    assert!(!ok, "drift must fail the heartbeat: {tick}");
    assert_eq!(tick["frozen"], true, "{tick}");
    assert_eq!(tick["session_ok"], false, "{tick}");
    assert_eq!(tick["safe_next"], "re_pin", "{tick}");
    assert_eq!(tick["doctor_verdict"], "UNSAFE", "{tick}");

    // The freeze is persisted, not just reported: status agrees, and the
    // human heartbeat flags it.
    let status = env.run(&["status", "--oneline"]);
    assert_eq!(String::from_utf8_lossy(&status.stdout).trim(), "frozen");
    let out = env.run(&["watch", "--once"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("FROZEN"));

    // Restoring the file does not silently thaw the pin.
    std::fs::write(&path, original).unwrap();
    let (ok, tick) = env.tick();
    assert!(!ok && tick["frozen"] == true, "{tick}");
}

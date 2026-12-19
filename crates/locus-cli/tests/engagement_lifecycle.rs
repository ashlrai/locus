//! `locus engagement init` / `close` end to end: what a user gets on disk,
//! what is refused, and that closing keeps its first timestamp and audit slice.
#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;

use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output};

struct Env {
    home: tempfile::TempDir,
    cwd: tempfile::TempDir,
    cap: String,
}

fn run(env: &Env, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_locus"))
        .args(args)
        .env("LOCUS_HOME", env.home.path())
        .env("LOCUS_CONTROL_CAPABILITY", &env.cap)
        .env("NO_COLOR", "1")
        .current_dir(env.cwd.path())
        .output()
        .expect("locus binary runs")
}

fn setup() -> Env {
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
    let cap = common::read_cap(home.path()).trim().to_string();
    Env { home, cwd, cap }
}

fn json(o: &Output) -> Value {
    assert!(o.status.success(), "command failed: {o:?}");
    serde_json::from_slice(&o.stdout).expect("stdout is JSON")
}

fn err(o: &Output) -> String {
    assert!(!o.status.success(), "expected failure: {o:?}");
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn meta(home: &Path, alias: &str) -> Value {
    let p = home.join("engagements").join(format!("{alias}.json"));
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

#[test]
fn init_writes_refs_only_binding_workspace_and_readme() {
    let e = setup();
    let out = json(&run(
        &e,
        &[
            "--json",
            "engagement",
            "init",
            "zeta",
            "--tenant",
            "zeta-co",
            "--workspace",
        ],
    ));
    assert_eq!(out["alias"], "zeta");
    assert_eq!(out["tenant"], "zeta-co");

    let binding = std::fs::read_to_string(e.home.path().join("bindings/zeta.toml")).unwrap();
    assert!(binding.contains("tenant = \"zeta-co\""));
    // Credentials are locators only, never values.
    assert!(binding.contains("phm:SUPABASE_ZETA"), "{binding}");

    let ws = std::fs::read_to_string(e.cwd.path().join(".locus.toml")).unwrap();
    assert!(ws.contains("default_binding = \"zeta\""), "{ws}");
    assert!(ws.contains("allowed_bindings = [\"zeta\"]"), "{ws}");
    assert!(ws.contains("require_pin = true"), "{ws}");
    assert!(e.cwd.path().join(".locus/README.md").is_file());
    assert_eq!(meta(e.home.path(), "zeta")["status"], "open");
}

#[test]
fn init_refuses_overwrite_until_forced_and_no_readme_skips_files() {
    let e = setup();
    json(&run(
        &e,
        &[
            "--json",
            "engagement",
            "init",
            "zeta",
            "--tenant",
            "zeta-co",
        ],
    ));
    let msg = err(&run(
        &e,
        &["--json", "engagement", "init", "zeta", "--tenant", "other"],
    ));
    assert!(
        msg.contains("already exists") && msg.contains("--force"),
        "{msg}"
    );
    // The refused retry must not have changed the saved tenant.
    let kept = std::fs::read_to_string(e.home.path().join("bindings/zeta.toml")).unwrap();
    assert!(kept.contains("tenant = \"zeta-co\""), "{kept}");

    let forced = json(&run(
        &e,
        &[
            "--json",
            "engagement",
            "init",
            "zeta",
            "--tenant",
            "other",
            "--force",
            "--no-readme",
        ],
    ));
    assert_eq!(forced["tenant"], "other");
    assert!(forced["readme_path"].is_null());
    assert!(forced["workspace_path"].is_null());
}

#[test]
fn init_rejects_path_traversal_alias() {
    let e = setup();
    let msg = err(&run(
        &e,
        &["--json", "engagement", "init", "../x", "--tenant", "t"],
    ));
    assert!(msg.contains("invalid alias"), "{msg}");
    assert!(!e.home.path().join("x.toml").exists());
}

#[test]
fn close_leaves_the_pin_archives_audit_and_is_idempotent() {
    let e = setup();
    json(&run(
        &e,
        &[
            "--json",
            "engagement",
            "init",
            "zeta",
            "--tenant",
            "zeta-co",
        ],
    ));
    let enter = run(&e, &["enter", "zeta"]);
    assert!(enter.status.success(), "{enter:?}");

    let first = json(&run(
        &e,
        &["--json", "engagement", "close", "zeta", "--archive"],
    ));
    assert_eq!(first["left_session"], true);
    let archive = first["archive_path"].as_str().expect("archive path");
    let lines = std::fs::read_to_string(archive).unwrap();
    assert!(
        !lines.trim().is_empty(),
        "archive holds the binding's audit slice"
    );
    for l in lines.lines() {
        let v: Value = serde_json::from_str(l).unwrap();
        assert_eq!(v["binding"], "zeta", "archive leaks other bindings: {l}");
    }
    // Closing never deletes anything: the checklist says secrets are manual.
    assert!(first["checklist"].to_string().contains("SUPABASE_ZETA"));
    assert!(e.home.path().join("bindings/zeta.toml").is_file());
    let who = run(&e, &["whoami"]);
    assert!(!who.status.success(), "pin must be cleared after close");

    let closed_at = meta(e.home.path(), "zeta")["closed_at"].clone();
    assert_eq!(closed_at, first["closed_at"]);

    // A second close keeps the original close time and archive pointer.
    let second = json(&run(&e, &["--json", "engagement", "close", "zeta"]));
    assert_eq!(second["left_session"], false);
    assert_eq!(second["closed_at"], closed_at, "re-close rewrote closed_at");
    let m = meta(e.home.path(), "zeta");
    assert_eq!(m["closed_at"], closed_at);
    assert_eq!(m["archive_path"], first["archive_path"]);
}

#[test]
fn close_unknown_alias_is_not_found_and_creates_nothing() {
    let e = setup();
    let msg = err(&run(&e, &["--json", "engagement", "close", "nope"]));
    assert!(
        msg.contains("binding not found") && msg.contains("nope"),
        "{msg}"
    );
    assert!(!e.home.path().join("engagements/nope.json").exists());
}

#[test]
fn engagement_commands_need_the_control_capability() {
    let e = setup();
    let o = Command::new(env!("CARGO_BIN_EXE_locus"))
        .args(["--json", "engagement", "init", "zeta", "--tenant", "z"])
        .env("LOCUS_HOME", e.home.path())
        .env_remove("LOCUS_CONTROL_CAPABILITY")
        .output()
        .unwrap();
    assert!(err(&o).contains("LOCUS_CONTROL_CAPABILITY"));
    assert!(!e.home.path().join("bindings/zeta.toml").exists());
}

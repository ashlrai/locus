//! Contract for `locus mcp --supervised`.
//!
//! A directly launched locus-mcp runs executor-restricted with no executor
//! capability, so it serves control tools only. The supervised launch grants
//! the active pin's executor capability to the child, with the same isolated
//! env as `locus exec --no-resolve`, and falls back to an unsupervised launch
//! (control tools only) when it cannot grant one.
//!
//! The child here is a stub that records its environment, so the test pins
//! what locus hands to locus-mcp without depending on the locus-mcp binary.
//! The authority broker is supervised by this test process (the parent of
//! `locus enter`), so it stays alive for the whole test.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Output, Stdio};

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;
use common::write_executable_script;

const CONTROL: &str = "0b5e7a1c9d2f4e6a8b0c1d3e5f7a9b1c2d4e6f8a0b1c3d5e7f9a1b2c4d6e8f0a";

fn locus(home: &Path, cwd: &Path, control: bool, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_locus"));
    cmd.args(args)
        .env("LOCUS_HOME", home)
        .env_remove("LOCUS_CONTROL_CAPABILITY")
        .env_remove("LOCUS_EXECUTOR_CAPABILITY")
        .env_remove("LOCUS_SESSION_ID")
        .env("LOCUS_CLIENT", "claude")
        .current_dir(cwd)
        .stdin(Stdio::null());
    if control {
        cmd.env("LOCUS_CONTROL_CAPABILITY", CONTROL);
    }
    cmd.output().expect("locus binary runs")
}

/// Stub locus-mcp: dump its env (NUL-separated) to `out`, its argv (one per
/// line) to `out.argv`, and exit 0.
fn env_recorder(dir: &Path, out: &Path) -> String {
    let script = dir.join("fake-locus-mcp");
    let out = out.display();
    write_executable_script(
        &script,
        &format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{out}.argv'\n/usr/bin/env -0 > '{out}'\n"),
        0o755,
    );
    script.display().to_string()
}

fn recorded_env(path: &Path) -> BTreeMap<String, String> {
    let raw = std::fs::read(path).expect("stub locus-mcp ran");
    raw.split(|b| *b == 0)
        .filter(|kv| !kv.is_empty())
        .filter_map(|kv| {
            let kv = String::from_utf8_lossy(kv);
            kv.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect()
}

fn init_store(home: &Path, cwd: &Path) {
    let init = locus(
        home,
        cwd,
        true,
        &["init", "--with-samples", "--no-persist-capability"],
    );
    assert!(init.status.success(), "init failed: {init:?}");
}

#[test]
fn supervised_launch_hands_child_executor_capability_and_no_control_authority() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    init_store(home.path(), cwd.path());
    let enter = locus(home.path(), cwd.path(), true, &["enter", "personal"]);
    assert!(enter.status.success(), "enter failed: {enter:?}");

    let out = cwd.path().join("env.bin");
    let stub = env_recorder(cwd.path(), &out);
    let run = locus(
        home.path(),
        cwd.path(),
        true,
        &["mcp", "--supervised", "--mcp-bin", &stub],
    );
    assert!(run.status.success(), "supervised launch failed: {run:?}");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        stderr.contains("supervised as personal"),
        "stderr: {stderr}"
    );
    assert!(run.stdout.is_empty(), "stdout is the MCP channel: {run:?}");

    let env = recorded_env(&out);
    let cap = env
        .get("LOCUS_EXECUTOR_CAPABILITY")
        .expect("child gets the executor capability");
    assert_eq!(cap.len(), 64, "executor capability is 32 bytes hex");
    assert!(
        !env.contains_key("LOCUS_CONTROL_CAPABILITY"),
        "control authority must never reach the agent-facing server"
    );
    // The store canonicalizes LOCUS_HOME (macOS: /var → /private/var) and
    // the child env carries the canonical spelling.
    assert_eq!(
        env.get("LOCUS_HOME").map(String::as_str),
        Some(home.path().canonicalize().unwrap().to_str().unwrap())
    );
    assert_eq!(
        env.get("LOCUS_WORKER_HOME"),
        env.get("HOME"),
        "HOME is the isolated worker home, as under locus exec"
    );
    assert_eq!(env.get("LOCUS_CLIENT").map(String::as_str), Some("claude"));

    let audit = std::fs::read_dir(home.path().join("audit"))
        .unwrap()
        .filter_map(|e| std::fs::read_to_string(e.unwrap().path()).ok())
        .collect::<String>();
    assert!(
        audit.contains("session.mcp.supervised"),
        "supervised launch is audited: {audit}"
    );
}

/// The grant and exit records go through the live broker (fsync off the
/// launch path). The grant must still be in the log before the child runs,
/// and both must be the operator's records, not executor-sourced ones.
#[test]
fn supervised_launch_audits_grant_before_the_child_starts() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    init_store(home.path(), cwd.path());
    let enter = locus(home.path(), cwd.path(), true, &["enter", "personal"]);
    assert!(enter.status.success(), "enter failed: {enter:?}");

    let events = home.path().join("audit").join("events.jsonl");
    let seen = cwd.path().join("audit-at-launch");
    let stub = cwd.path().join("snapshot-locus-mcp");
    write_executable_script(
        &stub,
        &format!(
            "#!/bin/sh\n/bin/cat '{}' > '{}'\n",
            events.display(),
            seen.display()
        ),
        0o755,
    );
    let run = locus(
        home.path(),
        cwd.path(),
        true,
        &["mcp", "--supervised", "--mcp-bin", stub.to_str().unwrap()],
    );
    assert!(run.status.success(), "supervised launch failed: {run:?}");

    let records = |raw: &str| -> Vec<serde_json::Value> {
        raw.lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|r| r["op"] == "session.mcp.supervised")
            .collect()
    };
    let at_launch = records(&std::fs::read_to_string(&seen).expect("stub ran"));
    assert_eq!(
        at_launch.len(),
        1,
        "grant only, before the child: {at_launch:?}"
    );
    assert_eq!(at_launch[0]["detail"]["phase"], "grant");

    let all = records(&std::fs::read_to_string(&events).unwrap());
    let phases: Vec<&str> = all
        .iter()
        .map(|r| r["detail"]["phase"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(phases, ["grant", "exit"], "records: {all:?}");
    assert_eq!(all[1]["detail"]["exit"], 0);
    for r in &all {
        assert!(
            r.get("source").is_none(),
            "operator record, not executor: {r}"
        );
        assert_eq!(r["binding"], "personal");
    }
}

#[test]
fn supervised_launch_without_pin_falls_back_to_control_tools_only() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    init_store(home.path(), cwd.path());

    let out = cwd.path().join("env.bin");
    let stub = env_recorder(cwd.path(), &out);
    let run = locus(
        home.path(),
        cwd.path(),
        true,
        &["mcp", "--supervised", "--mcp-bin", &stub],
    );
    assert!(run.status.success(), "fallback still serves: {run:?}");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        stderr.contains("serving control tools only") && stderr.contains("active pin"),
        "stderr: {stderr}"
    );
    assert!(!recorded_env(&out).contains_key("LOCUS_EXECUTOR_CAPABILITY"));
}

#[test]
fn supervised_launch_without_control_capability_grants_nothing() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    init_store(home.path(), cwd.path());
    let enter = locus(home.path(), cwd.path(), true, &["enter", "personal"]);
    assert!(enter.status.success(), "enter failed: {enter:?}");

    let out = cwd.path().join("env.bin");
    let stub = env_recorder(cwd.path(), &out);
    let run = locus(
        home.path(),
        cwd.path(),
        false,
        &["mcp", "--supervised", "--mcp-bin", &stub],
    );
    assert!(run.status.success(), "fallback still serves: {run:?}");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        stderr.contains("serving control tools only")
            && stderr.contains("LOCUS_CONTROL_CAPABILITY"),
        "stderr: {stderr}"
    );
    assert!(!recorded_env(&out).contains_key("LOCUS_EXECUTOR_CAPABILITY"));
}

#[test]
fn supervised_conflicts_with_grant_subcommands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let run = locus(
        home.path(),
        cwd.path(),
        true,
        &["mcp", "--supervised", "list"],
    );
    assert!(!run.status.success());
}

#[test]
fn fallback_strips_an_inherited_executor_capability() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    init_store(home.path(), cwd.path());

    let out = cwd.path().join("env.bin");
    let stub = env_recorder(cwd.path(), &out);
    let run = Command::new(env!("CARGO_BIN_EXE_locus"))
        .args(["mcp", "--supervised", "--mcp-bin", &stub])
        .env("LOCUS_HOME", home.path())
        .env("LOCUS_CONTROL_CAPABILITY", CONTROL)
        .env("LOCUS_EXECUTOR_CAPABILITY", "f".repeat(64))
        .env_remove("LOCUS_SESSION_ID")
        .current_dir(cwd.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(run.status.success(), "fallback still serves: {run:?}");
    assert!(
        !recorded_env(&out).contains_key("LOCUS_EXECUTOR_CAPABILITY"),
        "an unsupervised fallback never forwards a stray executor capability"
    );
}

#[test]
fn supervised_under_locus_exec_passes_the_parent_grant_through() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    init_store(home.path(), cwd.path());
    let enter = locus(home.path(), cwd.path(), true, &["enter", "personal"]);
    assert!(enter.status.success(), "enter failed: {enter:?}");

    let out = cwd.path().join("env.bin");
    let stub = env_recorder(cwd.path(), &out);
    let locus_bin = env!("CARGO_BIN_EXE_locus");
    let run = locus(
        home.path(),
        cwd.path(),
        true,
        &[
            "exec",
            "--no-resolve",
            "--",
            locus_bin,
            "mcp",
            "--supervised",
            "--mcp-bin",
            &stub,
        ],
    );
    assert!(run.status.success(), "nested launch failed: {run:?}");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("already supervised"), "stderr: {stderr}");
    let env = recorded_env(&out);
    assert_eq!(
        env.get("LOCUS_EXECUTOR_CAPABILITY").map(String::len),
        Some(64),
        "the parent's grant reaches the server"
    );
    assert!(!env.contains_key("LOCUS_CONTROL_CAPABILITY"));
}

/// `locus mcp --route` forwards every route to the child and implies
/// `--supervised`; the routing itself is covered in locus-mcp's mcp_protocol.
#[test]
fn route_forwards_each_provider_and_implies_supervised() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    init_store(home.path(), cwd.path());
    let enter = locus(home.path(), cwd.path(), true, &["enter", "personal"]);
    assert!(enter.status.success(), "enter failed: {enter:?}");

    let out = cwd.path().join("env.bin");
    let stub = env_recorder(cwd.path(), &out);
    let run = locus(
        home.path(),
        cwd.path(),
        true,
        &[
            "mcp",
            "--route",
            "github",
            "--route",
            "supabase",
            "--mcp-bin",
            &stub,
        ],
    );
    assert!(run.status.success(), "routed launch failed: {run:?}");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        stderr.contains("supervised as personal"),
        "stderr: {stderr}"
    );
    assert!(run.stdout.is_empty(), "stdout is the MCP channel: {run:?}");
    assert_eq!(
        std::fs::read_to_string(cwd.path().join("env.bin.argv")).unwrap(),
        "--route\ngithub\n--route\nsupabase\n"
    );
    assert_eq!(
        recorded_env(&out)
            .get("LOCUS_EXECUTOR_CAPABILITY")
            .map(String::len),
        Some(64),
        "--route grants the executor capability like --supervised"
    );
}

/// An upstream worker that tries to start `locus mcp` is refused before any
/// child launches, for either marker and even when the marker is empty.
#[test]
fn route_refuses_recursion_markers_before_child_launch() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let marker = cwd.path().join("should-not-launch");
    let stub = cwd.path().join("fake-locus-mcp");
    write_executable_script(
        &stub,
        &format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
        0o755,
    );
    let stub = stub.display().to_string();
    for variable in ["LOCUS_MCP_UPSTREAM_CHILD", "LOCUS_WORKER_PROVIDER"] {
        for value in ["", "1"] {
            let run = Command::new(env!("CARGO_BIN_EXE_locus"))
                .args(["mcp", "--route", "github", "--mcp-bin", &stub])
                .env("LOCUS_HOME", home.path())
                .env(variable, value)
                .current_dir(cwd.path())
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(!run.status.success(), "{variable}={value:?}: {run:?}");
            assert!(String::from_utf8_lossy(&run.stderr).contains("recursive"));
            assert!(run.stdout.is_empty() && !marker.exists());
        }
    }
}

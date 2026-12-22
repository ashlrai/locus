//! E2E: `locus exec` exit codes an agent can branch on. A command that never
//! started must not look like a child that ran and exited 1: not found is
//! 127 and not executable is 126 (shell convention), with an error naming
//! the next step. A child killed by a signal exits 128 + signal.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;
use common::stderr;

struct Fixture {
    home: tempfile::TempDir,
    cwd: tempfile::TempDir,
    cap: String,
}

fn fixture() -> Fixture {
    let mut f = Fixture {
        home: tempfile::tempdir().unwrap(),
        cwd: tempfile::tempdir().unwrap(),
        cap: String::new(),
    };
    let qs = f.locus(&["quickstart"]);
    assert!(qs.status.success(), "quickstart failed: {qs:?}");
    f.cap = common::read_cap(f.home.path()).trim().to_string();
    f
}

impl Fixture {
    fn locus(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_locus"));
        cmd.args(args)
            .env("LOCUS_HOME", self.home.path())
            .env("NO_COLOR", "1")
            .env_remove("LOCUS_PHANTOM_PROJECT")
            .env_remove("LOCUS_CONTROL_CAPABILITY")
            .current_dir(self.cwd.path());
        if !self.cap.is_empty() {
            cmd.env("LOCUS_CONTROL_CAPABILITY", &self.cap);
        }
        cmd.output().expect("locus binary runs")
    }
}

#[test]
fn child_exit_code_passes_through() {
    let f = fixture();
    let out = f.locus(&["exec", "--", "sh", "-c", "exit 3"]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
}

#[test]
fn missing_command_exits_127_with_next_step() {
    let f = fixture();
    let out = f.locus(&["exec", "--", "locus-definitely-not-a-command"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(127), "{err}");
    assert!(
        err.contains("spawn locus-definitely-not-a-command: command not found"),
        "{err}"
    );
    assert!(err.contains("absolute path"), "next step missing: {err}");

    // Same code under --json, and the error line is JSON.
    let out = f.locus(&["--json", "exec", "--", "locus-definitely-not-a-command"]);
    assert_eq!(out.status.code(), Some(127), "{}", stderr(&out));
    let last = stderr(&out).lines().last().unwrap_or_default().to_string();
    let v: serde_json::Value =
        serde_json::from_str(&last).unwrap_or_else(|e| panic!("json error line: {e}: {last}"));
    assert_eq!(v["ok"], false);
    assert!(v["error"].as_str().unwrap().contains("command not found"));
}

#[test]
fn non_executable_file_exits_126() {
    let f = fixture();
    let script = f.cwd.path().join("not-exec.sh");
    std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644)).unwrap();
    let out = f.locus(&["exec", "--", script.to_str().unwrap()]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(126), "{err}");
    assert!(err.contains("permission denied"), "{err}");
}

/// A bare name is found on the child's PATH with execvp's rules whether or
/// not the posix_spawn fast path takes it: argv[0] stays the typed name, a
/// non-executable earlier match is skipped, a script without `#!` still runs
/// through /bin/sh, and a name found only non-executable still exits 126.
#[test]
fn bare_names_resolve_on_the_child_path_like_execvp() {
    let f = fixture();
    let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let write = |dir: &std::path::Path, name: &str, body: &str, mode: u32| {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    write(first.path(), "locus-t-tool", "#!/bin/sh\nexit 3\n", 0o644);
    write(second.path(), "locus-t-tool", "#!/bin/sh\nexit 9\n", 0o755);
    write(second.path(), "locus-t-noshebang", "exit 7\n", 0o755);
    write(first.path(), "locus-t-noexec", "#!/bin/sh\nexit 0\n", 0o644);
    let path = format!(
        "{}:{}:/usr/bin:/bin",
        first.path().display(),
        second.path().display()
    );
    let run = |args: &[&str], stdin: &str| {
        use std::io::Write as _;
        let mut child = Command::new(env!("CARGO_BIN_EXE_locus"))
            .arg("exec")
            .arg("--")
            .args(args)
            .env("PATH", &path)
            .env("LOCUS_HOME", f.home.path())
            .env("LOCUS_CONTROL_CAPABILITY", &f.cap)
            .env("NO_COLOR", "1")
            .current_dir(f.cwd.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("locus binary runs");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };

    let out = run(&["locus-t-tool"], "");
    assert_eq!(out.status.code(), Some(9), "{}", stderr(&out));
    let out = run(&["locus-t-noshebang"], "");
    assert_eq!(out.status.code(), Some(7), "{}", stderr(&out));
    let out = run(&["locus-t-noexec"], "");
    assert_eq!(out.status.code(), Some(126), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("permission denied"),
        "{}",
        stderr(&out)
    );
    // A shell reading commands from stdin sets $0 to its own argv[0].
    let out = run(&["sh", "-s"], "echo \"$0\"\n");
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "sh",
        "argv[0] must be the name as typed, not the resolved path"
    );
}

#[test]
fn signal_killed_child_exits_128_plus_signal() {
    let f = fixture();
    let out = f.locus(&["exec", "--", "sh", "-c", "kill -TERM $$"]);
    assert_eq!(out.status.code(), Some(128 + 15), "{}", stderr(&out));
}

#[test]
fn unstartable_run_child_is_audited_and_cleaned_up() {
    let f = fixture();
    let out = f.locus(&[
        "run",
        "--binding",
        "personal",
        "--",
        "locus-definitely-not-a-command",
    ]);
    assert_eq!(out.status.code(), Some(127), "{}", stderr(&out));

    // The audit used to be skipped when the child never started.
    let audit = std::fs::read_to_string(f.home.path().join("audit").join("events.jsonl")).unwrap();
    let event: serde_json::Value = audit
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .rfind(|e| e["op"] == "session.run")
        .unwrap_or_else(|| panic!("no session.run event: {audit}"));
    assert_eq!(event["detail"]["exit"], 127, "{event}");
    assert!(
        event["detail"]["spawn_error"]
            .as_str()
            .is_some_and(|e| e.contains("command not found")),
        "{event}"
    );

    // ...and so was the temporary run session's cleanup.
    let leftovers: Vec<_> = std::fs::read_dir(f.home.path().join("sessions"))
        .map(|d| {
            d.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("run-"))
                .collect()
        })
        .unwrap_or_default();
    assert!(leftovers.is_empty(), "run session leaked: {leftovers:?}");
}

#[test]
fn option_in_command_position_is_refused_before_any_effect() {
    let f = fixture();
    let audit = f.home.path().join("audit").join("events.jsonl");
    let before = std::fs::read_to_string(&audit).unwrap_or_default();

    // `exec` has no --binding: it used to spawn `--binding` (exit 127) as the
    // pinned binding, after writing a session.exec event.
    let out = f.locus(&["exec", "--binding", "acme", "--", "true"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains("`--binding` is not a `locus exec` option"),
        "{err}"
    );
    assert!(
        err.contains("locus run --binding <alias> -- <command>"),
        "{err}"
    );

    // A mistyped option after the binding minted a temporary run session.
    for args in [
        &[
            "run",
            "--binding",
            "personal",
            "--strict-cred",
            "--",
            "true",
        ][..],
        &[
            "ci",
            "run",
            "--binding",
            "personal",
            "--strict-cred",
            "--",
            "true",
        ][..],
    ] {
        let out = f.locus(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", stderr(&out));
        assert!(
            stderr(&out).contains("`--strict-cred` is not a"),
            "{}",
            stderr(&out)
        );
    }

    let after = std::fs::read_to_string(&audit).unwrap_or_default();
    assert_eq!(
        before, after,
        "a refused command must not be audited as run"
    );
}

#[test]
fn run_with_unknown_binding_names_the_known_aliases() {
    let f = fixture();
    for args in [
        &["run", "--binding", "acmee", "--", "true"][..],
        &["ci", "run", "--binding", "acmee", "--", "true"][..],
    ] {
        let out = f.locus(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", stderr(&out));
        let err = stderr(&out);
        assert!(err.contains("known aliases: acme, personal"), "{err}");
        assert!(err.contains("did you mean `acme`?"), "{err}");
    }
}

#[test]
fn nonzero_child_codes_propagate_unchanged_through_every_entry_point() {
    let f = fixture();
    // 1 and 2 collide with Locus' own failure/usage codes and 255 is the
    // ceiling: all must come back as the child's code, not remapped.
    for code in [1, 2, 7, 42, 255] {
        let script = format!("exit {code}");
        let argv: [&[&str]; 4] = [
            &["exec", "--", "sh", "-c", &script],
            &["--json", "exec", "--", "sh", "-c", &script],
            &["run", "--binding", "personal", "--", "sh", "-c", &script],
            &[
                "ci",
                "run",
                "--binding",
                "personal",
                "--",
                "sh",
                "-c",
                &script,
            ],
        ];
        for args in argv {
            let out = f.locus(args);
            assert_eq!(
                out.status.code(),
                Some(code),
                "{args:?} must exit with the child's code: {}",
                stderr(&out)
            );
        }
    }
}

#[test]
fn nonzero_child_output_is_passed_through_and_not_wrapped() {
    let f = fixture();
    let out = f.locus(&[
        "exec",
        "--",
        "sh",
        "-c",
        "echo child-out; echo child-err >&2; exit 5",
    ]);
    assert_eq!(out.status.code(), Some(5), "{}", stderr(&out));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "child-out");
    // Locus' banner/warnings precede the child; after it, the child's own
    // stderr is last: a child that ran and failed adds no Locus error line.
    let err = stderr(&out);
    assert_eq!(err.trim_end().lines().last(), Some("child-err"), "{err}");
    assert!(!err.contains("\"ok\":false"), "{err}");
}

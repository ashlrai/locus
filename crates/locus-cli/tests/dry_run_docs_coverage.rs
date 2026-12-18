//! Exercise the copyable procedure with deterministic LLVM-style runtime writes.
use std::process::Command;

#[cfg(unix)]
#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;

#[test]
fn procedure_routes_profiles_outside_state_and_still_rejects_mutations() {
    let doc = include_str!("../../../docs/dry-run-verification.md");
    let script = doc
        .split("```bash\n")
        .nth(1)
        .unwrap()
        .split("\n```")
        .next()
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let wrapper = root.path().join("instrumented-locus");
    // Emulate the runtime even in ordinary builds, so this regression does not
    // depend on CI instrumentation. A missing override writes into the cwd.
    // Exec preserves the shell supervisor, exercising Bash subshell lifetime
    // and the documented retirement barrier with the real authority broker.
    let wrapper_source = format!(
        r#"#!/usr/bin/env python3
import os, subprocess, sys
from pathlib import Path
profile = os.environ.get('LLVM_PROFILE_FILE', 'default.profraw')
profile = profile.replace('%p', str(os.getpid())).replace('%m', 'fixture')
p = Path(profile)
p.parent.mkdir(parents=True, exist_ok=True)
p.write_bytes(b'synthetic profile')
if '--dry-run' in sys.argv and (Path(os.environ['LOCUS_HOME']) / 'runtime/authority.json').exists():
    sys.exit('fixture broker must retire before preview')
if False and '--dry-run' in sys.argv:
    Path('unexpected-state').write_text('preview mutation')
if os.name == 'nt':
    # Windows has no in-place exec: os.execv spawns asynchronously and exits
    # Python immediately, leaving locus with an already-dead parent PID.
    sys.exit(subprocess.call([{binary:?}] + sys.argv[1:]))
os.execv({binary:?}, [{binary:?}] + sys.argv[1:])
"#,
        binary = env!("CARGO_BIN_EXE_locus"),
    );
    #[cfg(unix)]
    common::write_executable_script(&wrapper, &wrapper_source, 0o700);
    #[cfg(not(unix))]
    std::fs::write(&wrapper, &wrapper_source).unwrap();
    for kind in ["absent", "absolute", "relative", "empty", "mutation"] {
        let mut command = bash_command();
        command
            .args(["-c", script])
            .current_dir(root.path())
            .env("HOME", root.path())
            .env("USERPROFILE", root.path())
            .env("LOCUS_BIN", &wrapper)
            .env_remove("LLVM_PROFILE_FILE");
        let profiles = root.path().join(kind);
        std::fs::create_dir(&profiles).unwrap();
        match kind {
            "absolute" => {
                command.env("LLVM_PROFILE_FILE", profiles.join("test-%p-%m.profraw"));
            }
            "relative" => {
                command.env("LLVM_PROFILE_FILE", "relative/test-%p-%m.profraw");
            }
            "empty" => {
                command.env("LLVM_PROFILE_FILE", "");
            }
            "mutation" => {
                let mutated = wrapper_source.replace("if False", "if True");
                #[cfg(unix)]
                common::write_executable_script(&wrapper, &mutated, 0o700);
                #[cfg(not(unix))]
                std::fs::write(&wrapper, mutated).unwrap();
            }
            _ => {}
        }
        let output = command.output().unwrap();
        if kind == "mutation" {
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr)
                .contains("FAIL: paths, contents or metadata changed during preview"));
        } else {
            assert!(
                output.status.success(),
                "{kind} ({}): {}{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("PASS: help, planned actions"));
            if matches!(kind, "absolute" | "relative") {
                assert!(std::fs::read_dir(&profiles).unwrap().next().is_some());
            }
        }
        assert!(!root.path().join("default.profraw").exists());
    }
}

#[test]
fn procedure_requires_fixture_broker_retirement_before_baselining() {
    let doc = include_str!("../../../docs/dry-run-verification.md");
    let setup = doc
        .split("# Only fixture setup writes state.")
        .nth(1)
        .unwrap()
        .split("for scenario in")
        .next()
        .unwrap();
    for state in ["retired", "live", "missing"] {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("state/locus/runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        if state != "missing" {
            std::fs::write(runtime.join("authority-retired.json"), "{}").unwrap();
        }
        if state == "live" {
            std::fs::write(runtime.join("authority.json"), "{}").unwrap();
        }
        // Exercise the copyable barrier without real sockets or wall-clock
        // delays, including a retirement record with an endpoint still live.
        let output = bash_command()
            .args([
                "-c",
                &format!("set -eu\nlocus_test() {{ :; }}\nsleep() {{ :; }}\n# {setup}"),
            ])
            .env("scratch", root.path())
            .env("HOME", root.path())
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            state == "retired",
            "{state}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if state != "retired" {
            assert!(String::from_utf8_lossy(&output.stderr)
                .contains("FAIL: fixture authority broker did not retire"));
        }
    }
}

/// `bash` for script-driven tests. On Windows, a bare `bash` resolves to
/// `C:\\Windows\\System32\\bash.exe` (the WSL launcher, which has no distro on
/// hosted runners) before Git for Windows' Bash, so prefer Git's Bash there.
fn bash_command() -> Command {
    #[cfg(windows)]
    {
        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        for key in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
            if let Some(root) = std::env::var_os(key) {
                candidates.push(std::path::Path::new(&root).join("Git/bin/bash.exe"));
            }
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            candidates.push(std::path::Path::new(&local).join("Programs/Git/bin/bash.exe"));
        }
        // `git.exe` lives in Git\cmd; its sibling Git\bin holds bash.exe.
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                if dir.join("git.exe").is_file() {
                    if let Some(root) = dir.parent() {
                        candidates.push(root.join("bin/bash.exe"));
                        candidates.push(root.join("usr/bin/bash.exe"));
                    }
                }
            }
        }
        if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
            return Command::new(found);
        }
    }
    Command::new("bash")
}

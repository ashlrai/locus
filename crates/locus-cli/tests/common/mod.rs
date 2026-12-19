//! Helpers shared by the CLI integration tests (`mod common;`).
#![allow(dead_code)] // each test binary uses only a subset

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The workspace root (two levels above this crate).
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

pub fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Stdout then stderr, concatenated (for assertions that don't care which).
pub fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// Parse `o.stdout` as JSON, panicking with the full output on failure.
pub fn json(o: &Output) -> serde_json::Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("bad json {e}: {o:?}"))
}

/// One audit-event JSON value for fixture writers.
pub fn ev(ts: &str, op: &str, binding: &str, detail: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"ts": ts, "op": op, "binding": binding, "detail": detail})
}

/// Open (creating when needed) a store under `path`.
pub fn open_store(path: &Path) -> locus_core::Store {
    locus_core::Store::open(path).unwrap()
}

/// Fresh temp `LOCUS_HOME` plus an open store inside it. Keep the `TempDir`
/// alive for the test's scope — dropping it removes the home.
pub fn store_home() -> (tempfile::TempDir, locus_core::Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path());
    (dir, store)
}

/// Contents of the persisted control capability under `home` (the 0600 file
/// `locus init`/`quickstart` writes). Panics when it cannot be read.
pub fn read_cap(home: impl AsRef<Path>) -> String {
    std::fs::read_to_string(locus_core::control_capability_file(home.as_ref()))
        .expect("read control_capability")
}

/// [`read_cap`] variant that returns `None` when the file cannot be read.
pub fn try_read_cap(home: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(locus_core::control_capability_file(home.as_ref())).ok()
}

/// Write an executable script via a short-lived `/bin/sh` child so this
/// multi-threaded test binary never holds an open writable fd to `path`.
/// Avoids Linux `ETXTBSY` when sibling tests concurrently spawn processes.
#[cfg(unix)]
pub fn write_executable_script(path: &std::path::Path, body: &str, mode: u32) {
    let mode_octal = format!("{mode:o}");
    let status = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "umask 077 && rm -f -- \"$1\" && printf '%s' \"$2\" > \"$1\" && chmod \"$3\" \"$1\"",
            "sh",
        ])
        .arg(path)
        .arg(body)
        .arg(&mode_octal)
        .stdin(std::process::Stdio::null())
        .status()
        .expect("spawn /bin/sh to write executable test script");
    assert!(
        status.success(),
        "failed to write executable script {}: {status}",
        path.display()
    );
}

/// `bash` for script-driven tests. On Windows, a bare `bash` resolves to
/// `C:\\Windows\\System32\\bash.exe` (the WSL launcher, which has no distro on
/// hosted runners) before Git for Windows' Bash, so prefer Git's Bash there.
pub fn bash_command() -> Command {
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

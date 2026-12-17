//! Helpers shared by the CLI integration tests (`mod common;`).
#![allow(dead_code)] // each test binary uses only a subset

use std::path::{Path, PathBuf};
use std::process::Output;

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

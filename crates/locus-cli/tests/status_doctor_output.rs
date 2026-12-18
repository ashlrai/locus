//! Snapshot the public CLI wire format and retain the human/shell forms.
use std::process::{Command, Output};

struct Sandbox {
    home: tempfile::TempDir,
    cwd: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        Self {
            home: tempfile::tempdir().unwrap(),
            cwd: tempfile::tempdir().unwrap(),
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_locus"))
            .args(args)
            .env_clear()
            .env("HOME", self.home.path())
            .env("LOCUS_HOME", self.home.path().join("locus"))
            .env("PATH", "")
            .env("NO_COLOR", "1")
            .current_dir(self.cwd.path())
            .output()
            .unwrap()
    }

    fn normalized(&self, bytes: &[u8]) -> String {
        let mut out = String::from_utf8(bytes.to_vec()).unwrap();
        let home_canon = self.home.path().canonicalize().unwrap();
        let cwd_canon = self.cwd.path().canonicalize().unwrap();
        for (path, token) in [
            (home_canon.as_path(), "<HOME>"),
            (cwd_canon.as_path(), "<CWD>"),
            (self.home.path(), "<HOME>"),
            (self.cwd.path(), "<CWD>"),
        ] {
            let raw = path.to_str().unwrap();
            let json_escaped = raw.replace('\\', "\\\\");
            out = out.replace(&json_escaped, token).replace(raw, token);
        }
        #[cfg(windows)]
        {
            // Path separators only: a blanket backslash rewrite would also turn
            // the JSON escape \" (as in `\\"$(locus hook bash)\\"`) into `/"`.
            out = out.replace("\\\\", "/");
            let mut normalized = String::with_capacity(out.len());
            let mut chars = out.chars().peekable();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    match chars.peek() {
                        Some('"') | Some('\\') | Some('n') | Some('r') | Some('t') | Some('u')
                        | Some('/') => normalized.push(c),
                        _ => normalized.push('/'),
                    }
                } else {
                    normalized.push(c);
                }
            }
            out = normalized;
        }
        out
    }
}

#[test]
fn status_json_and_text_snapshots() {
    let sandbox = Sandbox::new();
    for args in [["status", "--json"], ["--json", "status"]] {
        let out = sandbox.run(&args);
        assert!(out.status.success());
        assert!(out.stderr.is_empty());
        assert_eq!(
            sandbox.normalized(&out.stdout),
            include_str!("snapshots/status.json")
        );
    }
    let out = sandbox.run(&["status"]);
    assert!(out.status.success());
    assert_eq!(
        sandbox.normalized(&out.stdout),
        include_str!("snapshots/status.txt")
    );
    let out = sandbox.run(&["status", "--oneline"]);
    assert!(out.status.success());
    assert_eq!(out.stdout, b"unpinned\n");
}

#[test]
fn doctor_json_and_text_snapshots() {
    let sandbox = Sandbox::new();
    for args in [["doctor", "--json"], ["--json", "doctor"]] {
        let out = sandbox.run(&args);
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stderr.is_empty());
        let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let actual = sandbox.normalized(serde_json::to_string(&value).unwrap().as_bytes());
        assert_eq!(actual, include_str!("snapshots/doctor.json").trim_end());
    }
    let out = sandbox.run(&["doctor"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stderr.is_empty());
    assert_eq!(
        sandbox.normalized(&out.stdout),
        include_str!("snapshots/doctor.txt")
    );
}

/// Regression: empty-state message is human-readable and actionable.
/// The text must mention the next step (no sub-command, no cryptic code).
#[test]
fn status_empty_state_is_readable() {
    let sandbox = Sandbox::new();
    let out = sandbox.run(&["status"]);
    assert!(out.status.success());
    let text = sandbox.normalized(&out.stdout);
    assert!(
        text.contains("no pin"),
        "empty-state must say 'no pin' clearly: {text}"
    );
    assert!(
        text.contains("locus enter <alias>"),
        "must include the one next step: {text}"
    );
    assert!(
        !text.contains("!"),
        "no punctuation noise in the empty-state message: {text}"
    );
}

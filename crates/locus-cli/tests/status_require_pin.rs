//! `locus status` in a workspace whose `.locus.toml` sets `require_pin = true`
//! but has no pin: the hook-friendly token, the JSON flag, and the human hint
//! must all say a pin is required, and unpinned status must still exit 0.
use std::process::{Command, Output};

struct Sandbox {
    home: tempfile::TempDir,
    cwd: tempfile::TempDir,
}

impl Sandbox {
    fn new(workspace_toml: Option<&str>) -> Self {
        let s = Self {
            home: tempfile::tempdir().unwrap(),
            cwd: tempfile::tempdir().unwrap(),
        };
        if let Some(toml) = workspace_toml {
            std::fs::write(s.cwd.path().join(".locus.toml"), toml).unwrap();
        }
        s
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
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

#[test]
fn unpinned_status_reports_require_pin_in_every_form() {
    let sb = Sandbox::new(Some("version = 1\nrequire_pin = true\n"));

    let oneline = sb.run(&["status", "--oneline"]);
    assert!(oneline.status.success());
    assert_eq!(out(&oneline), "require_pin");

    let json = sb.run(&["status", "--json"]);
    assert!(json.status.success());
    let v: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(v["schema"], "locus.status.v1");
    assert_eq!(v["pinned"], false);
    assert_eq!(v["require_pin"], true);

    let human = sb.run(&["status"]);
    assert!(human.status.success());
    let text = out(&human);
    assert!(text.contains("workspace requires one"), "{text}");
    assert!(text.contains("`locus enter <alias>`"), "{text}");
}

#[test]
fn unpinned_status_without_require_pin_stays_plain() {
    for toml in [None, Some("version = 1\nrequire_pin = false\n")] {
        let sb = Sandbox::new(toml);
        assert_eq!(out(&sb.run(&["status", "--oneline"])), "unpinned");
        let v: serde_json::Value =
            serde_json::from_slice(&sb.run(&["status", "--json"]).stdout).unwrap();
        assert_eq!(v["require_pin"], false);
        let text = out(&sb.run(&["status"]));
        assert!(!text.contains("requires"), "{text}");
    }
}

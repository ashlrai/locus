//! Credential diagnostics contract: the lines `locus exec` (and `doctor`)
//! print for credential refs that do not resolve. The contract pins the
//! `binding=.. provider=.. source=.. code=.. env=..: cause` shape, the
//! `--strict-creds` pre-spawn refusal, and that locator names (the string
//! after `phm:`) and resolved values never appear.

#![cfg(unix)]

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;
use common::text;
use std::process::{Command, Output};

const PHM_TOML: &str = r#"
[binding]
id = "bnd_phmb"
alias = "phmb"
tenant = "phmb"
[[binding.providers]]
provider = "github"
account = "phmb"
credential_ref = "phm:GH_SECRET_LOCATOR_XYZ"
"#;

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
        self.locus_env(args, &[])
    }
    fn locus_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_locus"));
        cmd.args(args)
            .env("LOCUS_HOME", self.home.path())
            .env("NO_COLOR", "1")
            .env_remove("LOCUS_PHANTOM_PROJECT")
            .env_remove("LOCUS_CONTROL_CAPABILITY")
            .env_remove("LOCUS_PIN_HISTORY")
            .envs(env.iter().copied())
            .current_dir(self.cwd.path());
        if !self.cap.is_empty() {
            cmd.env("LOCUS_CONTROL_CAPABILITY", &self.cap);
        }
        cmd.output().expect("locus binary runs")
    }
    /// A `phm:`-ref binding the fixture operator pins.
    fn add_phm_binding(&self) {
        std::fs::write(
            self.home.path().join("bindings").join("phmb.toml"),
            PHM_TOML,
        )
        .unwrap();
    }
    fn marker(&self) -> std::path::PathBuf {
        self.cwd.path().join("child-ran")
    }
    fn exec(&self, alias: &str, extra: &[&str]) -> Output {
        let touch = format!("touch '{}'", self.marker().display());
        let mut args = vec!["exec", "--expect", alias];
        args.extend_from_slice(extra);
        args.extend(["--", "sh", "-c", touch.as_str()]);
        self.locus(&args)
    }
}

fn no_locators_or_refs(t: &str) {
    for needle in ["GH_SECRET_LOCATOR_XYZ", "phm:GH_SECRET", "credential_ref"] {
        assert!(!t.contains(needle), "output leaks {needle}: {t}");
    }
}

// ------------------------------------------------------------------- doctor

#[test]
fn doctor_reports_phm_refs_with_cause_and_never_names_the_locator() {
    let f = fixture();
    f.add_phm_binding();
    let out = f.locus(&["doctor"]);
    // warn-level findings (unresolved_phm, phantom_missing) give a WARN
    // verdict — `locus doctor` exits 1 so it can gate CI.
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let t = text(&out);
    assert!(
        t.contains("credentials  1 unavailable: provider=github source=phantom code=unsupported-integration"),
        "{t}"
    );
    assert!(
        t.contains(
            "cause unsupported-integration: Phantom credential integration unsupported; use an explicit env:VAR reference"
        ),
        "{t}"
    );
    no_locators_or_refs(&t);
}

#[test]
fn doctor_json_reports_the_issue_without_names_or_values() {
    let f = fixture();
    f.add_phm_binding();
    let out = f.locus(&["doctor", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let v: serde_json::Value = common::json(&out);
    let unresolved = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["code"] == "unresolved_phm")
        .unwrap_or_else(|| panic!("no unresolved_phm finding: {v}"));
    let msg = unresolved["message"].as_str().unwrap();
    assert!(
        msg.contains("provider=github source=phantom code=unsupported-integration"),
        "{msg}"
    );
    no_locators_or_refs(&text(&out));
}

// --------------------------------------------------------------------- exec

#[test]
fn exec_warns_per_unresolved_env_credential_in_the_line_shape() {
    let f = fixture();
    // quickstart pins `personal`; none of its env: refs are set.
    let out = f.exec("personal", &[]);
    assert!(out.status.success(), "exec failed: {}", text(&out));
    assert!(f.marker().exists(), "child did not run");
    let err = String::from_utf8_lossy(&out.stderr);
    for (provider, env) in [
        ("supabase", "SUPABASE_ACCESS_TOKEN"),
        (
            "github",
            "GH_TOKEN,GITHUB_TOKEN,GITHUB_PERSONAL_ACCESS_TOKEN",
        ),
        ("vercel", "VERCEL_TOKEN"),
    ] {
        let line = format!(
            "binding=personal provider={provider} source=environment code=unavailable env={env}: environment variable not set"
        );
        assert!(
            err.contains(&format!(
                "unresolved credential, child runs without it (--strict-creds to fail): {line}"
            )),
            "missing {line}: {err}"
        );
    }
}

#[test]
fn exec_with_the_env_var_set_resolves_and_stays_quiet_for_that_provider() {
    let f = fixture();
    let out = f.locus_env(
        &[
            "exec",
            "--expect",
            "personal",
            "--",
            "sh",
            "-c",
            "test -n \"$GH_TOKEN\" && touch gh-ok",
        ],
        &[("LOCUS_GH_TOKEN_PERSONAL", "fixture-token-value")],
    );
    assert!(out.status.success(), "{}", text(&out));
    assert!(f.cwd.path().join("gh-ok").exists());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !err.contains("provider=github"),
        "github resolved yet still warned: {err}"
    );
    assert!(
        !err.contains("fixture-token-value"),
        "secret value leaked: {err}"
    );
}

#[test]
fn strict_creds_refuses_before_the_child_and_lists_every_failure() {
    let f = fixture();
    let out = f.exec("personal", &["--strict-creds"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(
        !f.marker().exists(),
        "child ran under --strict-creds refusal"
    );
    let t = text(&out);
    assert!(
        t.contains("credential resolve failed (--strict-creds):"),
        "{t}"
    );
    for provider in ["supabase", "github", "vercel"] {
        assert!(t.contains(&format!("provider={provider} ")), "{t}");
    }
    assert!(t.contains("child did not start"), "{t}");
}

#[test]
fn exec_phm_binding_refuses_at_preflight_and_names_no_locator() {
    let f = fixture();
    f.add_phm_binding();
    let enter = f.locus(&["enter", "phmb"]);
    assert!(enter.status.success(), "enter phmb: {}", text(&enter));
    // Since v0.5.1 `phm:` resolution fails closed before the child or any
    // session effect: the refusal explains the unsupported integration and
    // the env:VAR workaround — never the locator string.
    for extra in [&[][..], &["--strict-creds"][..]] {
        let out = f.exec("phmb", extra);
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        assert!(!f.marker().exists(), "child ran on phm preflight refusal");
        let t = text(&out);
        assert!(t.contains("credential preflight failed"), "{t}");
        assert!(
            t.contains("Phantom credential integration unsupported"),
            "{t}"
        );
        assert!(t.contains("env:VAR"), "{t}");
        no_locators_or_refs(&t);
    }
}

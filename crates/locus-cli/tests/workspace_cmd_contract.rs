//! Behavior contract of `locus workspace`: the `.locus.toml` it writes always
//! names bindings that can exist, lists the default first in the allowlist,
//! and is never written (or replaced) by a refused run.

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;
use common::{json, read_cap, stderr as err, stdout as out};
use locus_core::WorkspaceConfig;
use std::path::Path;
use std::process::{Command, Output};

fn locus(home: &Path, cwd: &Path, cap: Option<&str>, args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_locus"));
    c.args(args)
        .env_remove("LOCUS_CONTROL_CAPABILITY")
        .env_remove("LOCUS_SESSION_ID")
        .env("LOCUS_HOME", home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("NO_COLOR", "1")
        .current_dir(cwd);
    if let Some(cap) = cap {
        c.env("LOCUS_CONTROL_CAPABILITY", cap);
    }
    c.output().unwrap()
}

/// A home with the `personal` and `acme` sample bindings, an empty project
/// directory, and the operator capability.
fn setup() -> (tempfile::TempDir, tempfile::TempDir, String) {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let init = locus(
        home.path(),
        project.path(),
        None,
        &["init", "--with-samples"],
    );
    assert!(init.status.success(), "{}", err(&init));
    let cap = read_cap(home.path()).trim().to_string();
    (home, project, cap)
}

fn policy(project: &Path) -> WorkspaceConfig {
    let raw = std::fs::read_to_string(project.join(".locus.toml")).unwrap();
    WorkspaceConfig::parse(&raw).unwrap()
}

#[test]
fn the_allowlist_is_the_default_then_each_allowed_alias_once() {
    let (home, project, cap) = setup();
    let o = locus(
        home.path(),
        project.path(),
        Some(&cap),
        &[
            "--json",
            "workspace",
            "--default",
            " personal ",
            "--allow",
            "acme, personal,,ghost,acme",
            "--require-pin",
        ],
    );
    assert!(o.status.success(), "{}", err(&o));
    let v = json(&o);
    assert_eq!(v["ok"], true);
    assert_eq!(v["default_binding"], "personal");
    assert_eq!(
        v["allowed_bindings"],
        serde_json::json!(["personal", "acme", "ghost"])
    );
    assert_eq!(v["require_pin"], true);
    // A name with no local binding is reported, not refused.
    assert_eq!(v["unknown_bindings"], serde_json::json!(["ghost"]));

    // The file on disk says what the command reported.
    let cfg = policy(project.path());
    assert_eq!(cfg.default_binding.as_deref(), Some("personal"));
    assert_eq!(cfg.allowed_bindings, ["personal", "acme", "ghost"]);
    assert!(cfg.require_pin);

    // The default it wrote is the one a bare `locus enter` picks up.
    let enter = locus(home.path(), project.path(), Some(&cap), &["enter"]);
    assert!(enter.status.success(), "{}", err(&enter));
    assert!(out(&enter).contains("entered personal"), "{}", out(&enter));
}

/// An empty `--default` used to be written as `default_binding = ""` with
/// `allowed_bindings = [""]`: an allowlist no binding satisfies, so every
/// `locus enter <alias>` in that directory was refused.
#[test]
fn a_name_no_binding_can_carry_is_refused_and_nothing_is_written() {
    let (home, project, cap) = setup();
    let refused: [(&[&str], &str); 7] = [
        (&["--default", ""], "invalid --default alias"),
        (&["--default", "   "], "invalid --default alias"),
        (&["--default", "two words"], "invalid --default alias"),
        (&["--default", "../elsewhere"], "invalid --default alias"),
        (&["--default", "$(id)"], "invalid --default alias"),
        (
            &["--default", "personal", "--allow", "acme,two words"],
            "invalid --allow alias",
        ),
        (
            &["--default", "personal", "--allow", "a/b"],
            "invalid --allow alias",
        ),
    ];
    for (flags, expected) in refused {
        for dry_run in [false, true] {
            let mut args = vec!["workspace"];
            args.extend_from_slice(flags);
            if dry_run {
                args.push("--dry-run");
            }
            let o = locus(home.path(), project.path(), Some(&cap), &args);
            assert!(!o.status.success(), "{args:?} must be refused");
            let e = err(&o);
            assert!(e.contains(expected), "{args:?}: {e}");
            assert!(e.contains("letters, digits, '-', '_'"), "{args:?}: {e}");
            assert!(
                !project.path().join(".locus.toml").exists(),
                "{args:?} wrote a policy file"
            );
        }
    }
    // The directory is still an ordinary one: any binding can be entered.
    let enter = locus(home.path(), project.path(), Some(&cap), &["enter", "acme"]);
    assert!(enter.status.success(), "{}", err(&enter));
}

#[test]
fn an_existing_policy_survives_every_refused_run_and_force_replaces_it_whole() {
    let (home, project, cap) = setup();
    let file = project.path().join(".locus.toml");
    let first = locus(
        home.path(),
        project.path(),
        Some(&cap),
        &[
            "workspace",
            "--default",
            "acme",
            "--allow",
            "personal",
            "--require-pin",
        ],
    );
    assert!(first.status.success(), "{}", err(&first));
    let before = std::fs::read(&file).unwrap();

    let refused: [(Option<&str>, &[&str]); 4] = [
        // No --force.
        (Some(&cap), &["workspace", "--default", "personal"]),
        // --force with a bad name.
        (Some(&cap), &["workspace", "--default", "", "--force"]),
        // --force without the operator capability.
        (None, &["workspace", "--default", "personal", "--force"]),
        // --dry-run plans, it does not write.
        (
            Some(&cap),
            &["workspace", "--default", "personal", "--force", "--dry-run"],
        ),
    ];
    for (cap, args) in refused {
        let o = locus(home.path(), project.path(), cap, args);
        if !args.contains(&"--dry-run") {
            assert!(!o.status.success(), "{args:?} must be refused");
        }
        assert_eq!(std::fs::read(&file).unwrap(), before, "{args:?}");
    }

    let forced = locus(
        home.path(),
        project.path(),
        Some(&cap),
        &["workspace", "--default", "personal", "--force"],
    );
    assert!(forced.status.success(), "{}", err(&forced));
    // Replaced, not merged: the old allowlist and require_pin are gone.
    let cfg = policy(project.path());
    assert_eq!(cfg.default_binding.as_deref(), Some("personal"));
    assert_eq!(cfg.allowed_bindings, ["personal"]);
    assert!(!cfg.require_pin);
}

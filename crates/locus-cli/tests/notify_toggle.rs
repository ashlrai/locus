//! Behavior contract of `locus notify on|off|status`: banners are opt-in,
//! toggling needs the operator's control capability, and the kill switches
//! (`LOCUS_NOTIFY=0`, `CI`, `LOCUS_QUIET`) beat a saved opt-in.
#![cfg(unix)]

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;
use common::{read_cap, stderr as err, stdout as out};
use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output};

fn locus(home: &Path, cap: Option<&str>, env: &[(&str, &str)], args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_locus"));
    c.args(args)
        .env_remove("LOCUS_CONTROL_CAPABILITY")
        .env_remove("LOCUS_SESSION_ID")
        .env_remove("LOCUS_NOTIFY")
        .env_remove("LOCUS_QUIET")
        .env_remove("CI")
        .env("LOCUS_HOME", home)
        .env("NO_COLOR", "1")
        .current_dir(home);
    if let Some(cap) = cap {
        c.env("LOCUS_CONTROL_CAPABILITY", cap);
    }
    for (k, v) in env {
        c.env(k, v);
    }
    c.output().unwrap()
}

fn status(home: &Path, env: &[(&str, &str)]) -> Value {
    let o = locus(home, None, env, &["notify", "status", "--json"]);
    assert!(o.status.success(), "{}", err(&o));
    serde_json::from_str(out(&o).lines().last().unwrap()).unwrap()
}

#[test]
fn notifications_are_off_until_the_operator_opts_in_and_kill_switches_win() {
    let home = tempfile::tempdir().unwrap();
    let init = locus(home.path(), None, &[], &["init"]);
    assert!(init.status.success(), "{}", err(&init));
    let cap = read_cap(home.path());
    let cap = cap.trim();

    let v = status(home.path(), &[]);
    assert_eq!(
        (&v["config_enabled"], &v["effective"]),
        (&false.into(), &false.into())
    );

    // No capability: refused, and nothing is saved.
    let refused = locus(home.path(), None, &[], &["notify", "on"]);
    assert!(!refused.status.success());
    assert_eq!(status(home.path(), &[])["config_enabled"], false);

    let on = locus(home.path(), Some(cap), &[], &["notify", "on"]);
    assert!(on.status.success(), "{}", err(&on));
    let v = status(home.path(), &[]);
    assert_eq!(
        (&v["config_enabled"], &v["effective"]),
        (&true.into(), &true.into())
    );

    for env in [("LOCUS_NOTIFY", "0"), ("CI", "true"), ("LOCUS_QUIET", "1")] {
        let v = status(home.path(), &[env]);
        assert_eq!(v["config_enabled"], true, "{env:?}");
        assert_eq!(v["effective"], false, "{env:?} must beat a saved opt-in");
    }

    let off = locus(home.path(), Some(cap), &[], &["notify", "off"]);
    assert!(off.status.success(), "{}", err(&off));
    let v = status(home.path(), &[]);
    assert_eq!(
        (&v["config_enabled"], &v["effective"]),
        (&false.into(), &false.into())
    );

    // The env opt-in works without touching config.
    let v = status(home.path(), &[("LOCUS_NOTIFY", "1")]);
    assert_eq!(
        (&v["config_enabled"], &v["effective"]),
        (&false.into(), &true.into())
    );
}

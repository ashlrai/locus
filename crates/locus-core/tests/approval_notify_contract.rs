//! Behavior contract for opt-in approval notifications: they are silent unless
//! the operator opted in, every kill switch beats every opt-in, and the banner
//! text never claims that a local review is authority.

use chrono::Utc;
use locus_core::approval::{
    notification_body, partial_grant_notification_body, ApprovalAuthority, ApprovalGrant,
    ApprovalStatus,
};
use locus_core::{notifications_enabled, ApprovalRecord};

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;

/// Fresh `$LOCUS_HOME` with an optional `[notify]` opt-in, and a clean
/// notification environment, for the lifetime of the guard.
fn setup(config_opt_in: bool, vars: &[(&str, &str)]) -> (common::EnvGuard, tempfile::TempDir) {
    let home = tempfile::tempdir().unwrap();
    if config_opt_in {
        std::fs::write(
            home.path().join("config.toml"),
            "[notify]\nenabled = true\n",
        )
        .unwrap();
    }
    let mut env = common::EnvGuard::acquire();
    env.set("LOCUS_HOME", home.path());
    for key in ["CI", "LOCUS_QUIET", "LOCUS_NOTIFY"] {
        env.remove(key);
    }
    for (k, v) in vars {
        env.set(k, v);
    }
    (env, home)
}

#[test]
fn off_by_default_and_on_only_after_an_explicit_opt_in() {
    {
        let _s = setup(false, &[]);
        assert!(!notifications_enabled());
    }
    for token in ["1", "true", "YES", "on"] {
        let _s = setup(false, &[("LOCUS_NOTIFY", token)]);
        assert!(notifications_enabled(), "LOCUS_NOTIFY={token}");
    }
    {
        let _s = setup(true, &[]);
        assert!(notifications_enabled(), "config opt-in");
    }
    // An unrecognised value is not an opt-in.
    let _s = setup(false, &[("LOCUS_NOTIFY", "maybe")]);
    assert!(!notifications_enabled());
}

#[test]
fn every_kill_switch_beats_every_opt_in() {
    for opt_in_config in [false, true] {
        for kill in [("CI", "true"), ("LOCUS_QUIET", "1"), ("LOCUS_NOTIFY", "0")] {
            let mut vars = vec![kill];
            if kill.0 != "LOCUS_NOTIFY" {
                vars.push(("LOCUS_NOTIFY", "1"));
            }
            let _s = setup(opt_in_config, &vars);
            assert!(
                !notifications_enabled(),
                "{kill:?} must silence notifications (config opt-in: {opt_in_config})"
            );
        }
    }
}

fn record(grants: &[&str]) -> ApprovalRecord {
    ApprovalRecord {
        id: "appr_aabbccddeeff001122334455".into(),
        tool: "supabase.table.delete".into(),
        binding: "acme".into(),
        args_digest: "sha256:digest-must-not-leak".into(),
        created_at: Utc::now(),
        status: ApprovalStatus::Pending,
        session_id: "ses_must_not_leak".into(),
        requester: "agent".into(),
        grants: grants
            .iter()
            .map(|p| ApprovalGrant {
                principal: (*p).into(),
                granted_at: Utc::now(),
                authority: ApprovalAuthority::LocalAdvisory,
                envelope_id: None,
            })
            .collect(),
        expires_at: None,
        granted_at: None,
    }
}

#[test]
fn partial_grant_banner_counts_distinct_principals_and_disclaims_authority() {
    let body = partial_grant_notification_body(&record(&["alice"]));
    for needle in [
        "supabase.table.delete",
        "acme",
        "1/2",
        "alice",
        "appr_aabbccddeeff001122334455",
        "authority still required",
    ] {
        assert!(body.contains(needle), "missing {needle:?}: {body}");
    }

    // A grant-less record still renders a placeholder rather than an empty list.
    assert!(partial_grant_notification_body(&record(&[])).contains("0/2 (-)"));
    // The same principal twice is listed once.
    let twice = partial_grant_notification_body(&record(&["alice", "alice"]));
    assert_eq!(twice.matches("alice").count(), 1, "{twice}");
}

#[test]
fn banners_never_carry_the_args_digest_or_the_session_id() {
    let rec = record(&["alice"]);
    for body in [
        notification_body(&rec),
        partial_grant_notification_body(&rec),
    ] {
        assert!(!body.contains("digest-must-not-leak"), "{body}");
        assert!(!body.contains("ses_must_not_leak"), "{body}");
    }
}

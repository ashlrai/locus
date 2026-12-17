//! Public contract of `config.toml` handling as seen by doctor/status and the
//! budget gate: zero caps mean "unset", a corrupt file degrades to defaults,
//! autopin misconfiguration is reported with an actionable note, and env
//! booleans parse the documented tokens. Env-driven checks share one test.

use locus_core::config::{
    config_path, env_bool, env_truthy, load_config, AutopinStatus, BudgetConfig, LocusConfig,
};

#[test]
fn budget_caps_treat_zero_as_unset() {
    let cfg = LocusConfig::parse("[budget]\nmax_actions = 0\nmax_minutes = 0\n").unwrap();
    assert_eq!(cfg.budget.actions_cap(), None);
    assert_eq!(cfg.budget.minutes_cap(), None);
    assert!(!cfg.budget.is_enabled());

    let cfg = LocusConfig::parse("[budget]\nmax_actions = 200\n").unwrap();
    assert_eq!(cfg.budget.actions_cap(), Some(200));
    assert_eq!(cfg.budget.minutes_cap(), None);
    assert!(cfg.budget.is_enabled());

    let only_minutes = BudgetConfig {
        max_actions: None,
        max_minutes: Some(90),
    };
    assert!(only_minutes.is_enabled());
    // Unset caps are not written back out.
    let out = LocusConfig::default().to_toml().unwrap();
    assert!(
        !out.contains("max_actions") && !out.contains("max_minutes"),
        "{out}"
    );
}

#[test]
fn unreadable_or_corrupt_config_never_blocks_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(load_config(dir.path()), LocusConfig::default());
    std::fs::write(config_path(dir.path()), "[budget\nmax_actions = ").unwrap();
    assert_eq!(load_config(dir.path()), LocusConfig::default());
    // Wrong-typed value: the strict loader errors, the lenient one defaults.
    std::fs::write(
        config_path(dir.path()),
        "[budget]\nmax_actions = \"many\"\n",
    )
    .unwrap();
    assert!(LocusConfig::load(&config_path(dir.path())).is_err());
    assert_eq!(load_config(dir.path()), LocusConfig::default());
}

fn status(toml: Option<&str>) -> AutopinStatus {
    let dir = tempfile::tempdir().unwrap();
    let path = config_path(dir.path());
    let cfg = toml.map(|t| {
        std::fs::write(&path, t).unwrap();
        LocusConfig::parse(t).unwrap()
    });
    AutopinStatus::from_config(&path, cfg.as_ref())
}

#[test]
fn autopin_status_reports_each_misconfiguration_with_a_note() {
    let absent = status(None);
    assert!(absent.ok && !absent.present);
    assert!(absent.note.unwrap().contains("not present"));

    let empty = status(Some(""));
    assert!(empty.ok && empty.present && empty.auto_pin.is_none());
    assert!(empty.note.unwrap().contains("manual pin only"));

    for v in ["cwd", "none", "last"] {
        let s = status(Some(&format!("[clients]\nauto_pin = \"{v}\"\n")));
        assert!(s.ok && s.note.is_none(), "{v}: {:?}", s.note);
    }

    let bad = status(Some("[clients]\nauto_pin = \"Cwd\"\n"));
    assert!(!bad.ok);
    assert!(bad.note.unwrap().contains("expected cwd|none|last"));

    let no_rules = status(Some("[autopin]\nenabled = true\n"));
    assert!(!no_rules.ok && no_rules.remote_autopin_enabled && no_rules.remote_rules == 0);
    assert!(no_rules
        .note
        .unwrap()
        .contains("no [[autopin.remotes]] rules"));

    let with_rules = status(Some(
        "[autopin]\nenabled = true\n[[autopin.remotes]]\nmatch = \"github.com/acme\"\nbinding = \"acme\"\n",
    ));
    assert!(with_rules.ok && with_rules.remote_rules == 1);
    assert!(with_rules.note.unwrap().contains("1 remote rule(s)"));

    // Both problems at once are both reported.
    let both = status(Some(
        "[clients]\nauto_pin = \"x\"\n[autopin]\nenabled = true\n",
    ));
    let note = both.note.unwrap();
    assert!(
        !both.ok && note.contains("unknown auto_pin") && note.contains("no [[autopin.remotes]]")
    );
}

#[test]
fn env_booleans_read_the_process_environment() {
    const KEY: &str = "LOCUS_TEST_CONFIG_CONTRACT_FLAG";
    std::env::remove_var(KEY);
    assert_eq!(env_bool(KEY), None);
    assert!(!env_truthy(KEY));
    for (raw, want) in [
        ("1", Some(true)),
        (" On ", Some(true)),
        ("off", Some(false)),
        ("", None),
        ("maybe", None),
    ] {
        std::env::set_var(KEY, raw);
        assert_eq!(env_bool(KEY), want, "{raw:?}");
        assert_eq!(env_truthy(KEY), want == Some(true), "{raw:?}");
    }
    std::env::remove_var(KEY);
}

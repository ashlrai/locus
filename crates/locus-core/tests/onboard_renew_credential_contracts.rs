//! Behavior contracts for three operator-facing surfaces that had no
//! integration coverage in `locus-core`:
//!
//! 1. `locus onboard`: ambient-identity detection (labels only, the preview
//!    detector runs no external program), the resumable refs-only plan, and
//!    the plan-to-binding conversion.
//! 2. `locus renew`: the pure expiry arithmetic shared by the real renew and
//!    its `--dry-run` plan (`renew_bounds`).
//! 3. Credential diagnostics: the provider label and Phantom name grammar
//!    that `locus doctor` and the credential diagnostics match on.

use chrono::{Duration, Utc};
use locus_core::credential::valid_phantom_name;
use locus_core::onboard::{detect_ambient_candidates_read_only, DetectedCandidate};
use locus_core::{
    migrate_legacy_phantom_ref, renew_bounds, safe_provider_label, steps, Binding, CredentialRef,
    OnboardPlan, PinSource, PlannedBinding, Policy, Scope, SealKey, Session,
};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

/// Detection reads process env; serialize it with the tests that mutate env.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn env_lock() -> MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

// ── 1. `locus onboard` ─────────────────────────────────────────────────────

/// Candidates from the file probes only (env probes depend on the host).
fn file_candidates(home: &Path, cwd: &Path) -> Vec<DetectedCandidate> {
    let _env = env_lock();
    detect_ambient_candidates_read_only(home, cwd)
        .into_iter()
        .filter(|c| c.source != "env")
        .collect()
}

fn hints<'a>(cands: &'a [DetectedCandidate], source: &str) -> Vec<&'a str> {
    cands
        .iter()
        .filter(|c| c.source == source)
        .map(|c| c.account_hint.as_str())
        .collect()
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[test]
fn file_probes_report_account_labels_in_a_stable_order() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    write(
        &home.path().join(".aws/config"),
        "[default]\nregion = us-west-2\n[profile acme-prod]\nregion = us-east-1\n[profile acme-prod]\n",
    );
    write(
        &home.path().join(".ashlr/config.json"),
        r#"{"accounts": ["personal", {"name": "acme"}, 7], "tenants": ["personal"], "token": "not-a-label"}"#,
    );
    write(
        &cwd.path().join(".mcp.json"),
        r#"{"mcpServers": {"Linear": {"command": "npx", "env": {"LINEAR_API_KEY": "canary-value"}}}}"#,
    );

    let cands = file_candidates(home.path(), cwd.path());
    assert_eq!(hints(&cands, "aws-config"), ["default", "acme-prod"]);
    assert_eq!(hints(&cands, "ashlr-config"), ["personal", "acme"]);
    assert_eq!(hints(&cands, "mcp-json"), ["Linear"]);
    let linear = cands.iter().find(|c| c.source == "mcp-json").unwrap();
    assert_eq!(
        linear.provider, "linear",
        "provider ids are lowercase; the hint keeps the operator's spelling"
    );
    assert!(cands.iter().all(|c| c.source != "gh"));

    // Only names are reported: no file value reaches a candidate.
    let rendered = serde_json::to_string(&cands).unwrap();
    for value in ["canary-value", "not-a-label", "us-east-1", "npx"] {
        assert!(!rendered.contains(value), "{value} leaked: {rendered}");
    }
    // Same inputs, same answer (the wizard stores `source|provider|hint` keys).
    assert_eq!(cands, file_candidates(home.path(), cwd.path()));
}

#[test]
fn a_flat_mcp_json_is_read_like_the_wrapped_shape() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    write(&cwd.path().join(".mcp.json"), r#"{"notion": {}}"#);
    let cands = file_candidates(home.path(), cwd.path());
    assert_eq!(hints(&cands, "mcp-json"), ["notion"]);
}

#[test]
fn missing_or_malformed_probe_files_yield_nothing() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    assert!(file_candidates(home.path(), cwd.path()).is_empty());

    write(&home.path().join(".aws/config"), "[profile ]\n[profile\n");
    write(&home.path().join(".ashlr/config.json"), "{oops");
    write(&cwd.path().join(".mcp.json"), "[1, 2");
    assert!(file_candidates(home.path(), cwd.path()).is_empty());
}

/// A cloned repository controls `.mcp.json`. The wizard prints every hint to
/// the operator's terminal, so a name that carries control characters (an
/// escape sequence, a forged extra line) or is implausibly long is dropped.
#[test]
fn labels_that_could_rewrite_the_terminal_are_dropped() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let long = "x".repeat(65);
    write(
        &home.path().join(".aws/config"),
        &format!("[profile ok-profile]\n[profile bad\u{1b}[2Kprofile]\n[profile {long}]\n"),
    );
    write(
        &home.path().join(".ashlr/config.json"),
        &serde_json::json!({"accounts": ["ok-account", "bad\naccount", "bad\u{7}bell", long]})
            .to_string(),
    );
    write(
        &cwd.path().join(".mcp.json"),
        &serde_json::json!({"mcpServers": {
            "ok-server": {},
            "evil\u{1b}[1A\u{1b}[2Kgithub  acme  verified": {},
            "two\nlines": {},
            long.clone(): {},
        }})
        .to_string(),
    );

    let cands = file_candidates(home.path(), cwd.path());
    assert_eq!(hints(&cands, "aws-config"), ["ok-profile"]);
    assert_eq!(hints(&cands, "ashlr-config"), ["ok-account"]);
    assert_eq!(hints(&cands, "mcp-json"), ["ok-server"]);
    for c in &cands {
        for field in [&c.provider, &c.account_hint, &c.detail] {
            assert!(!field.chars().any(char::is_control), "{field:?}");
        }
    }
}

#[test]
fn env_probe_reports_the_variable_name_and_never_its_value() {
    let _env = env_lock();
    let home = tempfile::tempdir().unwrap();
    let previous = std::env::var_os("RESEND_API_KEY");
    std::env::set_var("RESEND_API_KEY", "re_canary_value_do_not_print");
    let cands = detect_ambient_candidates_read_only(home.path(), home.path());
    match previous {
        Some(value) => std::env::set_var("RESEND_API_KEY", value),
        None => std::env::remove_var("RESEND_API_KEY"),
    }

    let found = cands
        .iter()
        .find(|c| c.source == "env" && c.account_hint == "RESEND_API_KEY")
        .expect("a set provider variable is a candidate");
    assert_eq!(found.provider, "resend");
    assert!(!serde_json::to_string(&cands)
        .unwrap()
        .contains("re_canary_value_do_not_print"));
}

/// `locus onboard --dry-run` must not run `gh`: even a status command can
/// refresh tokens or touch the keyring. The real wizard does run it.
#[cfg(unix)]
#[test]
fn the_preview_detector_never_executes_the_github_cli() {
    use locus_core::onboard::detect_ambient_candidates;
    use std::os::unix::fs::PermissionsExt;

    let _env = env_lock();
    let home = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let marker = home.path().join("gh-was-run");
    let gh = bin.path().join("gh");
    std::fs::write(
        &gh,
        format!(
            "#!/bin/sh\nprintf x >> '{}'\nprintf 'Logged in to github.com account octo-cat (keyring)\\n'\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();

    let previous = std::env::var_os("PATH").unwrap_or_default();
    let mut path = std::ffi::OsString::from(bin.path());
    path.push(":");
    path.push(&previous);
    std::env::set_var("PATH", path);

    let preview = detect_ambient_candidates_read_only(home.path(), home.path());
    let ran_during_preview = marker.exists();
    // Positive control: the same PATH does reach `gh` through the full
    // detector. The probe has a short deadline, so allow a loaded host a
    // few attempts to start the script at all.
    let mut full = Vec::new();
    for _ in 0..20 {
        full = detect_ambient_candidates(home.path(), home.path());
        if marker.exists() {
            break;
        }
    }
    std::env::set_var("PATH", previous);

    assert!(!ran_during_preview, "the preview detector executed gh");
    assert!(preview.iter().all(|c| c.source != "gh"), "{preview:?}");
    assert!(marker.exists(), "the full detector never started gh");
    for c in full.iter().filter(|c| c.source == "gh") {
        assert_eq!(
            (c.provider.as_str(), c.account_hint.as_str()),
            ("github", "octo-cat")
        );
    }
}

fn draft(alias: &str) -> PlannedBinding {
    PlannedBinding {
        alias: alias.into(),
        tenant: "acme-corp".into(),
        provider: "github".into(),
        account: "acme".into(),
        credential_ref: "env:GH_ACME".into(),
        read_only: false,
        project_ref: None,
        team_id: None,
        account_id: None,
        org: None,
        repos: vec![],
        description: None,
    }
}

#[test]
fn a_missing_plan_is_a_fresh_version_1_plan() {
    let home = tempfile::tempdir().unwrap();
    let plan = OnboardPlan::load(home.path()).unwrap();
    assert_eq!(plan.version, 1);
    assert!(plan.completed.is_empty() && plan.bindings.is_empty());
    assert!(plan.selected.is_empty() && plan.workspaces.is_empty());
    assert!(
        !OnboardPlan::plan_path(home.path()).exists(),
        "loading never creates the plan file"
    );
}

#[test]
fn a_saved_plan_resumes_exactly_and_reset_discards_it() {
    let home = tempfile::tempdir().unwrap();
    let mut plan = OnboardPlan::load(home.path()).unwrap();
    plan.mark_done(steps::DETECT);
    plan.mark_done(steps::DETECT);
    plan.mark_done(steps::TENANTS);
    plan.bindings.push(PlannedBinding {
        read_only: true,
        org: Some("acme-org".into()),
        repos: vec!["acme-org/app".into()],
        ..draft("acme")
    });
    plan.selected.push("gh|github|octo-cat".into());
    plan.workspaces.push("/work/acme".into());
    plan.save(home.path()).unwrap();

    let path = OnboardPlan::plan_path(home.path());
    assert_eq!(path, home.path().join("onboard-plan.json"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the plan is private to the operator");
    }

    let resumed = OnboardPlan::load(home.path()).unwrap();
    assert_eq!(resumed.version, 1);
    assert_eq!(
        resumed.completed,
        [steps::DETECT, steps::TENANTS],
        "marking a step done twice records it once"
    );
    assert!(resumed.is_done(steps::TENANTS) && !resumed.is_done(steps::CREDENTIALS));
    assert_eq!(resumed.bindings, plan.bindings);
    assert_eq!(resumed.selected, plan.selected);
    assert_eq!(resumed.workspaces, plan.workspaces);

    OnboardPlan::reset(home.path()).unwrap();
    assert!(!path.exists());
    OnboardPlan::reset(home.path()).expect("resetting with no plan is not an error");
    assert!(OnboardPlan::load(home.path()).unwrap().bindings.is_empty());
}

#[test]
fn a_plan_with_only_a_version_loads_and_a_damaged_one_names_the_fix() {
    let home = tempfile::tempdir().unwrap();
    let path = OnboardPlan::plan_path(home.path());

    std::fs::write(&path, r#"{"version": 1}"#).unwrap();
    let plan = OnboardPlan::load(home.path()).unwrap();
    assert!(plan.completed.is_empty() && plan.bindings.is_empty());

    for damaged in ["{", r#"{"version": 1, "bindings": [{"alias": "acme"}]}"#] {
        std::fs::write(&path, damaged).unwrap();
        let err = OnboardPlan::load(home.path()).unwrap_err().to_string();
        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(err.contains("`locus onboard --reset`"), "{err}");
    }
}

#[test]
fn a_reviewed_draft_becomes_a_binding_the_store_accepts() {
    let binding = PlannedBinding {
        read_only: true,
        project_ref: Some("proj-1".into()),
        team_id: Some("team-1".into()),
        account_id: Some("acct-1".into()),
        org: Some("acme-org".into()),
        repos: vec!["acme-org/app".into(), "acme-org/site".into()],
        ..draft("acme-prod")
    }
    .into_binding()
    .unwrap();

    assert_eq!(binding.id, "bnd_acme-prod");
    assert_eq!(binding.alias, "acme-prod");
    assert_eq!(binding.tenant, "acme-corp");
    assert_eq!(binding.principal, None);
    assert_eq!(
        binding.description.as_deref(),
        Some("created by locus onboard")
    );
    assert_eq!(binding.policy, Policy::default());
    assert_eq!(binding.providers.len(), 1);
    let provider = &binding.providers[0];
    assert_eq!(provider.provider, "github");
    assert_eq!(provider.account, "acme");
    assert_eq!(provider.credential_ref, "env:GH_ACME");
    assert!(provider.upstream.is_none());
    assert_eq!(
        provider.scope,
        Scope {
            project_ref: Some("proj-1".into()),
            team_id: Some("team-1".into()),
            account_id: Some("acct-1".into()),
            read_only: Some(true),
            orgs: vec!["acme-org".into()],
            repos: vec!["acme-org/app".into(), "acme-org/site".into()],
            ..Scope::default()
        }
    );

    binding.validate().expect("the store accepts it as written");
    let reparsed = Binding::parse_toml(&binding.to_toml().unwrap()).unwrap();
    assert_eq!(reparsed, binding);
}

#[test]
fn an_unscoped_draft_freezes_nothing_and_keeps_its_own_description() {
    let binding = PlannedBinding {
        description: Some("acme production".into()),
        ..draft("acme")
    }
    .into_binding()
    .unwrap();
    assert_eq!(binding.description.as_deref(), Some("acme production"));
    assert_eq!(
        binding.providers[0].scope,
        Scope::default(),
        "read_only = false writes no read_only key at all"
    );
}

/// `validate` is the gate the wizard runs over every draft before it writes
/// the first binding: a draft it accepts must never fail later at save,
/// which would leave a plan half applied.
#[test]
fn validate_rejects_every_draft_the_store_would_refuse() {
    let rejected = [
        (
            "blank alias",
            PlannedBinding {
                alias: " ".into(),
                ..draft("acme")
            },
        ),
        (
            "blank tenant",
            PlannedBinding {
                tenant: "".into(),
                ..draft("acme")
            },
        ),
        (
            "blank provider",
            PlannedBinding {
                provider: "".into(),
                ..draft("acme")
            },
        ),
        (
            "blank account",
            PlannedBinding {
                account: "\t".into(),
                ..draft("acme")
            },
        ),
        ("path alias", draft("../escape")),
        ("spaced alias", draft("acme prod")),
    ];
    for (what, bad) in rejected {
        assert!(bad.validate().is_err(), "{what} passed validate");
        assert!(bad.into_binding().is_err(), "{what} became a binding");
    }

    let ok = draft("acme");
    ok.validate().unwrap();
    ok.into_binding().unwrap().validate().unwrap();
}

#[test]
fn a_draft_holding_a_raw_token_is_refused_without_echoing_it() {
    for raw in [
        "ghp_rawtokenvalue0123456789",
        "GH_ACME",
        "",
        " env:GH_ACME",
        "env:",
        "env:9BAD",
        "phm:lowercase",
        "test:inline-secret",
    ] {
        let bad = PlannedBinding {
            credential_ref: raw.into(),
            ..draft("acme")
        };
        let err = bad.validate().unwrap_err().to_string();
        assert!(err.contains("`acme`"), "names the binding: {err}");
        assert!(err.contains("env:VAR"), "names the fix: {err}");
        if raw.len() > 8 {
            assert!(!err.contains(raw.trim()), "echoed the value: {err}");
        }
        assert!(bad.into_binding().is_err());
    }
    for good in ["env:GH_ACME", "env:_private", "phm:GH_ACME"] {
        PlannedBinding {
            credential_ref: good.into(),
            ..draft("acme")
        }
        .validate()
        .unwrap();
    }
}

// ── 2. `locus renew` bounds ────────────────────────────────────────────────

fn renewable(max_ttl: Option<&str>, lifetime: Option<&str>) -> Binding {
    let mut binding = draft("acme").into_binding().unwrap();
    binding.policy.max_ttl = max_ttl.map(str::to_string);
    binding.policy.max_session_lifetime = lifetime.map(str::to_string);
    binding
}

/// A pin made `age` ago that expires `remaining` from now.
fn pin(binding: &Binding, age: Duration, remaining: Duration) -> Session {
    let mut session = Session::new(
        &binding.id,
        &binding.alias,
        &binding.tenant,
        None,
        PinSource::Explicit,
        None,
        Duration::hours(1),
        "/tmp/locus-worker".into(),
        &SealKey::generate(),
    );
    let now = Utc::now();
    session.pinned_at = now - age;
    session.expires_at = now + remaining;
    session
}

fn refusal(session: &Session, binding: &Binding) -> String {
    renew_bounds(session, binding).unwrap_err().to_string()
}

#[test]
fn renew_is_opt_in_per_binding() {
    let binding = renewable(Some("8h"), None);
    let err = refusal(
        &pin(&binding, Duration::zero(), Duration::hours(1)),
        &binding,
    );
    assert!(err.contains("renew is disabled for 'acme'"), "{err}");
    assert!(err.contains("policy.max_session_lifetime"), "{err}");
    assert!(err.contains("`locus enter acme`"), "{err}");
}

#[test]
fn renew_extends_by_max_ttl_from_now_while_the_lifetime_allows() {
    let binding = renewable(Some("2h"), Some("24h"));
    let session = pin(&binding, Duration::hours(1), Duration::minutes(10));
    let before = Utc::now();
    let (expiry, lifetime_ends, capped_by) = renew_bounds(&session, &binding).unwrap();
    let after = Utc::now();

    assert_eq!(capped_by, "max_ttl");
    assert_eq!(lifetime_ends, session.pinned_at + Duration::hours(24));
    assert!(expiry > before + Duration::hours(2) - Duration::seconds(1));
    assert!(expiry <= after + Duration::hours(2));
    assert_eq!(
        expiry.timestamp_subsec_nanos(),
        0,
        "whole seconds keep the sealed expiry stable"
    );
}

#[test]
fn an_unset_max_ttl_renews_in_eight_hour_steps() {
    let binding = renewable(None, Some("7d"));
    let session = pin(&binding, Duration::hours(1), Duration::minutes(10));
    let (expiry, _, capped_by) = renew_bounds(&session, &binding).unwrap();
    assert_eq!(capped_by, "max_ttl");
    let step = expiry - Utc::now();
    assert!(step > Duration::hours(8) - Duration::seconds(5) && step <= Duration::hours(8));
}

#[test]
fn renew_never_passes_the_session_lifetime() {
    // Sweep pin ages: whatever renew grants ends at or before
    // `pinned_at + max_session_lifetime`, and extends the pin by >= 1m.
    let binding = renewable(Some("8h"), Some("12h"));
    for age_minutes in (0..12 * 60).step_by(47) {
        let session = pin(
            &binding,
            Duration::minutes(age_minutes),
            Duration::minutes(5),
        );
        let lifetime_end = session.pinned_at + Duration::hours(12);
        match renew_bounds(&session, &binding) {
            Ok((expiry, lifetime_ends, capped_by)) => {
                assert_eq!(lifetime_ends, lifetime_end);
                assert!(
                    expiry <= lifetime_end,
                    "age {age_minutes}m passed the lifetime"
                );
                assert!(expiry >= session.expires_at + Duration::minutes(1));
                let hits_lifetime = age_minutes > 4 * 60;
                assert_eq!(
                    capped_by,
                    if hits_lifetime {
                        "max_session_lifetime"
                    } else {
                        "max_ttl"
                    },
                    "age {age_minutes}m"
                );
                if hits_lifetime {
                    assert_eq!(expiry.timestamp(), lifetime_end.timestamp());
                }
            }
            Err(e) => {
                // Only a pin within ~6m of its lifetime end has nothing to gain.
                assert!(age_minutes > 12 * 60 - 7, "age {age_minutes}m refused: {e}");
            }
        }
    }
}

#[test]
fn a_pin_past_its_lifetime_needs_a_human_re_pin() {
    let binding = renewable(Some("8h"), Some("12h"));
    for remaining in [Duration::minutes(30), -Duration::minutes(30)] {
        let err = refusal(&pin(&binding, Duration::hours(13), remaining), &binding);
        assert!(err.contains("policy.max_session_lifetime (12h)"), "{err}");
        assert!(err.contains("human re-pin required"), "{err}");
        assert!(err.contains("`locus enter acme`"), "{err}");
    }
}

#[test]
fn a_renew_that_gains_under_a_minute_is_refused_with_the_reason() {
    // Already at max_ttl: nothing is wrong, the operator just renewed.
    let binding = renewable(Some("2h"), Some("24h"));
    let fresh = pin(&binding, Duration::zero(), Duration::hours(2));
    let err = refusal(&fresh, &binding);
    assert!(
        err.contains("would not extend the pin by at least 1m"),
        "{err}"
    );
    assert!(err.contains("already at policy.max_ttl"), "{err}");
    assert!(!err.contains("human re-pin required"), "{err}");

    // Already at the lifetime end: only a human re-pin helps.
    let binding = renewable(Some("8h"), Some("12h"));
    let spent = pin(&binding, Duration::hours(11), Duration::hours(1));
    let err = refusal(&spent, &binding);
    assert!(
        err.contains("would not extend the pin by at least 1m"),
        "{err}"
    );
    assert!(err.contains("policy.max_session_lifetime (12h"), "{err}");
    assert!(err.contains("human re-pin required"), "{err}");
}

#[test]
fn an_unparseable_policy_duration_refuses_instead_of_guessing() {
    for (max_ttl, lifetime) in [(Some("soon"), Some("24h")), (Some("8h"), Some("forever"))] {
        let binding = renewable(max_ttl, lifetime);
        let err = refusal(
            &pin(&binding, Duration::zero(), Duration::minutes(5)),
            &binding,
        );
        assert!(err.contains("invalid ttl"), "{err}");
    }
}

// ── 3. Credential diagnostics labels ───────────────────────────────────────

#[test]
fn provider_labels_are_lowercase_identifiers_or_unknown() {
    for (raw, label) in [
        ("github", "github"),
        ("GitHub", "github"),
        ("my_provider-2", "my_provider-2"),
        ("", "unknown"),
        ("git hub", "unknown"),
        ("github\n", "unknown"),
        ("../etc", "unknown"),
        ("gïthub", "unknown"),
        ("github;rm", "unknown"),
    ] {
        assert_eq!(safe_provider_label(raw), label, "{raw:?}");
    }
    assert_eq!(safe_provider_label(&"A".repeat(64)), "a".repeat(64));
    assert_eq!(safe_provider_label(&"a".repeat(65)), "unknown");

    // Diagnostics match issues back to providers by this label, so applying
    // it twice must not change it.
    for raw in ["GitHub", "", "bad label", "unknown"] {
        let once = safe_provider_label(raw);
        assert_eq!(safe_provider_label(&once), once);
    }
}

#[test]
fn phantom_names_are_upper_snake_identifiers() {
    for good in ["GH_ACME", "_PRIVATE", "A", "KEY_2", &"K".repeat(256)] {
        assert!(valid_phantom_name(good), "{good}");
    }
    for bad in [
        "",
        "gh_acme",
        "Gh_ACME",
        "2KEY",
        "GH-ACME",
        "GH ACME",
        "GH_ACME\n",
        "GH_ACMÉ",
        "$(id)",
        &"K".repeat(257),
    ] {
        assert!(!valid_phantom_name(bad), "{bad:?}");
    }
}

#[test]
fn every_reference_surface_agrees_on_the_phantom_name_grammar() {
    for name in [
        "GH_ACME",
        "_X",
        "gh_acme",
        "2KEY",
        "GH-ACME",
        "",
        "ghp_rawtoken",
    ] {
        let valid = valid_phantom_name(name);
        assert_eq!(
            CredentialRef::validate(&format!("phm:{name}")).is_ok(),
            valid,
            "phm:{name}"
        );
        // Legacy bare names migrate only when the result is a valid ref.
        match migrate_legacy_phantom_ref(name) {
            Some(migrated) => {
                assert!(valid, "{name} migrated");
                assert_eq!(migrated, format!("phm:{name}"));
                CredentialRef::validate(&migrated).unwrap();
            }
            None => assert!(!valid, "{name} was not migrated"),
        }
    }
}

#[test]
fn reference_metadata_names_the_scheme_and_never_the_locator() {
    for (raw, source) in [
        ("env:GH_ACME_CANARY", "environment"),
        ("phm:GH_ACME_CANARY", "phantom"),
        ("GH_ACME_CANARY", "unsupported"),
    ] {
        assert_eq!(CredentialRef::parse(raw).source(), source);
    }
    // A stored Phantom reference alone is never usable: no scoped bridge.
    assert!(!CredentialRef::parse("phm:GH_ACME_CANARY").present());
    assert!(!CredentialRef::parse("GH_ACME_CANARY").present());
    // Inline `test:` plaintext is refused by a production build of the crate.
    assert!(CredentialRef::validate("test:inline-secret").is_err());
    assert!(!CredentialRef::parse("test:inline-secret").present());
}

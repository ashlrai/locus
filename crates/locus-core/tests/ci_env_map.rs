//! Public contract for `build_ci_env_map` — the `locus ci env` / `ci mint`
//! export surface — and the PATH helpers operators rely on.
//!
//! The CI map is a *positive construction*: it contains only LOCUS_* identity
//! variables and the pinned binding's frozen scope, never the parent process
//! environment. Resolved secrets appear only under the double opt-in of
//! `resolve_secrets` **and** `LOCUS_CI_ALLOW_SECRETS=1`.
//!
//! One test function mutates process env (`LOCUS_HOME`,
//! `LOCUS_CI_ALLOW_SECRETS`, `PATH`, fixture locator vars); every other test
//! in this binary is pure so they can run in parallel with it.

use chrono::Duration;
#[cfg(unix)]
use locus_core::is_executable_file;
use locus_core::seal::SealKey;
use locus_core::session::{PinSource, Session};
use locus_core::{
    build_ci_env_map, ci_secrets_allowed, find_executable_on_path, find_file_in_paths,
    is_runtime_env_key, Binding, BindingBody, Policy, ProviderBinding, Scope,
};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use tempfile::tempdir;

fn binding(providers: Vec<ProviderBinding>) -> Binding {
    Binding::from_body(BindingBody {
        id: "bnd_ci_env".into(),
        alias: "ci-fixture".into(),
        tenant: "tenant-fixture".into(),
        principal: None,
        description: None,
        policy: Policy::default(),
        providers,
    })
}

fn provider(provider: &str, credential_ref: &str, scope: Scope) -> ProviderBinding {
    ProviderBinding {
        provider: provider.into(),
        account: format!("{provider}-account"),
        credential_ref: credential_ref.into(),
        scope,
        upstream: None,
    }
}

fn session(b: &Binding, worker_home: &str) -> Session {
    Session::new(
        &b.id,
        &b.alias,
        &b.tenant,
        Some("operator-fixture".into()),
        PinSource::Explicit,
        None,
        Duration::hours(2),
        worker_home.into(),
        &SealKey::generate(),
    )
}

fn no_value_carries(vars: &BTreeMap<String, String>, needle: &str) -> bool {
    vars.values().all(|v| !v.contains(needle))
}

#[test]
fn ci_map_is_only_identity_and_frozen_scope_keys() {
    let home = tempdir().unwrap();
    let worker = home.path().join("worker");
    let b = binding(vec![
        provider(
            "supabase",
            "env:CI_ENV_FIXTURE_SUPABASE",
            Scope {
                project_ref: Some("proj_acme".into()),
                read_only: Some(false),
                ..Scope::default()
            },
        ),
        provider(
            "vercel",
            "env:CI_ENV_FIXTURE_VERCEL",
            Scope {
                team_id: Some("team_acme".into()),
                projects: vec!["web".into(), "api".into()],
                ..Scope::default()
            },
        ),
        provider(
            "github",
            "env:CI_ENV_FIXTURE_GH",
            Scope {
                orgs: vec!["acme-corp".into()],
                repos: vec!["acme-corp/app".into()],
                ..Scope::default()
            },
        ),
    ]);
    let s = session(&b, &worker.display().to_string());

    let map = build_ci_env_map(&s, &b, false);

    // Identity: everything an exported CI job needs to re-authenticate a pin.
    for key in [
        "LOCUS_SESSION_ID",
        "LOCUS_BINDING",
        "LOCUS_BINDING_ID",
        "LOCUS_TENANT",
        "LOCUS_PRINCIPAL",
        "LOCUS_SEAL",
        "LOCUS_WORKER_HOME",
        "LOCUS_EXPIRES_AT",
        "LOCUS_PROVIDERS",
        "GH_CONFIG_DIR",
        "AWS_CONFIG_FILE",
        "AWS_SHARED_CREDENTIALS_FILE",
    ] {
        assert!(map.contains_key(key), "missing {key}");
    }
    assert_eq!(map["LOCUS_SESSION_ID"], s.session_id);
    assert_eq!(map["LOCUS_BINDING"], "ci-fixture");
    assert_eq!(map["LOCUS_BINDING_ID"], "bnd_ci_env");
    assert_eq!(map["LOCUS_TENANT"], "tenant-fixture");
    assert_eq!(map["LOCUS_PRINCIPAL"], "operator-fixture");
    assert_eq!(map["LOCUS_PROVIDERS"], "supabase,vercel,github");
    chrono::DateTime::parse_from_rfc3339(&map["LOCUS_EXPIRES_AT"])
        .expect("LOCUS_EXPIRES_AT must be RFC 3339");
    // Private CLI config roots live under the worker home, never user home.
    for key in [
        "GH_CONFIG_DIR",
        "AWS_CONFIG_FILE",
        "AWS_SHARED_CREDENTIALS_FILE",
    ] {
        assert!(
            map[key].starts_with(&worker.display().to_string()),
            "{key}={}",
            map[key]
        );
    }

    // Frozen scope is exported per provider under LOCUS_<PROVIDER>_*, plus the
    // well-known provider CLI aliases.
    assert_eq!(map["LOCUS_SUPABASE_ACCOUNT"], "supabase-account");
    assert_eq!(map["LOCUS_SUPABASE_PROJECT_REF"], "proj_acme");
    assert_eq!(map["SUPABASE_PROJECT_REF"], "proj_acme");
    assert_eq!(map["SUPABASE_PROJECT_ID"], "proj_acme");
    assert_eq!(map["LOCUS_SUPABASE_READ_ONLY"], "false");
    assert_eq!(map["LOCUS_VERCEL_TEAM_ID"], "team_acme");
    assert_eq!(map["VERCEL_ORG_ID"], "team_acme");
    assert_eq!(map["VERCEL_TEAM_ID"], "team_acme");
    // First declared project wins the single-value CLI alias.
    assert_eq!(map["LOCUS_VERCEL_PROJECTS"], "web,api");
    assert_eq!(map["VERCEL_PROJECT_ID"], "web");
    assert_eq!(map["LOCUS_GITHUB_ORGS"], "acme-corp");
    assert_eq!(map["LOCUS_GITHUB_REPOS"], "acme-corp/app");

    // No secret resolution was requested: flags report it and no provider
    // credential variable is present.
    for p in ["SUPABASE", "VERCEL", "GITHUB"] {
        assert_eq!(map[&format!("LOCUS_{p}_CREDENTIAL_RESOLVED")], "0");
    }
    for key in [
        "SUPABASE_ACCESS_TOKEN",
        "VERCEL_TOKEN",
        "GH_TOKEN",
        "GITHUB_TOKEN",
    ] {
        assert!(!map.contains_key(key), "{key} leaked without opt-in");
    }

    // The parent environment is never part of the map: no HOME/USERPROFILE,
    // no PATH, and no arbitrary variable from the test process.
    for parent_only in ["HOME", "USERPROFILE", "PATH", "LANG", "TMPDIR"] {
        assert!(!map.contains_key(parent_only), "{parent_only} crossed over");
    }
    // The credential *locator* names never appear, resolved or not.
    for needle in [
        "CI_ENV_FIXTURE_SUPABASE",
        "CI_ENV_FIXTURE_VERCEL",
        "CI_ENV_FIXTURE_GH",
    ] {
        assert!(!map.contains_key(needle));
        assert!(no_value_carries(&map, needle), "{needle}");
    }
}

#[test]
fn ci_map_scope_dimensions_and_alias_edges() {
    let home = tempdir().unwrap();
    let b = binding(vec![
        provider(
            "cloudflare",
            "env:CI_ENV_FIXTURE_CF",
            Scope {
                account_id: Some("cf_acct".into()),
                ..Scope::default()
            },
        ),
        provider(
            "aws",
            "env:CI_ENV_FIXTURE_AWS",
            Scope {
                account_id: Some("123456789012".into()),
                read_only: Some(true),
                ..Scope::default()
            },
        ),
        provider("stripe", "env:CI_ENV_FIXTURE_STRIPE", Scope::default()),
    ]);
    let s = session(&b, &home.path().join("w").display().to_string());
    let map = build_ci_env_map(&s, &b, false);

    assert_eq!(map["LOCUS_CLOUDFLARE_ACCOUNT_ID"], "cf_acct");
    assert_eq!(map["CLOUDFLARE_ACCOUNT_ID"], "cf_acct");
    assert_eq!(map["LOCUS_AWS_ACCOUNT_ID"], "123456789012");
    assert_eq!(map["AWS_ACCOUNT_ID"], "123456789012");
    assert_eq!(map["LOCUS_AWS_READ_ONLY"], "true");
    assert_eq!(map["LOCUS_PROVIDERS"], "cloudflare,aws,stripe");

    // A provider with no frozen scope exports only account + resolved flag.
    assert_eq!(map["LOCUS_STRIPE_ACCOUNT"], "stripe-account");
    let stripe_keys: Vec<&str> = map
        .keys()
        .filter(|k| k.starts_with("LOCUS_STRIPE"))
        .map(String::as_str)
        .collect();
    assert_eq!(
        stripe_keys,
        ["LOCUS_STRIPE_ACCOUNT", "LOCUS_STRIPE_CREDENTIAL_RESOLVED"]
    );

    // A session without a principal omits LOCUS_PRINCIPAL entirely.
    let mut no_principal = session(&b, "w");
    no_principal.principal = None;
    let map = build_ci_env_map(&no_principal, &b, false);
    assert!(!map.contains_key("LOCUS_PRINCIPAL"));
}

#[test]
fn secrets_need_resolve_and_exactly_the_one_opt_in_token() {
    let home = tempdir().unwrap();
    std::env::set_var("LOCUS_HOME", home.path());
    std::env::set_var("CI_ENV_FIXTURE_TOKEN", "ci-env-canary-placeholder");

    let b = binding(vec![provider(
        "supabase",
        "env:CI_ENV_FIXTURE_TOKEN",
        Scope::default(),
    )]);
    let s = session(&b, &home.path().join("w").display().to_string());

    // The allow gate accepts exactly "1" — nothing truthier.
    for (value, allowed) in [
        (None, false),
        (Some("0"), false),
        (Some("true"), false),
        (Some("yes"), false),
        (Some("2"), false),
        (Some(" 1"), false),
        (Some("1"), true),
    ] {
        match value {
            Some(v) => std::env::set_var("LOCUS_CI_ALLOW_SECRETS", v),
            None => std::env::remove_var("LOCUS_CI_ALLOW_SECRETS"),
        }
        assert_eq!(ci_secrets_allowed(), allowed, "value={value:?}");
    }

    // Without the opt-in a resolved flag request is ignored entirely.
    std::env::remove_var("LOCUS_CI_ALLOW_SECRETS");
    let map = build_ci_env_map(&s, &b, true);
    assert_eq!(map["LOCUS_SUPABASE_CREDENTIAL_RESOLVED"], "0");
    assert!(!map.contains_key("SUPABASE_ACCESS_TOKEN"));
    assert!(no_value_carries(&map, "ci-env-canary-placeholder"));
    assert!(no_value_carries(&map, "CI_ENV_FIXTURE_TOKEN"));

    // Both switches on: the provider's standard key carries the resolved value.
    std::env::set_var("LOCUS_CI_ALLOW_SECRETS", "1");
    let map = build_ci_env_map(&s, &b, true);
    assert_eq!(
        map["SUPABASE_ACCESS_TOKEN"], "ci-env-canary-placeholder",
        "env: ref did not inject"
    );
    assert_eq!(map["LOCUS_SUPABASE_CREDENTIAL_RESOLVED"], "1");
    assert!(no_value_carries(&map, "CI_ENV_FIXTURE_TOKEN"));

    // resolve_secrets=false alone is never enough: the opt-in is conjunctive.
    let map = build_ci_env_map(&s, &b, false);
    assert!(!map.contains_key("SUPABASE_ACCESS_TOKEN"));
    assert_eq!(map["LOCUS_SUPABASE_CREDENTIAL_RESOLVED"], "0");

    // A ref to a missing variable resolves nothing and reports 0.
    let missing = binding(vec![provider(
        "supabase",
        "env:CI_ENV_FIXTURE_MISSING",
        Scope::default(),
    )]);
    let map = build_ci_env_map(&s, &missing, true);
    assert!(!map.contains_key("SUPABASE_ACCESS_TOKEN"));
    assert_eq!(map["LOCUS_SUPABASE_CREDENTIAL_RESOLVED"], "0");

    // A phm: ref fails closed even with every opt-in: the flag reports the
    // truth and no value materializes.
    let phantom = binding(vec![provider(
        "supabase",
        "phm:CI_ENV_FIXTURE_VAULT",
        Scope::default(),
    )]);
    let map = build_ci_env_map(&s, &phantom, true);
    assert!(!map.contains_key("SUPABASE_ACCESS_TOKEN"));
    assert_eq!(map["LOCUS_SUPABASE_CREDENTIAL_RESOLVED"], "0");
    assert!(no_value_carries(&map, "CI_ENV_FIXTURE_VAULT"));

    // PATH helpers that read the process env use the same controlled surface.
    let bin_dir = home.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let tool = bin_dir.join("fixture-tool");
    std::fs::write(&tool, "#!/bin/sh\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let old_path = std::env::var_os("PATH").unwrap_or_default();
    std::env::set_var("PATH", &bin_dir);
    assert_eq!(find_executable_on_path("fixture-tool"), Some(tool.clone()));
    assert_eq!(find_executable_on_path("fixture-tool-missing"), None);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let non_exec = bin_dir.join("fixture-data");
        std::fs::write(&non_exec, "x").unwrap();
        assert!(!is_executable_file(&non_exec));
        assert_eq!(find_executable_on_path("fixture-data"), None);
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(find_executable_on_path("fixture-data"), Some(non_exec));
    }
    std::env::set_var("PATH", old_path);

    for key in [
        "LOCUS_HOME",
        "LOCUS_CI_ALLOW_SECRETS",
        "CI_ENV_FIXTURE_TOKEN",
    ] {
        std::env::remove_var(key);
    }
}

#[test]
fn runtime_env_key_is_the_documented_minimum() {
    for key in ["PATH", "LANG", "TERM", "TMPDIR", "SystemRoot", "PATHEXT"] {
        assert!(is_runtime_env_key(key), "{key}");
    }
    for key in ["LC_ALL", "LC_TIME", "LC_ANYTHING"] {
        assert!(is_runtime_env_key(key), "{key}");
    }
    for key in [
        "HOME",
        "USERPROFILE",
        "AWS_PROFILE",
        "GH_TOKEN",
        "SUPABASE_ACCESS_TOKEN",
        "VERCEL_TOKEN",
        "LOCUS_SESSION_ID",
        "PATH_LIKE",
        "PATHS",
        "LC",
        "LCALL",
    ] {
        assert!(!is_runtime_env_key(key), "{key}");
    }
}

#[test]
fn find_file_in_paths_takes_the_first_regular_file() {
    let dir = tempdir().unwrap();
    let first = dir.path().join("a");
    let second = dir.path().join("b");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();

    let hit = second.join("tool");
    std::fs::write(&hit, "x").unwrap();
    let paths = std::env::join_paths([&first, &second]).unwrap();
    assert_eq!(find_file_in_paths("tool", &paths), Some(hit));

    // A directory named like the command is skipped, not returned.
    let dir_named_tool = first.join("tool");
    std::fs::create_dir_all(&dir_named_tool).unwrap();
    let paths = std::env::join_paths([&first, &second]).unwrap();
    assert_eq!(
        find_file_in_paths("tool", &paths),
        Some(second.join("tool")),
        "first match is a directory; the second regular file must win"
    );

    // Empty and nonexistent directories yield nothing.
    assert_eq!(find_file_in_paths("tool", OsStr::new("")), None);
    let ghost = dir.path().join("ghost").into_os_string();
    assert_eq!(find_file_in_paths("tool", &ghost), None);
}

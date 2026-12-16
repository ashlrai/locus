//! Behavior contracts for the `locus exec` / `locus run` / `locus ci`
//! environment builders in `locus_core::isolation` — the module every
//! isolated child process inherits its world from.
//!
//! Pinned contracts:
//! - `is_runtime_env_key` is an exact-case allowlist of OS/runtime names.
//! - `find_on_path` / `find_executable_on_path` / `find_file_in_paths` /
//!   `is_executable_file` resolve names the way spawning relies on.
//! - `build_isolated_env` scrubs ambient identity and emits only the pinned
//!   binding's providers, scopes, and LOCUS_* identity.
//! - `build_routed_cli_env` narrows a multi-provider binding to one provider.
//! - `build_ci_env_map` never inherits the parent env; resolved secrets need
//!   `LOCUS_CI_ALLOW_SECRETS=1` exactly.

use chrono::Duration;
use locus_core::isolation::build_routed_cli_env;
use locus_core::{
    build_ci_env_map, build_isolated_env_opts, ci_secrets_allowed, find_file_in_paths,
    is_executable_file, is_runtime_env_key, Binding, BindingBody, PinSource, Policy,
    ProviderBinding, Scope, SealKey, Session,
};
use std::ffi::OsStr;
use std::sync::Mutex;
use tempfile::tempdir;

/// Serializes tests that mutate process env (libtest runs them on parallel
/// threads of one binary).
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Restore mutated env vars (including prior values) when the guard drops.
struct EnvReset(Vec<(String, Option<std::ffi::OsString>)>);

impl EnvReset {
    fn set(key: &str, value: impl AsRef<OsStr>) -> Self {
        Self(vec![]).and_set(key, value)
    }

    fn and_set(mut self, key: &str, value: impl AsRef<OsStr>) -> Self {
        if !self.0.iter().any(|(k, _)| k == key) {
            self.0.push((key.to_string(), std::env::var_os(key)));
        }
        std::env::set_var(key, value);
        self
    }
}

impl Drop for EnvReset {
    fn drop(&mut self) {
        for (key, old) in self.0.drain(..) {
            match old {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }
}

fn binding(provider: &str, credential_ref: &str, scope: Scope) -> Binding {
    Binding::from_body(BindingBody {
        id: format!("bnd_{provider}"),
        alias: "acme".into(),
        tenant: "acme-corp".into(),
        principal: None,
        description: None,
        policy: Policy::default(),
        providers: vec![ProviderBinding {
            provider: provider.into(),
            account: "acme".into(),
            credential_ref: credential_ref.into(),
            scope,
            upstream: None,
        }],
    })
}

fn session(binding: &Binding, worker_home: &str) -> Session {
    Session::new(
        &binding.id,
        &binding.alias,
        &binding.tenant,
        None,
        PinSource::Explicit,
        None,
        Duration::hours(1),
        worker_home.into(),
        &SealKey::generate(),
    )
}

#[test]
fn runtime_env_allowlist_is_exact_and_minimal() {
    for key in [
        "PATH",
        "LANG",
        "TERM",
        "COLORTERM",
        "NO_COLOR",
        "TMPDIR",
        "TMP",
        "TEMP",
        "SystemRoot",
        "WINDIR",
        "PATHEXT",
        "ComSpec",
        "LC_ALL",
        "LC_CTYPE",
        "LC_FUTURE_LOCALE_KEY",
    ] {
        assert!(is_runtime_env_key(key), "{key} must cross");
    }
    // Identity, provider, proxy, shell and Locus-internal names never cross.
    for key in [
        "HOME",
        "USERPROFILE",
        "USER",
        "SHELL",
        "PWD",
        "PATHS",
        "PATH_EXTRA",
        "AWS_PROFILE",
        "AWS_ACCESS_KEY_ID",
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "SSH_AUTH_SOCK",
        "XDG_CONFIG_HOME",
        "LOCUS_HOME",
        "LOCUS_SEAL",
        "LOCUS_SESSION_ID",
        "SUPABASE_ACCESS_TOKEN",
        "VERCEL_TOKEN",
        "path", // allowlist is exact-case; lowercase PATH is not the runtime PATH
    ] {
        assert!(!is_runtime_env_key(key), "{key} must be scrubbed");
    }
}

#[test]
fn executable_detection_matches_spawn_semantics() {
    let root = tempdir().unwrap();
    let exec = root.path().join("tool");
    let plain = root.path().join("not-a-tool");
    let dir = root.path().join("a-dir");
    std::fs::write(&exec, "#!/bin/sh\n").unwrap();
    std::fs::write(&plain, "not executable\n").unwrap();
    std::fs::create_dir(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&exec).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&exec, perms).unwrap();
        assert!(is_executable_file(&exec));
        assert!(!is_executable_file(&plain));
        assert!(!is_executable_file(&dir));
        assert!(!is_executable_file(&root.path().join("missing")));
    }
    #[cfg(not(unix))]
    {
        // Non-unix: any regular file counts; dirs and missing paths do not.
        assert!(is_executable_file(&exec));
        assert!(!is_executable_file(&dir));
        assert!(!is_executable_file(&root.path().join("missing")));
    }
}

#[test]
fn path_lookup_first_regular_file_wins_and_dirs_are_not_files() {
    let one = tempdir().unwrap();
    let two = tempdir().unwrap();
    // A directory named like the command is skipped by `is_file`.
    std::fs::create_dir(one.path().join("cmd")).unwrap();
    std::fs::write(two.path().join("cmd"), "real file\n").unwrap();
    std::fs::write(one.path().join("other"), "first\n").unwrap();
    std::fs::write(two.path().join("other"), "second\n").unwrap();

    let paths = std::env::join_paths([one.path(), two.path()]).unwrap();
    assert_eq!(
        find_file_in_paths("cmd", &paths).as_deref(),
        Some(two.path().join("cmd").as_path())
    );
    assert_eq!(
        find_file_in_paths("other", &paths).as_deref(),
        Some(one.path().join("other").as_path())
    );
    assert!(find_file_in_paths("missing", &paths).is_none());
}

#[cfg(unix)]
#[test]
fn find_on_path_detects_but_only_executable_variant_skips_non_executables() {
    use locus_core::{find_executable_on_path, find_on_path};
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let one = tempdir().unwrap();
    let two = tempdir().unwrap();

    use std::os::unix::fs::PermissionsExt;
    let shadow = one.path().join("mycmd");
    let real = two.path().join("mycmd");
    std::fs::write(&shadow, "not executable\n").unwrap();
    std::fs::write(&real, "#!/bin/sh\n").unwrap();
    let mut perms = std::fs::metadata(&real).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&real, perms).unwrap();

    let paths = std::env::join_paths([one.path(), two.path()]).unwrap();
    let old_path = std::env::var_os("PATH");
    std::env::set_var("PATH", &paths);
    // Detection (`is the name installed`) reports the first regular file —
    // even when a non-executable shadows a later real binary.
    assert_eq!(find_on_path("mycmd").as_deref(), Some(shadow.as_path()));
    // Spawn resolution skips the non-executable shadow.
    assert_eq!(
        find_executable_on_path("mycmd").as_deref(),
        Some(real.as_path())
    );
    assert!(find_on_path("definitely-missing-cmd").is_none());
    assert!(find_executable_on_path("definitely-missing-cmd").is_none());
    match old_path {
        Some(v) => std::env::set_var("PATH", v),
        None => std::env::remove_var("PATH"),
    }
}

#[test]
fn isolated_env_scrubs_ambient_identity_and_scopes_only_pinned_providers() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempdir().unwrap();
    let _env = EnvReset::set("LOCUS_HOME", home.path())
        .and_set("AWS_PROFILE", "personal-prod")
        .and_set("GH_TOKEN", "ghp_ambient_parent_token")
        .and_set("HTTP_PROXY", "http://ambient-proxy:3128")
        .and_set("LOCUS_TEST_AMBIENT_CANARY", "must-not-cross");

    let b = Binding::from_body(BindingBody {
        id: "bnd_acme".into(),
        alias: "acme".into(),
        tenant: "acme-corp".into(),
        principal: Some("ops".into()),
        description: None,
        policy: Policy::default(),
        providers: vec![
            ProviderBinding {
                provider: "supabase".into(),
                account: "acme".into(),
                credential_ref: "phm:SUPABASE_ACME".into(),
                scope: Scope {
                    project_ref: Some("proj_acme".into()),
                    read_only: Some(true),
                    orgs: vec!["acme-corp".into()],
                    ..Scope::default()
                },
                upstream: None,
            },
            ProviderBinding {
                provider: "vercel".into(),
                account: "acme".into(),
                credential_ref: "phm:VERCEL_ACME".into(),
                scope: Scope {
                    team_id: Some("team_acme".into()),
                    projects: vec!["prj_one".into()],
                    ..Scope::default()
                },
                upstream: None,
            },
        ],
    });
    let worker = tempdir().unwrap();
    let mut s = session(&b, &worker.path().display().to_string());
    s.principal = Some("ops".into());

    let iso = build_isolated_env_opts(&s, &b, false);

    // Ambient identity and provider env never cross.
    for key in [
        "AWS_PROFILE",
        "GH_TOKEN",
        "HTTP_PROXY",
        "LOCUS_TEST_AMBIENT_CANARY",
        "LOCUS_HOME",
    ] {
        assert!(!iso.vars.contains_key(key), "{key} leaked into child env");
        assert!(iso.scrubbed.iter().any(|k| k == key), "{key} not scrubbed");
    }

    // Identity and private config roots.
    let worker = worker.path().display().to_string();
    assert_eq!(iso.vars["LOCUS_SESSION_ID"], s.session_id);
    assert_eq!(iso.vars["LOCUS_BINDING"], "acme");
    assert_eq!(iso.vars["LOCUS_BINDING_ID"], "bnd_acme");
    assert_eq!(iso.vars["LOCUS_TENANT"], "acme-corp");
    assert_eq!(iso.vars["LOCUS_PRINCIPAL"], "ops");
    assert_eq!(iso.vars["LOCUS_SEAL"], s.seal);
    assert_eq!(iso.vars["HOME"], worker);
    assert_eq!(iso.vars["USERPROFILE"], worker);
    assert!(iso.vars["GH_CONFIG_DIR"].starts_with(&worker));
    assert!(iso.vars["AWS_CONFIG_FILE"].starts_with(&worker));
    assert!(iso.vars["AWS_SHARED_CREDENTIALS_FILE"].starts_with(&worker));

    // Only the pinned binding's providers and scopes appear.
    assert_eq!(iso.vars["LOCUS_PROVIDERS"], "supabase,vercel");
    assert_eq!(iso.vars["LOCUS_SUPABASE_ACCOUNT"], "acme");
    assert_eq!(iso.vars["LOCUS_SUPABASE_PROJECT_REF"], "proj_acme");
    assert_eq!(iso.vars["SUPABASE_PROJECT_REF"], "proj_acme");
    assert_eq!(iso.vars["SUPABASE_PROJECT_ID"], "proj_acme");
    assert_eq!(iso.vars["LOCUS_SUPABASE_READ_ONLY"], "true");
    assert_eq!(iso.vars["LOCUS_SUPABASE_ORGS"], "acme-corp");
    assert_eq!(iso.vars["LOCUS_VERCEL_TEAM_ID"], "team_acme");
    assert_eq!(iso.vars["VERCEL_ORG_ID"], "team_acme");
    assert_eq!(iso.vars["VERCEL_TEAM_ID"], "team_acme");
    assert_eq!(iso.vars["LOCUS_VERCEL_PROJECTS"], "prj_one");
    assert_eq!(iso.vars["VERCEL_PROJECT_ID"], "prj_one");

    // No secret material or locator names, and the resolve flag starts at 0.
    assert_eq!(iso.vars["LOCUS_SUPABASE_CREDENTIAL_RESOLVED"], "0");
    assert_eq!(iso.vars["LOCUS_VERCEL_CREDENTIAL_RESOLVED"], "0");
    for (k, v) in &iso.vars {
        assert!(!v.contains("phm:"), "{k} carries a credential ref");
        assert!(!v.contains("SUPABASE_ACME"), "{k} names a phantom secret");
        assert!(
            !v.contains("ghp_ambient_parent_token"),
            "{k} leaked a parent token"
        );
    }
    assert_eq!(iso.secrets_resolved, 0);
}

#[test]
fn resolved_env_secrets_inject_under_provider_keys_never_source_names() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempdir().unwrap();
    let _env = EnvReset::set("LOCUS_HOME", home.path())
        .and_set("LOCUS_TEST_ISOLATION_SRC", "sb_secret_resolved_value");

    let b = binding("supabase", "env:LOCUS_TEST_ISOLATION_SRC", Scope::default());
    let worker = tempdir().unwrap();
    let s = session(&b, &worker.path().display().to_string());

    let iso = build_isolated_env_opts(&s, &b, true);
    assert_eq!(
        iso.vars.get("SUPABASE_ACCESS_TOKEN").map(String::as_str),
        Some("sb_secret_resolved_value")
    );
    assert_eq!(iso.vars["LOCUS_SUPABASE_CREDENTIAL_RESOLVED"], "1");
    // The parent variable named by the ref is scrubbed, not forwarded.
    assert!(!iso.vars.contains_key("LOCUS_TEST_ISOLATION_SRC"));
    assert!(iso.scrubbed.iter().any(|k| k == "LOCUS_TEST_ISOLATION_SRC"));
    assert!(iso.secrets_resolved >= 1);
    assert!(iso.secrets_failed.is_empty(), "{:?}", iso.secrets_failed);

    // An unresolvable ref reports a safe issue — never a value, never fatal.
    let phm = binding("supabase", "phm:SUPABASE_ACME", Scope::default());
    let iso_phm = build_isolated_env_opts(&s, &phm, true);
    assert_eq!(
        iso_phm.vars["LOCUS_SUPABASE_CREDENTIAL_RESOLVED"], "0",
        "phm: must fail closed without a bridge"
    );
    assert!(!iso_phm.vars.contains_key("SUPABASE_ACCESS_TOKEN"));
    assert!(!iso_phm.secrets_failed.is_empty());
    for issue in &iso_phm.secrets_failed {
        assert!(!issue.code.contains("SUPABASE_ACME"));
        assert!(!issue.provider.contains("SUPABASE_ACME"));
        assert!(!issue.source.contains("SUPABASE_ACME"));
    }
}

#[test]
fn routed_cli_env_carries_only_the_selected_provider() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempdir().unwrap();
    let _env = EnvReset::set("LOCUS_HOME", home.path())
        .and_set("LOCUS_TEST_ROUTE_SUPA_SRC", "supa_value")
        .and_set("LOCUS_TEST_ROUTE_GH_SRC", "gh_value");

    let b = Binding::from_body(BindingBody {
        id: "bnd_acme".into(),
        alias: "acme".into(),
        tenant: "acme-corp".into(),
        principal: None,
        description: None,
        policy: Policy::default(),
        providers: vec![
            ProviderBinding {
                provider: "supabase".into(),
                account: "acme".into(),
                credential_ref: "env:LOCUS_TEST_ROUTE_SUPA_SRC".into(),
                scope: Scope {
                    project_ref: Some("proj_acme".into()),
                    ..Scope::default()
                },
                upstream: None,
            },
            ProviderBinding {
                provider: "github".into(),
                account: "acme".into(),
                credential_ref: "env:LOCUS_TEST_ROUTE_GH_SRC".into(),
                scope: Scope {
                    orgs: vec!["acme-corp".into()],
                    ..Scope::default()
                },
                upstream: None,
            },
        ],
    });
    let worker = tempdir().unwrap();
    let s = session(&b, &worker.path().display().to_string());

    let iso = build_routed_cli_env(&s, &b, &b.providers[1]);

    // Only the routed provider's surface is visible.
    assert_eq!(iso.vars["LOCUS_PROVIDERS"], "github");
    assert_eq!(iso.vars["LOCUS_GITHUB_ACCOUNT"], "acme");
    assert_eq!(iso.vars["LOCUS_GITHUB_ORGS"], "acme-corp");
    assert!(!iso.vars.keys().any(|k| k.starts_with("LOCUS_SUPABASE")));
    assert!(!iso.vars.keys().any(|k| k.starts_with("SUPABASE_")));

    // Both providers' credential *source* names are scrubbed; only the mapped
    // output keys carry the resolved value.
    for src in ["LOCUS_TEST_ROUTE_SUPA_SRC", "LOCUS_TEST_ROUTE_GH_SRC"] {
        assert!(!iso.vars.contains_key(src), "{src} leaked");
    }
    assert_eq!(iso.vars["GH_TOKEN"], "gh_value");
    assert_eq!(iso.vars["GITHUB_TOKEN"], "gh_value");
    assert!(!iso.vars.values().any(|v| v == "supa_value"));
}

#[test]
fn ci_env_map_never_inherits_parent_env_and_gates_secrets_on_exact_flag() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempdir().unwrap();
    let _env = EnvReset::set("LOCUS_HOME", home.path())
        .and_set("LOCUS_TEST_CI_AMBIENT", "must-not-export")
        .and_set("LOCUS_TEST_CI_SRC", "resolved-secret")
        .and_set("LOCUS_CI_ALLOW_SECRETS", "1");

    let b = binding("supabase", "env:LOCUS_TEST_CI_SRC", Scope::default());
    let worker = tempdir().unwrap();
    let s = session(&b, &worker.path().display().to_string());

    // The allow flag is exactly "1" — nothing else enables secret export.
    for value in ["0", "true", "yes", "on", ""] {
        std::env::set_var("LOCUS_CI_ALLOW_SECRETS", value);
        assert!(!ci_secrets_allowed(), "value {value:?} enabled secrets");
        let map = build_ci_env_map(&s, &b, true);
        assert!(
            !map.values().any(|v| v == "resolved-secret"),
            "secrets exported with LOCUS_CI_ALLOW_SECRETS={value:?}"
        );
        assert_eq!(map["LOCUS_SUPABASE_CREDENTIAL_RESOLVED"], "0");
    }
    std::env::set_var("LOCUS_CI_ALLOW_SECRETS", "1");
    assert!(ci_secrets_allowed());
    let map = build_ci_env_map(&s, &b, true);
    assert_eq!(
        map.get("SUPABASE_ACCESS_TOKEN").map(String::as_str),
        Some("resolved-secret")
    );
    assert_eq!(map["LOCUS_SUPABASE_CREDENTIAL_RESOLVED"], "1");

    // The map is an export surface: identity + scopes only, no parent env.
    assert!(!map.contains_key("LOCUS_TEST_CI_AMBIENT"));
    assert!(!map.contains_key("LOCUS_TEST_CI_SRC"));
    assert!(!map.contains_key("PATH"));
    assert_eq!(map["LOCUS_BINDING"], "acme");
    assert_eq!(map["LOCUS_PROVIDERS"], "supabase");
    assert!(map["LOCUS_EXPIRES_AT"].ends_with('Z') || map["LOCUS_EXPIRES_AT"].contains('+'));
}

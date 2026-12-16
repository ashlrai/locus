//! Integration: exclusive pin isolation — acme vs personal credential refs.
//!
//! A session pinned to one binding must never surface the sibling binding's
//! credential refs in agent-facing output, project refs, or ambient provider env.

use locus_core::{
    build_isolated_env, build_isolated_env_for_provider_opts, build_isolated_env_opts,
    find_workspace, stage_file_replace, Binding, BindingBody, Policy, ProviderBinding, Scope,
    Store,
};
use std::ffi::OsString;
use std::sync::{Mutex, MutexGuard};
use tempfile::tempdir;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    _lock: MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn acquire() -> Self {
        Self {
            _lock: ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner()),
            saved: Vec::new(),
        }
    }

    fn set(&mut self, key: &'static str, value: &str) {
        self.saved.push((key, std::env::var_os(key)));
        std::env::set_var(key, value);
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in self.saved.drain(..).rev() {
            match value {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[test]
fn empty_workspace_initializes_without_affecting_another_workspace() {
    let root = tempdir().unwrap();
    let existing = root.path().join("existing");
    let empty = root.path().join("empty");
    std::fs::create_dir(&existing).unwrap();
    std::fs::create_dir(&empty).unwrap();

    let existing_policy = existing.join(".locus.toml");
    let existing_contents =
        b"default_binding = \"acme\"\nallowed_bindings = [\"acme\"]\nrequire_pin = true\n";
    std::fs::write(&existing_policy, existing_contents).unwrap();
    let before = find_workspace(&existing).unwrap().unwrap();
    assert_eq!(before.0, existing_policy);
    assert_eq!(std::fs::read_dir(&empty).unwrap().count(), 0);
    assert!(find_workspace(&empty).unwrap().is_none());

    let empty_policy = empty.join(".locus.toml");
    stage_file_replace(
        &empty_policy,
        b"default_binding = \"personal\"\nallowed_bindings = [\"personal\"]\n",
    )
    .unwrap()
    .commit()
    .unwrap();

    let (path, initialized) = find_workspace(&empty).unwrap().unwrap();
    assert_eq!(path, empty_policy);
    assert_eq!(initialized.default_binding.as_deref(), Some("personal"));
    assert!(initialized.allows("personal"));
    assert!(!initialized.allows("acme"));
    assert!(!initialized.require_pin);
    assert_eq!(std::fs::read_dir(&empty).unwrap().count(), 1);

    let after = find_workspace(&existing).unwrap().unwrap();
    assert_eq!(after, before);
    assert!(after.1.allows("acme"));
    assert!(!after.1.allows("personal"));
    assert!(after.1.require_pin);
    assert_eq!(std::fs::read(&existing_policy).unwrap(), existing_contents);
    assert_eq!(std::fs::read_dir(&existing).unwrap().count(), 1);
}

#[test]
fn independently_created_workspace_policy_changes_are_isolated() {
    let root = tempdir().unwrap();
    let first = root.path().join("first");
    let second = root.path().join("second");
    std::fs::create_dir_all(first.join("nested")).unwrap();
    std::fs::create_dir_all(second.join("nested")).unwrap();

    let first_policy = first.join(".locus.toml");
    let second_policy = second.join(".locus.toml");
    std::fs::write(
        &first_policy,
        "default_binding = \"acme\"\nallowed_bindings = [\"acme\"]\n",
    )
    .unwrap();
    std::fs::write(
        &second_policy,
        "default_binding = \"personal\"\nallowed_bindings = [\"personal\"]\n",
    )
    .unwrap();

    let (second_path, before) = find_workspace(&second.join("nested")).unwrap().unwrap();
    assert_eq!(second_path, second_policy);
    assert_eq!(before.default_binding.as_deref(), Some("personal"));
    assert!(before.allows("personal"));
    assert!(!before.allows("acme"));

    stage_file_replace(
        &first_policy,
        b"default_binding = \"acme-ro\"\nallowed_bindings = [\"acme-ro\"]\n",
    )
    .unwrap()
    .commit()
    .unwrap();

    let (first_path, changed) = find_workspace(&first.join("nested")).unwrap().unwrap();
    assert_eq!(first_path, first_policy);
    assert_eq!(changed.default_binding.as_deref(), Some("acme-ro"));
    assert!(changed.allows("acme-ro"));
    assert!(!changed.allows("acme"));
    let (second_path_after, after) = find_workspace(&second.join("nested")).unwrap().unwrap();
    assert_eq!(second_path_after, second_policy);
    assert_eq!(after, before);
    assert!(!after.allows("acme-ro"));
}

fn binding(
    alias: &str,
    tenant: &str,
    gh_ref: &str,
    vercel_ref: &str,
    sb_ref: &str,
    project: &str,
    team: &str,
) -> Binding {
    Binding::from_body(BindingBody {
        id: format!("bnd_{alias}"),
        alias: alias.into(),
        tenant: tenant.into(),
        principal: None,
        description: None,
        policy: Policy {
            require_approval: vec!["*.delete*".into(), "vercel.deploy.prod".into()],
            max_ttl: Some("1h".into()),
            ..Policy::default()
        },
        providers: vec![
            ProviderBinding {
                provider: "github".into(),
                account: format!("{alias}-gh"),
                credential_ref: gh_ref.into(),
                scope: Scope {
                    orgs: vec![tenant.into()],
                    ..Scope::default()
                },
                upstream: None,
            },
            ProviderBinding {
                provider: "vercel".into(),
                account: format!("{alias}-vc"),
                credential_ref: vercel_ref.into(),
                scope: Scope {
                    team_id: Some(team.into()),
                    projects: vec![format!("{alias}-web")],
                    ..Scope::default()
                },
                upstream: None,
            },
            ProviderBinding {
                provider: "supabase".into(),
                account: format!("{alias}-db"),
                credential_ref: sb_ref.into(),
                scope: Scope {
                    project_ref: Some(project.into()),
                    read_only: Some(true),
                    ..Scope::default()
                },
                upstream: None,
            },
        ],
    })
}

#[test]
fn pin_acme_vs_personal_exclusive_credential_refs() {
    let _env = EnvGuard::acquire();
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();

    let acme = binding(
        "acme",
        "acme-corp",
        "phm:GH_TOKEN_ACME",
        "phm:VERCEL_TOKEN_ACME",
        "phm:SUPABASE_ACME",
        "proj_acme",
        "team_acme",
    );
    let personal = binding(
        "personal",
        "personal",
        "phm:GH_TOKEN_PERSONAL",
        "phm:VERCEL_TOKEN_PERSONAL",
        "phm:SUPABASE_PERSONAL",
        "proj_me",
        "team_personal",
    );
    store.save_binding(&acme).unwrap();
    store.save_binding(&personal).unwrap();

    // ── pin acme ──────────────────────────────────────────────────────────
    let s_acme = store
        .pin("acme", dir.path(), Some("test".into()), false)
        .unwrap();
    let w = store.whoami().unwrap();
    assert_eq!(w.binding_alias, "acme");
    assert_eq!(w.tenant, "acme-corp");

    // phm: locators remain readable, but the unsupported bridge fails closed.
    assert!(w.providers.iter().all(|p| !p.credential.present));
    assert!(w.providers.iter().all(|p| p.credential.source == "phantom"));
    let whoami_json = serde_json::to_string(&w).unwrap();
    assert!(!whoami_json.contains("GH_TOKEN_ACME"));
    assert!(!whoami_json.contains("PERSONAL"));
    assert!(!whoami_json.contains("credential_ref"));
    assert!(w
        .providers
        .iter()
        .all(|p| p.project_ref.as_deref() != Some("proj_me")));

    let iso = build_isolated_env(&s_acme, &acme);
    assert!(!iso.vars.values().any(|v| v.contains("PERSONAL")));
    assert!(!iso.vars.values().any(|v| v.contains("proj_me")));
    assert!(!iso.vars.keys().any(|key| key.contains("CREDENTIAL_REF")));
    assert!(!iso
        .vars
        .values()
        .any(|value| value.contains("GH_TOKEN_ACME")));

    // ── switch to personal — exclusive ────────────────────────────────────
    let s_personal = store
        .pin("personal", dir.path(), Some("test".into()), false)
        .unwrap();
    let w2 = store.whoami().unwrap();
    assert_eq!(w2.binding_alias, "personal");
    for p in &w2.providers {
        assert!(!p.credential.present);
        assert_eq!(p.credential.source, "phantom");
    }
    let whoami_json = serde_json::to_string(&w2).unwrap();
    assert!(!whoami_json.contains("GH_TOKEN_PERSONAL"));
    assert!(!whoami_json.contains("ACME"));
    assert!(!whoami_json.contains("credential_ref"));
    assert!(w2
        .providers
        .iter()
        .all(|p| p.project_ref.as_deref() != Some("proj_acme")));

    let iso2 = build_isolated_env(&s_personal, &personal);
    assert!(!iso2.vars.values().any(|v| v.contains("ACME")));
    assert!(!iso2.vars.values().any(|v| v.contains("proj_acme")));
    assert!(!iso2.vars.values().any(|v| v.contains("team_acme")));
    assert!(!iso2.vars.keys().any(|key| key.contains("CREDENTIAL_REF")));
    assert!(!iso2
        .vars
        .values()
        .any(|value| value.contains("GH_TOKEN_PERSONAL")));
}

#[test]
fn production_library_rejects_test_credentials_even_with_env_opt_in() {
    let mut env = EnvGuard::acquire();
    env.set("LOCUS_ALLOW_TEST_CREDS", "1");
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let binding = binding(
        "release-probe",
        "release-probe",
        "test:RELEASE_CANARY",
        "phm:VERCEL_RELEASE",
        "phm:SUPABASE_RELEASE",
        "proj_release",
        "team_release",
    );

    let error = store.save_binding(&binding).unwrap_err().to_string();
    assert!(error.contains("invalid credential_ref"));
    assert!(!error.contains("RELEASE_CANARY"));
}

#[test]
fn resolution_failures_and_child_env_never_expose_locator_names() {
    let _env = EnvGuard::acquire();
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let binding = binding(
        "failure-probe",
        "failure-probe",
        "env:LOCUS_MISSING_LOCATOR_CANARY",
        "phm:VERCEL_FAILURE",
        "phm:SUPABASE_FAILURE",
        "proj_failure",
        "team_failure",
    );
    store.save_binding(&binding).unwrap();
    let session = store.pin("failure-probe", dir.path(), None, false).unwrap();

    let env = build_isolated_env_opts(&session, &binding, true);
    let serialized = serde_json::to_string(&env.secrets_failed).unwrap();
    assert!(!serialized.contains("LOCUS_MISSING_LOCATOR_CANARY"));
    assert!(!env.vars.keys().any(|key| key.contains("CREDENTIAL_REF")));
    assert!(!env
        .vars
        .values()
        .any(|value| value.contains("LOCUS_MISSING_LOCATOR_CANARY")));
}

#[test]
fn provider_worker_gets_only_its_named_provider_credential_and_scope() {
    let mut env = EnvGuard::acquire();
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let mut scoped = binding(
        "scoped",
        "scoped-corp",
        "env:LOCUS_TEST_GITHUB_CANARY",
        "phm:VERCEL_UNUSED",
        "env:LOCUS_TEST_SUPABASE_CANARY",
        "project-scoped",
        "team-scoped",
    );
    scoped.providers.retain(|p| p.provider != "vercel");
    store.save_binding(&scoped).unwrap();
    let session = store.pin("scoped", dir.path(), None, false).unwrap();
    env.set("LOCUS_TEST_GITHUB_CANARY", "github-secret-canary");
    env.set("LOCUS_TEST_SUPABASE_CANARY", "supabase-secret-canary");

    let github =
        build_isolated_env_for_provider_opts(&session, &scoped, &scoped.providers[0], true);
    assert_eq!(
        github.vars.get("GH_TOKEN").map(String::as_str),
        Some("github-secret-canary")
    );
    assert!(!github.vars.contains_key("SUPABASE_ACCESS_TOKEN"));
    assert!(!github.vars.contains_key("LOCUS_SUPABASE_PROJECT_REF"));
    assert_eq!(
        github.vars.get("LOCUS_PROVIDERS").map(String::as_str),
        Some("github")
    );

    let supabase =
        build_isolated_env_for_provider_opts(&session, &scoped, &scoped.providers[1], true);
    assert_eq!(
        supabase
            .vars
            .get("SUPABASE_ACCESS_TOKEN")
            .map(String::as_str),
        Some("supabase-secret-canary")
    );
    assert!(!supabase.vars.contains_key("GH_TOKEN"));
    assert!(!supabase.vars.contains_key("LOCUS_GITHUB_ACCOUNT"));
    assert_eq!(
        supabase.vars.get("LOCUS_PROVIDERS").map(String::as_str),
        Some("supabase")
    );
}

#[test]
fn call_tool_github_and_vercel_scope_under_pin() {
    use locus_core::call_tool;
    use serde_json::json;

    let dir = tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let acme = binding(
        "acme",
        "acme-corp",
        "phm:GH_TOKEN_ACME",
        "phm:VERCEL_TOKEN_ACME",
        "phm:SUPABASE_ACME",
        "proj_acme",
        "team_acme",
    );
    store.save_binding(&acme).unwrap();
    store.pin("acme", dir.path(), None, false).unwrap();
    let binding = store.load_binding("acme").unwrap();

    let gh = call_tool(&binding, "github.scope", &json!({})).unwrap();
    assert!(gh.ok, "github.scope failed: {:?}", gh.content);
    assert!(gh.content.get("credential_ref").is_none());
    assert_eq!(gh.content["credential"]["present"], false);
    assert_eq!(gh.content["credential"]["source"], "phantom");
    assert!(!serde_json::to_string(&gh.content)
        .unwrap()
        .contains("GH_TOKEN_ACME"));
    assert_eq!(
        gh.content.get("tenant").and_then(|v| v.as_str()),
        Some("acme-corp")
    );

    let vc = call_tool(&binding, "vercel.scope", &json!({})).unwrap();
    assert!(vc.ok, "vercel.scope failed: {:?}", vc.content);
    assert_eq!(
        vc.content.get("team_id").and_then(|v| v.as_str()),
        Some("team_acme")
    );

    // freeze deny on wrong team_id
    let denied = call_tool(&binding, "vercel.scope", &json!({ "team_id": "team_evil" }));
    assert!(denied.is_err(), "expected freeze deny, got {denied:?}");
    let msg = denied.unwrap_err().to_string();
    assert!(
        msg.contains("scope freeze") || msg.contains("team_evil"),
        "unexpected: {msg}"
    );
}

#[test]
fn gateway_and_proxy_variables_from_the_parent_never_reach_the_child() {
    let mut env_guard = EnvGuard::acquire();
    // docs/gateway-base-urls.md says `locus exec` rebuilds the child env from an
    // allowlist, so a gateway URL or proxy exported in the parent shell is dropped.
    // This pins that behaviour: loosening the allowlist must be a deliberate change.
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let binding = binding(
        "gateway-probe",
        "gateway-probe",
        "env:LOCUS_GATEWAY_PROBE_UNSET",
        "phm:VERCEL_GATEWAY",
        "phm:SUPABASE_GATEWAY",
        "proj_gateway",
        "team_gateway",
    );
    store.save_binding(&binding).unwrap();
    let session = store.pin("gateway-probe", dir.path(), None, false).unwrap();

    let dropped = [
        ("OPENAI_BASE_URL", "http://127.0.0.1:4000/v1"),
        ("ANTHROPIC_BASE_URL", "http://127.0.0.1:4000"),
        ("OLLAMA_HOST", "gpu-box:11434"),
        ("HTTPS_PROXY", "http://127.0.0.1:8888"),
        ("HTTP_PROXY", "http://127.0.0.1:8888"),
        ("NO_PROXY", "localhost"),
    ];
    for (k, v) in dropped {
        env_guard.set(k, v);
    }

    let env = build_isolated_env(&session, &binding);

    for (k, _) in dropped {
        assert!(!env.vars.contains_key(k), "{k} must not reach the child");
        assert!(
            env.scrubbed.iter().any(|s| s == k),
            "{k} should be reported as scrubbed"
        );
    }
    // The allowlist still passes what a command needs to run.
    if std::env::var_os("PATH").is_some() {
        assert!(env.vars.contains_key("PATH"));
    }
}

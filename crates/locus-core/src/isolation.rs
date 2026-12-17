//! Build an isolated process environment for `locus exec`.
//!
//! Invariants:
//! - Only the **pinned** binding's providers appear.
//! - Credential locator names are never exported to children or diagnostics.
//! - Private GH/AWS config dirs point at the session worker home.
//! - Parent env is rebuilt from a small runtime allowlist; unknown variables
//!   never cross into child processes.

use crate::binding::{Binding, ProviderBinding};
use crate::credential::{resolve_binding_secrets, CredentialRef, CredentialResolutionIssue};
use crate::session::Session;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Complete environment map for an isolated child.
#[derive(Debug, Clone)]
pub struct IsolatedEnv {
    pub vars: BTreeMap<String, String>,
    /// Keys removed from parent env for isolation.
    pub scrubbed: Vec<String>,
    /// How many credential refs were successfully resolved into secret env vars.
    pub secrets_resolved: usize,
    /// Safe provider/source failures. Locator names and provider stderr are absent.
    pub secrets_failed: Vec<CredentialResolutionIssue>,
}

/// OS/process basics needed to find executables and create temporary files.
/// Identity, provider, cloud, proxy, and application variables are excluded.
const RUNTIME_ENV_KEYS: &[&str] = &[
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
];

/// True when `key` is one of the minimal OS runtime environment variables
/// (executables, locale, temp dirs) safe to forward across process boundaries.
pub fn is_runtime_env_key(key: &str) -> bool {
    RUNTIME_ENV_KEYS.contains(&key) || key.starts_with("LC_")
}

/// True when `path` resolves to a regular file that is executable on this OS
/// (any execute bit set on Unix; any regular file elsewhere).
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// Locate a bare command name in a `PATH`-formatted directory list (first regular file wins).
pub fn find_file_in_paths(name: &str, paths: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(paths)
        .map(|d| d.join(name))
        .find(|c| c.is_file())
}

/// Locate a bare command name on `PATH` (first regular file wins).
pub fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    find_file_in_paths(name, &path)
}

/// Locate an executable command on `PATH` (first matching executable file wins).
pub fn find_executable_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|c| is_executable_file(c))
}

/// Build isolated env. When `resolve_secrets` is true, CredentialRefs are
/// resolved (`phm:` / `env:`) and injected as standard provider env vars.
/// Values and locator names never appear in logs or the child environment.
pub fn build_isolated_env(session: &Session, binding: &Binding) -> IsolatedEnv {
    build_isolated_env_opts(session, binding, false)
}

pub fn build_isolated_env_opts(
    session: &Session,
    binding: &Binding,
    resolve_secrets: bool,
) -> IsolatedEnv {
    build_isolated_env_inner(session, binding, resolve_secrets, None)
}

/// Routed CLIs do not inherit opt-in parent variables: even a placeholder or
/// profile from another provider would widen the selected identity surface.
/// The caller supplies a fresh private worker home and the full pinned binding
/// so credential source names from unselected providers are also scrubbed.
pub fn build_routed_cli_env(
    session: &Session,
    binding: &Binding,
    provider: &ProviderBinding,
) -> IsolatedEnv {
    let mut scoped = binding.clone();
    scoped.providers = vec![provider.clone()];
    build_isolated_env_inner(session, &scoped, true, Some(binding))
}

fn build_isolated_env_inner(
    session: &Session,
    binding: &Binding,
    resolve_secrets: bool,
    route_parent_binding: Option<&Binding>,
) -> IsolatedEnv {
    let home = crate::store::locus_home().ok();
    let cfg = home.as_ref().map(|path| crate::config::load_config(path));
    let inherit = cfg
        .as_ref()
        .filter(|_| route_parent_binding.is_none())
        .map(|cfg| cfg.exec.inherit_env.as_slice())
        .unwrap_or(&[]);

    let mut vars = BTreeMap::new();
    let mut scrubbed = Vec::new();
    let mut parent = BTreeMap::new();
    // CredentialRefs may name even runtime variables such as LANG. Exclude
    // every provider's source before injection, including unselected ones.
    // Removing them after injection would also remove a valid selected output
    // alias when its reference is e.g. env:GH_TOKEN.
    let credential_sources: Vec<String> = route_parent_binding
        .into_iter()
        .flat_map(|binding| &binding.providers)
        .filter_map(
            |provider| match CredentialRef::parse(&provider.credential_ref) {
                CredentialRef::Env { var } => Some(var),
                _ => None,
            },
        )
        .collect();
    // Positive construction: unknown parent keys never reach the child.
    // Values are kept only when `[exec] inherit_env` might copy one across.
    for (k, v) in std::env::vars() {
        let runtime = if route_parent_binding.is_some() {
            RUNTIME_ENV_KEYS.contains(&k.as_str())
                || matches!(
                    k.as_str(),
                    "LC_ALL"
                        | "LC_CTYPE"
                        | "LC_COLLATE"
                        | "LC_MESSAGES"
                        | "LC_MONETARY"
                        | "LC_NUMERIC"
                        | "LC_TIME"
                )
        } else {
            is_runtime_env_key(&k)
        };
        if !runtime || credential_sources.contains(&k) {
            scrubbed.push(k.clone());
            if !inherit.is_empty() {
                parent.insert(k, v);
            }
            continue;
        }
        vars.insert(k, v);
    }

    // Core identity
    vars.insert("LOCUS_SESSION_ID".into(), session.session_id.clone());
    vars.insert("LOCUS_BINDING".into(), session.binding_alias.clone());
    vars.insert("LOCUS_BINDING_ID".into(), session.binding_id.clone());
    vars.insert("LOCUS_TENANT".into(), session.tenant.clone());
    if let Some(ref p) = session.principal {
        vars.insert("LOCUS_PRINCIPAL".into(), p.clone());
    }
    vars.insert("LOCUS_SEAL".into(), session.seal.clone());
    vars.insert("LOCUS_WORKER_HOME".into(), session.worker_home.clone());

    // Private CLI config roots — never touch the user's global configs
    let worker = Path::new(&session.worker_home);
    vars.insert("HOME".into(), session.worker_home.clone());
    vars.insert("USERPROFILE".into(), session.worker_home.clone());
    vars.insert(
        "GH_CONFIG_DIR".into(),
        worker.join("gh").display().to_string(),
    );
    vars.insert(
        "AWS_CONFIG_FILE".into(),
        worker.join("aws").join("config").display().to_string(),
    );
    vars.insert(
        "AWS_SHARED_CREDENTIALS_FILE".into(),
        worker.join("aws").join("credentials").display().to_string(),
    );

    // Provider surface — only this binding
    let names: Vec<&str> = binding.provider_names();
    vars.insert("LOCUS_PROVIDERS".into(), names.join(","));

    for p in &binding.providers {
        let prefix = format!("LOCUS_{}", p.provider.to_uppercase());
        vars.insert(format!("{prefix}_ACCOUNT"), p.account.clone());

        if let Some(ref r) = p.scope.project_ref {
            vars.insert(format!("{prefix}_PROJECT_REF"), r.clone());
            // Common alias for Supabase CLIs
            if p.provider.eq_ignore_ascii_case("supabase") {
                vars.insert("SUPABASE_PROJECT_REF".into(), r.clone());
                vars.insert("SUPABASE_PROJECT_ID".into(), r.clone());
            }
        }
        if let Some(ref t) = p.scope.team_id {
            vars.insert(format!("{prefix}_TEAM_ID"), t.clone());
            if p.provider.eq_ignore_ascii_case("vercel") {
                vars.insert("VERCEL_ORG_ID".into(), t.clone());
                vars.insert("VERCEL_TEAM_ID".into(), t.clone());
            }
        }
        if let Some(ref a) = p.scope.account_id {
            vars.insert(format!("{prefix}_ACCOUNT_ID"), a.clone());
            if p.provider.eq_ignore_ascii_case("cloudflare") {
                vars.insert("CLOUDFLARE_ACCOUNT_ID".into(), a.clone());
            }
            if p.provider.eq_ignore_ascii_case("aws") {
                vars.insert("AWS_ACCOUNT_ID".into(), a.clone());
            }
        }
        if let Some(ro) = p.scope.read_only {
            vars.insert(format!("{prefix}_READ_ONLY"), ro.to_string());
        }
        if !p.scope.orgs.is_empty() {
            vars.insert(format!("{prefix}_ORGS"), p.scope.orgs.join(","));
        }
        if !p.scope.repos.is_empty() {
            vars.insert(format!("{prefix}_REPOS"), p.scope.repos.join(","));
        }
        if !p.scope.projects.is_empty() {
            vars.insert(format!("{prefix}_PROJECTS"), p.scope.projects.join(","));
            if p.provider.eq_ignore_ascii_case("vercel") {
                if let Some(first) = p.scope.projects.first() {
                    vars.insert("VERCEL_PROJECT_ID".into(), first.clone());
                }
            }
        }

        vars.insert(
            format!("LOCUS_{}_CREDENTIAL_RESOLVED", p.provider.to_uppercase()),
            "0".into(),
        );
    }

    let mut secrets_resolved = 0usize;
    let mut secrets_failed = Vec::new();

    // Opt-in `[gateway]`: the URL comes from config only, never the parent env.
    // Off (the default) changes nothing. An opted-in but invalid block fails
    // closed: no credential is resolved, so a key never reaches a child that
    // would talk to the provider directly instead of the configured gateway.
    let mut resolve_secrets = resolve_secrets;
    let gateway = cfg
        .as_ref()
        .map(|cfg| crate::gateway::resolve(&cfg.gateway))
        .unwrap_or(crate::gateway::GatewayChild::Off);
    match gateway {
        crate::gateway::GatewayChild::Off => {}
        crate::gateway::GatewayChild::Set {
            target,
            vars: names,
        } => {
            for name in names {
                vars.entry(name).or_insert_with(|| target.base_url.clone());
            }
        }
        crate::gateway::GatewayChild::Refused(code) => {
            resolve_secrets = false;
            secrets_failed.push(CredentialResolutionIssue {
                provider: "gateway".into(),
                source: "gateway".into(),
                code: code.into(),
            });
        }
    }

    if resolve_secrets {
        let outcome = resolve_binding_secrets(binding);
        let allowed_secret_keys = binding
            .providers
            .iter()
            .flat_map(|provider| {
                crate::credential::inject_keys_for_binding_provider(provider).unwrap_or_default()
            })
            .collect::<std::collections::BTreeSet<_>>();
        let mut injected = std::collections::BTreeSet::new();
        for (k, v) in outcome.env {
            if allowed_secret_keys.contains(k.as_str()) {
                injected.insert(k.clone());
                vars.insert(k, v.as_str().to_string());
                secrets_resolved += 1;
            }
        }
        secrets_failed.extend(outcome.issues);
        // Opt-in signed, value-free audit (`[credential_audit]`); no-op when off.
        let audit_issues = crate::credential_audit::audit_injected(
            session,
            binding,
            &mut vars,
            &injected,
            "child-env",
        );
        if !audit_issues.is_empty() {
            secrets_resolved = injected.iter().filter(|k| vars.contains_key(*k)).count();
            secrets_failed.extend(audit_issues);
        }
        for p in &binding.providers {
            let flag = format!("LOCUS_{}_CREDENTIAL_RESOLVED", p.provider.to_uppercase());
            let keys = crate::credential::inject_keys_for_binding_provider(p).unwrap_or_default();
            let ok = keys.iter().any(|k| vars.contains_key(k));
            vars.insert(flag, if ok { "1".into() } else { "0".into() });
        }
    }

    // Opt-in `[exec] inherit_env`: exact names only, applied last so Locus's
    // own variables, the gateway URL and injected credentials always win.
    // Empty (the default) changes nothing. Key-shaped names cross only as
    // `phm_` placeholders; see `inherit_env.rs`.
    if !inherit.is_empty() {
        let allowed_hosts = cfg
            .as_ref()
            .map(|cfg| cfg.gateway.allowed_hosts.as_slice())
            .unwrap_or(&[]);
        secrets_failed.extend(crate::inherit_env::apply(
            inherit,
            allowed_hosts,
            &parent,
            &mut vars,
            &mut scrubbed,
        ));
    }
    drop(parent);

    IsolatedEnv {
        vars,
        scrubbed,
        secrets_resolved,
        secrets_failed,
    }
}

/// Build a child environment for exactly one named provider worker.
///
/// This deliberately narrows both frozen scope metadata and credential
/// resolution to `provider`; a multi-provider binding is never forwarded to
/// an individual upstream process.
pub fn build_isolated_env_for_provider_opts(
    session: &Session,
    binding: &Binding,
    provider: &ProviderBinding,
    resolve_secrets: bool,
) -> IsolatedEnv {
    let mut scoped = binding.clone();
    scoped.providers = vec![provider.clone()];
    build_isolated_env_opts(session, &scoped, resolve_secrets)
}

/// Build the **export surface** for CI mint JSON / `locus ci env`.
///
/// Contains only LOCUS_* identity vars and provider frozen scopes (project_ref,
/// team_id, orgs, …). Never inherits the parent process env.
///
/// Secrets are **never** included unless `resolve_secrets` is true **and**
/// `LOCUS_CI_ALLOW_SECRETS=1` is set in the environment.
pub fn build_ci_env_map(
    session: &Session,
    binding: &Binding,
    resolve_secrets: bool,
) -> BTreeMap<String, String> {
    let allow_secrets =
        resolve_secrets && std::env::var("LOCUS_CI_ALLOW_SECRETS").ok().as_deref() == Some("1");

    // Start empty — no parent env.
    let mut vars = BTreeMap::new();

    vars.insert("LOCUS_SESSION_ID".into(), session.session_id.clone());
    vars.insert("LOCUS_BINDING".into(), session.binding_alias.clone());
    vars.insert("LOCUS_BINDING_ID".into(), session.binding_id.clone());
    vars.insert("LOCUS_TENANT".into(), session.tenant.clone());
    if let Some(ref p) = session.principal {
        vars.insert("LOCUS_PRINCIPAL".into(), p.clone());
    }
    vars.insert("LOCUS_SEAL".into(), session.seal.clone());
    vars.insert("LOCUS_WORKER_HOME".into(), session.worker_home.clone());
    vars.insert("LOCUS_EXPIRES_AT".into(), session.expires_at.to_rfc3339());

    let worker = Path::new(&session.worker_home);
    vars.insert(
        "GH_CONFIG_DIR".into(),
        worker.join("gh").display().to_string(),
    );
    vars.insert(
        "AWS_CONFIG_FILE".into(),
        worker.join("aws").join("config").display().to_string(),
    );
    vars.insert(
        "AWS_SHARED_CREDENTIALS_FILE".into(),
        worker.join("aws").join("credentials").display().to_string(),
    );

    let names: Vec<&str> = binding.provider_names();
    vars.insert("LOCUS_PROVIDERS".into(), names.join(","));

    for p in &binding.providers {
        let prefix = format!("LOCUS_{}", p.provider.to_uppercase());
        vars.insert(format!("{prefix}_ACCOUNT"), p.account.clone());
        vars.insert(format!("{prefix}_CREDENTIAL_RESOLVED"), "0".into());

        if let Some(ref r) = p.scope.project_ref {
            vars.insert(format!("{prefix}_PROJECT_REF"), r.clone());
            if p.provider.eq_ignore_ascii_case("supabase") {
                vars.insert("SUPABASE_PROJECT_REF".into(), r.clone());
                vars.insert("SUPABASE_PROJECT_ID".into(), r.clone());
            }
        }
        if let Some(ref t) = p.scope.team_id {
            vars.insert(format!("{prefix}_TEAM_ID"), t.clone());
            if p.provider.eq_ignore_ascii_case("vercel") {
                vars.insert("VERCEL_ORG_ID".into(), t.clone());
                vars.insert("VERCEL_TEAM_ID".into(), t.clone());
            }
        }
        if let Some(ref a) = p.scope.account_id {
            vars.insert(format!("{prefix}_ACCOUNT_ID"), a.clone());
            if p.provider.eq_ignore_ascii_case("cloudflare") {
                vars.insert("CLOUDFLARE_ACCOUNT_ID".into(), a.clone());
            }
            if p.provider.eq_ignore_ascii_case("aws") {
                vars.insert("AWS_ACCOUNT_ID".into(), a.clone());
            }
        }
        if let Some(ro) = p.scope.read_only {
            vars.insert(format!("{prefix}_READ_ONLY"), ro.to_string());
        }
        if !p.scope.orgs.is_empty() {
            vars.insert(format!("{prefix}_ORGS"), p.scope.orgs.join(","));
        }
        if !p.scope.repos.is_empty() {
            vars.insert(format!("{prefix}_REPOS"), p.scope.repos.join(","));
        }
        if !p.scope.projects.is_empty() {
            vars.insert(format!("{prefix}_PROJECTS"), p.scope.projects.join(","));
            if p.provider.eq_ignore_ascii_case("vercel") {
                if let Some(first) = p.scope.projects.first() {
                    vars.insert("VERCEL_PROJECT_ID".into(), first.clone());
                }
            }
        }
    }

    if allow_secrets {
        let outcome = resolve_binding_secrets(binding);
        let mut injected = std::collections::BTreeSet::new();
        for (k, v) in outcome.env {
            injected.insert(k.clone());
            vars.insert(k, v.as_str().to_string());
        }
        // Opt-in signed, value-free audit; withheld on write failure.
        let _ = crate::credential_audit::audit_injected(
            session,
            binding,
            &mut vars,
            &injected,
            "ci-export",
        );
        for p in &binding.providers {
            let flag = format!("LOCUS_{}_CREDENTIAL_RESOLVED", p.provider.to_uppercase());
            let keys = crate::credential::inject_keys_for_binding_provider(p).unwrap_or_default();
            let ok = keys.iter().any(|k| vars.contains_key(k));
            vars.insert(flag, if ok { "1".into() } else { "0".into() });
        }
    }

    vars
}

/// True when CI mint/env is allowed to emit resolved secrets.
pub fn ci_secrets_allowed() -> bool {
    std::env::var("LOCUS_CI_ALLOW_SECRETS").ok().as_deref() == Some("1")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binding::{Binding, BindingBody, Policy, ProviderBinding, Scope};
    use crate::seal::SealKey;
    use crate::session::{PinSource, Session};
    use chrono::Duration;

    fn binding_pair() -> (Binding, Binding) {
        let acme = Binding::from_body(BindingBody {
            id: "bnd_acme".into(),
            alias: "acme".into(),
            tenant: "acme-corp".into(),
            principal: None,
            description: None,
            policy: Policy::default(),
            providers: vec![ProviderBinding {
                provider: "supabase".into(),
                account: "acme".into(),
                credential_ref: "phm:SUPABASE_ACME".into(),
                scope: Scope {
                    project_ref: Some("proj_acme".into()),
                    ..Scope::default()
                },
                upstream: None,
            }],
        });
        let personal = Binding::from_body(BindingBody {
            id: "bnd_personal".into(),
            alias: "personal".into(),
            tenant: "personal".into(),
            principal: None,
            description: None,
            policy: Policy::default(),
            providers: vec![ProviderBinding {
                provider: "supabase".into(),
                account: "me".into(),
                credential_ref: "phm:SUPABASE_PERSONAL".into(),
                scope: Scope {
                    project_ref: Some("proj_me".into()),
                    ..Scope::default()
                },
                upstream: None,
            }],
        });
        (acme, personal)
    }

    #[test]
    fn env_only_contains_pinned_binding_identity_without_locator_names() {
        if !crate::test_support::run_in_isolated_process(
            module_path!(),
            "env_only_contains_pinned_binding_identity_without_locator_names",
        ) {
            return;
        }
        let (acme, personal) = binding_pair();
        let key = SealKey::generate();
        let session = Session::new(
            &acme.id,
            &acme.alias,
            &acme.tenant,
            None,
            PinSource::Explicit,
            None,
            Duration::hours(1),
            "/tmp/locus-test-worker".into(),
            &key,
        );
        // Simulate ambient wrong account
        std::env::set_var("SUPABASE_PROJECT_REF", "proj_me");
        std::env::set_var("AWS_PROFILE", "personal-prod");
        std::env::set_var("UNLISTED_SECRET_CANARY", "must-not-cross-boundary");

        let iso = build_isolated_env(&session, &acme);
        assert_eq!(
            iso.vars.get("SUPABASE_PROJECT_REF").map(String::as_str),
            Some("proj_acme")
        );
        assert!(!iso.vars.keys().any(|k| k.contains("CREDENTIAL_REF")));
        assert!(!iso.vars.values().any(|v| v.contains("SUPABASE_ACME")));
        assert!(!iso.vars.values().any(|v| v.contains("PERSONAL")));
        assert!(!iso.vars.values().any(|v| v.contains("proj_me")));
        assert!(!iso.vars.contains_key("UNLISTED_SECRET_CANARY"));
        assert!(!iso.vars.values().any(|v| v == "must-not-cross-boundary"));
        assert_eq!(
            iso.vars.get("HOME").map(String::as_str),
            Some("/tmp/locus-test-worker")
        );
        assert!(iso.scrubbed.iter().any(|k| k == "AWS_PROFILE"));
        assert!(iso.scrubbed.iter().any(|k| k == "UNLISTED_SECRET_CANARY"));
        // personal binding not used
        let _ = personal;
    }

    #[test]
    fn resolve_test_creds_into_env() {
        if !crate::test_support::run_in_isolated_process(
            module_path!(),
            "resolve_test_creds_into_env",
        ) {
            return;
        }
        // Use env: to exercise the production resolver path.
        std::env::set_var("LOCUS_ISOLATION_TEST_TOKEN", "super-secret-token");
        let acme = Binding::from_body(BindingBody {
            id: "bnd_acme".into(),
            alias: "acme".into(),
            tenant: "acme-corp".into(),
            principal: None,
            description: None,
            policy: Policy::default(),
            providers: vec![ProviderBinding {
                provider: "supabase".into(),
                account: "acme".into(),
                credential_ref: "env:LOCUS_ISOLATION_TEST_TOKEN".into(),
                scope: Scope {
                    project_ref: Some("proj_acme".into()),
                    ..Scope::default()
                },
                upstream: None,
            }],
        });
        let key = SealKey::generate();
        let session = Session::new(
            &acme.id,
            &acme.alias,
            &acme.tenant,
            None,
            PinSource::Explicit,
            None,
            Duration::hours(1),
            "/tmp/locus-test-worker2".into(),
            &key,
        );
        let iso = build_isolated_env_opts(&session, &acme, true);
        assert_eq!(
            iso.vars.get("SUPABASE_ACCESS_TOKEN").map(String::as_str),
            Some("super-secret-token")
        );
        assert!(!iso.vars.contains_key("LOCUS_ISOLATION_TEST_TOKEN"));
        assert!(iso
            .scrubbed
            .iter()
            .any(|key| key == "LOCUS_ISOLATION_TEST_TOKEN"));
        assert!(iso.secrets_resolved >= 1);
    }

    #[test]
    fn ci_env_map_never_includes_secrets_by_default() {
        if !crate::test_support::run_in_isolated_process(
            module_path!(),
            "ci_env_map_never_includes_secrets_by_default",
        ) {
            return;
        }
        std::env::set_var("LOCUS_CI_SECRET_TOKEN", "super-secret-ci");
        std::env::remove_var("LOCUS_CI_ALLOW_SECRETS");
        let acme = Binding::from_body(BindingBody {
            id: "bnd_acme".into(),
            alias: "acme".into(),
            tenant: "acme-corp".into(),
            principal: Some("ci".into()),
            description: None,
            policy: Policy::default(),
            providers: vec![ProviderBinding {
                provider: "supabase".into(),
                account: "acme".into(),
                credential_ref: "env:LOCUS_CI_SECRET_TOKEN".into(),
                scope: Scope {
                    project_ref: Some("proj_acme".into()),
                    ..Scope::default()
                },
                upstream: None,
            }],
        });
        let key = SealKey::generate();
        let session = Session::new(
            &acme.id,
            &acme.alias,
            &acme.tenant,
            Some("ci".into()),
            PinSource::Ci,
            Some("ci".into()),
            Duration::minutes(15),
            "/tmp/locus-ci-worker".into(),
            &key,
        );

        // Even with resolve_secrets=true, without LOCUS_CI_ALLOW_SECRETS secrets stay out
        let map = build_ci_env_map(&session, &acme, true);
        assert_eq!(
            map.get("LOCUS_SESSION_ID").map(String::as_str),
            Some(session.session_id.as_str())
        );
        assert_eq!(
            map.get("SUPABASE_PROJECT_REF").map(String::as_str),
            Some("proj_acme")
        );
        assert!(!map.keys().any(|k| k.contains("CREDENTIAL_REF")));
        assert!(!map.values().any(|v| v.contains("LOCUS_CI_SECRET_TOKEN")));
        assert!(!map.values().any(|v| v == "super-secret-ci"));
        assert!(!map.contains_key("SUPABASE_ACCESS_TOKEN"));

        // With allow flag, secrets may resolve
        std::env::set_var("LOCUS_CI_ALLOW_SECRETS", "1");
        let map2 = build_ci_env_map(&session, &acme, true);
        assert_eq!(
            map2.get("SUPABASE_ACCESS_TOKEN").map(String::as_str),
            Some("super-secret-ci")
        );
    }

    fn multi_provider_binding() -> Binding {
        Binding::from_body(BindingBody {
            id: "bnd_route".into(),
            alias: "route".into(),
            tenant: "route-corp".into(),
            principal: None,
            description: None,
            policy: Policy::default(),
            providers: vec![
                ProviderBinding {
                    provider: "github".into(),
                    account: "route-gh".into(),
                    credential_ref: "env:LOCUS_ROUTE_GH".into(),
                    scope: Scope {
                        orgs: vec!["route-corp".into()],
                        ..Scope::default()
                    },
                    upstream: None,
                },
                ProviderBinding {
                    provider: "supabase".into(),
                    account: "route-db".into(),
                    credential_ref: "env:LOCUS_ROUTE_SB".into(),
                    scope: Scope {
                        project_ref: Some("proj_route".into()),
                        ..Scope::default()
                    },
                    upstream: None,
                },
            ],
        })
    }

    fn session_for(binding: &Binding, worker_home: &str) -> Session {
        let key = SealKey::generate();
        Session::new(
            &binding.id,
            &binding.alias,
            &binding.tenant,
            None,
            PinSource::Explicit,
            None,
            Duration::hours(1),
            worker_home.into(),
            &key,
        )
    }

    #[test]
    fn routed_cli_env_scrubs_unselected_provider_credential_sources() {
        if !crate::test_support::run_in_isolated_process(
            module_path!(),
            "routed_cli_env_scrubs_unselected_provider_credential_sources",
        ) {
            return;
        }

        let home = tempfile::tempdir().unwrap();
        std::env::set_var("LOCUS_HOME", home.path());
        crate::config::save_config(
            home.path(),
            &crate::config::LocusConfig {
                exec: crate::config::ExecConfig {
                    inherit_env: vec!["ANTHROPIC_API_KEY".into()],
                },
                ..Default::default()
            },
        )
        .unwrap();

        std::env::set_var("LOCUS_ROUTE_GH", "github-route-secret");
        std::env::set_var("LOCUS_ROUTE_SB", "supabase-route-secret");
        std::env::set_var("ANTHROPIC_API_KEY", "must-not-inherit-on-route");

        let binding = multi_provider_binding();
        let session = session_for(&binding, "/tmp/locus-route-worker");
        let github = &binding.providers[0];
        let iso = build_routed_cli_env(&session, &binding, github);

        assert_eq!(
            iso.vars.get("LOCUS_PROVIDERS").map(String::as_str),
            Some("github")
        );
        assert_eq!(
            iso.vars.get("GH_TOKEN").map(String::as_str),
            Some("github-route-secret")
        );
        assert!(!iso.vars.contains_key("SUPABASE_ACCESS_TOKEN"));
        assert!(!iso.vars.contains_key("SUPABASE_PROJECT_REF"));
        assert!(!iso.vars.contains_key("LOCUS_ROUTE_GH"));
        assert!(!iso.vars.contains_key("LOCUS_ROUTE_SB"));
        assert!(!iso.vars.contains_key("ANTHROPIC_API_KEY"));
        assert!(iso.scrubbed.iter().any(|k| k == "LOCUS_ROUTE_GH"));
        assert!(iso.scrubbed.iter().any(|k| k == "LOCUS_ROUTE_SB"));
        assert!(iso.scrubbed.iter().any(|k| k == "ANTHROPIC_API_KEY"));
        assert_eq!(
            iso.vars.get("HOME").map(String::as_str),
            Some("/tmp/locus-route-worker")
        );
        assert!(iso
            .vars
            .get("GH_CONFIG_DIR")
            .is_some_and(|v| v.contains("locus-route-worker")));
        assert_eq!(iso.secrets_resolved, 3); // GH_TOKEN + GITHUB_TOKEN + GITHUB_PERSONAL_ACCESS_TOKEN
        assert!(iso.secrets_failed.is_empty());
    }

    #[test]
    fn isolated_env_records_redacted_failure_when_resolution_fails() {
        if !crate::test_support::run_in_isolated_process(
            module_path!(),
            "isolated_env_records_redacted_failure_when_resolution_fails",
        ) {
            return;
        }

        std::env::remove_var("LOCUS_STRICT_MISSING");
        let binding = Binding::from_body(BindingBody {
            id: "bnd_strict".into(),
            alias: "strict".into(),
            tenant: "strict".into(),
            principal: None,
            description: None,
            policy: Policy::default(),
            providers: vec![ProviderBinding {
                provider: "supabase".into(),
                account: "strict".into(),
                credential_ref: "env:LOCUS_STRICT_MISSING".into(),
                scope: Scope::default(),
                upstream: None,
            }],
        });
        let session = session_for(&binding, "/tmp/locus-strict-worker");

        let soft = build_isolated_env_opts(&session, &binding, true);
        assert!(!soft.secrets_failed.is_empty());
        assert!(!soft.vars.contains_key("SUPABASE_ACCESS_TOKEN"));
        let soft_serialized = serde_json::to_string(&soft.secrets_failed).unwrap();
        assert!(!soft_serialized.contains("LOCUS_STRICT_MISSING"));
    }

    #[test]
    fn ci_env_map_secrets_require_exact_allow_flag() {
        if !crate::test_support::run_in_isolated_process(
            module_path!(),
            "ci_env_map_secrets_require_exact_allow_flag",
        ) {
            return;
        }

        std::env::set_var("LOCUS_CI_EXACT_TOKEN", "ci-exact-secret");
        let binding = Binding::from_body(BindingBody {
            id: "bnd_ci_exact".into(),
            alias: "ci-exact".into(),
            tenant: "ci-exact".into(),
            principal: Some("ci".into()),
            description: None,
            policy: Policy::default(),
            providers: vec![ProviderBinding {
                provider: "supabase".into(),
                account: "ci".into(),
                credential_ref: "env:LOCUS_CI_EXACT_TOKEN".into(),
                scope: Scope {
                    project_ref: Some("proj_ci".into()),
                    ..Scope::default()
                },
                upstream: None,
            }],
        });
        let session = Session::new(
            &binding.id,
            &binding.alias,
            &binding.tenant,
            Some("ci".into()),
            PinSource::Ci,
            Some("ci".into()),
            Duration::minutes(15),
            "/tmp/locus-ci-exact-worker".into(),
            &SealKey::generate(),
        );

        for flag in [
            None,
            Some(""),
            Some("true"),
            Some("yes"),
            Some("TRUE"),
            Some("1 "),
        ] {
            match flag {
                None => std::env::remove_var("LOCUS_CI_ALLOW_SECRETS"),
                Some(v) => std::env::set_var("LOCUS_CI_ALLOW_SECRETS", v),
            }
            assert!(!ci_secrets_allowed(), "flag={flag:?}");
            let map = build_ci_env_map(&session, &binding, true);
            assert!(!map.contains_key("SUPABASE_ACCESS_TOKEN"), "flag={flag:?}");
            assert!(
                !map.values().any(|v| v == "ci-exact-secret"),
                "flag={flag:?}"
            );
        }

        std::env::set_var("LOCUS_CI_ALLOW_SECRETS", "1");
        assert!(ci_secrets_allowed());
        let allowed = build_ci_env_map(&session, &binding, true);
        assert_eq!(
            allowed.get("SUPABASE_ACCESS_TOKEN").map(String::as_str),
            Some("ci-exact-secret")
        );

        // Exact allow flag is still gated by resolve_secrets=false.
        let denied = build_ci_env_map(&session, &binding, false);
        assert!(!denied.contains_key("SUPABASE_ACCESS_TOKEN"));
        assert!(!denied.values().any(|v| v == "ci-exact-secret"));
    }

    #[test]
    fn path_walk_finds_file_only_in_listed_dirs() {
        let with = tempfile::tempdir().unwrap();
        let without = tempfile::tempdir().unwrap();
        let hit_file = with.path().join("phantom");
        std::fs::write(&hit_file, b"").unwrap();
        let hit = std::env::join_paths([without.path(), with.path()]).unwrap();
        assert_eq!(find_file_in_paths("phantom", &hit), Some(hit_file.clone()));
        let miss = std::env::join_paths([without.path()]).unwrap();
        assert_eq!(find_file_in_paths("phantom", &miss), None);
        assert_eq!(find_file_in_paths("phantom", OsStr::new("")), None);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(!is_executable_file(&hit_file));
            std::fs::set_permissions(&hit_file, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(is_executable_file(&hit_file));
        }
    }
}

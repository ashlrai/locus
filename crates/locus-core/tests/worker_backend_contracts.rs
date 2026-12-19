//! Public behavior contracts for the two worker backends every provider tool
//! call crosses — `workers::SyntheticBackend` (in-process adapters, the
//! default) and `workers::McpStdioBackend` (upstream MCP servers over stdio).
//!
//! What is pinned is behavior, not internals: the slot `ensure` hands back,
//! namespaced vs exclusive key derivation, credential metadata never carrying
//! a resolved value, fail-closed dispatch while no live child exists, and the
//! exact environment a spawned upstream child would receive (`env_clear`, so
//! `Command::get_envs` is the complete child environment — nothing is spawned).

use locus_core::workers::{
    McpStdioBackend, McpStdioConfig, SyntheticBackend, WorkerBackend, WorkerState,
};
use locus_core::{
    Binding, BindingBody, PinSource, Policy, ProviderBinding, Scope, SealKey, Session, SessionMode,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::sync::Mutex;

/// Serializes process-env mutation inside this test binary (same pattern as
/// tests/exec_env_contract.rs). Every test that builds a worker command or
/// touches env takes it — readers race a writer's marker otherwise.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Restores each mutated variable on drop, in reverse order.
struct EnvReset(Vec<(String, Option<std::ffi::OsString>)>);

impl EnvReset {
    fn set(key: &str, value: impl AsRef<OsStr>) -> Self {
        Self(Vec::new()).and_set(key, value)
    }

    fn and_set(mut self, key: &str, value: impl AsRef<OsStr>) -> Self {
        self.0.push((key.to_string(), std::env::var_os(key)));
        std::env::set_var(key, value);
        self
    }
}

impl Drop for EnvReset {
    fn drop(&mut self) {
        for (key, value) in self.0.drain(..).rev() {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

fn github_provider(credential_ref: &str) -> ProviderBinding {
    ProviderBinding {
        provider: "github".into(),
        account: "acme-corp".into(),
        credential_ref: credential_ref.into(),
        scope: Scope {
            orgs: vec!["acme-corp".into()],
            ..Scope::default()
        },
        upstream: None,
    }
}

fn binding(provider: ProviderBinding) -> Binding {
    Binding::from_body(BindingBody {
        id: "bnd_worker_contract".into(),
        alias: "acme".into(),
        tenant: "acme-corp".into(),
        principal: None,
        description: None,
        policy: Policy::default(),
        providers: vec![provider],
    })
}

fn new_session(binding: &Binding, worker_home: &std::path::Path) -> Session {
    Session::new(
        &binding.id,
        &binding.alias,
        &binding.tenant,
        None,
        PinSource::Explicit,
        None,
        chrono::Duration::hours(1),
        worker_home.display().to_string(),
        &SealKey::generate(),
    )
}

/// What the spawned child would see: `build_command` clears inheritance, so
/// `get_envs` is the whole environment, not a delta.
fn command_env(cmd: &std::process::Command) -> BTreeMap<String, String> {
    cmd.get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.unwrap_or_default().to_string_lossy().into_owned(),
            )
        })
        .collect()
}

// ---------------------------------------------------------------- synthetic

#[test]
fn synthetic_ensure_creates_workdir_and_returns_metadata_only_slot() {
    let dir = tempfile::tempdir().unwrap();
    let binding = binding(github_provider("env:LOCUS_WORKER_TEST_NEVER_SET"));
    let session = new_session(&binding, &dir.path().join("worker-home"));
    let work_dir = dir.path().join("slot-gh");

    let slot = SyntheticBackend
        .ensure(&session, &binding, &binding.providers[0], &work_dir)
        .unwrap();

    assert!(work_dir.is_dir(), "ensure must create the slot work dir");
    assert_eq!(slot.state, WorkerState::Ready);
    assert_eq!(slot.backend, "synthetic");
    assert_eq!(slot.pid, None, "synthetic workers never spawn");
    assert_eq!(slot.binding_id, binding.id);
    assert_eq!(slot.binding_alias, binding.alias);
    assert_eq!(slot.account, "acme-corp");
    assert_eq!(slot.work_dir, work_dir);
    // Credential is presence + locator metadata only — never a value.
    let credential = serde_json::to_value(&slot.credential).unwrap();
    assert_eq!(credential["source"], "environment");
    assert_eq!(credential["present"], false);
    let slot_json = serde_json::to_string(&slot).unwrap();
    assert!(
        !slot_json.contains("LOCUS_WORKER_TEST_NEVER_SET"),
        "slot leaked the credential locator name: {slot_json}"
    );
}

#[test]
fn synthetic_ensure_derives_key_from_session_mode() {
    let dir = tempfile::tempdir().unwrap();
    let binding = binding(github_provider("env:LOCUS_WORKER_TEST_NEVER_SET"));

    let exclusive = new_session(&binding, &dir.path().join("exclusive"));
    let slot = SyntheticBackend
        .ensure(
            &exclusive,
            &binding,
            &binding.providers[0],
            &dir.path().join("s1"),
        )
        .unwrap();
    assert_eq!(slot.key.session_id, exclusive.session_id);
    assert_eq!(slot.key.provider, "github");
    assert!(
        slot.key.binding_alias.is_empty(),
        "exclusive pin must not namespace worker keys"
    );

    let mut namespaced = new_session(&binding, &dir.path().join("namespaced"));
    namespaced.mode = SessionMode::Namespaced;
    namespaced.namespaces = vec!["personal".into()];
    let slot = SyntheticBackend
        .ensure(
            &namespaced,
            &binding,
            &binding.providers[0],
            &dir.path().join("s2"),
        )
        .unwrap();
    assert_eq!(slot.key.binding_alias, "acme");

    // Namespaced mode with an empty namespace list degrades to exclusive
    // keys rather than minting an empty-alias collision domain.
    let mut degenerate = new_session(&binding, &dir.path().join("degenerate"));
    degenerate.mode = SessionMode::Namespaced;
    let slot = SyntheticBackend
        .ensure(
            &degenerate,
            &binding,
            &binding.providers[0],
            &dir.path().join("s3"),
        )
        .unwrap();
    assert!(slot.key.binding_alias.is_empty());
}

#[test]
fn synthetic_call_tool_dispatches_adapter_and_echoes_slot_provider() {
    let dir = tempfile::tempdir().unwrap();
    let binding = binding(github_provider("env:LOCUS_WORKER_TEST_NEVER_SET"));
    let session = new_session(&binding, &dir.path().join("worker-home"));
    let slot = SyntheticBackend
        .ensure(
            &session,
            &binding,
            &binding.providers[0],
            &dir.path().join("slot"),
        )
        .unwrap();

    let result = SyntheticBackend
        .call_tool(&slot, &binding, "github.whoami", &json!({}))
        .unwrap();
    assert!(result.ok, "whoami must succeed: {}", result.content);
    assert_eq!(result.provider, "github");
    assert_eq!(result.content["provider"], "github");
    assert_eq!(result.content["account"], "acme-corp");
    // The result carries identity metadata only — no credential material.
    let text = serde_json::to_string(&result.content).unwrap();
    assert!(!text.contains("phm:") && !text.contains("env:"), "{text}");

    // Unknown tools fail closed as a result, not a crash.
    let unknown = SyntheticBackend
        .call_tool(&slot, &binding, "github.not_a_tool", &json!({}))
        .unwrap();
    assert!(!unknown.ok);
    assert_eq!(unknown.provider, "github");
}

#[test]
fn synthetic_teardown_is_inert() {
    let dir = tempfile::tempdir().unwrap();
    let binding = binding(github_provider("env:LOCUS_WORKER_TEST_NEVER_SET"));
    let session = new_session(&binding, &dir.path().join("worker-home"));
    let slot = SyntheticBackend
        .ensure(
            &session,
            &binding,
            &binding.providers[0],
            &dir.path().join("slot"),
        )
        .unwrap();
    SyntheticBackend.teardown(&slot).unwrap();
    // Idempotent: nothing was ever spawned, so a second teardown is also fine.
    SyntheticBackend.teardown(&slot).unwrap();
}

// --------------------------------------------------------------- mcp_stdio

fn stdio_backend(command: &str, resolve_secrets: bool) -> McpStdioBackend {
    McpStdioBackend::new(McpStdioConfig {
        command: command.into(),
        resolve_secrets,
        ..Default::default()
    })
}

#[test]
fn stdio_ensure_without_spawn_reports_ready_clientless_slot() {
    let dir = tempfile::tempdir().unwrap();
    let binding = binding(github_provider("env:LOCUS_WORKER_TEST_NEVER_SET"));
    let session = new_session(&binding, &dir.path().join("worker-home"));
    let backend = stdio_backend("locus-upstream-fixture", false);
    let work_dir = dir.path().join("slot");

    let slot = backend
        .ensure(&session, &binding, &binding.providers[0], &work_dir)
        .unwrap();

    assert!(work_dir.is_dir());
    assert_eq!(slot.state, WorkerState::Ready);
    assert_eq!(slot.backend, "mcp_stdio");
    assert_eq!(slot.pid, None, "spawn=false must not launch a child");
    assert!(slot.key.binding_alias.is_empty());

    let mut namespaced = new_session(&binding, &dir.path().join("ns-home"));
    namespaced.mode = SessionMode::Namespaced;
    namespaced.namespaces = vec!["personal".into()];
    let slot = backend
        .ensure(
            &namespaced,
            &binding,
            &binding.providers[0],
            &dir.path().join("slot-ns"),
        )
        .unwrap();
    assert_eq!(slot.key.binding_alias, "acme");
    assert_eq!(slot.key.session_id, namespaced.session_id);
}

#[test]
fn stdio_call_tool_without_live_client_fails_closed_as_data() {
    let dir = tempfile::tempdir().unwrap();
    let binding = binding(github_provider("env:LOCUS_WORKER_TEST_NEVER_SET"));
    let session = new_session(&binding, &dir.path().join("worker-home"));
    let backend = stdio_backend("locus-upstream-fixture", false);
    let slot = backend
        .ensure(
            &session,
            &binding,
            &binding.providers[0],
            &dir.path().join("slot"),
        )
        .unwrap();

    // Provider-prefixed and bare tool names both reach the same refusal;
    // prefix normalization never panics or misroutes.
    for tool in ["github.whoami", "whoami"] {
        let result = backend
            .call_tool(&slot, &binding, tool, &json!({}))
            .unwrap_or_else(|e| panic!("{tool} must fail closed as data: {e}"));
        assert!(!result.ok, "{tool} must not succeed without a live client");
        assert_eq!(result.provider, "github");
        assert_eq!(
            result.content["error"], "mcp_stdio_not_connected",
            "{tool}: {}",
            result.content
        );
    }
}

#[test]
fn stdio_list_upstream_tools_refuses_when_no_client_held() {
    let dir = tempfile::tempdir().unwrap();
    let binding = binding(github_provider("env:LOCUS_WORKER_TEST_NEVER_SET"));
    let session = new_session(&binding, &dir.path().join("worker-home"));
    let backend = stdio_backend("locus-upstream-fixture", false);

    // A backend answers only for children it holds — exact session, binding
    // and provider keys; anything else is an error, never an empty list.
    for args in [
        (session.session_id.as_str(), None, "github"),
        (session.session_id.as_str(), Some("acme"), "github"),
        (session.session_id.as_str(), Some("acme"), "GitHub"),
        ("ses_other", None, "github"),
        (session.session_id.as_str(), None, "vercel"),
    ] {
        let err = backend
            .list_upstream_tools_for(args.0, args.1, args.2)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no live upstream worker for provider"),
            "{args:?}: {err}"
        );
        assert!(err.contains("`locus doctor`"), "{args:?}: {err}");
    }
}

#[test]
fn stdio_teardown_on_unspawned_slot_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let binding = binding(github_provider("env:LOCUS_WORKER_TEST_NEVER_SET"));
    let session = new_session(&binding, &dir.path().join("worker-home"));
    let backend = stdio_backend("locus-upstream-fixture", false);
    let slot = backend
        .ensure(
            &session,
            &binding,
            &binding.providers[0],
            &dir.path().join("slot"),
        )
        .unwrap();
    backend.teardown(&slot).unwrap();
    backend.teardown(&slot).unwrap();
    // After teardown the slot is still refused closed, never silently revived.
    let result = backend
        .call_tool(&slot, &binding, "whoami", &json!({}))
        .unwrap();
    assert!(!result.ok);
    assert_eq!(result.content["error"], "mcp_stdio_not_connected");
}

#[test]
fn stdio_build_command_env_is_isolated_and_worker_tagged() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let _env = EnvReset::set("LOCUS_HOME", dir.path().join("locus-home"))
        .and_set("GH_TOKEN", "ambient-ghp-marker")
        .and_set("AWS_PROFILE", "ambient-aws-profile")
        .and_set("SUPABASE_ACCESS_TOKEN", "ambient-supabase-marker")
        .and_set("VERCEL_TOKEN", "ambient-vercel-marker")
        .and_set("LOCUS_AMBIENT_CANARY", "ambient-locus-marker");

    let binding = binding(github_provider("env:LOCUS_WORKER_TEST_NEVER_SET"));
    let session = new_session(&binding, &dir.path().join("worker-home"));
    let backend = stdio_backend("locus-upstream-fixture", false);
    let work_dir = dir.path().join("slot");

    let cmd = backend
        .build_command(&session, &binding, &binding.providers[0], &work_dir)
        .unwrap();
    assert_eq!(cmd.get_program(), "locus-upstream-fixture");
    let env = command_env(&cmd);

    // Worker markers describe the pinned provider slot.
    assert_eq!(env["LOCUS_WORKER_PROVIDER"], "github");
    assert_eq!(env["LOCUS_WORKER_ACCOUNT"], "acme-corp");
    assert_eq!(env["LOCUS_WORKER_DIR"], work_dir.display().to_string());
    // A builtin (non-community) provider never gets the community trio.
    for key in [
        "LOCUS_WORKER_BINDING",
        "LOCUS_WORKER_BINDING_ID",
        "LOCUS_WORKER_TENANT",
    ] {
        assert!(
            !env.contains_key(key),
            "{key} must not reach a builtin child"
        );
    }

    // Home and CLI config roots are private to the session, never the user's.
    let worker_home = dir.path().join("worker-home").display().to_string();
    assert_eq!(env["HOME"], worker_home);
    assert_eq!(env["USERPROFILE"], worker_home);
    assert_eq!(env["GH_CONFIG_DIR"], format!("{worker_home}/gh"));
    assert_eq!(env["AWS_CONFIG_FILE"], format!("{worker_home}/aws/config"));
    assert_eq!(
        env["AWS_SHARED_CREDENTIALS_FILE"],
        format!("{worker_home}/aws/credentials")
    );

    // Identity metadata is present; the credential is declared unresolved
    // and no secret material or ambient identity crossed the boundary.
    assert_eq!(env["LOCUS_SESSION_ID"], session.session_id);
    assert_eq!(env["LOCUS_BINDING"], "acme");
    assert_eq!(env["LOCUS_TENANT"], "acme-corp");
    assert!(!env["LOCUS_SEAL"].is_empty());
    assert_eq!(env["LOCUS_GITHUB_CREDENTIAL_RESOLVED"], "0");
    for (key, ambient) in [
        ("GH_TOKEN", "ambient-ghp-marker"),
        ("GITHUB_TOKEN", "ambient-ghp-marker"),
        ("AWS_PROFILE", "ambient-aws-profile"),
        ("SUPABASE_ACCESS_TOKEN", "ambient-supabase-marker"),
        ("VERCEL_TOKEN", "ambient-vercel-marker"),
        ("LOCUS_AMBIENT_CANARY", "ambient-locus-marker"),
    ] {
        assert_ne!(
            env.get(key).map(String::as_str),
            Some(ambient),
            "ambient {key} reached the worker child"
        );
    }
    for key in [
        "AWS_PROFILE",
        "SUPABASE_ACCESS_TOKEN",
        "VERCEL_TOKEN",
        "LOCUS_AMBIENT_CANARY",
    ] {
        assert!(!env.contains_key(key), "ambient {key} reached the child");
    }
}

#[test]
fn stdio_build_command_refuses_before_launch_when_secret_unresolved() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let _env = EnvReset::set("LOCUS_HOME", dir.path().join("locus-home"));
    let binding = binding(github_provider("env:LOCUS_WORKER_TEST_NEVER_SET"));
    let session = new_session(&binding, &dir.path().join("worker-home"));
    // resolve_secrets=true with a credential_ref whose env var is absent.
    let backend = stdio_backend("locus-upstream-fixture", true);

    let err = backend
        .build_command(
            &session,
            &binding,
            &binding.providers[0],
            &dir.path().join("slot"),
        )
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("upstream credential resolution failed"),
        "{err}"
    );
    assert!(err.contains("did not resolve"), "{err}");
}

#[test]
fn stdio_build_command_injects_resolved_secret_under_pinned_provider_keys() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let _env = EnvReset::set("LOCUS_HOME", dir.path().join("locus-home"))
        .and_set("LOCUS_WORKER_TEST_CRED", "resolved-marker-7f2a")
        .and_set("GH_TOKEN", "ambient-ghp-marker")
        .and_set("AWS_PROFILE", "ambient-aws-profile");
    let binding = binding(github_provider("env:LOCUS_WORKER_TEST_CRED"));
    let session = new_session(&binding, &dir.path().join("worker-home"));
    let backend = stdio_backend("locus-upstream-fixture", true);

    let cmd = backend
        .build_command(
            &session,
            &binding,
            &binding.providers[0],
            &dir.path().join("slot"),
        )
        .unwrap();
    let env = command_env(&cmd);

    // The resolved value lands under every github inject key — and only ever
    // the resolved value, never the ambient one.
    for key in ["GH_TOKEN", "GITHUB_TOKEN", "GITHUB_PERSONAL_ACCESS_TOKEN"] {
        assert_eq!(env[key], "resolved-marker-7f2a", "{key}");
    }
    assert_eq!(env["LOCUS_GITHUB_CREDENTIAL_RESOLVED"], "1");
    // Keys belonging to other providers and the ambient shell stay out.
    for key in [
        "AWS_PROFILE",
        "SUPABASE_ACCESS_TOKEN",
        "VERCEL_TOKEN",
        "RESEND_API_KEY",
        "STRIPE_API_KEY",
    ] {
        assert!(!env.contains_key(key), "unexpected key {key} in child env");
    }
}

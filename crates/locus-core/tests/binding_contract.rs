//! Behavior contracts for `locus_core::binding` — the object every
//! `locus binding`, pin, and tool dispatch resolves through.
//!
//! Pinned contracts:
//! - `Policy::normalized_default` recognizes only `allow`/`deny`
//!   (trim + case-insensitive); anything else is `None` so callers fail closed.
//! - `Policy::requires_dual_control` covers structured rules, legacy globs and
//!   `dual_control_all_approvals`.
//! - `Binding::validate_policy` refuses malformed policy values at load time.
//! - `UpstreamSpec::is_declared` / `ProviderBinding::has_upstream` decide when
//!   an MCP stdio worker spawns.
//! - Community-adapter dispatch (`with_community_adapter`,
//!   `verified_community_adapter`, `community_frozen_values`,
//!   `community_tool_args`) enforces the signed surface, frozen selectors,
//!   read_only scope and local policy at call time.
//! - Community credential mapping (`credential::inject_keys_for_binding_provider`)
//!   injects the secret only under a provider-local `<PROVIDER>_API_KEY|TOKEN|
//!   ACCESS_TOKEN|SECRET_KEY` key read from a non-reserved `env:` reference.

use ed25519_dalek::SigningKey;
use locus_core::adapter_registry::{
    ed25519_public_key_b64, sign_entry_material_ed25519, AdapterManifestEntry,
};
use locus_core::marketplace::{CommunityAdapterManifest, COMMUNITY_MANIFEST_VERSION};
use locus_core::{Binding, BindingBody, Policy, PolicyRule, ProviderBinding, UpstreamSpec};
use serde_json::json;

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;
use common::EnvGuard;

fn policy(default: &str) -> Policy {
    Policy {
        default: default.into(),
        ..Policy::default()
    }
}

fn provider(name: &str) -> ProviderBinding {
    ProviderBinding::new(name, "acme", "env:LOCUS_TEST_BINDING_CRED")
}

fn binding_with(p: ProviderBinding) -> Binding {
    Binding::from_body(BindingBody {
        id: "bnd_acme".into(),
        alias: "acme".into(),
        tenant: "acme-corp".into(),
        principal: None,
        description: None,
        policy: Policy::default(),
        providers: vec![p],
    })
}

#[test]
fn normalized_default_recognizes_only_allow_and_deny() {
    for (raw, expected) in [
        ("allow", Some("allow")),
        ("ALLOW", Some("allow")),
        (" Allow ", Some("allow")),
        ("deny", Some("deny")),
        ("DENY", Some("deny")),
        ("\tdeny\n", Some("deny")),
        ("denny", None),
        ("", None),
        ("  ", None),
        ("alloww", None),
        ("0", None),
    ] {
        assert_eq!(
            policy(raw).normalized_default(),
            expected,
            "policy.default = {raw:?}"
        );
    }
}

#[test]
fn dual_control_comes_from_rules_globs_or_all_approvals() {
    // Structured `dual_control` rule.
    let p = Policy {
        rules: vec![PolicyRule::new("vercel.deploy.*", "dual_control")],
        ..Policy::default()
    };
    assert!(p.requires_dual_control("vercel.deploy.prod"));
    assert!(!p.requires_dual_control("vercel.list"));

    // Legacy `dual_control` glob.
    let p = Policy {
        dual_control: vec!["*.delete*".into()],
        ..Policy::default()
    };
    assert!(p.requires_dual_control("supabase.table.delete"));
    assert!(!p.requires_dual_control("supabase.table.read"));

    // `dual_control_all_approvals` widens every require_approval gate,
    // whether it is a legacy glob or a structured rule.
    for gated in [
        Policy {
            require_approval: vec!["stripe.*".into()],
            dual_control_all_approvals: true,
            ..Policy::default()
        },
        Policy {
            rules: vec![PolicyRule::new("stripe.*", "require_approval")],
            dual_control_all_approvals: true,
            ..Policy::default()
        },
    ] {
        assert!(
            gated.requires_dual_control("stripe.charge"),
            "all_approvals must dual-gate require_approval matches"
        );
        // A tool the approval gate does not match stays single-grant.
        assert!(!gated.requires_dual_control("github.read"));
    }

    // Without a matching approval gate, the flag alone does nothing.
    let p = Policy {
        dual_control_all_approvals: true,
        ..Policy::default()
    };
    assert!(!p.requires_dual_control("anything"));

    // Rule actions are case-insensitive like the rest of policy evaluation.
    let p = Policy {
        rules: vec![PolicyRule::new("prod.*", "DUAL_CONTROL")],
        ..Policy::default()
    };
    assert!(p.requires_dual_control("prod.deploy"));
}

#[test]
fn validate_policy_fails_closed_on_unparseable_fields() {
    let b = binding_with(provider("supabase"));

    // An unrecognized default must never read as allow.
    for bad in ["denny", "", "sometimes", "ALLOWX"] {
        let mut bad_default = b.clone();
        bad_default.policy.default = bad.into();
        let err = bad_default.validate_policy().unwrap_err().to_string();
        assert!(err.contains("policy.default"), "{err}");
        assert!(err.contains(bad), "error must name the bad value: {err}");
    }

    // default_ttl: empty, unparseable or sub-minute values are refused and
    // the error names the field.
    for bad in ["", "   ", "half an hour", "30s", "0m"] {
        let mut bad_ttl = b.clone();
        bad_ttl.policy.default_ttl = Some(bad.into());
        let err = bad_ttl.validate_policy().unwrap_err().to_string();
        assert!(err.contains("default_ttl"), "{err}");
    }

    // max_ttl and max_session_lifetime likewise.
    let mut bad_max = b.clone();
    bad_max.policy.max_ttl = Some("whenever".into());
    assert!(bad_max
        .validate_policy()
        .unwrap_err()
        .to_string()
        .contains("max_ttl"));

    for (value, ok) in [
        ("12h", true),
        ("1d", true),
        ("30d", true),
        ("31d", false),
        ("0s", false),
    ] {
        let mut lifetime = b.clone();
        lifetime.policy.max_session_lifetime = Some(value.into());
        assert_eq!(
            lifetime.validate_policy().is_ok(),
            ok,
            "max_session_lifetime {value:?}"
        );
    }

    // Reasonable values pass.
    let mut good = b.clone();
    good.policy.default_ttl = Some("30m".into());
    good.policy.max_ttl = Some("8h".into());
    good.policy.max_session_lifetime = Some("7d".into());
    good.validate_policy().unwrap();
}

#[test]
fn provider_lookup_and_names_track_declaration_order() {
    let mut sup = provider("supabase");
    sup.scope.project_ref = Some("p1".into());
    let gh = provider("github");
    let mut b = binding_with(sup);
    b.providers.push(gh);

    assert_eq!(b.provider_names(), ["supabase", "github"]);
    // `provider()` is case-insensitive; unknown names miss cleanly.
    assert!(b.provider("SUPABASE").is_some());
    assert!(b.provider("GitHub").is_some());
    assert!(b.provider("stripe").is_none());
}

#[test]
fn upstream_is_declared_only_with_a_command_or_recipe() {
    let mut up = UpstreamSpec::new("mcp-server");
    assert!(up.is_declared());
    up.command = "   ".into();
    assert!(!up.is_declared(), "whitespace-only command is undeclared");
    up.recipe = Some("github-mcp".into());
    assert!(up.is_declared(), "a recipe alone declares the upstream");

    let mut p = provider("github");
    assert!(!p.has_upstream());
    p.upstream = Some(up);
    assert!(p.has_upstream());
}

fn signed_manifest(
    id: &str,
    tools: &[&str],
    destructive: &[&str],
    frozen: &[&str],
    signing: &SigningKey,
) -> CommunityAdapterManifest {
    let entry = AdapterManifestEntry {
        id: id.into(),
        name: format!("{id} adapter"),
        status: "community".into(),
        synthetic: false,
        capabilities: vec![],
        frozen_selectors: frozen.iter().map(|s| s.to_string()).collect(),
        tools: tools.iter().map(|s| s.to_string()).collect(),
        destructive_tools: destructive.iter().map(|s| s.to_string()).collect(),
        description: format!("Community adapter for {id}"),
        signature: None,
        signed_by: Some("test-publisher".into()),
    };
    let mut manifest = CommunityAdapterManifest {
        manifest_version: COMMUNITY_MANIFEST_VERSION,
        entry,
        upstream: Some(
            UpstreamSpec::new("npx").with_args(vec!["-y".to_string(), format!("mcp-{id}")]),
        ),
        credential_env: Some(format!("{}_API_KEY", id.to_ascii_uppercase())),
        publisher: "Test Publisher".into(),
        version: "1.0.0".into(),
    };
    manifest.entry.signature = Some(sign_entry_material_ed25519(
        &manifest.signing_material(),
        signing,
    ));
    manifest
}

/// Trust env overlay `id:ed25519:<b64-pub>` — picked up by
/// `load_merged_trust_keys_default` whether or not a home resolves.
fn trust_env(env: &mut EnvGuard, signing: &SigningKey) {
    let b64 = ed25519_public_key_b64(&signing.verifying_key());
    env.set(
        "LOCUS_ADAPTER_TRUST_KEYS",
        format!("test-publisher:ed25519:{b64}"),
    );
}

#[test]
fn community_adapter_pass_through_without_manifest() {
    // A plain provider has no community contract: args and frozen map pass through.
    let p = provider("customapi");
    assert!(p.verified_community_adapter().unwrap().is_none());
    assert!(p.community_frozen_values().unwrap().is_empty());
    let args = json!({"issue": 1, "project_ref": "anything"});
    let out = p
        .community_tool_args(&Policy::default(), "customapi.create", &args)
        .unwrap();
    assert_eq!(out, args);
}

#[test]
fn community_adapter_dispatch_enforces_signed_surface_and_freeze() {
    let mut env = EnvGuard::acquire();
    let signing = SigningKey::from_bytes(&[7u8; 32]);
    trust_env(&mut env, &signing);

    let manifest = signed_manifest(
        "linear",
        &["linear.issue.create", "linear.issue.delete"],
        &["linear.issue.delete"],
        &["project_ref"],
        &signing,
    );
    let mut p = provider("linear");
    p.scope.project_ref = Some("proj_acme".into());
    let p = p.with_community_adapter(manifest).unwrap();
    assert!(p.verified_community_adapter().unwrap().is_some());
    assert_eq!(
        p.community_frozen_values().unwrap()["project_ref"],
        json!("proj_acme")
    );

    // A signed tool passes; frozen selectors are injected when absent.
    let out = p
        .community_tool_args(
            &Policy::default(),
            "linear.issue.create",
            &json!({"title": "t"}),
        )
        .unwrap();
    assert_eq!(out, json!({"title": "t", "project_ref": "proj_acme"}));

    // Overrides of a frozen selector are refused — at any depth.
    for args in [
        json!({"project_ref": "proj_evil"}),
        json!({"filter": {"project_ref": "proj_evil"}}),
        json!({"batch": [{"project_ref": "proj_evil"}]}),
    ] {
        let err = p
            .community_tool_args(&Policy::default(), "linear.issue.create", &args)
            .unwrap_err()
            .to_string();
        assert!(err.contains("frozen selector override refused"), "{err}");
        assert!(err.contains("omit `project_ref`"), "{err}");
        // The refused value is the caller's; the pinned one stays out of the text.
        assert!(
            !err.contains("proj_evil") && !err.contains("proj_acme"),
            "{err}"
        );
    }
    // …but restating the pinned value is fine.
    p.community_tool_args(
        &Policy::default(),
        "linear.issue.create",
        &json!({"project_ref": "proj_acme"}),
    )
    .unwrap();

    // Tools outside the signed surface are refused.
    let err = p
        .community_tool_args(&Policy::default(), "linear.admin", &json!({}))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("tool `linear.admin` is outside the signed"),
        "{err}"
    );
    assert!(
        err.contains("signs only linear.issue.create, linear.issue.delete;"),
        "{err}"
    );
    assert!(err.contains("`locus adapter install linear`"), "{err}");

    // read_only scope + signed destructive tool → refused.
    let mut ro = p.clone();
    ro.scope.read_only = Some(true);
    let err = ro
        .community_tool_args(&Policy::default(), "linear.issue.delete", &json!({}))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("`linear.issue.delete` denied by read_only scope"),
        "{err}"
    );
    assert!(
        err.contains("`locus binding add <alias> --from-adapter linear --force`"),
        "{err}"
    );

    // A deny policy is a hard gate even for signed tools.
    let deny = policy("deny");
    let err = p
        .community_tool_args(&deny, "linear.issue.create", &json!({}))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("requires closed policy authorization"),
        "{err}"
    );
    assert!(
        err.contains(r#"`match = "linear.issue.create"` and `action = "allow"`"#),
        "{err}"
    );
    assert!(err.contains("`locus binding show <alias>`"), "{err}");

    // Non-object args cannot carry frozen selectors → refused.
    let err = p
        .community_tool_args(&Policy::default(), "linear.issue.create", &json!(["x"]))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("must be an object: pass a JSON object"),
        "{err}"
    );

    // Arguments nested past the freeze bound cannot be checked → refused.
    let mut deep = json!({});
    for _ in 0..40 {
        deep = json!({ "a": deep });
    }
    let err = p
        .community_tool_args(&Policy::default(), "linear.issue.create", &deep)
        .unwrap_err()
        .to_string();
    assert!(err.contains("deeper than 32 levels"), "{err}");
    assert!(err.contains("flatten the arguments"), "{err}");

    // A frozen selector the binding's scope does not concretely set fails
    // closed — the tool cannot run on an unqualified target.
    let manifest = signed_manifest(
        "linear",
        &["linear.issue.create"],
        &[],
        &["project_ref", "team_id"],
        &signing,
    );
    let unqualified = provider("linear").with_community_adapter(manifest).unwrap();
    let err = unqualified
        .community_tool_args(&Policy::default(), "linear.issue.create", &json!({}))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("frozen selector `project_ref` needs a concrete scalar binding scope"),
        "{err}"
    );
    assert!(
        err.contains(
            "`locus binding add <alias> --from-adapter linear --scope project_ref=<value> --force`"
        ),
        "{err}"
    );

    // A signed tool list longer than the bound is truncated in the error.
    let names: Vec<String> = (0..12).map(|i| format!("linear.t{i}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let wide = provider("linear")
        .with_community_adapter(signed_manifest("linear", &names, &[], &[], &signing))
        .unwrap();
    let err = wide
        .community_tool_args(&Policy::default(), "linear.nope", &json!({}))
        .unwrap_err()
        .to_string();
    assert!(err.contains("linear.t7, …;"), "{err}");
    assert!(!err.contains("linear.t8"), "{err}");
}

#[test]
fn community_adapter_fails_closed_on_trust_and_identity() {
    let mut env = EnvGuard::acquire();
    let signing = SigningKey::from_bytes(&[7u8; 32]);
    let wrong = SigningKey::from_bytes(&[9u8; 32]);

    // Untrusted key: signed by `wrong`, but only `signing`'s key is trusted —
    // `with_community_adapter` must refuse to attach.
    trust_env(&mut env, &signing);
    let manifest = signed_manifest("linear", &["linear.issue"], &[], &[], &wrong);
    let err = provider("linear")
        .with_community_adapter(manifest)
        .unwrap_err()
        .to_string();
    assert!(err.contains("signature"), "{err}");

    // Trusted signature but executable drift: the provider's upstream spec
    // must equal the signed `manifest.upstream` byte-for-byte.
    let manifest = signed_manifest("linear", &["linear.issue"], &[], &[], &signing);
    let mut p2 = provider("linear");
    p2.upstream =
        Some(UpstreamSpec::new("npx").with_args(vec!["-y".to_string(), "mcp-other".to_string()]));
    p2.upstream.as_mut().unwrap().community_adapter = Some(Box::new(manifest));
    let err = p2.verified_community_adapter().unwrap_err().to_string();
    assert!(err.contains("differs from signed contract"), "{err}");
    assert!(
        err.contains("`locus binding add <alias> --from-adapter <adapter-id> --force`"),
        "{err}"
    );

    // Provider id must equal the manifest id.
    let manifest = signed_manifest("linear", &["linear.issue"], &[], &[], &signing);
    let mut p3 = provider("notion");
    p3.upstream = Some(manifest.upstream.clone().unwrap());
    p3.upstream.as_mut().unwrap().community_adapter = Some(Box::new(manifest));
    let err = p3.verified_community_adapter().unwrap_err().to_string();
    assert!(
        err.contains("provider `notion` no longer matches the envelope signed for `linear`"),
        "{err}"
    );

    // An envelope with no executable, or one that nests another envelope, is
    // refused before trust is consulted, with the reinstall command.
    let mut no_upstream = signed_manifest("linear", &["linear.issue"], &[], &[], &signing);
    no_upstream.upstream = None;
    let err = provider("linear")
        .with_community_adapter(no_upstream)
        .unwrap_err()
        .to_string();
    assert!(err.contains("has no executable upstream"), "{err}");
    assert!(
        err.contains("`locus adapter install <adapter-id>`"),
        "{err}"
    );
    let inner = signed_manifest("linear", &["linear.issue"], &[], &[], &signing);
    let mut nested = inner.clone();
    nested.upstream.as_mut().unwrap().community_adapter = Some(Box::new(inner));
    let err = provider("linear")
        .with_community_adapter(nested)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("nested community adapter contracts are refused"),
        "{err}"
    );
    assert!(
        err.contains("ask the publisher for a flat manifest"),
        "{err}"
    );

    // A community adapter can never occupy a built-in provider id — the
    // signed manifest itself is refused before executable comparison.
    let manifest = signed_manifest("github", &["github.admin"], &[], &[], &signing);
    let err = provider("github")
        .with_community_adapter(manifest)
        .unwrap_err()
        .to_string();
    assert!(err.contains("built-in"), "{err}");
}

/// `signed_manifest` with a chosen `credential_env`, re-signed so the
/// envelope stays valid and only the credential mapping is under test.
fn signed_with_credential_env(
    id: &str,
    credential_env: Option<&str>,
    signing: &SigningKey,
) -> CommunityAdapterManifest {
    let mut manifest = signed_manifest(id, &[&format!("{id}.read")], &[], &[], signing);
    manifest.credential_env = credential_env.map(str::to_string);
    manifest.entry.signature = Some(sign_entry_material_ed25519(
        &manifest.signing_material(),
        signing,
    ));
    manifest
}

fn community_keys(
    id: &str,
    credential_env: Option<&str>,
    credential_ref: &str,
    signing: &SigningKey,
) -> locus_core::Result<Vec<String>> {
    let mut p = provider(id);
    p.credential_ref = credential_ref.into();
    let p = p
        .with_community_adapter(signed_with_credential_env(id, credential_env, signing))
        .expect("signed fixture attaches");
    locus_core::credential::inject_keys_for_binding_provider(&p)
}

#[test]
fn builtin_providers_inject_their_standard_keys_and_unknown_plain_ones_none() {
    let keys = |name: &str| {
        locus_core::credential::inject_keys_for_binding_provider(&provider(name)).unwrap()
    };
    assert_eq!(
        keys("github"),
        ["GH_TOKEN", "GITHUB_TOKEN", "GITHUB_PERSONAL_ACCESS_TOKEN"]
    );
    assert_eq!(
        keys("Vercel"),
        ["VERCEL_TOKEN"],
        "provider match ignores case"
    );
    // A plain provider with no signed community contract gets no key at all:
    // the secret is never exported under a guessed name.
    assert!(keys("linear").is_empty());
}

#[test]
fn community_credential_env_maps_only_provider_local_secret_suffixes() {
    let mut env = EnvGuard::acquire();
    let signing = SigningKey::from_bytes(&[7u8; 32]);
    trust_env(&mut env, &signing);
    let source = "env:LOCUS_TEST_BINDING_CRED";

    for key in [
        "LINEAR_API_KEY",
        "LINEAR_TOKEN",
        "LINEAR_ACCESS_TOKEN",
        "LINEAR_SECRET_KEY",
    ] {
        assert_eq!(
            community_keys("linear", Some(key), source, &signing).unwrap(),
            [key],
            "{key}"
        );
    }
    // Hyphens in the adapter id become underscores in the expected prefix.
    assert_eq!(
        community_keys("my-api", Some("MY_API_TOKEN"), source, &signing).unwrap(),
        ["MY_API_TOKEN"]
    );
    // No declared key: nothing is injected (the worker gets no secret).
    assert!(community_keys("linear", None, source, &signing)
        .unwrap()
        .is_empty());

    for key in [
        // Another provider's slot: a community adapter must not receive (or
        // shadow) the GitHub token a sibling worker reads.
        "GITHUB_TOKEN",
        "OPENAI_API_KEY",
        // Ambient process variables that change how the child runs.
        "PATH",
        "LD_PRELOAD",
        // Provider-local but not a credential-shaped suffix.
        "LINEAR_PASSWORD",
        "LINEAR_API_KEY_EXTRA",
        "LINEAR_",
        // Not all-caps.
        "linear_api_key",
        "Linear_Token",
    ] {
        let err = community_keys("linear", Some(key), source, &signing)
            .expect_err(key)
            .to_string();
        assert!(
            err.contains("community credential mapping requires a provider-local key"),
            "{key}: {err}"
        );
        assert!(err.contains("locus adapter verify"), "{key}: {err}");
    }
    // A provider-local key that lands in the LOCUS_* namespace is refused even
    // when the suffix is valid.
    assert!(community_keys("locus-x", Some("LOCUS_X_TOKEN"), source, &signing).is_err());
}

#[test]
fn community_credential_source_must_be_a_non_reserved_env_reference() {
    let mut env = EnvGuard::acquire();
    let signing = SigningKey::from_bytes(&[7u8; 32]);
    trust_env(&mut env, &signing);

    // Locus authority material is never a credential source, in any case.
    for source in [
        "env:LOCUS_CONTROL_CAPABILITY",
        "env:locus_control_capability",
        "env:LOCUS_EXECUTOR_CAPABILITY",
        "env:LOCUS_SEAL",
        "env:LOCUS_ADAPTER_TRUST_KEYS",
        "env:LOCUS_REGISTRY_SIGNING_KEY",
        // Phantom references have no scoped bridge: fail closed, no fallback.
        "phm:LINEAR_API_KEY",
    ] {
        let err = community_keys("linear", Some("LINEAR_API_KEY"), source, &signing)
            .expect_err(source)
            .to_string();
        assert!(
            err.contains("credential_ref must be `env:VAR`"),
            "{source}: {err}"
        );
        // The refusal names the rule, never the operator's reference.
        let var = source.split_once(':').unwrap().1;
        assert!(!err.contains(var), "{source}: {err}");
    }
    // An unparseable reference is refused before any mapping happens.
    assert!(community_keys("linear", Some("LINEAR_API_KEY"), "env:", &signing).is_err());
}

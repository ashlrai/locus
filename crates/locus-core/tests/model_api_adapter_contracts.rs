//! Public contract for the OpenAI and Anthropic synthetic adapters.
//!
//! Exercised only via `tools_for_binding` / `call_tool`, the path `locus-mcp`
//! uses. `account_id` freezes the organization and `project_ref` freezes the
//! project (OpenAI) / workspace (Anthropic). Nothing here calls a provider API.

use locus_core::adapters::{call_tool, tools_for_binding};
use locus_core::{Binding, BindingBody, Policy, ProviderBinding, Scope};
use serde_json::{json, Value};

struct Flavor {
    provider: &'static str,
    /// Spelling of the project/workspace selector the tools advertise.
    project_key: &'static str,
    /// Spelling of the project/workspace selector that is NOT advertised.
    project_alias: &'static str,
}

const OPENAI: Flavor = Flavor {
    provider: "openai",
    project_key: "project_id",
    project_alias: "project",
};
const ANTHROPIC: Flavor = Flavor {
    provider: "anthropic",
    project_key: "workspace_id",
    project_alias: "workspace",
};

fn binding(f: &Flavor, org: Option<&str>, project: Option<&str>) -> Binding {
    Binding::from_body(BindingBody {
        id: "bnd_model_api".into(),
        alias: "model-api".into(),
        tenant: "tenant-fixture".into(),
        principal: None,
        description: None,
        policy: Policy::default(),
        providers: vec![ProviderBinding {
            provider: f.provider.into(),
            account: "account-fixture".into(),
            credential_ref: "env:MODEL_API_CONTRACT_LOCATOR".into(),
            scope: Scope {
                account_id: org.map(Into::into),
                project_ref: project.map(Into::into),
                ..Scope::default()
            },
            upstream: None,
        }],
    })
}

fn ok(b: &Binding, tool: &str, args: Value) -> Value {
    let r = call_tool(b, tool, &args).unwrap_or_else(|e| panic!("{tool} {args}: {e}"));
    assert!(r.ok, "{tool} {args}: {}", r.content);
    r.content
}

fn refused(b: &Binding, tool: &str, args: Value) -> String {
    match call_tool(b, tool, &args) {
        Err(e) => e.to_string(),
        Ok(r) => panic!("{tool} {args} must be refused, got {}", r.content),
    }
}

fn names(b: &Binding) -> Vec<String> {
    tools_for_binding(b).into_iter().map(|t| t.name).collect()
}

#[test]
fn catalog_is_identity_plus_stubs_with_only_key_create_destructive() {
    for f in [&OPENAI, &ANTHROPIC] {
        let b = binding(f, Some("org_a"), Some("proj_a"));
        let p = f.provider;
        let tools = tools_for_binding(&b);
        let got: Vec<_> = tools.iter().map(|t| t.name.clone()).collect();
        assert_eq!(
            got,
            [
                format!("{p}.scope"),
                format!("{p}.whoami"),
                format!("{p}.usage"),
                format!("{p}.keys.list"),
                format!("{p}.keys.create"),
            ]
        );
        for t in &tools {
            assert_eq!(t.provider, p);
            assert_eq!(t.input_schema["additionalProperties"], json!(false));
            assert_eq!(t.destructive, t.name.ends_with("keys.create"), "{}", t.name);
            // Frozen identity is visible to the model, not just enforced.
            assert!(t.description.contains("org_a"), "{}", t.description);
            assert!(t.description.contains("proj_a"), "{}", t.description);
        }
    }
}

#[test]
fn unset_scope_falls_back_to_account_and_marks_project_unset() {
    for f in [&OPENAI, &ANTHROPIC] {
        let b = binding(f, None, None);
        let tools = tools_for_binding(&b);
        assert!(tools[0].description.contains("account-fixture"));
        assert!(tools[0].description.contains("<unset>"));
        let c = ok(&b, &format!("{}.whoami", f.provider), json!({}));
        assert_eq!(c["org_id"], Value::Null);
        assert_eq!(c[f.project_key], Value::Null);
        assert_eq!(c["identity"], format!("{}:account-fixture:*", f.provider));
    }
}

#[test]
fn scope_and_whoami_report_the_pinned_identity_without_credentials() {
    for f in [&OPENAI, &ANTHROPIC] {
        let b = binding(f, Some("org_a"), Some("proj_a"));
        for tool in ["scope", "whoami"] {
            let c = ok(&b, &format!("{}.{tool}", f.provider), json!({}));
            assert_eq!(c["provider"], f.provider);
            assert_eq!(c["account"], "account-fixture");
            assert_eq!(c["org_id"], "org_a");
            assert_eq!(c[f.project_key], "proj_a");
            assert_eq!(c["tenant"], "tenant-fixture");
            assert_eq!(c["binding"], "model-api");
            assert_eq!(c["identity"], format!("{}:org_a:proj_a", f.provider));
            assert_eq!(c["frozen_selectors"], json!(["org_id", f.project_key]));
            // The locator never leaks into responses.
            assert!(!c.to_string().contains("MODEL_API_CONTRACT_LOCATOR"));
        }
        // Matching selectors are accepted and do not change identity.
        let c = ok(
            &b,
            &format!("{}.scope", f.provider),
            json!({"org_id": "org_a", f.project_key: "proj_a"}),
        );
        assert_eq!(c["org_id"], "org_a");
    }
}

#[test]
fn foreign_org_or_project_is_refused_on_every_tool_in_every_spelling() {
    for f in [&OPENAI, &ANTHROPIC] {
        let b = binding(f, Some("org_a"), Some("proj_a"));
        let foreign = [
            json!({"org_id": "org_b"}),
            json!({"organization": "org_b"}),
            json!({"org": "org_b"}),
            json!({"account_id": "org_b"}),
            json!({f.project_key: "proj_b"}),
            json!({f.project_alias: "proj_b"}),
            json!({"project_ref": "proj_b"}),
            // Type games must not dodge the freeze.
            json!({"org_id": 7}),
        ];
        for tool in ["scope", "whoami", "usage", "keys.list", "keys.create"] {
            for args in &foreign {
                let e = refused(&b, &format!("{}.{tool}", f.provider), args.clone());
                assert!(
                    e.contains("scope freeze"),
                    "{} {tool} {args}: {e}",
                    f.provider
                );
            }
        }
    }
}

#[test]
fn unfrozen_selector_is_reported_back_not_dropped() {
    // With no frozen project the model may choose one; it is echoed so the
    // call is attributable, while the frozen org still applies.
    for f in [&OPENAI, &ANTHROPIC] {
        let b = binding(f, Some("org_a"), None);
        let c = ok(
            &b,
            &format!("{}.usage", f.provider),
            json!({f.project_key: "proj_x"}),
        );
        assert_eq!(c["org_id"], "org_a");
        assert_eq!(c[f.project_key], "proj_x");
        assert_eq!(c["stub"], true);
        refused(
            &b,
            &format!("{}.usage", f.provider),
            json!({"org_id": "org_b"}),
        );
    }
}

#[test]
fn stubs_never_return_key_material_or_create_keys() {
    for f in [&OPENAI, &ANTHROPIC] {
        let b = binding(f, Some("org_a"), Some("proj_a"));
        let listed = ok(&b, &format!("{}.keys.list", f.provider), json!({}));
        assert_eq!(listed["stub"], true);
        assert_eq!(listed["keys"], json!([]));
        let usage = ok(&b, &format!("{}.usage", f.provider), json!({}));
        assert_eq!(usage["stub"], true);
        assert_eq!(
            usage["spend_boundary"],
            format!("{}:org_a:proj_a", f.provider)
        );
        let created = ok(
            &b,
            &format!("{}.keys.create", f.provider),
            json!({"name": "ci"}),
        );
        assert_eq!(created["stub"], true);
        assert_eq!(created["name"], "ci");
        assert!(created.get("key").is_none() && created.get("secret").is_none());
    }
}

#[test]
fn undeclared_arguments_and_unknown_tools_fail_closed() {
    for f in [&OPENAI, &ANTHROPIC] {
        let b = binding(f, Some("org_a"), Some("proj_a"));
        assert!(call_tool(
            &b,
            &format!("{}.scope", f.provider),
            &json!({"anything_else": 1})
        )
        .is_err());
        // A tool outside the catalog is never dispatched.
        let other = if f.provider == "openai" {
            "anthropic.scope"
        } else {
            "openai.scope"
        };
        assert!(!names(&b).iter().any(|n| n == other));
        let r = call_tool(&b, other, &json!({}));
        assert!(r.is_err() || !r.unwrap().ok, "{other} must not run");
        let r = call_tool(&b, &format!("{}.keys.delete", f.provider), &json!({}));
        assert!(r.is_err() || !r.unwrap().ok);
    }
}

//! Public contract for the Resend and AWS synthetic identity adapters.
//!
//! Driven only through `tools_for_binding` / `call_tool` (the path `locus-mcp`
//! uses). Both adapters are local identity stubs: nothing here resolves a
//! credential or touches a provider API, and responses must carry credential
//! metadata only.

use locus_core::adapters::{call_tool, tools_for_binding};
use locus_core::{Binding, BindingBody, Policy, ProviderBinding, Scope};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const LOCATOR: &str = "env:IDENTITY_CONTRACT_LOCATOR";

fn binding(provider: &str, scope: Scope) -> Binding {
    Binding::from_body(BindingBody {
        id: "bnd_identity_contract".into(),
        alias: "identity-contract".into(),
        tenant: "tenant-fixture".into(),
        principal: None,
        description: None,
        policy: Policy::default(),
        providers: vec![ProviderBinding {
            provider: provider.into(),
            account: "account-fixture".into(),
            credential_ref: LOCATOR.into(),
            scope,
            upstream: None,
        }],
    })
}

fn ok(b: &Binding, tool: &str, args: Value) -> Value {
    let r = call_tool(b, tool, &args).unwrap_or_else(|e| panic!("{tool} {args}: {e}"));
    assert!(r.ok, "{tool} {args} not ok: {}", r.content);
    let text = r.content.to_string();
    assert!(!text.contains(LOCATOR), "locator leaked: {text}");
    r.content
}

fn refused(b: &Binding, tool: &str, args: Value) -> String {
    match call_tool(b, tool, &args) {
        Err(e) => e.to_string(),
        Ok(r) => panic!(
            "{tool} {args} must be refused, got ok={} {}",
            r.ok, r.content
        ),
    }
}

fn names(b: &Binding) -> Vec<String> {
    tools_for_binding(b).into_iter().map(|t| t.name).collect()
}

fn extra(pairs: &[(&str, &str)]) -> BTreeMap<String, toml::Value> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), toml::Value::String((*v).to_string())))
        .collect()
}

// ---------------------------------------------------------------- resend

fn resend(domains: &[&str]) -> Binding {
    binding(
        "resend",
        Scope {
            projects: domains.iter().map(|s| (*s).to_string()).collect(),
            ..Scope::default()
        },
    )
}

#[test]
fn resend_catalog_is_two_non_destructive_identity_tools() {
    let b = resend(&["example.com"]);
    assert_eq!(names(&b), ["resend.scope", "resend.whoami"]);
    for t in tools_for_binding(&b) {
        assert!(!t.destructive, "{} must not be destructive", t.name);
        assert_eq!(t.provider, "resend");
        assert_eq!(t.input_schema["additionalProperties"], json!(false));
    }
}

#[test]
fn resend_reports_the_pinned_identity_and_credential_metadata_only() {
    let b = resend(&["example.com", "mail.example.com"]);
    for tool in ["resend.scope", "resend.whoami"] {
        let c = ok(&b, tool, json!({}));
        assert_eq!(c["provider"], "resend");
        assert_eq!(c["tenant"], "tenant-fixture");
        assert_eq!(c["binding"], "identity-contract");
        assert_eq!(c["domains"], json!(["example.com", "mail.example.com"]));
        assert_eq!(
            c["identity"],
            "resend:account-fixture:domains=example.com,mail.example.com"
        );
        assert_eq!(c["credential"]["present"], json!(false));
    }
}

#[test]
fn resend_domains_fall_back_to_scope_extra_and_unrestricted_means_star() {
    let from_extra = binding(
        "resend",
        Scope {
            extra: BTreeMap::from([(
                "domains".to_string(),
                toml::Value::Array(vec![toml::Value::String("extra.example".into())]),
            )]),
            ..Scope::default()
        },
    );
    assert_eq!(
        ok(&from_extra, "resend.whoami", json!({}))["domains"],
        json!(["extra.example"])
    );
    refused(
        &from_extra,
        "resend.scope",
        json!({"domain": "other.example"}),
    );

    let open = resend(&[]);
    let c = ok(&open, "resend.scope", json!({"domain": "anything.example"}));
    assert_eq!(c["identity"], "resend:account-fixture:domains=*");
    assert_eq!(c["domain"], "anything.example");
}

#[test]
fn resend_allowlisted_domain_is_echoed_and_foreign_domains_are_refused() {
    let b = resend(&["example.com"]);
    assert_eq!(
        ok(&b, "resend.scope", json!({"domain": "example.com"}))["domain"],
        "example.com"
    );
    // Allowlist matching is exact: case, subdomain, suffix and whitespace
    // variants of an allowed domain are all foreign.
    for foreign in [
        "evil.test",
        "EXAMPLE.COM",
        "mail.example.com",
        "example.com.evil.test",
        " example.com",
        "",
    ] {
        let err = refused(&b, "resend.scope", json!({"domain": foreign}));
        assert!(err.contains("scope"), "{foreign:?}: {err}");
    }
}

#[test]
fn resend_wildcard_allowlist_accepts_any_domain() {
    let b = resend(&["*"]);
    assert_eq!(
        ok(&b, "resend.scope", json!({"domain": "any.example"}))["domain"],
        "any.example"
    );
}

#[test]
fn resend_rejects_undeclared_arguments_and_unknown_tools() {
    let b = resend(&["example.com"]);
    let err = refused(&b, "resend.scope", json!({"from": "a@example.com"}));
    assert!(err.contains("from"), "{err}");
    refused(&b, "resend.whoami", json!({"domain": "example.com"}));
    // A pinned binding without the provider never reaches the adapter.
    let err = refused(&resend(&["example.com"]), "stripe.scope", json!({}));
    assert!(err.contains("not part of the pinned binding"), "{err}");
}

// ------------------------------------------------------------------- aws

fn aws(account_id: Option<&str>, pairs: &[(&str, &str)]) -> Binding {
    binding(
        "aws",
        Scope {
            account_id: account_id.map(str::to_string),
            extra: extra(pairs),
            ..Scope::default()
        },
    )
}

#[test]
fn aws_catalog_is_two_non_destructive_identity_tools() {
    let b = aws(Some("111122223333"), &[]);
    assert_eq!(names(&b), ["aws.scope", "aws.whoami"]);
    for t in tools_for_binding(&b) {
        assert!(!t.destructive);
        assert_eq!(t.provider, "aws");
        assert_eq!(t.input_schema["additionalProperties"], json!(false));
    }
}

#[test]
fn aws_reports_the_frozen_identity_for_both_tools() {
    let b = aws(
        Some("111122223333"),
        &[
            ("profile", "ci"),
            ("region", "us-east-2"),
            ("role_arn", "arn:aws:iam::111122223333:role/ci"),
        ],
    );
    for tool in ["aws.scope", "aws.whoami"] {
        let c = ok(&b, tool, json!({}));
        assert_eq!(c["account_id"], "111122223333");
        assert_eq!(c["profile"], "ci");
        assert_eq!(c["region"], "us-east-2");
        assert_eq!(c["role_arn"], "arn:aws:iam::111122223333:role/ci");
        assert_eq!(c["identity"], "aws:111122223333:ci");
        assert_eq!(c["tenant"], "tenant-fixture");
        assert_eq!(c["credential"]["present"], json!(false));
    }
}

#[test]
fn aws_identity_falls_back_to_the_account_label_and_default_profile() {
    let b = aws(None, &[]);
    let c = ok(&b, "aws.whoami", json!({}));
    assert_eq!(c["identity"], "aws:account-fixture:default");
    assert!(c["account_id"].is_null() && c["profile"].is_null() && c["region"].is_null());
}

#[test]
fn aws_matching_selectors_are_accepted_and_every_flip_is_refused() {
    let b = aws(
        Some("111122223333"),
        &[("profile", "ci"), ("region", "us-east-2")],
    );
    ok(
        &b,
        "aws.scope",
        json!({"account_id": "111122223333", "profile": "ci", "region": "us-east-2"}),
    );
    for args in [
        json!({"account_id": "999988887777"}),
        json!({"profile": "admin"}),
        json!({"region": "eu-west-1"}),
        // One wrong selector poisons an otherwise matching call.
        json!({"account_id": "111122223333", "region": "eu-west-1"}),
    ] {
        let err = refused(&b, "aws.scope", args.clone());
        assert!(
            err.contains("scope") || err.contains("freeze"),
            "{args}: {err}"
        );
    }
}

#[test]
fn aws_unfrozen_selectors_are_echoed_back_not_invented() {
    let b = aws(None, &[]);
    let c = ok(
        &b,
        "aws.scope",
        json!({"profile": "dev", "region": "ap-south-1"}),
    );
    assert_eq!(c["profile"], "dev");
    assert_eq!(c["region"], "ap-south-1");
    assert_eq!(c["identity"], "aws:account-fixture:dev");
}

#[test]
fn aws_rejects_undeclared_arguments_and_whoami_takes_none() {
    let b = aws(Some("111122223333"), &[]);
    let err = refused(
        &b,
        "aws.scope",
        json!({"role_arn": "arn:aws:iam::1:role/x"}),
    );
    assert!(err.contains("role_arn"), "{err}");
    refused(&b, "aws.whoami", json!({"region": "us-east-1"}));
}

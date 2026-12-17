//! Public contract for the Vercel, Stripe, Cloudflare and Supabase synthetic
//! adapters.
//!
//! These are exercised only through the public dispatch surface
//! (`tools_for_binding` / `call_tool`) — the same path `locus-mcp` uses — so a
//! test fails if either the shared preflight gate or the adapter itself lets a
//! model-supplied selector escape the pinned scope. All tools are local stubs;
//! nothing here touches a provider API or resolves a credential.

use locus_core::adapters::{call_tool, shape_catalog_tool, tools_for_binding};
use locus_core::{Binding, BindingBody, Policy, PolicyRule, ProviderBinding, Scope};
use serde_json::{json, Value};

fn binding_with(provider: &str, scope: Scope, policy: Policy) -> Binding {
    Binding::from_body(BindingBody {
        id: "bnd_platform_contract".into(),
        alias: "platform-contract".into(),
        tenant: "tenant-fixture".into(),
        principal: None,
        description: None,
        policy,
        providers: vec![ProviderBinding {
            provider: provider.into(),
            account: "account-fixture".into(),
            // Never resolved; responses expose metadata only.
            credential_ref: "env:PLATFORM_CONTRACT_LOCATOR".into(),
            scope,
            upstream: None,
        }],
    })
}

fn binding(provider: &str, scope: Scope) -> Binding {
    binding_with(provider, scope, Policy::default())
}

fn ok_content(b: &Binding, tool: &str, args: Value) -> Value {
    let r = call_tool(b, tool, &args).unwrap_or_else(|e| panic!("{tool} {args}: {e}"));
    assert!(r.ok, "{tool} {args} not ok: {}", r.content);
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

// ---------------------------------------------------------------- vercel

fn vercel_scope(env: &[&str]) -> Scope {
    Scope {
        team_id: Some("team_fixture".into()),
        projects: vec!["web".into()],
        env: env.iter().map(|s| (*s).to_string()).collect(),
        ..Scope::default()
    }
}

#[test]
fn vercel_catalog_is_scope_plus_destructive_deploy() {
    let b = binding("vercel", vercel_scope(&["preview"]));
    let tools = tools_for_binding(&b);
    let names: Vec<_> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["vercel.scope", "vercel.deploy.prod"]);
    assert!(!tools[0].destructive);
    assert!(
        tools[1].destructive,
        "prod deploy must be classified destructive"
    );
    for t in &tools {
        assert_eq!(t.provider, "vercel");
        assert_eq!(t.input_schema["additionalProperties"], json!(false));
        assert!(t.description.contains("team_fixture"), "{}", t.description);
        assert!(t.description.contains("preview"), "{}", t.description);
    }
}

#[test]
fn vercel_scope_reports_the_pinned_identity() {
    let b = binding("vercel", vercel_scope(&["preview"]));
    let c = ok_content(&b, "vercel.scope", json!({}));
    assert_eq!(c["provider"], "vercel");
    assert_eq!(c["account"], "account-fixture");
    assert_eq!(c["team_id"], "team_fixture");
    assert_eq!(c["projects"], json!(["web"]));
    assert_eq!(c["env"], json!(["preview"]));
    assert_eq!(c["env_target"], Value::Null);
    assert_eq!(c["tenant"], "tenant-fixture");
    assert_eq!(c["binding"], "platform-contract");

    // Matching selectors are accepted and do not change identity.
    let c = ok_content(
        &b,
        "vercel.scope",
        json!({"team_id": "team_fixture", "env": "Preview"}),
    );
    assert_eq!(c["team_id"], "team_fixture");
    assert_eq!(c["env_target"], "Preview");
}

#[test]
fn vercel_refuses_a_foreign_team_in_every_spelling() {
    let b = binding("vercel", vercel_scope(&[]));
    for args in [
        json!({"team_id": "team_other"}),
        json!({"teamId": "team_other"}),
        json!({"team_id": 7}),
    ] {
        for tool in ["vercel.scope", "vercel.deploy.prod"] {
            let e = refused(&b, tool, args.clone());
            assert!(e.contains("scope freeze"), "{tool} {args}: {e}");
        }
    }
}

#[test]
fn vercel_env_allowlist_cannot_be_escaped_via_the_target_alias() {
    let b = binding("vercel", vercel_scope(&["preview"]));
    for args in [
        json!({"env": "production"}),
        json!({"target": "production"}),
        // Both aliases: every supplied spelling must be inside the allowlist.
        json!({"env": "preview", "target": "production"}),
        json!({"target": "preview", "env": "production"}),
        // An empty / null `env` must not hide `target` from the freeze.
        json!({"env": "", "target": "production"}),
        json!({"env": "   ", "target": "production"}),
        json!({"env": null, "target": "production"}),
        // Type games: a non-string env target cannot dodge the allowlist.
        json!({"env": ["production"]}),
        json!({"target": {"name": "production"}}),
        json!({"env": 1}),
    ] {
        for tool in ["vercel.scope", "vercel.deploy.prod"] {
            let e = refused(&b, tool, args.clone());
            assert!(e.contains("scope freeze"), "{tool} {args}: {e}");
        }
    }

    // Agreeing aliases are fine.
    let c = ok_content(
        &b,
        "vercel.deploy.prod",
        json!({"env": "preview", "target": "PREVIEW"}),
    );
    assert_eq!(c["env_target"], "preview");
    assert_eq!(c["stub"], true);
}

#[test]
fn vercel_unrestricted_env_accepts_any_target_but_not_conflicting_aliases() {
    let b = binding("vercel", vercel_scope(&[]));
    let c = ok_content(&b, "vercel.scope", json!({"target": "production"}));
    assert_eq!(c["env_target"], "production");
    let c = ok_content(
        &b,
        "vercel.scope",
        json!({"env": "", "target": "development"}),
    );
    assert_eq!(c["env_target"], "development");
    // Two different targets in one call is ambiguous: deny rather than guess.
    let e = refused(
        &b,
        "vercel.deploy.prod",
        json!({"env": "preview", "target": "production"}),
    );
    assert!(e.contains("scope freeze"), "{e}");
}

#[test]
fn vercel_wildcard_env_allows_every_target() {
    let b = binding("vercel", vercel_scope(&["*"]));
    let c = ok_content(&b, "vercel.scope", json!({"env": "production"}));
    assert_eq!(c["env_target"], "production");
}

#[test]
fn vercel_prod_deploy_is_a_synthetic_stub_and_respects_read_only_and_policy() {
    let b = binding("vercel", vercel_scope(&["production"]));
    let c = ok_content(&b, "vercel.deploy.prod", json!({"env": "production"}));
    assert_eq!(c["stub"], true);
    assert!(c["message"].as_str().unwrap().contains("no deployment"));

    // read_only pin: hidden from the catalog and denied at the gate.
    let mut scope = vercel_scope(&["production"]);
    scope.read_only = Some(true);
    let ro = binding("vercel", scope);
    let listed: Vec<String> = tools_for_binding(&ro)
        .into_iter()
        .filter_map(|mut t| {
            let name = t.name.clone();
            shape_catalog_tool(&ro, &name, &mut t).then_some(name)
        })
        .collect();
    assert_eq!(listed, ["vercel.scope"]);
    let r = call_tool(&ro, "vercel.deploy.prod", &json!({})).unwrap();
    assert!(!r.ok);
    assert_eq!(r.content["error"], "denied_read_only_scope");

    // Policy deny rule blocks before the adapter runs.
    let policy = Policy {
        rules: vec![PolicyRule {
            match_glob: "vercel.deploy.*".into(),
            action: "deny".into(),
        }],
        ..Policy::default()
    };
    let denied = binding_with("vercel", vercel_scope(&[]), policy);
    let r = call_tool(&denied, "vercel.deploy.prod", &json!({})).unwrap();
    assert!(!r.ok, "{}", r.content);
}

#[test]
fn vercel_rejects_undeclared_arguments_and_unknown_tools() {
    let b = binding("vercel", vercel_scope(&[]));
    let e = refused(&b, "vercel.scope", json!({"project": "other"}));
    assert!(e.contains("undeclared argument"), "{e}");
    let r = call_tool(&b, "vercel.domains.delete", &json!({})).unwrap();
    assert!(!r.ok);
    assert!(r.content["error"]
        .as_str()
        .unwrap()
        .contains("unknown vercel tool"));
}

// ---------------------------------------------------------------- stripe

fn stripe_scope(livemode: Option<toml::Value>, read_only: Option<bool>) -> Scope {
    let mut s = Scope {
        account_id: Some("acct_fixture".into()),
        read_only,
        ..Scope::default()
    };
    if let Some(v) = livemode {
        s.extra.insert("livemode".into(), v);
    }
    s
}

#[test]
fn stripe_catalog_is_read_only_identity_tools() {
    let b = binding("stripe", stripe_scope(Some(false.into()), None));
    let tools = tools_for_binding(&b);
    let names: Vec<_> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["stripe.scope", "stripe.whoami"]);
    for t in &tools {
        assert!(!t.destructive);
        assert!(t.description.contains("acct_fixture"), "{}", t.description);
        assert!(t.description.contains("mode=test"), "{}", t.description);
    }
}

#[test]
fn stripe_reports_the_frozen_mode_for_every_livemode_spelling() {
    // (extra.livemode, read_only, expected mode)
    let cases: [(Option<toml::Value>, Option<bool>, &str); 8] = [
        (Some(true.into()), None, "live"),
        (Some(false.into()), None, "test"),
        // String spellings are honoured identically by gate and adapter.
        (Some("true".into()), None, "live"),
        (Some("false".into()), None, "test"),
        (Some("false".into()), Some(false), "test"),
        (Some("true".into()), Some(true), "live"),
        // Without an explicit livemode, read_only implies test mode.
        (None, Some(true), "test"),
        (None, None, "unset"),
    ];
    for (live, ro, expected) in cases {
        let b = binding("stripe", stripe_scope(live.clone(), ro));
        for tool in ["stripe.scope", "stripe.whoami"] {
            let c = ok_content(&b, tool, json!({}));
            assert_eq!(c["mode"], expected, "{tool} livemode={live:?} ro={ro:?}");
            assert_eq!(c["account_id"], "acct_fixture");
            assert_eq!(c["identity"], format!("stripe:acct_fixture:{expected}"));
        }
        let label = (expected != "unset").then_some(format!("mode={expected}"));
        if let Some(label) = label {
            let desc = &tools_for_binding(&b)[0].description;
            assert!(desc.contains(&label), "livemode={live:?} ro={ro:?}: {desc}");
        }
    }
}

#[test]
fn stripe_matching_livemode_is_accepted_and_flips_are_refused() {
    for (live, ro, frozen) in [
        (Some(toml::Value::Boolean(false)), None, false),
        (
            Some(toml::Value::String("false".into())),
            Some(false),
            false,
        ),
        (Some(toml::Value::String("true".into())), None, true),
        (None, Some(true), false),
    ] {
        let b = binding("stripe", stripe_scope(live.clone(), ro));
        let c = ok_content(&b, "stripe.scope", json!({"livemode": frozen}));
        assert_eq!(c["livemode"], frozen, "livemode={live:?} ro={ro:?}");
        for args in [
            json!({"livemode": !frozen}),
            json!({"livemode": if frozen { "false" } else { "true" }}),
        ] {
            let e = refused(&b, "stripe.scope", args.clone());
            assert!(e.contains("scope freeze"), "livemode={live:?} {args}: {e}");
        }
    }
}

#[test]
fn stripe_refuses_a_foreign_account_in_every_spelling() {
    let b = binding("stripe", stripe_scope(None, None));
    for args in [
        json!({"account_id": "acct_other"}),
        json!({"stripe_account": "acct_other"}),
        json!({"stripeAccount": "acct_other"}),
        json!({"accountId": "acct_other"}),
    ] {
        for tool in ["stripe.scope", "stripe.whoami"] {
            let e = refused(&b, tool, args.clone());
            assert!(e.contains("scope freeze"), "{tool} {args}: {e}");
        }
    }
    let c = ok_content(&b, "stripe.scope", json!({"account_id": "acct_fixture"}));
    assert_eq!(c["account_id"], "acct_fixture");
}

// ------------------------------------------------------------ cloudflare

fn cloudflare_scope(projects: &[&str], zones: Option<&[&str]>) -> Scope {
    let mut s = Scope {
        account_id: Some("cf_account_fixture".into()),
        projects: projects.iter().map(|s| (*s).to_string()).collect(),
        ..Scope::default()
    };
    if let Some(z) = zones {
        s.extra.insert(
            "zones".into(),
            toml::Value::Array(z.iter().map(|z| (*z).into()).collect()),
        );
    }
    s
}

#[test]
fn cloudflare_catalog_is_read_only_identity_tools() {
    let b = binding("cloudflare", cloudflare_scope(&[], Some(&["example.com"])));
    let tools = tools_for_binding(&b);
    let names: Vec<_> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["cloudflare.scope", "cloudflare.whoami"]);
    for t in &tools {
        assert!(!t.destructive);
        assert!(
            t.description.contains("cf_account_fixture"),
            "{}",
            t.description
        );
        assert!(t.description.contains("example.com"), "{}", t.description);
    }
}

#[test]
fn cloudflare_zones_come_from_projects_then_extra_zones() {
    for (projects, zones, expected) in [
        (
            &["a.example"][..],
            Some(&["b.example"][..]),
            json!(["a.example"]),
        ),
        (
            &[][..],
            Some(&["b.example", "c.example"][..]),
            json!(["b.example", "c.example"]),
        ),
        (&[][..], None, json!([])),
    ] {
        let b = binding("cloudflare", cloudflare_scope(projects, zones));
        for tool in ["cloudflare.scope", "cloudflare.whoami"] {
            let c = ok_content(&b, tool, json!({}));
            assert_eq!(c["zones"], expected, "{tool}");
            assert_eq!(c["account_id"], "cf_account_fixture");
            assert_eq!(c["identity"], "cloudflare:cf_account_fixture");
            assert_eq!(c["tenant"], "tenant-fixture");
        }
    }
}

#[test]
fn cloudflare_identity_falls_back_to_account_when_unfrozen() {
    let b = binding("cloudflare", Scope::default());
    let c = ok_content(&b, "cloudflare.scope", json!({}));
    assert_eq!(c["account_id"], Value::Null);
    assert_eq!(c["identity"], "cloudflare:account-fixture");
    let c = ok_content(&b, "cloudflare.scope", json!({"account_id": "cf_any"}));
    assert_eq!(c["identity"], "cloudflare:cf_any");
}

#[test]
fn cloudflare_refuses_a_foreign_account_and_undeclared_args() {
    let b = binding("cloudflare", cloudflare_scope(&[], None));
    for args in [
        json!({"account_id": "cf_other"}),
        json!({"accountId": "cf_other"}),
        json!({"account_id": ["cf_other"]}),
    ] {
        let e = refused(&b, "cloudflare.scope", args.clone());
        assert!(e.contains("scope freeze"), "{args}: {e}");
    }
    // whoami takes no arguments at all.
    let e = refused(&b, "cloudflare.whoami", json!({"zone": "evil.example"}));
    assert!(e.contains("undeclared argument"), "{e}");
    let e = refused(&b, "cloudflare.scope", json!("not-an-object"));
    assert!(e.contains("expected a JSON object"), "{e}");
}

#[test]
fn a_tool_for_an_unpinned_provider_is_denied_fail_closed() {
    let b = binding("cloudflare", cloudflare_scope(&[], None));
    for tool in ["vercel.scope", "stripe.whoami"] {
        let e = refused(&b, tool, json!({}));
        assert!(e.contains("not part of the pinned binding"), "{tool}: {e}");
    }
}

// -------------------------------------------------------------- supabase

fn supabase_scope(project_ref: Option<&str>, read_only: Option<bool>) -> Scope {
    Scope {
        project_ref: project_ref.map(str::to_string),
        read_only,
        ..Scope::default()
    }
}

#[test]
fn supabase_catalog_is_scope_tools_plus_a_destructive_stub() {
    let b = binding("supabase", supabase_scope(Some("proj_fixture"), None));
    let tools = tools_for_binding(&b);
    let names: Vec<_> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "supabase.scope",
            "supabase.project_ref",
            "supabase.table.delete"
        ]
    );
    for t in &tools {
        assert_eq!(t.provider, "supabase");
        assert_eq!(t.input_schema["additionalProperties"], json!(false));
        assert!(t.description.contains("proj_fixture"), "{}", t.description);
    }
    assert!(!tools[0].destructive && !tools[1].destructive);
    assert!(
        tools[2].destructive,
        "table.delete must be classified destructive"
    );
}

#[test]
fn supabase_scope_reports_pinned_identity_and_credential_metadata_only() {
    let b = binding(
        "supabase",
        supabase_scope(Some("proj_fixture"), Some(false)),
    );
    for tool in ["supabase.scope", "supabase.project_ref"] {
        let c = ok_content(&b, tool, json!({}));
        assert_eq!(c["provider"], "supabase");
        assert_eq!(c["account"], "account-fixture");
        assert_eq!(c["project_ref"], "proj_fixture");
        assert_eq!(c["read_only"], false);
        assert_eq!(c["tenant"], "tenant-fixture");
        assert_eq!(c["binding"], "platform-contract");
        assert_eq!(c["frozen_selectors"], json!(["project_ref", "read_only"]));
        // Metadata only: a credential ref is a probe, never a resolved value.
        assert_eq!(c["credential"]["source"], "environment");
        let text = c.to_string();
        assert!(
            !text.contains("PLATFORM_CONTRACT_LOCATOR"),
            "{tool}: {text}"
        );
    }
}

#[test]
fn supabase_freezes_project_ref_on_every_tool() {
    let b = binding("supabase", supabase_scope(Some("proj_fixture"), None));
    for args in [
        json!({"project_ref": "proj_other"}),
        json!({"project_ref": 7}),
    ] {
        for tool in [
            "supabase.scope",
            "supabase.project_ref",
            "supabase.table.delete",
        ] {
            let e = refused(&b, tool, args.clone());
            assert!(e.contains("scope freeze"), "{tool} {args}: {e}");
        }
    }
    // The matching ref is accepted everywhere and stays the pinned one.
    for tool in ["supabase.scope", "supabase.project_ref"] {
        let c = ok_content(&b, tool, json!({"project_ref": "proj_fixture"}));
        assert_eq!(c["project_ref"], "proj_fixture");
    }
    let c = ok_content(
        &b,
        "supabase.table.delete",
        json!({"table": "t", "project_ref": "proj_fixture"}),
    );
    assert_eq!(c["project_ref"], "proj_fixture");
}

#[test]
fn supabase_unfrozen_ref_accepts_a_supplied_project_ref() {
    let b = binding("supabase", supabase_scope(None, None));
    let c = ok_content(
        &b,
        "supabase.project_ref",
        json!({"project_ref": "proj_any"}),
    );
    assert_eq!(c["project_ref"], "proj_any");
    let c = ok_content(&b, "supabase.scope", json!({}));
    assert_eq!(c["project_ref"], Value::Null);
    assert!(tools_for_binding(&b)[0].description.contains("<unset>"));
}

#[test]
fn supabase_table_delete_is_a_synthetic_stub_and_respects_read_only_and_policy() {
    let b = binding("supabase", supabase_scope(Some("proj_fixture"), None));
    let c = ok_content(
        &b,
        "supabase.table.delete",
        json!({"table": "users", "confirm": true}),
    );
    assert_eq!(c["stub"], true);
    assert_eq!(c["action"], "delete");
    assert_eq!(c["table"], "users");
    assert!(c["message"].as_str().unwrap().contains("no rows deleted"));

    // read_only pin: hidden from the shaped catalog and denied at the gate.
    let ro = binding("supabase", supabase_scope(Some("proj_fixture"), Some(true)));
    let listed: Vec<String> = tools_for_binding(&ro)
        .into_iter()
        .filter_map(|mut t| {
            let name = t.name.clone();
            shape_catalog_tool(&ro, &name, &mut t).then_some(name)
        })
        .collect();
    assert_eq!(listed, ["supabase.scope", "supabase.project_ref"]);
    let r = call_tool(&ro, "supabase.table.delete", &json!({"table": "t"})).unwrap();
    assert!(!r.ok);
    assert_eq!(r.content["error"], "denied_read_only_scope");

    // A policy deny rule blocks before the adapter runs.
    let policy = Policy {
        rules: vec![PolicyRule {
            match_glob: "supabase.table.*".into(),
            action: "deny".into(),
        }],
        ..Policy::default()
    };
    let denied = binding_with("supabase", supabase_scope(None, None), policy);
    let r = call_tool(&denied, "supabase.table.delete", &json!({"table": "t"})).unwrap();
    assert!(!r.ok, "{}", r.content);
    assert_eq!(r.content["error"], "denied_by_policy");
}

#[test]
fn supabase_rejects_undeclared_arguments_and_unknown_tools() {
    let b = binding("supabase", supabase_scope(Some("proj_fixture"), None));
    let e = refused(&b, "supabase.scope", json!({"region": "us-west"}));
    assert!(e.contains("undeclared argument"), "{e}");
    let e = refused(
        &b,
        "supabase.table.delete",
        json!({"table": "t", "cascade": true}),
    );
    assert!(e.contains("undeclared argument"), "{e}");
    let r = call_tool(&b, "supabase.branches.create", &json!({})).unwrap();
    assert!(!r.ok);
    assert!(r.content["error"]
        .as_str()
        .unwrap()
        .contains("unknown supabase tool"));
}

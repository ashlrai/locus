//! Contract of the built-in upstream recipes as a binding author meets them:
//! `locus upstream suggest` prints a `copy:` line that is pasted into a
//! binding, and `UpstreamSpec::expand` turns it into the child command that
//! actually runs. Pins that every shipped snippet is accepted as written and
//! that sandbox / secret defaults never silently loosen.

use locus_core::{
    all_recipes, recipe_toml_snippet, suggest_for_provider, ProviderBinding, UpstreamSpec,
};

/// Parse a snippet exactly as a binding file would carry it.
fn spec_from_snippet(snippet: &str) -> UpstreamSpec {
    let doc = format!(
        "provider = \"p\"\naccount = \"a\"\ncredential_ref = \"env:UPSTREAM_CONTRACT\"\n{snippet}\n"
    );
    let provider: ProviderBinding = toml::from_str(&doc)
        .unwrap_or_else(|e| panic!("snippet `{snippet}` is not valid binding TOML: {e}"));
    provider.upstream.expect("snippet declares an upstream")
}

#[test]
fn every_shipped_snippet_is_accepted_as_written() {
    let recipes = all_recipes().unwrap();
    assert!(!recipes.is_empty());
    for r in &recipes {
        let snippet = recipe_toml_snippet(r);
        let expanded = spec_from_snippet(&snippet)
            .expand()
            .unwrap_or_else(|e| panic!("`{snippet}` must validate: {e}"));
        assert_eq!(expanded.command, r.command, "{}", r.id);
        assert_eq!(expanded.args, r.args, "{}", r.id);
        assert_eq!(expanded.recipe.as_deref(), Some(r.id.as_str()));
        // The expanded spec always carries an explicit sandbox decision.
        let sandbox = expanded.sandbox.expect("expand fixes the sandbox choice");
        match r.sandbox_compatibility.as_str() {
            "incompatible" => assert!(!sandbox, "{} must run unsandboxed only by ack", r.id),
            _ => assert_eq!(sandbox, r.default_sandbox, "{}", r.id),
        }
        // Secret resolution is never enabled by a snippet beyond the recipe default.
        assert_eq!(
            expanded.resolve_secrets, r.default_resolve_secrets,
            "{}",
            r.id
        );
    }
}

#[test]
fn unsandboxable_recipes_need_an_explicit_acknowledgement() {
    let recipes = all_recipes().unwrap();
    let gated: Vec<_> = recipes
        .iter()
        .filter(|r| r.sandbox_compatibility.as_str() == "incompatible")
        .collect();
    assert!(
        !gated.is_empty(),
        "the catalog ships at least one gated recipe"
    );
    for r in gated {
        // Omitted and `sandbox = true` are both refused, naming the fix.
        for body in [
            format!("upstream = {{ recipe = \"{}\" }}", r.id),
            format!("upstream = {{ recipe = \"{}\", sandbox = true }}", r.id),
        ] {
            let err = spec_from_snippet(&body).expand().unwrap_err().to_string();
            assert!(err.contains(&r.id), "{err}");
            assert!(err.contains("sandbox = false"), "{err}");
        }
        // The snippet the CLI offers carries the acknowledgement itself.
        assert!(
            recipe_toml_snippet(r).contains("sandbox = false"),
            "{}",
            r.id
        );
    }
}

#[test]
fn overriding_the_command_keeps_recipe_policy_but_not_secret_defaults() {
    let r = all_recipes()
        .unwrap()
        .into_iter()
        .find(|r| r.default_resolve_secrets && r.sandbox_compatibility.as_str() == "compatible")
        .expect("a secret-resolving sandbox-compatible recipe ships");
    let spec = spec_from_snippet(&format!(
        "upstream = {{ recipe = \"{}\", command = \"/opt/custom-mcp\" }}",
        r.id
    ));
    let expanded = spec.expand().unwrap();
    assert_eq!(expanded.command, "/opt/custom-mcp");
    assert_eq!(
        expanded.args, r.args,
        "unset args still come from the recipe"
    );
    // A hand-rolled command does not inherit secret injection...
    assert!(!expanded.resolve_secrets);
    // ...while the recipe's sandbox default still applies.
    assert_eq!(expanded.sandbox, Some(r.default_sandbox));
}

#[test]
fn suggestions_are_sorted_case_insensitive_and_match_provider_or_id_prefix() {
    let all = all_recipes().unwrap();
    let ids: Vec<_> = all.iter().map(|r| r.id.clone()).collect();
    let mut sorted = ids.clone();
    sorted.sort();
    assert_eq!(ids, sorted, "the catalog is sorted by id");
    let mut unique = ids.clone();
    unique.dedup();
    assert_eq!(unique.len(), ids.len(), "recipe ids are unique");

    let lower = suggest_for_provider("github").unwrap();
    assert!(!lower.is_empty());
    assert_eq!(lower, suggest_for_provider("  GitHub ").unwrap());
    for r in &lower {
        let id = r.id.to_ascii_lowercase();
        assert!(
            r.providers.iter().any(|p| p.eq_ignore_ascii_case("github"))
                || id == "github"
                || id.starts_with("github-"),
            "{} does not relate to github",
            r.id
        );
    }
    // A provider no recipe serves is an empty answer, not an error.
    assert!(suggest_for_provider("no-such-provider").unwrap().is_empty());
}

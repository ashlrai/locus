//! `locus adapter list` is the public catalog; `adapter_for` is what actually
//! runs. This pins that the two agree, so the catalog never advertises a tool,
//! a destructive flag or a CLI route the adapter does not really have (and no
//! dispatchable provider is missing from the catalog).

use locus_core::adapter_registry::list_adapters;
use locus_core::adapters::{adapter_for, known_providers};
use locus_core::{Binding, BindingBody, Policy, ProviderBinding, Scope};
use std::collections::BTreeSet;

fn binding_for(provider: &str) -> Binding {
    Binding::from_body(BindingBody {
        id: "bnd_catalog".into(),
        alias: "catalog".into(),
        tenant: "example".into(),
        principal: None,
        description: None,
        policy: Policy::default(),
        providers: vec![ProviderBinding {
            provider: provider.into(),
            account: "example-account".into(),
            credential_ref: "env:CATALOG_FIXTURE".into(),
            scope: Scope::default(),
            upstream: None,
        }],
    })
}

#[test]
fn catalog_lists_exactly_the_dispatchable_providers() {
    let catalog: BTreeSet<String> = list_adapters().unwrap().into_iter().map(|e| e.id).collect();
    let dispatch: BTreeSet<String> = known_providers().iter().map(|p| p.to_string()).collect();
    assert_eq!(catalog, dispatch);
}

#[test]
fn catalog_tools_destructive_flags_and_cli_route_match_the_adapter() {
    for entry in list_adapters().unwrap() {
        let adapter =
            adapter_for(&entry.id).unwrap_or_else(|| panic!("no adapter for {}", entry.id));
        assert_eq!(adapter.name(), entry.id);

        let b = binding_for(&entry.id);
        let tools = adapter.tools(&b.providers[0], &b);
        let mut real: Vec<_> = tools.iter().map(|t| t.name.clone()).collect();
        let mut listed = entry.tools.clone();
        real.sort();
        listed.sort();
        assert_eq!(
            listed, real,
            "{}: catalog tools differ from adapter tools",
            entry.id
        );

        let mut real_destructive: Vec<_> = tools
            .iter()
            .filter(|t| t.destructive)
            .map(|t| t.name.clone())
            .collect();
        let mut listed_destructive = entry.destructive_tools.clone();
        real_destructive.sort();
        listed_destructive.sort();
        assert_eq!(
            listed_destructive, real_destructive,
            "{}: catalog destructive tools differ from adapter",
            entry.id
        );

        assert_eq!(
            entry.capabilities.iter().any(|c| c == "cli_isolation"),
            adapter.cli_name().is_some(),
            "{}: cli_isolation capability must match a real CLI route",
            entry.id
        );
    }
}

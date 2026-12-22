//! Behavior contract for the `Store` binding inventory: what `locus binding
//! add|list|rm` and every pin rely on.
//!
//! Pinned: listing is sorted and complete, removal deletes exactly the named
//! binding and leaves an audit record, a missing or path-like alias is refused
//! without touching the disk, and one corrupt binding file fails the whole
//! listing closed rather than being silently skipped.

use locus_core::{Binding, BindingBody, LocusError, Policy, ProviderBinding};

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;

fn binding(alias: &str) -> Binding {
    Binding::from_body(BindingBody {
        id: format!("bnd_{alias}"),
        alias: alias.into(),
        tenant: format!("tenant-{alias}"),
        principal: None,
        description: None,
        policy: Policy::default(),
        providers: vec![ProviderBinding::new(
            "supabase",
            "acct",
            "env:LOCUS_STORE_CONTRACT_CRED",
        )],
    })
}

#[test]
fn listing_is_complete_and_sorted_by_alias() {
    let (_dir, store) = common::store_home();
    assert!(store.list_bindings().unwrap().is_empty());
    for alias in ["zeta", "alpha", "mid"] {
        store.save_binding(&binding(alias)).unwrap();
    }
    let aliases: Vec<String> = store
        .list_bindings()
        .unwrap()
        .into_iter()
        .map(|s| s.alias)
        .collect();
    assert_eq!(aliases, ["alpha", "mid", "zeta"]);
    let loaded: Vec<String> = store
        .load_bindings()
        .unwrap()
        .into_iter()
        .map(|b| b.alias)
        .collect();
    assert_eq!(loaded, aliases);
}

#[test]
fn remove_deletes_only_the_named_binding_and_is_audited() {
    let (_dir, store) = common::store_home();
    store.save_binding(&binding("keep")).unwrap();
    store.save_binding(&binding("drop")).unwrap();
    store.remove_binding("drop").unwrap();

    assert!(matches!(
        store.load_binding("drop"),
        Err(LocusError::BindingNotFound(_))
    ));
    assert_eq!(store.load_binding("keep").unwrap().alias, "keep");
    let events = store.read_audit_events().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.op == "binding.remove" && e.binding == "drop"),
        "{events:?}"
    );
}

#[test]
fn removing_an_unknown_binding_reports_not_found_and_changes_nothing() {
    let (_dir, store) = common::store_home();
    store.save_binding(&binding("keep")).unwrap();
    let err = store.remove_binding("ghost").unwrap_err();
    assert!(
        matches!(err, LocusError::BindingNotFound(ref a) if a == "ghost"),
        "{err}"
    );
    assert_eq!(store.list_bindings().unwrap().len(), 1);
    assert!(!store
        .read_audit_events()
        .unwrap()
        .iter()
        .any(|e| e.op == "binding.remove"));
}

#[test]
fn path_like_aliases_are_refused_and_cannot_delete_outside_the_bindings_dir() {
    let (dir, store) = common::store_home();
    store.save_binding(&binding("keep")).unwrap();
    let outside = dir.path().join("victim.toml");
    std::fs::write(&outside, "x").unwrap();
    for alias in ["../victim", "a/b", "..", "", "keep\0", "a\\b"] {
        assert!(store.remove_binding(alias).is_err(), "{alias:?}");
    }
    assert!(outside.exists(), "removal escaped the bindings directory");
    assert_eq!(store.list_bindings().unwrap().len(), 1);
}

#[test]
fn one_corrupt_binding_fails_the_listing_closed() {
    let (dir, store) = common::store_home();
    store.save_binding(&binding("good")).unwrap();
    let bad = dir.path().join("bindings").join("broken.toml");
    std::fs::write(&bad, "this is = not [valid binding toml").unwrap();
    let err = store.list_bindings().unwrap_err().to_string();
    assert!(err.contains("broken"), "should name the file: {err}");
    // The healthy binding is still individually loadable.
    assert_eq!(store.load_binding("good").unwrap().alias, "good");
}

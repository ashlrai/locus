//! `locus upstream list` / `suggest`: the built-in recipe catalog contract.

use serde_json::Value;
use std::process::{Command, Output};

fn locus(home: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_locus"))
        .args(args)
        .env("LOCUS_HOME", home)
        .env("NO_COLOR", "1")
        .output()
        .expect("locus binary runs")
}

fn ids(o: &Output) -> Vec<String> {
    assert!(o.status.success(), "{o:?}");
    let v: Value = serde_json::from_slice(&o.stdout).expect("JSON array");
    v.as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn list_is_a_stable_catalog_with_safe_readiness_metadata() {
    let home = tempfile::tempdir().unwrap();
    let o = locus(home.path(), &["--json", "upstream", "list"]);
    let ids_listed = ids(&o);
    for want in [
        "github-mcp",
        "github-official",
        "supabase-mcp",
        "vercel-mcp",
    ] {
        assert!(
            ids_listed.iter().any(|i| i == want),
            "missing {want}: {ids_listed:?}"
        );
    }
    let mut sorted = ids_listed.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), ids_listed.len(), "duplicate recipe ids");

    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    for r in v.as_array().unwrap() {
        // Recipes that cannot be sandboxed must say so instead of claiming ready.
        if r["sandbox_compatibility"] == "incompatible" {
            assert_eq!(r["readiness"], "explicit_unsandboxed_required", "{r}");
        }
        assert!(r["command"].as_str().is_some_and(|c| !c.is_empty()), "{r}");
    }
    // Read-only: listing must not create state under the home.
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn suggest_matches_provider_case_and_whitespace_insensitively() {
    let home = tempfile::tempdir().unwrap();
    let plain = ids(&locus(
        home.path(),
        &["--json", "upstream", "suggest", "github"],
    ));
    let messy = ids(&locus(
        home.path(),
        &["--json", "upstream", "suggest", " GitHub "],
    ));
    assert!(plain.contains(&"github-mcp".to_string()));
    assert_eq!(plain, messy);
    assert!(!plain.contains(&"supabase-mcp".to_string()));
}

#[test]
fn suggest_unknown_provider_is_empty_not_an_error_and_blank_is_rejected() {
    let home = tempfile::tempdir().unwrap();
    assert!(ids(&locus(
        home.path(),
        &["--json", "upstream", "suggest", "nonexistent"]
    ))
    .is_empty());
    let human = locus(home.path(), &["upstream", "suggest", "nonexistent"]);
    assert!(human.status.success());
    assert!(String::from_utf8_lossy(&human.stdout).contains("upstream list"));

    let blank = locus(home.path(), &["--json", "upstream", "suggest", ""]);
    assert!(!blank.status.success());
    assert!(String::from_utf8_lossy(&blank.stdout).contains("provider must be non-empty"));
}

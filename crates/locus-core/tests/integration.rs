//! Pure core integration tests share one harness to avoid linking each test separately.
//! Tests that mutate process-wide environment variables or are invoked via explicit
//! `--test <name>` commands stay declared as standalone `[[test]]` targets in Cargo.toml.

#[path = "adapter_boundaries.rs"]
mod adapter_boundaries;
#[path = "ci_gate_contract.rs"]
mod ci_gate_contract;
#[path = "engagement_contract.rs"]
mod engagement_contract;
#[path = "events_schema_contract.rs"]
mod events_schema_contract;
#[path = "model_api_adapter_contracts.rs"]
mod model_api_adapter_contracts;
#[path = "platform_adapter_contracts.rs"]
mod platform_adapter_contracts;
#[path = "policy_loopback_properties.rs"]
mod policy_loopback_properties;
#[path = "process_guard.rs"]
mod process_guard;
#[path = "release_manifest_coverage.rs"]
mod release_manifest_coverage;
#[path = "rust_version.rs"]
mod rust_version;

#[test]
fn all_core_integration_files_are_registered() {
    let tests = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let harness = include_str!("integration.rs");
    let manifest: toml::Value = toml::from_str(include_str!("../Cargo.toml")).unwrap();
    let standalone_tests = manifest["test"].as_array().unwrap();
    for entry in std::fs::read_dir(tests).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "rs")
            && path.file_name().unwrap() != "integration.rs"
        {
            let file_name = path.file_name().unwrap().to_str().unwrap();
            let declaration = format!("#[path = \"{file_name}\"]");
            let target_path = format!("tests/{file_name}");
            let standalone = standalone_tests
                .iter()
                .any(|target| target["path"].as_str() == Some(target_path.as_str()));
            assert!(
                harness.contains(&declaration) || standalone,
                "missing {declaration} or explicit Cargo test target"
            );
            assert!(
                !(harness.contains(&declaration) && standalone),
                "{file_name} is registered in both integration.rs and Cargo.toml"
            );
        }
    }
}

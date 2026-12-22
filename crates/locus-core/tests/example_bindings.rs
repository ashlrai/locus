//! Docs truth: the copyable example bindings under `examples/` must parse and
//! validate with the current binding schema, and must not present `phm:` refs
//! as usable credentials.
//!
//! `phm:` refs parse but fail closed until a scoped Phantom bridge exists
//! (docs/credential-compatibility.md). Each file is copied on its own
//! (`cp examples/.../client-a.toml ~/.locus/bindings/`), so every file that
//! carries a `phm:` ref states that in its own header comment.

use locus_core::Binding;
use std::fs;
use std::path::PathBuf;

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;
use common::repo_root;

fn example_binding_files() -> Vec<PathBuf> {
    let root = repo_root();
    let mut files = Vec::new();
    for entry in fs::read_dir(root.join("examples")).expect("examples/") {
        let path = entry.expect("examples entry").path();
        if path.to_string_lossy().ends_with(".binding.toml") {
            files.push(path);
        }
    }
    let starter = root.join("examples/agency-starter/bindings");
    for entry in fs::read_dir(&starter).expect("examples/agency-starter/bindings/") {
        let path = entry.expect("starter entry").path();
        if path.extension().and_then(|e| e.to_str()) == Some("toml") {
            files.push(path);
        }
    }
    files.sort();
    files
}

/// Leading `#` comment block, before the first TOML table.
fn header_comment(raw: &str) -> String {
    raw.lines()
        .take_while(|l| !l.trim_start().starts_with('['))
        .filter(|l| l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn example_bindings_parse_validate_and_flag_phm_refs() {
    let files = example_binding_files();
    assert!(
        files.len() >= 7,
        "expected the root and agency-starter example bindings, found {files:?}"
    );
    for path in files {
        let name = path.display();
        let raw = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
        let binding = Binding::parse_toml(&raw).unwrap_or_else(|e| panic!("{name}: {e}"));
        binding
            .validate()
            .unwrap_or_else(|e| panic!("{name}: validate: {e}"));
        assert!(!binding.providers.is_empty(), "{name}: no providers");

        let header = header_comment(&raw);
        assert!(
            !header.contains("use phm:"),
            "{name}: header recommends phm: refs, which fail closed"
        );
        if binding
            .providers
            .iter()
            .any(|p| p.credential_ref.starts_with("phm:"))
        {
            assert!(
                header.contains("fail closed"),
                "{name}: carries phm: refs but its header does not say they fail closed"
            );
        }
    }
}

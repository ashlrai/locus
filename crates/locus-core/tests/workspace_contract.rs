//! `.locus.toml` discovery and staged-write contracts (public API only).

use locus_core::{
    find_workspace, path_entry_exists, stage_file_replace, workspace_stub_toml, WorkspaceConfig,
};
use std::fs;

#[test]
fn no_workspace_anywhere_is_none_not_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("a/b");
    fs::create_dir_all(&nested).unwrap();
    // The walk may find a real `.locus.toml` above the temp dir on a dev box,
    // so assert only that nothing under the temp tree is discovered.
    if let Some((path, _)) = find_workspace(&nested).unwrap() {
        assert!(!path.starts_with(dir.path()), "{}", path.display());
    }
}

#[test]
fn the_nearest_workspace_wins_and_parent_policy_is_not_merged() {
    let dir = tempfile::tempdir().unwrap();
    let child = dir.path().join("apps/web");
    fs::create_dir_all(&child).unwrap();
    fs::write(
        dir.path().join(".locus.toml"),
        "allowed_bindings = [\"personal\"]\nrequire_pin = true\n",
    )
    .unwrap();
    fs::write(child.join(".locus.toml"), "default_binding = \"acme\"\n").unwrap();

    let (path, cfg) = find_workspace(&child).unwrap().unwrap();
    assert_eq!(path, child.join(".locus.toml"));
    assert_eq!(cfg.default_binding.as_deref(), Some("acme"));
    assert!(!cfg.require_pin, "parent require_pin must not leak down");
    assert!(
        cfg.allows("anything"),
        "parent allowlist must not leak down"
    );
}

#[test]
fn starting_from_a_file_path_searches_its_directory() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join(".locus.toml"),
        "default_binding = \"acme\"\n",
    )
    .unwrap();
    let file = dir.path().join("main.rs");
    fs::write(&file, "").unwrap();
    let (path, _) = find_workspace(&file).unwrap().unwrap();
    assert_eq!(path, dir.path().join(".locus.toml"));
}

#[test]
fn allowlist_is_exact_match_and_empty_means_unrestricted() {
    let open = WorkspaceConfig::default();
    assert!(open.allows("whatever"));
    let cfg = WorkspaceConfig::parse("allowed_bindings = [\"acme\"]\n").unwrap();
    assert!(cfg.allows("acme"));
    for no in ["acme-ro", "ACME", "", " acme"] {
        assert!(!cfg.allows(no), "{no:?}");
    }
}

#[test]
fn config_round_trips_and_omits_unset_fields() {
    let cfg = WorkspaceConfig::parse(
        "default_binding = \"acme\"\nallowed_bindings = [\"acme\"]\nrequire_pin = true\n",
    )
    .unwrap();
    assert_eq!(cfg.version, 1, "version defaults to 1");
    let text = cfg.to_toml().unwrap();
    assert_eq!(WorkspaceConfig::parse(&text).unwrap(), cfg);
    let bare = WorkspaceConfig::default().to_toml().unwrap();
    assert!(!bare.contains("default_binding"), "{bare}");
    assert!(!bare.contains("allowed_bindings"), "{bare}");
    assert!(!bare.contains("child_rss_cap_bytes"), "{bare}");
}

#[test]
fn the_init_stub_is_a_valid_fail_closed_workspace() {
    let cfg = WorkspaceConfig::parse(workspace_stub_toml()).unwrap();
    assert_eq!(cfg.version, 1);
    assert!(cfg.require_pin, "a fresh stub must require a pin");
    assert_eq!(cfg.default_binding, None);
    assert!(cfg.allowed_bindings.is_empty());
}

#[cfg(unix)]
#[test]
fn a_dangling_symlink_counts_as_an_existing_entry() {
    let dir = tempfile::tempdir().unwrap();
    let link = dir.path().join(".locus.toml");
    std::os::unix::fs::symlink(dir.path().join("gone"), &link).unwrap();
    assert!(!link.exists());
    assert!(path_entry_exists(&link));
    assert!(!path_entry_exists(&dir.path().join("absent")));
}

#[test]
fn staged_contents_are_invisible_until_commit_and_replace_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join(".locus.toml");
    fs::write(&target, "old").unwrap();
    let staged = stage_file_replace(&target, b"new").unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), "old");
    assert_eq!(staged.commit().unwrap(), target);
    assert_eq!(fs::read_to_string(&target).unwrap(), "new");
    let leftovers: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
    assert_eq!(leftovers.len(), 1, "no temp file may remain: {leftovers:?}");
}

#[test]
fn a_dropped_stage_leaves_the_target_and_directory_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join(".locus.toml");
    drop(stage_file_replace(&target, b"never committed").unwrap());
    assert!(!path_entry_exists(&target));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

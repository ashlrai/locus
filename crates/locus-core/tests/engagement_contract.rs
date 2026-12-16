//! Public contract for client-engagement scaffolding: the binding template,
//! sidecar metadata files and the offboard checklist.

use locus_core::engagement::{
    client_binding_template, close_checklist, cred_suffix, engagement_readme, read_meta,
    write_meta, EngagementMeta,
};

#[test]
fn template_is_a_valid_approval_gated_binding_with_alias_namespaced_refs() {
    let b = client_binding_template("acme-ro", "acme-corp");
    b.validate().unwrap();
    assert_eq!(b.id, "bnd_acme-ro");
    for (provider, cred) in [
        ("supabase", "phm:SUPABASE_ACME_RO"),
        ("github", "phm:GH_TOKEN_ACME_RO"),
        ("vercel", "phm:VERCEL_TOKEN_ACME_RO"),
    ] {
        assert_eq!(b.provider(provider).unwrap().credential_ref, cred);
    }
    // Destructive actions need a human, and prod deploys need two.
    for pat in ["*.delete*", "*.drop*", "vercel.deploy.prod"] {
        assert!(b.policy.require_approval.iter().any(|p| p == pat), "{pat}");
    }
    assert!(b
        .policy
        .dual_control
        .iter()
        .any(|p| p == "vercel.deploy.prod"));
    assert_eq!(b.policy.max_ttl.as_deref(), Some("8h"));
    // Placeholders must be obviously unfinished, and scope is tenant-bound.
    let sb = b.provider("supabase").unwrap();
    assert!(sb
        .scope
        .project_ref
        .as_deref()
        .unwrap()
        .contains("replace_me"));
    let gh = b.provider("github").unwrap();
    assert_eq!(gh.scope.orgs, ["acme-corp"]);
    assert_eq!(gh.scope.repos, ["acme-corp/*"]);
}

#[test]
fn credential_names_in_template_readme_and_checklist_agree() {
    let alias = "acme-ro";
    let suf = cred_suffix(alias);
    let readme = engagement_readme(alias, "acme-corp");
    let checklist = close_checklist(alias).join("\n");
    for name in ["SUPABASE", "GH_TOKEN", "VERCEL_TOKEN"] {
        let full = format!("{name}_{suf}");
        assert!(readme.contains(&format!("phm:{full}")), "readme {full}");
        assert!(checklist.contains(&full), "checklist {full}");
    }
    assert!(readme.contains("locus enter acme-ro"));
    assert!(readme.contains("locus engagement close acme-ro --archive"));
    // Offboarding is honest about what Locus does not do.
    assert!(checklist.contains("locus leave"));
    assert!(checklist.contains("Phantom owns"));
}

#[test]
fn meta_files_are_missing_open_then_closed_and_keep_the_archive_path() {
    let dir = tempfile::tempdir().unwrap();
    let eng = dir.path().join("engagements");
    // Absent dir/file is `None`, not an error.
    assert!(read_meta(&eng, "acme").unwrap().is_none());

    let mut meta = EngagementMeta::open("acme", "acme-corp");
    assert_eq!(meta.status, "open");
    assert!(meta.closed_at.is_none());
    let path = write_meta(&eng, &meta).unwrap();
    assert_eq!(path, eng.join("acme.json"));
    assert_eq!(read_meta(&eng, "acme").unwrap().unwrap(), meta);

    meta.mark_closed(Some("/archive/a.jsonl".into()));
    // Closing without an archive must not erase one already recorded.
    meta.mark_closed(None);
    assert_eq!(meta.status, "closed");
    assert!(meta.closed_at.is_some());
    assert_eq!(meta.archive_path.as_deref(), Some("/archive/a.jsonl"));
    write_meta(&eng, &meta).unwrap();
    assert_eq!(read_meta(&eng, "acme").unwrap().unwrap(), meta);

    // Optional fields are omitted from the file while unset.
    let open = EngagementMeta::open("beta", "beta-corp");
    let p = write_meta(&eng, &open).unwrap();
    let raw = std::fs::read_to_string(p).unwrap();
    assert!(!raw.contains("closed_at") && !raw.contains("archive_path"));
}

#[test]
fn alias_cannot_escape_the_engagements_dir() {
    let dir = tempfile::tempdir().unwrap();
    let eng = dir.path().join("engagements");
    for alias in ["../evil", "a/b", "..", "", "x\0y"] {
        let meta = EngagementMeta::open(alias, "t");
        assert!(write_meta(&eng, &meta).is_err(), "write {alias:?}");
        assert!(read_meta(&eng, alias).is_err(), "read {alias:?}");
    }
    assert!(!dir.path().join("evil.json").exists());
}

#[cfg(unix)]
#[test]
fn symlinked_meta_file_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let eng = dir.path().join("engagements");
    std::fs::create_dir_all(&eng).unwrap();
    let outside = dir.path().join("outside.json");
    std::fs::write(&outside, "{}").unwrap();
    std::os::unix::fs::symlink(&outside, eng.join("acme.json")).unwrap();
    assert!(read_meta(&eng, "acme").is_err());
    assert!(write_meta(&eng, &EngagementMeta::open("acme", "t")).is_err());
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "{}");
}

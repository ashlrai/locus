//! `--dry-run` prints a `locus.plan.v1` plan for every mutating command.
//! `dry_run_no_side_effects` pins that previews write nothing and
//! `dry_run_review_matrix` pins the help surface; these tests pin the plan
//! *content* — the actions, targets and extras a reviewer or an agent reads.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{json, Value};

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;

const CAPABILITY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

const ACME_TOML: &str = r#"
[binding]
id = "bnd_acme"
alias = "acme"
tenant = "acme"
[[binding.providers]]
provider = "github"
account = "acme"
credential_ref = "env:PLAN_FIXTURE"
"#;

const LIFE_TOML: &str = r#"
[binding]
id = "bnd_life"
alias = "life"
tenant = "life"
[binding.policy]
max_session_lifetime = "24h"
[[binding.providers]]
provider = "github"
account = "life"
credential_ref = "env:PLAN_FIXTURE"
"#;

/// A scratch user/project layout and an initialized store with `acme` +
/// `life` bindings, like `dry_run_no_side_effects`'s initialized fixture.
fn fixture() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("user")).unwrap();
    fs::create_dir(root.join("project")).unwrap();
    let store = common::open_store(&root.join("locus"));
    fs::write(store.bindings_dir().join("acme.toml"), ACME_TOML).unwrap();
    fs::write(store.bindings_dir().join("life.toml"), LIFE_TOML).unwrap();
    temp
}

fn store(root: &Path) -> locus_core::Store {
    common::open_store(&root.join("locus"))
}

/// `locus --dry-run <args> --json` against the fixture home. The preview must
/// never authenticate control or start a broker: the env capability is a
/// deliberate non-hex fixture by default.
fn locus(root: &Path, args: &[&str], capability: Option<&str>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_locus"));
    cmd.env_clear()
        .env("HOME", root.join("user"))
        .env("USERPROFILE", root.join("user"))
        .env("LOCUS_HOME", root.join("locus"))
        .env("NO_COLOR", "1")
        .env("LOCUS_NON_INTERACTIVE", "1")
        .current_dir(root.join("project"))
        .args(["--dry-run"])
        .args(args)
        .arg("--json");
    match capability {
        Some(c) => cmd.env("LOCUS_CONTROL_CAPABILITY", c),
        None => cmd.env("LOCUS_CONTROL_CAPABILITY", "invalid-preview-fixture"),
    };
    let profiles = tempfile::tempdir().unwrap();
    super::coverage_home_isolation::preserve_profile_output(&mut cmd, profiles.path());
    cmd.output().unwrap()
}

fn plan(root: &Path, args: &[&str]) -> Value {
    let out = locus(root, args, None);
    assert!(
        out.status.success(),
        "{args:?} exited {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["schema"], "locus.plan.v1", "{args:?}: {v}");
    assert_eq!(v["ok"], true, "{args:?}: {v}");
    assert_eq!(v["dry_run"], true, "{args:?}: {v}");
    v
}

fn plan_err(root: &Path, args: &[&str]) -> String {
    let out = locus(root, args, None);
    assert!(
        !out.status.success(),
        "{args:?} unexpectedly succeeded: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn actions(plan: &Value) -> Vec<&str> {
    plan["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["action"].as_str().unwrap())
        .collect()
}

fn notes(plan: &Value) -> Vec<String> {
    plan["notes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_str().unwrap().to_string())
        .collect()
}

// ------------------------------------------------------------------ pin

#[test]
fn pin_plans_the_sealed_session_write_and_reports_ttl_and_replaces() {
    let temp = fixture();
    let root = temp.path();

    let p = plan(root, &["pin", "acme"]);
    assert_eq!(p["command"], "locus pin acme");
    assert_eq!(actions(&p), ["pin", "create"]);
    assert!(p["changes"][1]["target"]
        .as_str()
        .unwrap()
        .ends_with("active.json"));
    assert_eq!(p["binding"], "acme");
    assert_eq!(p["tenant"], "acme");
    assert_eq!(p["providers"], 1);
    assert_eq!(p["source"], "explicit");
    assert_eq!(p["requires_control_capability"], true);
    // Presence only — the plan never carries the value.
    assert!(p["control_capability_in_env"].is_boolean());
    assert!(p["replaces"].is_null());

    // Pinned: the plan replaces the active session, never stacks.
    let s = store(root);
    s.pin("acme", &root.join("project"), None, false).unwrap();
    let p = plan(root, &["pin", "life"]);
    assert_eq!(actions(&p), ["unpin", "pin", "overwrite"]);
    assert_eq!(p["replaces"], "acme");
    assert_eq!(p["binding"], "life");
}

#[test]
fn pin_missing_alias_fails_with_suggestions() {
    let temp = fixture();
    let err = plan_err(temp.path(), &["pin", "missing"]);
    assert!(err.contains("missing") || err.contains("acme"), "{err}");
}

// ----------------------------------------------------------------- leave

#[test]
fn leave_plans_unpin_and_delete_only_when_pinned() {
    let temp = fixture();
    let root = temp.path();

    let p = plan(root, &["leave"]);
    assert_eq!(p["command"], "locus leave");
    assert_eq!(p["changes"], json!([]));
    assert!(notes(&p).iter().any(|n| n.contains("no active pin")));
    assert_eq!(p["requires_control_capability"], true);

    let s = store(root);
    s.pin("acme", &root.join("project"), None, false).unwrap();
    let p = plan(root, &["leave", "--force"]);
    assert_eq!(p["command"], "locus leave --force");
    assert_eq!(actions(&p), ["unpin", "delete"]);
    assert_eq!(p["changes"][0]["target"], "acme");
    assert!(p["changes"][1]["target"]
        .as_str()
        .unwrap()
        .ends_with("active.json"));
    assert_eq!(p["binding"], "acme");
}

// ----------------------------------------------------------------- renew

#[test]
fn renew_plans_expiry_extension_within_policy_bounds() {
    let temp = fixture();
    let root = temp.path();

    // Unpinned is a note, not an error.
    let p = plan(root, &["renew"]);
    assert_eq!(p["changes"], json!([]));
    assert!(notes(&p)
        .iter()
        .any(|n| n.contains("no active pin to renew")));

    // Pinned short of policy.max_ttl with policy.max_session_lifetime set:
    // one "renew" change + a rewrite of the active session file.
    let s = store(root);
    s.pin_with_ttl(
        "life",
        &root.join("project"),
        None,
        false,
        Some(chrono::Duration::minutes(30)),
    )
    .unwrap();
    let p = plan(root, &["renew"]);
    assert_eq!(actions(&p), ["renew", "overwrite"]);
    assert_eq!(p["binding"], "life");
    assert!(p["expires_at"].is_string());
    assert!(p["capped_by"].is_string());
    assert_eq!(p["requires_control_capability"], true);

    // Pinned without the policy: the real run refuses, so the plan does.
    s.pin("acme", &root.join("project"), None, true).unwrap();
    let err = plan_err(root, &["renew"]);
    assert!(err.contains("renew is disabled"), "{err}");
}

// ------------------------------------------------------- engagement/graph

#[test]
fn engagement_init_plans_binding_meta_workspace_and_readme() {
    let temp = fixture();
    let root = temp.path();
    let p = plan(
        root,
        &[
            "engagement",
            "init",
            "eng-acme",
            "--tenant",
            "eng-corp",
            "--workspace",
        ],
    );
    assert_eq!(p["command"], "locus engagement init eng-acme");
    assert_eq!(actions(&p), ["create", "create", "create", "create"]);
    let targets: Vec<&str> = p["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["target"].as_str().unwrap())
        .collect();
    assert!(
        std::path::Path::new(targets[0]).ends_with("bindings/eng-acme.toml"),
        "{targets:?}"
    );
    assert!(
        std::path::Path::new(targets[1]).ends_with("engagements/eng-acme.json"),
        "{targets:?}"
    );
    assert!(targets[2].ends_with(".locus.toml"), "{targets:?}");
    assert_eq!(p["alias"], "eng-acme");
    assert_eq!(p["tenant"], "eng-corp");
    assert_eq!(p["requires_control_capability"], true);
}

#[test]
fn engagement_close_plans_meta_update_and_keeps_binding_and_vault() {
    let temp = fixture();
    let root = temp.path();

    let err = plan_err(root, &["engagement", "close", "missing-eng"]);
    assert!(
        err.contains("missing-eng") || err.contains("not found"),
        "{err}"
    );

    let p = plan(root, &["engagement", "close", "acme"]);
    assert_eq!(p["command"], "locus engagement close acme");
    assert_eq!(actions(&p), ["create"]);
    assert!(
        std::path::Path::new(p["changes"][0]["target"].as_str().unwrap())
            .ends_with("engagements/acme.json")
    );
    assert!(notes(&p)
        .iter()
        .any(|n| n.contains("binding file and vault secrets are kept")));
}

#[test]
fn graph_export_plans_an_encrypted_write_without_secrets() {
    let temp = fixture();
    let root = temp.path();
    let p = plan(
        root,
        &[
            "graph",
            "export",
            "--bindings",
            "acme",
            "-o",
            "out.locusgraph",
        ],
    );
    assert_eq!(p["command"], "locus graph export");
    assert_eq!(actions(&p), ["create"]);
    assert_eq!(p["changes"][0]["target"], "out.locusgraph");
    assert_eq!(p["bindings"], json!(["acme"]));
    assert_eq!(p["workspaces"], json!([]));
    assert!(notes(&p)
        .iter()
        .any(|n| n.contains("LOCUS_GRAPH_PASSPHRASE")));
}

// ---------------------------------------------------------------- ci/mcp

#[test]
fn ci_mint_and_env_plan_session_file_and_executor_grant() {
    let temp = fixture();
    let root = temp.path();
    for (form, command) in [
        (&["ci", "mint", "-b", "acme"][..], "locus ci mint -b acme"),
        (&["ci", "env", "-b", "acme"][..], "locus ci env -b acme"),
    ] {
        let p = plan(root, form);
        assert_eq!(p["command"], command);
        assert_eq!(actions(&p), ["mint", "grant"]);
        assert!(p["changes"][0]["target"]
            .as_str()
            .unwrap()
            .contains("ci-<id>.json"));
        assert_eq!(p["changes"][1]["target"], "LOCUS_EXECUTOR_CAPABILITY");
        assert_eq!(p["binding"], "acme");
        assert_eq!(p["tenant"], "acme");
        assert_eq!(p["ttl_secs"], 900);
        assert_eq!(p["requires_control_capability"], true);
    }
}

#[test]
fn mcp_mint_plans_a_grant_and_revoke_notes_unknown_ids() {
    let temp = fixture();
    let root = temp.path();

    let p = plan(
        root,
        &["mcp", "mint", "-b", "acme", "--ttl", "30m", "--label", "ci"],
    );
    assert_eq!(p["command"], "locus mcp mint -b acme");
    assert_eq!(actions(&p), ["mint"]);
    assert_eq!(p["changes"][0]["target"], "mcp grant for acme");
    assert_eq!(p["label"], "ci");
    assert_eq!(p["ttl_secs"], 1800);

    let p = plan(root, &["mcp", "revoke", "lmt_missing"]);
    assert_eq!(p["changes"], json!([]));
    assert!(notes(&p)
        .iter()
        .any(|n| n.contains("unknown grant `lmt_missing`")));
}

// -------------------------------------------------------------- adapters

#[test]
fn adapter_uninstall_notes_missing_and_trust_add_plans_key_write() {
    let temp = fixture();
    let root = temp.path();

    let p = plan(root, &["adapter", "uninstall", "vendor.tool"]);
    assert_eq!(p["changes"], json!([]));
    assert!(notes(&p)
        .iter()
        .any(|n| n.contains("vendor.tool is not installed")));
    assert_eq!(p["id"], "vendor.tool");
    assert_eq!(p["requires_control_capability"], true);

    // A valid ed25519 public key (the base point) plans a trust-keys write.
    let p = plan(
        root,
        &[
            "adapter",
            "trust",
            "add",
            "--id",
            "vendor",
            "--ed25519-pub",
            "WGZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmY=",
        ],
    );
    assert_eq!(actions(&p), ["create"]);
    assert_eq!(p["id"], "vendor");
    assert_eq!(p["replaced"], false);

    let err = plan_err(
        root,
        &[
            "adapter",
            "trust",
            "add",
            "--id",
            "vendor",
            "--ed25519-pub",
            "!!!",
        ],
    );
    assert!(err.contains("trust key") || err.contains("add"), "{err}");
}

#[test]
fn adapter_registry_index_and_export_plans() {
    let temp = fixture();
    let root = temp.path();

    let p = plan(
        root,
        &[
            "adapter",
            "registry",
            "index",
            "add",
            "https://idx.example.com/index.json?token=s3cret",
            "--name",
            "main",
        ],
    );
    assert_eq!(actions(&p), ["create"]);
    // The URL is redacted for display — never the query credential.
    assert_eq!(p["url"], "https://idx.example.com/index.json?<redacted>");
    assert_eq!(p["name"], "main");
    let text = p.to_string();
    assert!(!text.contains("s3cret"), "{text}");

    let p = plan(root, &["adapter", "registry", "index", "remove", "absent"]);
    assert_eq!(p["changes"], json!([]));
    assert!(notes(&p)
        .iter()
        .any(|n| n.contains("no index source named absent")));

    let p = plan(root, &["adapter", "registry", "export"]);
    assert_eq!(actions(&p), ["print"]);
    assert_eq!(p["changes"][0]["target"], "stdout");
    assert_eq!(p["signed"], false);
    assert!(p["adapter_count"].as_u64().unwrap() > 0);
}

// ------------------------------------------------------------------ misc

#[test]
fn notify_plans_the_config_write_or_notes_noop() {
    let temp = fixture();
    let root = temp.path();

    // Default config disables notify: `on` plans the write, `off` notes noop.
    let p = plan(root, &["notify", "on"]);
    assert_eq!(p["command"], "locus notify on");
    assert_eq!(actions(&p), ["create"]);
    assert!(p["changes"][0]["detail"]
        .as_str()
        .unwrap()
        .contains("notify.enabled = true"));
    assert_eq!(p["enabled"], true);

    let p = plan(root, &["notify", "off"]);
    assert_eq!(p["changes"], json!([]));
    assert!(notes(&p)
        .iter()
        .any(|n| n.contains("notify.enabled is already false")));
}

#[test]
fn approve_plans_grant_or_deny_against_a_pending_record() {
    let temp = fixture();
    let root = temp.path();
    let s = store(root);
    let rec = s
        .create_pending_approval(
            "github.delete_repo",
            "acme",
            &json!({"repo": "web"}),
            "sess_fixture",
            "agent",
        )
        .unwrap();

    let p = plan(root, &["approve", "grant", &rec.id]);
    assert_eq!(p["command"], format!("locus approve grant {}", rec.id));
    assert_eq!(actions(&p), ["grant"]);
    assert_eq!(p["tool"], "github.delete_repo");
    assert_eq!(p["binding"], "acme");
    assert_eq!(p["status"], "pending");
    assert!(notes(&p).iter().any(|n| n.contains("advisory")));

    let p = plan(root, &["approve", "deny", &rec.id]);
    assert_eq!(p["command"], format!("locus approve deny {}", rec.id));
    assert_eq!(actions(&p), ["deny"]);

    let err = plan_err(root, &["approve", "grant", "appr_missing"]);
    assert!(err.contains("not found"), "{err}");
}

#[test]
fn events_export_plans_stdout_or_a_file_and_webhook_skip() {
    let temp = fixture();
    let root = temp.path();
    let s = store(root);
    s.audit("pin", "acme", None).unwrap();
    s.audit("whoami", "acme", None).unwrap();

    let p = plan(root, &["events", "export"]);
    assert_eq!(p["command"], "locus events export");
    assert_eq!(actions(&p), ["print"]);
    assert_eq!(p["changes"][0]["target"], "stdout");
    assert!(p["changes"][0]["detail"]
        .as_str()
        .unwrap()
        .contains("2 JSON line(s)"));

    let p = plan(root, &["events", "export", "--out", "events.ndjson"]);
    assert_eq!(actions(&p), ["create"]);
    assert_eq!(p["changes"][0]["target"], "events.ndjson");

    let p = plan(root, &["events", "export", "--sink", "webhook"]);
    assert!(notes(&p).iter().any(|n| n.contains("webhook sink skipped")));
}

#[test]
fn forensics_export_plans_pack_write_or_stdout_print() {
    let temp = fixture();
    let root = temp.path();

    // `-o` plans a file write; the --json default is a stdout print.
    let p = plan(root, &["forensics", "export", "-o", "pack.json"]);
    assert_eq!(p["command"], "locus forensics export");
    assert_eq!(actions(&p), ["create"]);
    assert_eq!(p["changes"][0]["target"], "pack.json");
    assert!(p["pack_version"].is_number());
    assert!(p["audit_event_count"].is_number());

    let p = plan(root, &["forensics", "export"]);
    assert_eq!(actions(&p), ["print"]);
    assert_eq!(p["changes"][0]["target"], "stdout");
}

#[test]
fn capability_persist_plans_the_file_or_mirrors_refusals() {
    let temp = fixture();
    let root = temp.path();
    let file = locus_core::control_capability_file(&root.join("locus"));

    // No persisted file + a valid env capability: plan the 0600 write.
    let out = locus(root, &["capability", "persist"], Some(CAPABILITY));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let p: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(p["command"], "locus capability persist");
    assert_eq!(actions(&p), ["create"]);
    // The plan reports the canonicalized store path.
    let want = file
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap()
        .join(file.file_name().unwrap());
    assert_eq!(p["file"], want.display().to_string());

    // A malformed env capability is refused like the real run, not planned.
    let out = locus(root, &["capability", "persist"], Some("not-hex"));
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("malformed"));

    // The same persisted value is a no-op note; a different one refuses.
    fs::write(&file, format!("{CAPABILITY}\n")).unwrap();
    let out = locus(root, &["capability", "persist"], Some(CAPABILITY));
    assert!(out.status.success());
    let p: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(p["changes"], json!([]));
    assert!(notes(&p).iter().any(|n| n.contains("already persisted")));

    let out = locus(root, &["capability", "persist"], Some(&"b".repeat(64)));
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("refusing to overwrite the persisted control capability"),
        "{err}"
    );
    assert!(err.contains("`locus capability unpersist`"), "{err}");
}

#[test]
fn capability_unpersist_notes_nothing_persisted() {
    let temp = fixture();
    let p = plan(temp.path(), &["capability", "unpersist"]);
    assert_eq!(p["changes"], json!([]));
    assert!(notes(&p).iter().any(|n| n.contains("nothing persisted")));
}

#[test]
fn binding_rm_and_migrate_and_offboard_plan_deletes() {
    let temp = fixture();
    let root = temp.path();

    let p = plan(root, &["binding", "rm", "acme", "--yes"]);
    assert_eq!(p["command"], "locus binding rm acme");
    assert_eq!(actions(&p), ["delete"]);
    assert!(
        std::path::Path::new(p["changes"][0]["target"].as_str().unwrap())
            .ends_with("bindings/acme.toml")
    );

    // An env: ref needs no migration: zero changes + the --write note.
    let p = plan(root, &["binding", "migrate-credential-refs", "acme"]);
    assert_eq!(p["changes"], json!([]));
    assert_eq!(p["migration"]["migrated"], 0);
    assert!(notes(&p).iter().any(|n| n.contains("--write")));

    // `offboard` previews every record it owns; --apply is the real write.
    let p = plan(root, &["offboard", "acme"]);
    assert_eq!(p["command"], "locus offboard acme --apply");
    assert!(actions(&p).contains(&"delete"));
    assert!(notes(&p)
        .iter()
        .any(|n| n.contains("nothing is removed without --apply")));
}

#[test]
fn plans_never_carry_capability_or_secret_values() {
    let temp = fixture();
    let root = temp.path();
    for args in [
        &["pin", "acme"][..],
        &["capability", "persist"][..],
        &["ci", "mint", "-b", "acme"][..],
        &["mcp", "mint", "-b", "acme"][..],
    ] {
        let out = locus(root, args, Some(CAPABILITY));
        assert!(out.status.success(), "{args:?}");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(!text.contains(CAPABILITY), "{args:?} leaked the capability");
    }
}

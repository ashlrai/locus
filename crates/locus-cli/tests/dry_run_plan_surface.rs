//! `--dry-run` `locus.plan.v1` content for the command surfaces
//! `dry_run_plan_contract` does not cover: `init`/`quickstart` bootstrap,
//! bare `enter`/`pin` workspace autopin, `onboard`, `doctor --fix` fix
//! targets, `graph export --out`, `binding add`, and the adapter
//! index/trust/install maintenance commands.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{json, Value};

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

fn fixture() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("user")).unwrap();
    fs::create_dir(root.join("project")).unwrap();
    let store = locus_core::Store::open(root.join("locus")).unwrap();
    fs::write(store.bindings_dir().join("acme.toml"), ACME_TOML).unwrap();
    temp
}

/// Dirs only — no store: `init`/`quickstart` plan against an uninitialized
/// home. (`Store::open` creates the seal key, which flips the plan to the
/// "already initialized" shape.)
fn uninitialized_fixture() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("user")).unwrap();
    fs::create_dir(root.join("project")).unwrap();
    temp
}

fn locus(root: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_locus"));
    cmd.env_clear()
        .env("HOME", root.join("user"))
        .env("USERPROFILE", root.join("user"))
        .env("LOCUS_HOME", root.join("locus"))
        .env("NO_COLOR", "1")
        .env("LOCUS_NON_INTERACTIVE", "1")
        .env("LOCUS_CONTROL_CAPABILITY", "invalid-preview-fixture")
        .current_dir(root.join("project"))
        .args(["--dry-run"])
        .args(args)
        .arg("--json");
    let profiles = tempfile::tempdir().unwrap();
    super::coverage_home_isolation::preserve_profile_output(&mut cmd, profiles.path());
    cmd.output().unwrap()
}

fn plan(root: &Path, args: &[&str]) -> Value {
    let out = locus(root, args);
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
    let out = locus(root, args);
    assert!(
        !out.status.success(),
        "{args:?} unexpectedly succeeded: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn actions(plan: &Value) -> Vec<String> {
    plan["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["action"].as_str().unwrap().to_string())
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

fn normalized_target(target: &str) -> String {
    target.replace('\\', "/")
}

fn targets(plan: &Value) -> Vec<String> {
    plan["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| normalized_target(c["target"].as_str().unwrap_or_default()))
        .collect()
}

#[test]
fn normalized_target_handles_windows_separators_for_exact_and_suffix_checks() {
    let win_out = r"C:\Users\RUNNER~1\AppData\Local\Temp\.tmpXYZ\project\team-graph.enc";
    let plan = json!({
        "changes": [
            { "target": win_out },
            { "target": r"\\?\C:\Users\runneradmin\AppData\Local\Temp\.tmpXYZ\locus\bindings\client.toml" },
        ]
    });
    let t = targets(&plan);
    assert_eq!(t[0], normalized_target(win_out));
    assert!(t[1].ends_with("bindings/client.toml"), "{t:?}");
}

// --------------------------------------------------------------- bootstrap

#[test]
fn quickstart_plans_the_full_bootstrap_and_first_pin() {
    let temp = uninitialized_fixture();
    let root = temp.path();

    let p = plan(root, &["quickstart"]);
    assert_eq!(p["command"], "locus quickstart");
    assert_eq!(p["pin"], "personal");
    assert_eq!(p["samples"], true);
    assert_eq!(p["requires_control_capability"], true);
    assert!(p["control_capability_in_env"].is_boolean());
    let t = targets(&p);
    // Home + seal, config, both sample bindings, the pin and the session.
    assert!(t[0].ends_with("locus"), "{t:?}");
    assert!(t[1].ends_with("config.toml"), "{t:?}");
    assert!(t[2].ends_with("bindings/personal.toml"), "{t:?}");
    assert!(t[3].ends_with("bindings/acme.toml"), "{t:?}");
    assert_eq!(p["changes"][4]["action"], "pin");
    assert_eq!(p["changes"][4]["target"], "personal");
    assert!(t[5].ends_with("sessions/active.json"), "{t:?}");
    assert_eq!(
        notes(&p),
        ["then prints whoami + doctor (read-only)"],
        "{}",
        notes(&p).join("\n")
    );
}

#[test]
fn init_plans_home_config_and_optional_samples() {
    let temp = uninitialized_fixture();
    let root = temp.path();

    let p = plan(root, &["init"]);
    assert_eq!(p["command"], "locus init");
    assert_eq!(p["samples"], false);
    let t = targets(&p);
    assert_eq!(t.len(), 2, "{t:?}");
    assert!(t[0].ends_with("locus"), "{t:?}");
    assert!(t[1].ends_with("config.toml"), "{t:?}");
    // The preview never plans writing a credential ref or a secret.
    assert!(notes(&p).is_empty(), "{p}");

    let p = plan(root, &["init", "--with-samples"]);
    assert_eq!(p["samples"], true);
    let t = targets(&p);
    assert_eq!(t.len(), 4, "{t:?}");
    assert!(t[2].ends_with("bindings/personal.toml"), "{t:?}");
    assert!(t[3].ends_with("bindings/acme.toml"), "{t:?}");
}

// ------------------------------------------------------------------- autopin

#[test]
fn bare_enter_resolves_the_workspace_default_in_the_plan() {
    let temp = fixture();
    let root = temp.path();
    fs::write(
        root.join("project").join(".locus.toml"),
        "default_binding = \"acme\"\n",
    )
    .unwrap();

    let p = plan(root, &["enter"]);
    assert_eq!(p["command"], "locus enter acme");
    assert_eq!(p["binding"], "acme");
    assert_eq!(p["source"], "workspace_default");
    assert_eq!(actions(&p), ["pin", "create"]);
}

#[test]
fn bare_enter_without_a_workspace_default_fails_with_next_steps() {
    let temp = fixture();
    let err = plan_err(temp.path(), &["enter"]);
    assert!(err.contains("no binding specified"), "{err}");
    assert!(err.contains("locus enter <alias>"), "{err}");
    assert!(err.contains("locus workspace --default"), "{err}");
}

// ------------------------------------------------------------------ onboard

fn saved_onboard_plan() -> String {
    serde_json::to_string_pretty(&json!({
        "version": 1,
        "completed": ["detect", "tenants"],
        "bindings": [{
            "alias": "client",
            "tenant": "client-tenant",
            "provider": "github",
            "account": "client",
            "credential_ref": "env:CLIENT_GH_TOKEN",
            "read_only": true
        }],
        "selected": [],
        "workspaces": []
    }))
    .unwrap()
}

#[test]
fn onboard_plans_saved_binding_creates_and_marks_steps_done() {
    let temp = fixture();
    let root = temp.path();
    fs::write(
        root.join("locus").join("onboard-plan.json"),
        saved_onboard_plan(),
    )
    .unwrap();

    let p = plan(root, &["onboard"]);
    assert_eq!(p["command"], "locus onboard");
    assert_eq!(actions(&p), ["create", "overwrite"]);
    let t = targets(&p);
    assert!(t[0].ends_with("bindings/client.toml"), "{t:?}");
    assert!(t[1].ends_with("onboard-plan.json"), "{t:?}");
    assert!(notes(&p)
        .iter()
        .any(|n| n.contains("not probed in preview")));
    // A saved draft already in the store plans no create for that alias.
    let store = locus_core::Store::open(root.join("locus")).unwrap();
    assert!(
        store.load_binding("client").is_err(),
        "preview wrote nothing"
    );
}

#[test]
fn onboard_reset_only_plans_deleting_the_saved_plan() {
    let temp = fixture();
    let root = temp.path();
    fs::write(
        root.join("locus").join("onboard-plan.json"),
        saved_onboard_plan(),
    )
    .unwrap();

    let p = plan(root, &["onboard", "--reset"]);
    assert_eq!(actions(&p), ["delete"]);
    assert!(targets(&p)[0].ends_with("onboard-plan.json"));
    // Without a saved plan, --reset plans nothing.
    fs::remove_file(root.join("locus").join("onboard-plan.json")).unwrap();
    let p = plan(root, &["onboard", "--reset"]);
    assert_eq!(p["changes"], json!([]), "{p}");
}

#[test]
fn onboard_detect_only_never_plans_writes() {
    let temp = fixture();
    let root = temp.path();
    fs::write(
        root.join("locus").join("onboard-plan.json"),
        saved_onboard_plan(),
    )
    .unwrap();
    let p = plan(root, &["onboard", "--detect-only"]);
    assert_eq!(p["changes"], json!([]), "{p}");
    assert!(notes(&p)
        .iter()
        .any(|n| n.contains("--detect-only writes nothing")));
}

#[test]
fn onboard_planning_needs_an_initialized_store() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("user")).unwrap();
    fs::create_dir(root.join("project")).unwrap();
    let err = plan_err(root, &["onboard"]);
    assert!(err.contains("not initialized"), "{err}");
    assert!(err.contains("locus init"), "{err}");
}

// -------------------------------------------------------------- doctor --fix

#[test]
fn doctor_fix_plans_update_targets_for_each_automatic_fix() {
    let temp = fixture();
    let root = temp.path();
    // Stale allowlist + stale default in the workspace file; a legacy bare
    // phantom name in one binding.
    fs::write(
        root.join("project").join(".locus.toml"),
        "default_binding = \"ghost\"\nallowed_bindings = [\"acme\", \"ghost\"]\n",
    )
    .unwrap();
    let legacy = ACME_TOML.replace("env:PLAN_FIXTURE", "PLAN_FIXTURE_LEGACY");
    fs::write(
        root.join("locus").join("bindings").join("acme.toml"),
        legacy,
    )
    .unwrap();

    let p = plan(root, &["doctor", "--fix"]);
    assert_eq!(p["command"], "locus doctor --fix --apply");
    assert_eq!(actions(&p), ["update", "update", "update"], "{p}");
    let t = targets(&p);
    assert!(t.iter().any(|t| t.ends_with(".locus.toml")), "{t:?}");
    assert!(t.iter().any(|t| t == "binding acme"), "{t:?}");
    assert!(notes(&p).iter().any(|n| n.contains("backed up first")));
    // The structured report rides along; the stale default names the file.
    let fixes = p["fix_report"]["plan"]["fixes"].as_array().unwrap();
    assert_eq!(fixes.len(), 3, "{fixes:?}");
    let codes: Vec<_> = fixes.iter().map(|f| f["code"].as_str().unwrap()).collect();
    assert!(codes.contains(&"stale_allowlist_entry"), "{codes:?}");
    assert!(codes.contains(&"stale_default_binding"), "{codes:?}");
    assert!(codes.contains(&"legacy_phantom_ref"), "{codes:?}");
}

// ------------------------------------------------------------------- graph

#[test]
fn graph_export_to_a_path_plans_a_file_write_instead_of_stdout() {
    let temp = fixture();
    let root = temp.path();
    let out_path = root.join("project").join("team-graph.enc");
    let out_str = out_path.display().to_string();

    let p = plan(root, &["graph", "export", "--out", &out_str]);
    assert_eq!(p["command"], "locus graph export");
    assert_eq!(actions(&p), ["create"]);
    assert_eq!(targets(&p), [normalized_target(&out_str)]);
    let detail = p["changes"][0]["detail"].as_str().unwrap();
    assert!(detail.contains("encrypted"), "{detail}");
    assert!(detail.contains("no secrets"), "{detail}");
    assert_eq!(p["bindings"], json!(["acme"]));
    assert!(notes(&p)
        .iter()
        .any(|n| n.contains("LOCUS_GRAPH_PASSPHRASE")));
}

// ------------------------------------------------------------ binding add

#[test]
fn binding_add_plans_the_create_and_echoes_refs_only_toml() {
    let temp = fixture();
    let root = temp.path();
    let args = [
        "binding",
        "add",
        "newco",
        "--tenant",
        "newco",
        "--provider",
        "github",
        "--account",
        "newco",
        "--credential-ref",
        "env:NEWCO_GH_TOKEN",
        "--non-interactive",
    ];
    let p = plan(root, &args);
    assert_eq!(p["command"], "locus binding add newco");
    assert_eq!(actions(&p), ["create"], "{p}");
    assert!(targets(&p)[0].ends_with("bindings/newco.toml"));
    assert_eq!(p["alias"], "newco");
    let toml = p["toml"].as_str().unwrap();
    assert!(
        toml.contains("credential_ref = \"env:NEWCO_GH_TOKEN\""),
        "{toml}"
    );
    // An identical existing binding plans zero changes: the real run no-ops.
    fs::write(root.join("locus").join("bindings").join("newco.toml"), toml).unwrap();
    let p = plan(root, &args);
    assert_eq!(p["changes"], json!([]), "{p}");
}

// ----------------------------------------------------------------- adapter

// A real (non-weak) ed25519 verifying key; all-zero keys are refused.
const TRUST_PUB_B64: &str = "WfyyYiwnZ2sJW/LTXiD7O2EuPPzlVE4PtQl5HUpACM0=";

#[test]
fn adapter_trust_add_plans_the_key_file_and_marks_replaces() {
    let temp = fixture();
    let root = temp.path();

    let p = plan(
        root,
        &[
            "adapter",
            "trust",
            "add",
            "--id",
            "root",
            "--ed25519-pub",
            TRUST_PUB_B64,
        ],
    );
    assert_eq!(p["command"], "locus adapter trust add --id root");
    assert_eq!(actions(&p), ["create"]);
    assert!(targets(&p)[0].ends_with("adapter-keys.toml"));
    assert_eq!(p["id"], "root");
    assert_eq!(p["replaced"], false);
}

#[test]
fn adapter_trust_add_rejects_bad_key_ids_and_bad_keys() {
    let temp = fixture();
    let root = temp.path();
    for (id, needle) in [("has:colon", "must not contain"), ("", "non-empty")] {
        let err = plan_err(
            root,
            &[
                "adapter",
                "trust",
                "add",
                "--id",
                id,
                "--ed25519-pub",
                TRUST_PUB_B64,
            ],
        );
        assert!(err.contains(needle), "{id:?}: {err}");
    }
    let err = plan_err(
        root,
        &[
            "adapter",
            "trust",
            "add",
            "--id",
            "root",
            "--ed25519-pub",
            "not-base64!!",
        ],
    );
    assert!(err.contains("trust key"), "{err}");
}

#[test]
fn adapter_registry_index_add_and_remove_plan_the_indexes_file() {
    let temp = fixture();
    let root = temp.path();
    let url = "https://idx.example.com/index.json";

    let p = plan(
        root,
        &["adapter", "registry", "index", "add", url, "--name", "corp"],
    );
    assert_eq!(p["command"], "locus adapter registry index");
    assert_eq!(actions(&p), ["create"]);
    assert!(targets(&p)[0].ends_with("adapter-indexes.toml"), "{p}");
    assert_eq!(p["name"], "corp");
    assert_eq!(p["url"], url);
    assert!(notes(&p).iter().any(|n| n.contains("does not fetch")));

    // Removing an unregistered name notes a no-op instead of planning a write.
    let p = plan(root, &["adapter", "registry", "index", "remove", "corp"]);
    assert_eq!(p["changes"], json!([]), "{p}");
    assert!(
        notes(&p).iter().any(|n| n.contains("nothing to remove")),
        "{p}"
    );
}

#[test]
fn adapter_install_without_indexes_refuses_like_the_real_command() {
    let temp = fixture();
    let root = temp.path();
    // No index sources configured: the plan fails closed just as the real
    // install does (the happy-path write is pinned in onboard_marketplace).
    let err = plan_err(root, &["adapter", "install", "acme-kit"]);
    assert!(err.contains("index"), "{err}");
}

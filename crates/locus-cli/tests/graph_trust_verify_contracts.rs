//! Real-run behavior contracts for three user-facing commands that only had
//! `--dry-run` / smoke coverage:
//!
//! - `locus graph export|import` — encrypted share of bindings + workspace
//!   templates: round trip, skip-vs-`--force`, wrong passphrase, no leaks.
//! - `locus adapter trust add|list` — the signing trust store: operator-only
//!   writes, replace-by-id, redacted listings, env overlay.
//! - `locus verify claim` — heuristic claim grounding with and without a pin.
//!
//! Each case uses its own temporary `LOCUS_HOME` + `HOME`. Control
//! capabilities are read in-process and never printed.

use serde_json::Value;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::process::{Command, Output};

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;
use common::{stderr, stdout};

const PASS: &str = "correct horse battery staple";
const SECRET_REF_NAME: &str = "ALPHA_GRAPH_TOKEN";

struct Env {
    root: tempfile::TempDir,
    cap: String,
}

impl Env {
    /// `init` (optionally with the sample bindings) and keep its capability.
    fn new(samples: bool) -> Self {
        let mut env = Self {
            root: tempfile::tempdir().unwrap(),
            cap: String::new(),
        };
        std::fs::create_dir_all(env.cwd()).unwrap();
        let out = env.run_with(
            None,
            &[],
            if samples {
                &["init", "--with-samples"]
            } else {
                &["init"]
            },
        );
        assert!(out.status.success(), "init: {}", stderr(&out));
        env.cap = common::read_cap(env.home()).trim().to_string();
        env
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("locus")
    }

    fn cwd(&self) -> PathBuf {
        self.root.path().join("work")
    }

    fn run_with(&self, cap: Option<&str>, extra: &[(&str, &str)], args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_locus"));
        cmd.args(args)
            .env("LOCUS_HOME", self.home())
            .env("HOME", self.root.path())
            .env("NO_COLOR", "1")
            .env_remove("LOCUS_SESSION_ID")
            .env_remove("LOCUS_CONTROL_CAPABILITY")
            .env_remove("LOCUS_GRAPH_PASSPHRASE")
            .env_remove("LOCUS_ADAPTER_TRUST_KEYS")
            .env_remove("LOCUS_NON_INTERACTIVE")
            .current_dir(self.cwd());
        if let Some(cap) = cap {
            cmd.env("LOCUS_CONTROL_CAPABILITY", cap);
        }
        for (k, v) in extra {
            cmd.env(k, v);
        }
        cmd.output().expect("locus binary runs")
    }

    /// Run as the operator (control capability present).
    fn run(&self, args: &[&str]) -> Output {
        self.run_with(Some(&self.cap), &[], args)
    }

    fn run_pass(&self, pass: &str, args: &[&str]) -> Output {
        self.run_with(Some(&self.cap), &[("LOCUS_GRAPH_PASSPHRASE", pass)], args)
    }

    fn json_ok(&self, out: &Output) -> Value {
        assert!(out.status.success(), "{}", stderr(out));
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {}", stdout(out)))
    }

    fn add_binding(&self, alias: &str, cred_env: &str) {
        let out = self.run(&[
            "binding",
            "add",
            alias,
            "--tenant",
            &format!("{alias}-corp"),
            "--provider",
            "github",
            "--account",
            "acct",
            "--credential-ref",
            &format!("env:{cred_env}"),
            "--non-interactive",
        ]);
        assert!(
            out.status.success(),
            "binding add {alias}: {}",
            stderr(&out)
        );
    }

    fn binding_file(&self, alias: &str) -> PathBuf {
        self.home().join("bindings").join(format!("{alias}.toml"))
    }

    fn workspace_file(&self, name: &str) -> PathBuf {
        self.home().join("workspaces").join(format!("{name}.toml"))
    }

    fn write_workspace(&self, name: &str, default_binding: &str) {
        std::fs::create_dir_all(self.home().join("workspaces")).unwrap();
        std::fs::write(
            self.workspace_file(name),
            format!("version = 1\ndefault_binding = \"{default_binding}\"\nallowed_bindings = [\"{default_binding}\"]\n"),
        )
        .unwrap();
    }
}

fn strs(v: &Value) -> Vec<&str> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect()
}

// ─────────────────────────────────────────────────────────────── graph

fn two_binding_source() -> Env {
    let src = Env::new(false);
    src.add_binding("alpha", SECRET_REF_NAME);
    src.add_binding("beta", "BETA_GRAPH_TOKEN");
    src.write_workspace("alpha-ws", "alpha");
    src.write_workspace("beta-ws", "beta");
    src
}

#[test]
fn graph_round_trips_through_an_opaque_file_and_import_never_clobbers_without_force() {
    let src = two_binding_source();
    let file = src.cwd().join("team.locusgraph");
    let out = src.run_pass(
        PASS,
        &["--json", "graph", "export", "--out", file.to_str().unwrap()],
    );
    let exported = src.json_ok(&out);
    assert_eq!(
        strs(&exported["binding_aliases"]),
        ["alpha", "beta"],
        "{exported}"
    );
    assert_eq!(
        strs(&exported["workspace_names"]),
        ["alpha-ws", "beta-ws"],
        "{exported}"
    );

    // The share file is ciphertext: no alias, tenant, credential ref or passphrase.
    let bytes = std::fs::read(&file).unwrap();
    assert!(bytes.starts_with(b"LOCUSGRAPH1"));
    let blob = String::from_utf8_lossy(&bytes);
    for needle in ["alpha", "beta", SECRET_REF_NAME, "github", "acct", PASS] {
        assert!(!blob.contains(needle), "export leaked `{needle}`");
    }
    assert!(!stdout(&out).contains(PASS) && !stderr(&out).contains(PASS));

    // A fresh home receives everything, CredentialRefs intact, no secret values.
    let dst = Env::new(false);
    let imported =
        dst.json_ok(&dst.run_pass(PASS, &["--json", "graph", "import", file.to_str().unwrap()]));
    assert_eq!(
        strs(&imported["bindings_imported"]),
        ["alpha", "beta"],
        "{imported}"
    );
    assert_eq!(
        strs(&imported["workspaces_imported"]),
        ["alpha-ws", "beta-ws"],
        "{imported}"
    );
    assert!(strs(&imported["bindings_skipped"]).is_empty());
    let alpha = std::fs::read_to_string(dst.binding_file("alpha")).unwrap();
    assert!(alpha.contains(&format!("env:{SECRET_REF_NAME}")), "{alpha}");
    assert!(dst.workspace_file("beta-ws").is_file());
    let listed = dst.json_ok(&dst.run(&["--json", "graph", "list"]));
    assert_eq!(listed.as_array().unwrap().len(), 4, "{listed}");

    // Re-import skips existing entries and keeps the local edits…
    std::fs::write(dst.binding_file("alpha"), format!("{alpha}# local edit\n")).unwrap();
    let again =
        dst.json_ok(&dst.run_pass(PASS, &["--json", "graph", "import", file.to_str().unwrap()]));
    assert_eq!(
        strs(&again["bindings_skipped"]),
        ["alpha", "beta"],
        "{again}"
    );
    assert!(strs(&again["bindings_imported"]).is_empty());
    assert!(std::fs::read_to_string(dst.binding_file("alpha"))
        .unwrap()
        .contains("# local edit"));
    // …and `--force` is the only way to overwrite them.
    let forced = dst.json_ok(&dst.run_pass(
        PASS,
        &[
            "--json",
            "graph",
            "import",
            "--force",
            file.to_str().unwrap(),
        ],
    ));
    assert_eq!(
        strs(&forced["bindings_imported"]),
        ["alpha", "beta"],
        "{forced}"
    );
    assert!(!std::fs::read_to_string(dst.binding_file("alpha"))
        .unwrap()
        .contains("# local edit"));
}

#[test]
fn graph_export_selection_takes_only_named_bindings_and_their_workspaces() {
    let src = two_binding_source();
    let file = src.cwd().join("alpha-only.locusgraph");
    let out = src.run_pass(
        PASS,
        &[
            "--json",
            "graph",
            "export",
            "--bindings",
            "alpha",
            "--out",
            file.to_str().unwrap(),
        ],
    );
    let exported = src.json_ok(&out);
    assert_eq!(strs(&exported["binding_aliases"]), ["alpha"], "{exported}");
    assert_eq!(
        strs(&exported["workspace_names"]),
        ["alpha-ws"],
        "{exported}"
    );

    // Unknown alias fails without writing a file.
    let missing = src.cwd().join("nope.locusgraph");
    let out = src.run_pass(
        PASS,
        &[
            "graph",
            "export",
            "--bindings",
            "ghost",
            "--out",
            missing.to_str().unwrap(),
        ],
    );
    assert!(!out.status.success());
    assert!(!missing.exists(), "failed export must not leave a file");
}

#[test]
fn graph_import_dry_run_previews_the_real_import_and_writes_nothing() {
    let src = two_binding_source();
    let file = src.cwd().join("team.locusgraph");
    let out = src.run_pass(PASS, &["graph", "export", "--out", file.to_str().unwrap()]);
    assert!(out.status.success(), "{}", stderr(&out));
    let path = file.to_str().unwrap();

    let dst = Env::new(false);
    let ls = |dir: &str| -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dst.home().join(dir))
            .map(|d| {
                d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    };
    let (bindings_before, workspaces_before) = (ls("bindings"), ls("workspaces"));

    // Preview into an empty store: everything would be created, nothing is.
    let plan = dst.json_ok(&dst.run_pass(PASS, &["--dry-run", "--json", "graph", "import", path]));
    assert_eq!(plan["schema"], "locus.plan.v1", "{plan}");
    assert_eq!(plan["dry_run"], true, "{plan}");
    assert_eq!(
        strs(&plan["bindings_imported"]),
        ["alpha", "beta"],
        "{plan}"
    );
    assert_eq!(
        strs(&plan["workspaces_imported"]),
        ["alpha-ws", "beta-ws"],
        "{plan}"
    );
    assert!(strs(&plan["bindings_skipped"]).is_empty(), "{plan}");
    assert_eq!(plan["changes"].as_array().unwrap().len(), 4, "{plan}");
    assert_eq!(
        (ls("bindings"), ls("workspaces")),
        (bindings_before, workspaces_before)
    );

    // After a real import the same preview reports skips (and says how to
    // overwrite) unless `--force`, and still leaves local edits untouched.
    dst.json_ok(&dst.run_pass(PASS, &["--json", "graph", "import", path]));
    let edited = format!(
        "{}# local edit\n",
        std::fs::read_to_string(dst.binding_file("alpha")).unwrap()
    );
    std::fs::write(dst.binding_file("alpha"), &edited).unwrap();
    let skip = dst.json_ok(&dst.run_pass(PASS, &["--dry-run", "--json", "graph", "import", path]));
    assert_eq!(strs(&skip["bindings_skipped"]), ["alpha", "beta"], "{skip}");
    assert!(strs(&skip["bindings_imported"]).is_empty(), "{skip}");
    assert!(skip["changes"].as_array().unwrap().is_empty(), "{skip}");
    assert!(skip.to_string().contains("--force"), "{skip}");
    let forced = dst.json_ok(&dst.run_pass(
        PASS,
        &["--dry-run", "--json", "graph", "import", "--force", path],
    ));
    assert_eq!(
        strs(&forced["bindings_imported"]),
        ["alpha", "beta"],
        "{forced}"
    );
    assert_eq!(
        std::fs::read_to_string(dst.binding_file("alpha")).unwrap(),
        edited
    );

    // A wrong passphrase fails the preview exactly like the real run.
    let bad = dst.run_pass(
        "wrong passphrase",
        &["--dry-run", "--json", "graph", "import", path],
    );
    assert_eq!(bad.status.code(), Some(1), "{}", stderr(&bad));
    assert!(
        stderr(&bad).contains("wrong passphrase"),
        "{}",
        stderr(&bad)
    );
}

#[test]
fn graph_import_fails_closed_and_writes_nothing() {
    let src = two_binding_source();
    let file = src.cwd().join("team.locusgraph");
    let out = src.run_pass(PASS, &["graph", "export", "--out", file.to_str().unwrap()]);
    assert!(out.status.success(), "{}", stderr(&out));
    let not_graph = src.cwd().join("notes.txt");
    std::fs::write(&not_graph, "hello").unwrap();

    let dst = Env::new(false);
    let bindings_before = std::fs::read_dir(dst.home().join("bindings"))
        .map(|d| d.count())
        .unwrap_or(0);
    let cases: Vec<(Output, &str)> = vec![
        (
            dst.run_pass(
                "wrong passphrase",
                &["graph", "import", file.to_str().unwrap()],
            ),
            "wrong passphrase",
        ),
        (
            dst.run_pass(PASS, &["graph", "import", not_graph.to_str().unwrap()]),
            "LOCUSGRAPH1",
        ),
        (
            dst.run_pass(PASS, &["graph", "import", "/nonexistent/x.locusgraph"]),
            "cannot read graph file",
        ),
        // Non-interactive with no passphrase never prompts.
        (
            dst.run(&["graph", "import", file.to_str().unwrap()]),
            "LOCUS_GRAPH_PASSPHRASE",
        ),
        // Without the operator capability the import is refused outright.
        (
            dst.run_with(
                None,
                &[("LOCUS_GRAPH_PASSPHRASE", PASS)],
                &["graph", "import", file.to_str().unwrap()],
            ),
            "LOCUS_CONTROL_CAPABILITY",
        ),
    ];
    for (out, needle) in cases {
        assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
        assert!(
            stderr(&out).contains(needle),
            "expected `{needle}` in: {}",
            stderr(&out)
        );
        assert!(!stderr(&out).contains(PASS) && !stdout(&out).contains(PASS));
    }
    let bindings_after = std::fs::read_dir(dst.home().join("bindings"))
        .map(|d| d.count())
        .unwrap_or(0);
    assert_eq!(
        bindings_before, bindings_after,
        "a refused import wrote bindings"
    );
}

// ─────────────────────────────────────────────────────────── adapter trust

// RFC 8032 test vectors 1 and 2 (public keys only).
const KEY_ONE: &str = "11qYAYKxCrfVS/7TyWQHOg7hcvPaoiMlrwIaaPcHURo=";
const KEY_TWO: &str = "PUAXw+hDiVqStwqnTRt+vJyYLM8uxJaMwM1V8Sr0Zgw=";
const HMAC_SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn trust_list(env: &Env, extra: &[(&str, &str)]) -> Vec<Value> {
    let out = env.run_with(
        Some(&env.cap),
        extra,
        &["--json", "adapter", "trust", "list"],
    );
    let v = env.json_ok(&out);
    assert!(
        !stdout(&out).contains(HMAC_SECRET),
        "trust list must never print HMAC secrets"
    );
    v["keys"].as_array().unwrap().clone()
}

#[test]
fn trust_add_is_operator_only_replaces_by_id_and_stores_owner_only() {
    let env = Env::new(false);
    assert!(trust_list(&env, &[]).is_empty());

    // Without the control capability the trust store cannot be widened.
    let denied = env.run_with(
        None,
        &[],
        &[
            "adapter",
            "trust",
            "add",
            "--id",
            "root",
            "--ed25519-pub",
            KEY_ONE,
        ],
    );
    assert_eq!(denied.status.code(), Some(1), "{}", stderr(&denied));
    assert!(
        stderr(&denied).contains("LOCUS_CONTROL_CAPABILITY"),
        "{}",
        stderr(&denied)
    );
    assert!(
        trust_list(&env, &[]).is_empty(),
        "denied add must not pin a key"
    );

    let added = env.json_ok(&env.run(&[
        "--json",
        "adapter",
        "trust",
        "add",
        "--id",
        "root",
        "--ed25519-pub",
        KEY_ONE,
    ]));
    assert_eq!(
        (added["ok"].as_bool(), added["replaced"].as_bool()),
        (Some(true), Some(false)),
        "{added}"
    );
    let keys = trust_list(&env, &[]);
    assert_eq!(
        (
            keys[0]["id"].as_str(),
            keys[0]["material"].as_str(),
            keys[0]["origin"].as_str()
        ),
        (Some("root"), Some(KEY_ONE), Some("file"))
    );

    // Same id (any case) replaces rather than duplicates.
    let again = env.json_ok(&env.run(&[
        "--json",
        "adapter",
        "trust",
        "add",
        "--id",
        "ROOT",
        "--ed25519-pub",
        KEY_TWO,
    ]));
    assert_eq!(again["replaced"], true, "{again}");
    let keys = trust_list(&env, &[]);
    assert_eq!(keys.len(), 1, "{keys:?}");
    assert_eq!(keys[0]["material"], KEY_TWO);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = Path::new(added["path"].as_str().unwrap());
        assert_eq!(
            std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn trust_add_rejects_bad_ids_and_keys_without_touching_the_store() {
    let env = Env::new(false);
    for (id, key) in [
        ("has:colon", KEY_ONE),
        ("a,b", KEY_ONE),
        ("root", "not-base64!!"),
        ("root", "AAAA"), // valid base64, wrong length for ed25519
    ] {
        let out = env.run(&["adapter", "trust", "add", "--id", id, "--ed25519-pub", key]);
        assert_eq!(out.status.code(), Some(1), "id={id} key={key}");
    }
    assert!(trust_list(&env, &[]).is_empty());
    assert!(!locus_core::adapter_trust_keys_path(&env.home()).exists());
}

#[test]
fn trust_env_overlay_wins_by_id_and_hmac_secrets_stay_redacted() {
    let env = Env::new(false);
    env.json_ok(&env.run(&[
        "--json",
        "adapter",
        "trust",
        "add",
        "--id",
        "root",
        "--ed25519-pub",
        KEY_ONE,
    ]));
    let overlay = format!("root:ed25519:{KEY_TWO};ci:hmac-sha256:{HMAC_SECRET}");
    let keys = trust_list(&env, &[("LOCUS_ADAPTER_TRUST_KEYS", &overlay)]);
    let by_id = |id: &str| {
        keys.iter()
            .find(|k| k["id"] == id)
            .unwrap_or_else(|| panic!("{id} missing: {keys:?}"))
    };
    assert_eq!(by_id("root")["material"], KEY_TWO);
    assert_eq!(by_id("root")["origin"], "env");
    assert_eq!(by_id("ci")["scheme"], "hmac-sha256");
    assert!(!by_id("ci")["material"]
        .as_str()
        .unwrap()
        .contains(HMAC_SECRET));

    // The overlay is not persisted: the file still holds the original key.
    let on_disk =
        std::fs::read_to_string(locus_core::adapter_trust_keys_path(&env.home())).unwrap();
    assert!(
        on_disk.contains(KEY_ONE) && !on_disk.contains(KEY_TWO) && !on_disk.contains(HMAC_SECRET)
    );

    // A malformed overlay is an error, not a silently empty trust set.
    let out = env.run_with(
        Some(&env.cap),
        &[("LOCUS_ADAPTER_TRUST_KEYS", "garbage")],
        &["--json", "adapter", "trust", "list"],
    );
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
}

// ───────────────────────────────────────────────────────────── verify claim

fn claim(env: &Env, text: &str) -> Value {
    let out = env.run(&["--json", "verify", "claim", "--text", text]);
    env.json_ok(&out)
}

#[test]
fn verify_claim_flags_unverifiable_facts_and_grounds_identity_claims_in_the_pin() {
    let env = Env::new(true);

    // Factual / absolute claims always ask for a tool, pinned or not.
    for (text, signal) in [
        ("latency dropped 40% after the deploy", "percentage"),
        ("see https://example.com/status for details", "url"),
        ("we run v1.4.2 in prod", "version"),
        ("the nightly job never fails", "absolute_language"),
    ] {
        let v = claim(&env, text);
        assert_eq!(
            (v["confidence"].as_str(), v["needs_tool"].as_bool()),
            (Some("low"), Some(true)),
            "{text}: {v}"
        );
        assert!(strs(&v["signals"]).contains(&signal), "{text}: {v}");
        assert_eq!(v["claim"], text);
    }
    // A plain qualitative claim is neither blocked nor blessed.
    let v = claim(&env, "the docs read well");
    assert_eq!(
        (v["confidence"].as_str(), v["needs_tool"].as_bool()),
        (Some("unknown"), Some(false)),
        "{v}"
    );

    // Identity language with no pin cannot be grounded.
    let v = claim(&env, "I am acting as acme");
    assert_eq!(
        (v["confidence"].as_str(), v["needs_tool"].as_bool()),
        (Some("low"), Some(true)),
        "{v}"
    );
    assert!(v.get("grounding").is_none(), "{v}");

    // With a healthy pin the same claim is grounded in whoami (alias/tenant only).
    let enter = env.run(&["enter", "personal", "--force"]);
    assert!(enter.status.success(), "enter: {}", stderr(&enter));
    let v = claim(&env, "I am acting as personal");
    assert_eq!(
        (v["confidence"].as_str(), v["needs_tool"].as_bool()),
        (Some("medium"), Some(false)),
        "{v}"
    );
    assert_eq!(v["grounding"]["kind"], "whoami");
    assert_eq!(v["grounding"]["binding_alias"], "personal");
    assert_eq!(v["grounding"]["seal_ok"], true);
    assert!(!v.to_string().contains(&env.cap));

    // A numeric identity claim stays low: facts outrank the pin.
    let v = claim(&env, "acting as personal on 300 accounts");
    assert_eq!(v["confidence"], "low", "{v}");
    assert_eq!(v["grounding"]["binding_alias"], "personal");

    // Every claim is audited once: unpinned ones by a direct append (no
    // broker), pinned ones through the live broker. Same operator record.
    let audit = std::fs::read_to_string(env.home().join("audit").join("events.jsonl")).unwrap();
    let claims: Vec<Value> = audit
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|r| r["op"] == "verify.claim")
        .collect();
    let bindings: Vec<&str> = claims
        .iter()
        .map(|r| r["binding"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(
        bindings,
        ["-", "-", "-", "-", "-", "-", "personal", "personal"],
        "{claims:?}"
    );
    for r in &claims {
        assert!(r.get("source").is_none(), "operator record: {r}");
        assert!(r["detail"]["confidence"].is_string(), "{r}");
    }
}

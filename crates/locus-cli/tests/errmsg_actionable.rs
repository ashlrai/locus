//! User-visible errors name what happened, why, and the exact command to fix it.
//! Stack traces are suppressed by default (even with `RUST_BACKTRACE=1`) and
//! shown only under `--debug`.
#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;

use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output};

const CAP: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn run_locus(
    home: &Path,
    cwd: &Path,
    cap: Option<&str>,
    extra_env: &[(&str, &str)],
    args: &[&str],
) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_locus"));
    cmd.args(args)
        .env("LOCUS_HOME", home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("NO_COLOR", "1")
        .env("SHELL", "/bin/zsh")
        .env_remove("LOCUS_CONTROL_CAPABILITY")
        .env_remove("LOCUS_SESSION_ID")
        .env_remove("LOCUS_GRAPH_PASSPHRASE")
        .env_remove("RUST_BACKTRACE")
        .env_remove("RUST_LIB_BACKTRACE")
        .current_dir(cwd);
    if let Some(c) = cap {
        cmd.env("LOCUS_CONTROL_CAPABILITY", c);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("locus binary runs")
}

fn assert_no_backtrace(text: &str) {
    assert!(
        !text.contains("Stack backtrace:") && !text.contains("stack backtrace"),
        "unexpected stack trace in default error output:\n{text}"
    );
}

fn init_samples(home: &Path, cwd: &Path) -> String {
    let out = run_locus(home, cwd, None, &[], &["init", "--with-samples"]);
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    common::read_cap(home).trim().to_string()
}

fn stderr_str(out: &Output) -> String {
    assert!(!out.status.success(), "expected failure, got {out:?}");
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_no_backtrace(&err);
    err
}

#[test]
fn default_errors_omit_stack_traces_even_with_rust_backtrace_and_debug_enables_them() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();

    // Default without RUST_BACKTRACE: no stack trace.
    let plain = run_locus(home.path(), cwd.path(), None, &[], &["whoami"]);
    assert!(!plain.status.success());
    let plain_err = String::from_utf8_lossy(&plain.stderr);
    assert_no_backtrace(&plain_err);

    // Default WITH RUST_BACKTRACE=1 / full: still no stack trace.
    for val in ["1", "full"] {
        let out = run_locus(
            home.path(),
            cwd.path(),
            None,
            &[("RUST_BACKTRACE", val)],
            &["whoami"],
        );
        assert!(!out.status.success());
        assert_no_backtrace(&String::from_utf8_lossy(&out.stderr));
    }

    // With --debug (before or after subcommand), even with RUST_BACKTRACE=0:
    // full diagnostic backtrace is printed to stderr.
    for args in [&["--debug", "whoami"][..], &["whoami", "--debug"][..]] {
        let out = run_locus(
            home.path(),
            cwd.path(),
            None,
            &[("RUST_BACKTRACE", "0")],
            args,
        );
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("no active pin") && err.contains("Stack backtrace:"),
            "{args:?}: expected error + Stack backtrace under --debug:\n{err}"
        );
    }

    // --json without --debug: valid JSON, no `debug` field, no stack trace even with RUST_BACKTRACE=1.
    let json_default = run_locus(
        home.path(),
        cwd.path(),
        None,
        &[("RUST_BACKTRACE", "1")],
        &["--json", "whoami"],
    );
    assert!(!json_default.status.success());
    assert_eq!(json_default.stdout, json_default.stderr);
    let doc: Value = serde_json::from_slice(&json_default.stderr).expect("valid JSON");
    assert!(doc.get("debug").is_none(), "{doc}");
    assert_no_backtrace(&String::from_utf8_lossy(&json_default.stderr));

    // --json --debug: valid JSON on both streams with `debug` carrying the stack backtrace.
    let json_debug = run_locus(
        home.path(),
        cwd.path(),
        None,
        &[("RUST_BACKTRACE", "0")],
        &["--json", "--debug", "whoami"],
    );
    assert!(!json_debug.status.success());
    assert_eq!(json_debug.stdout, json_debug.stderr);
    let doc: Value = serde_json::from_slice(&json_debug.stderr).expect("valid JSON");
    assert_eq!(doc["schema"], "locus.error.v1");
    assert_eq!(doc["ok"], false);
    assert!(
        doc["debug"]
            .as_str()
            .is_some_and(|d| d.contains("Stack backtrace:")),
        "{doc}"
    );
}

#[test]
fn binding_rm_without_yes_names_the_exact_command() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        None,
        &[],
        &["binding", "rm", "foo"],
    ));
    assert!(err.contains("re-run `locus binding rm foo --yes`"), "{err}");
    assert!(err.contains("`locus binding show foo`"), "{err}");
}

#[test]
fn serve_port_zero_and_corrupt_onboard_plan_name_exact_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    for (args, want) in [
        (&["serve", "--port", "0"][..], "`locus serve --port 8750`"),
        (
            &["serve", "--swarm", "g.json", "--port", "0"][..],
            "`locus serve --swarm <graph.json> --port 8750`",
        ),
    ] {
        let err = stderr_str(&run_locus(home.path(), cwd.path(), None, &[], args));
        assert!(err.contains("--port 0 is not allowed"), "{args:?}: {err}");
        assert!(err.contains(want), "{args:?}: {err}");
    }

    let cap = init_samples(home.path(), cwd.path());
    let plan = home.path().join("onboard-plan.json");
    std::fs::write(&plan, "{ truncated").unwrap();
    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["onboard", "--yes"],
    ));
    assert!(err.contains("is not valid JSON"), "{err}");
    assert!(
        err.contains(&plan.display().to_string())
            || plan
                .canonicalize()
                .is_ok_and(|p| err.contains(&p.display().to_string())),
        "{err}"
    );
    assert!(err.contains("`locus onboard --reset`"), "{err}");
}

/// Every saved draft is checked before the first binding is written: a bad
/// later draft must not leave the plan half applied.
#[test]
fn onboard_apply_with_one_bad_draft_writes_no_binding_at_all() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());
    let draft = |alias: &str, tenant: &str| {
        serde_json::json!({
            "alias": alias, "tenant": tenant, "provider": "github",
            "account": "acme", "credential_ref": "env:ACME_GH_TOKEN"
        })
    };
    std::fs::write(
        home.path().join("onboard-plan.json"),
        serde_json::json!({
            "version": 1,
            "bindings": [draft("onboard-first", "acme-corp"), draft("onboard-second", "")]
        })
        .to_string(),
    )
    .unwrap();

    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["onboard", "--yes"],
    ));
    for alias in ["onboard-first", "onboard-second"] {
        assert!(
            !home
                .path()
                .join("bindings")
                .join(format!("{alias}.toml"))
                .exists(),
            "{alias} was written by a refused apply"
        );
    }
    assert!(err.contains("empty tenant"), "{err}");
    assert!(err.contains("`locus onboard --reset`"), "{err}");
}

#[test]
fn not_pinned_names_what_why_and_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let err = stderr_str(&run_locus(home.path(), cwd.path(), None, &[], &["whoami"]));
    assert!(err.contains("no active pin"), "{err}");
    assert!(err.contains("no binding is pinned"), "{err}");
    assert!(err.contains("`locus enter <alias>`"), "{err}");
    assert!(err.contains("`locus binding list`"), "{err}");
    assert!(err.contains("`locus quickstart`"), "{err}");

    // exec says the same once, not "need active pin for exec: no active pin: ...".
    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        None,
        &[],
        &["exec", "--", "true"],
    ));
    assert!(err.starts_with("error: no active pin"), "{err}");
    assert!(!err.contains("need active pin"), "{err}");
    assert!(err.contains("`locus enter <alias>`"), "{err}");
}

#[test]
fn binding_not_found_names_known_aliases_and_exact_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();

    // Empty store.
    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        None,
        &[],
        &["binding", "show", "acme"],
    ));
    assert!(err.contains("binding not found: acme"), "{err}");
    assert!(err.contains("no bindings exist yet"), "{err}");
    assert!(err.contains("`locus init --with-samples`"), "{err}");
    assert!(err.contains("`locus binding add acme`"), "{err}");

    // Populated store with typo suggestion + ci mint wiring.
    let cap = init_samples(home.path(), cwd.path());
    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["enter", "personol"],
    ));
    assert!(err.contains("binding not found: personol"), "{err}");
    assert!(err.contains("did you mean `personal`?"), "{err}");
    assert!(err.contains("`locus binding list`"), "{err}");
    assert!(err.contains("`locus binding add personol`"), "{err}");

    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["ci", "mint", "-b", "personol"],
    ));
    assert!(err.contains("did you mean `personal`?"), "{err}");
    assert!(err.contains("`locus binding list`"), "{err}");
}

#[test]
fn bare_enter_without_workspace_default_names_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());

    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["enter"],
    ));
    assert!(err.contains("no binding specified"), "{err}");
    assert!(err.contains("`locus enter <alias>`"), "{err}");
    assert!(err.contains("`locus binding list`"), "{err}");
    assert!(err.contains("`locus workspace --default <alias>`"), "{err}");
}

#[test]
fn empty_and_malformed_control_capability_name_exact_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();

    let empty = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(""),
        &[],
        &["enter", "personal"],
    ));
    assert!(
        empty.contains("LOCUS_CONTROL_CAPABILITY is empty"),
        "{empty}"
    );
    assert!(empty.contains("eval \"$(locus hook zsh)\""), "{empty}");
    assert!(empty.contains("`locus capability status`"), "{empty}");

    let malformed = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some("NOT-HEX"),
        &[],
        &["enter", "personal"],
    ));
    assert!(
        malformed.contains("control capability is malformed"),
        "{malformed}"
    );
    assert!(malformed.contains("64 lowercase hex chars"), "{malformed}");
    assert!(
        malformed.contains("`locus capability status`"),
        "{malformed}"
    );
    assert!(
        malformed.contains("eval \"$(locus hook zsh)\""),
        "{malformed}"
    );
}

#[test]
fn live_broker_refusing_this_shell_capability_names_the_mismatch_not_a_re_enter_loop() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    // init starts the authority broker with the persisted capability.
    let cap = init_samples(home.path(), cwd.path());
    assert_ne!(cap, CAP);

    // A shell holding a different capability is refused by that live broker
    // (no pin yet, so this is the broker start path, not pin teardown).
    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(CAP),
        &[("LOCUS_AUTHORITY_BROKER_START_TIMEOUT_MS", "500")],
        &["enter", "personal"],
    ));
    assert!(
        err.contains("is running but refused this shell's control capability"),
        "{err}"
    );
    assert!(
        err.contains("does not match the persisted one") && err.contains("control_capability"),
        "{err}"
    );
    assert!(err.contains("eval \"$(locus hook zsh)\""), "{err}");
    // Not the old false claim that no broker exists.
    assert!(!err.contains("no supervised broker owns"), "{err}");
}

#[test]
fn capability_persist_without_env_names_exact_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let _cap = init_samples(home.path(), cwd.path());

    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        None,
        &[],
        &["capability", "persist", "--dry-run"],
    ));
    assert!(err.contains("cannot persist control capability"), "{err}");
    assert!(err.contains("`locus init`"), "{err}");
    assert!(err.contains("`locus capability status`"), "{err}");
}

#[test]
fn binding_add_missing_flags_and_invalid_credential_ref_are_actionable() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();

    let missing = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(CAP),
        &[],
        &["binding", "add", "--non-interactive"],
    ));
    assert!(missing.contains("cannot add binding"), "{missing}");
    assert!(missing.contains("non-interactive"), "{missing}");
    assert!(
        missing.contains("`locus binding add <alias> --tenant <tenant>"),
        "{missing}"
    );
    assert!(missing.contains("--credential-ref env:VAR"), "{missing}");

    let raw_secret = "sk_live_synthetic_canary_never_echo";
    let bad_ref = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(CAP),
        &[],
        &[
            "binding",
            "add",
            "acme",
            "--tenant",
            "acme",
            "--provider",
            "github",
            "--account",
            "acct",
            "--credential-ref",
            raw_secret,
            "--non-interactive",
        ],
    ));
    assert!(bad_ref.contains("invalid credential_ref"), "{bad_ref}");
    assert!(bad_ref.contains("never raw tokens"), "{bad_ref}");
    assert!(
        bad_ref.contains("--credential-ref env:GH_TOKEN"),
        "{bad_ref}"
    );
    assert!(!bad_ref.contains(raw_secret), "must not echo raw token");
}

#[test]
fn workspace_conflict_and_malformed_policy_name_exact_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());

    let first = run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["workspace", "--default", "personal"],
    );
    assert!(first.status.success());

    let conflict = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["workspace", "--default", "acme"],
    ));
    assert!(
        conflict.contains("refusing to overwrite existing workspace policy"),
        "{conflict}"
    );
    assert!(conflict.contains("nothing was written"), "{conflict}");
    assert!(
        conflict.contains("`locus workspace --default acme --force`"),
        "{conflict}"
    );

    std::fs::write(cwd.path().join(".locus.toml"), "default_binding = [broken").unwrap();
    let malformed = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["enter", "personal"],
    ));
    assert!(
        malformed.contains("workspace policy malformed"),
        "{malformed}"
    );
    // One line naming the position, without toml's source excerpt.
    assert!(
        malformed.contains(": TOML parse error at line 1, column "),
        "{malformed}"
    );
    assert!(!malformed.contains(": toml: "), "{malformed}");
    assert!(!malformed.contains("[broken"), "{malformed}");
    assert_eq!(malformed.trim_end().lines().count(), 1, "{malformed}");
    assert!(malformed.contains("Locus fails closed"), "{malformed}");
    assert!(
        malformed.contains("`locus workspace --default <alias> --force`"),
        "{malformed}"
    );
}

#[test]
fn malformed_binding_toml_fails_closed_with_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let _cap = init_samples(home.path(), cwd.path());

    std::fs::write(
        home.path().join("bindings/broken.toml"),
        "alias = \"broken\"\nproviders = [unterminated",
    )
    .unwrap();
    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        None,
        &[],
        &["binding", "show", "broken"],
    ));
    assert!(err.contains("binding 'broken' is malformed"), "{err}");
    assert!(err.contains("`locus doctor`"), "{err}");
    assert!(err.contains("`locus binding add broken --force`"), "{err}");
}

#[test]
fn agent_setup_hook_and_setup_client_errors_name_exact_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();

    let no_intent = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        None,
        &[],
        &["agent", "setup"],
    ));
    assert!(
        no_intent.contains("refused to modify AI client configs"),
        "{no_intent}"
    );
    assert!(
        no_intent.contains("`locus agent setup --dry-run`"),
        "{no_intent}"
    );
    assert!(
        no_intent.contains("`locus agent setup --apply`"),
        "{no_intent}"
    );

    let bad_shell = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        None,
        &[],
        &["hook", "tcsh"],
    ));
    assert!(
        bad_shell.contains("unsupported shell 'tcsh'"),
        "{bad_shell}"
    );
    assert!(
        bad_shell.contains("eval \"$(locus hook zsh)\""),
        "{bad_shell}"
    );
    assert!(
        bad_shell.contains("locus hook fish | source"),
        "{bad_shell}"
    );

    let bad_setup = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        None,
        &[],
        &["setup", "--client", "vscode"],
    ));
    assert!(bad_setup.contains("unknown client 'vscode'"), "{bad_setup}");
    assert!(
        bad_setup.contains("`locus setup --client claude`"),
        "{bad_setup}"
    );
    assert!(
        bad_setup.contains("`locus setup --client generic`"),
        "{bad_setup}"
    );

    let bad_agent_client = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        None,
        &[],
        &["agent", "setup", "--dry-run", "--client", "vscode"],
    ));
    assert!(
        bad_agent_client.contains("unknown client 'vscode'"),
        "{bad_agent_client}"
    );
    assert!(
        bad_agent_client.contains("`locus agent setup --client all --dry-run`"),
        "{bad_agent_client}"
    );
}

#[test]
fn routed_cli_approval_ttl_strict_creds_and_misc_errors_are_actionable() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());

    // Unknown approval id.
    let appr = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["approve", "status", "appr_missing"],
    ));
    assert!(appr.contains("approval not found: appr_missing"), "{appr}");
    assert!(appr.contains("`locus approve list`"), "{appr}");

    // Out-of-range / invalid --ttl.
    let bad_ttl = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["enter", "personal", "--ttl", "30s"],
    ));
    assert!(bad_ttl.contains("--ttl 30s is too short"), "{bad_ttl}");
    assert!(bad_ttl.contains("`--ttl 1m`"), "{bad_ttl}");

    let long_ttl = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["enter", "personal", "--ttl", "48h"],
    ));
    assert!(long_ttl.contains("--ttl 48h is too long"), "{long_ttl}");
    assert!(long_ttl.contains("`--ttl 24h`"), "{long_ttl}");
    assert!(long_ttl.contains("`locus renew`"), "{long_ttl}");

    // Strict creds failure.
    let strict = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &[
            "run",
            "-b",
            "personal",
            "--strict-creds",
            "--",
            "/usr/bin/true",
        ],
    ));
    assert!(
        strict.contains("credential resolve failed (--strict-creds)"),
        "{strict}"
    );
    assert!(strict.contains("child did not start"), "{strict}");
    assert!(strict.contains("`locus binding show personal`"), "{strict}");
    assert!(strict.contains("`locus doctor`"), "{strict}");
    assert!(strict.contains("`--no-resolve`"), "{strict}");

    // MCP revoke without target.
    let revoke = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["mcp", "revoke"],
    ));
    assert!(revoke.contains("nothing revoked"), "{revoke}");
    assert!(revoke.contains("`locus mcp list`"), "{revoke}");
    assert!(revoke.contains("`locus mcp revoke <grant_id>`"), "{revoke}");

    // Non-interactive graph export without passphrase.
    let graph = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["graph", "export", "--out", "out.locusgraph"],
    ));
    assert!(graph.contains("LOCUS_GRAPH_PASSPHRASE"), "{graph}");
    assert!(graph.contains("non-interactive"), "{graph}");
    assert!(graph.contains("locus graph export --out"), "{graph}");

    // Namespaced pin with only one alias.
    let ns = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["pin", "--ns", "personal"],
    ));
    assert!(ns.contains("namespaced pin refused"), "{ns}");
    assert!(ns.contains("`locus pin --ns personal,acme`"), "{ns}");
    assert!(ns.contains("`locus enter <alias>`"), "{ns}");

    // Unknown help topic.
    let topic = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        None,
        &[],
        &["topic", "nonexistent"],
    ));
    assert!(topic.contains("unknown topic 'nonexistent'"), "{topic}");
    assert!(topic.contains("`locus topic`"), "{topic}");

    // Routed CLI errors under a live pin.
    let enter = run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["enter", "personal"],
    );
    assert!(enter.status.success());

    let bad_cli = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["exec", "--for", "curl", "--", "curl"],
    ));
    assert!(bad_cli.contains("unsupported CLI for --for"), "{bad_cli}");
    assert!(
        bad_cli.contains("`locus exec --for gh -- gh <args>`"),
        "{bad_cli}"
    );

    let mismatch_cli = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["exec", "--for", "gh", "--", "sh"],
    ));
    assert!(
        mismatch_cli.contains("--for gh must match the command executable name"),
        "{mismatch_cli}"
    );
    assert!(
        mismatch_cli.contains("`locus exec --for gh -- gh <args>`"),
        "{mismatch_cli}"
    );

    let missing_provider = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["exec", "--for", "aws", "--", "aws"],
    ));
    assert!(
        missing_provider.contains("CLI aws is not pinned"),
        "{missing_provider}"
    );
    assert!(
        missing_provider.contains("`locus binding show personal`"),
        "{missing_provider}"
    );
    assert!(
        missing_provider.contains("`locus enter <alias>`"),
        "{missing_provider}"
    );

    // Frozen pin on exec after binding drift.
    let personal_path = home.path().join("bindings/personal.toml");
    let raw = std::fs::read_to_string(&personal_path).unwrap();
    std::fs::write(
        &personal_path,
        raw.replace("tenant = \"personal\"", "tenant = \"drifted\""),
    )
    .unwrap();
    let frozen = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["exec", "--no-resolve", "--", "/usr/bin/true"],
    ));
    assert!(frozen.contains("session_frozen:"), "{frozen}");
    assert!(frozen.contains("nothing was run"), "{frozen}");
    assert!(frozen.contains("`locus binding show personal`"), "{frozen}");
    assert!(frozen.contains("`locus enter personal`"), "{frozen}");

    let frozen_renew = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["renew", "--dry-run"],
    ));
    assert!(frozen_renew.contains("pin is frozen"), "{frozen_renew}");
    assert!(
        frozen_renew.contains("`locus binding show personal`"),
        "{frozen_renew}"
    );
    assert!(
        frozen_renew.contains("`locus enter personal`"),
        "{frozen_renew}"
    );
}

#[test]
fn delegated_session_credential_refusal_names_exact_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());

    let minted = run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["ci", "mint", "-b", "personal", "--ttl", "15m"],
    );
    assert!(
        minted.status.success(),
        "ci mint failed: {}",
        String::from_utf8_lossy(&minted.stderr)
    );
    let minted_doc: Value = serde_json::from_slice(&minted.stdout).unwrap();
    let session_id = minted_doc["session_id"].as_str().unwrap();

    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[("LOCUS_SESSION_ID", session_id)],
        &["exec", "--", "/usr/bin/true"],
    ));
    assert!(
        err.contains("locus exec cannot resolve credentials inside a delegated session"),
        "{err}"
    );
    assert!(err.contains("`--no-resolve`"), "{err}");
    assert!(err.contains("`unset LOCUS_SESSION_ID`"), "{err}");
}

#[test]
fn delegated_session_binding_and_flag_refusals_name_exact_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());

    let minted = run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["ci", "mint", "-b", "personal", "--ttl", "15m"],
    );
    assert!(
        minted.status.success(),
        "ci mint failed: {}",
        String::from_utf8_lossy(&minted.stderr)
    );
    let minted_doc: Value = serde_json::from_slice(&minted.stdout).unwrap();
    let session_id = minted_doc["session_id"].as_str().unwrap();
    let delegated = |args: &[&str]| {
        stderr_str(&run_locus(
            home.path(),
            cwd.path(),
            Some(&cap),
            &[("LOCUS_SESSION_ID", session_id)],
            args,
        ))
    };

    // Another binding than the one the delegated session is bound to.
    for (command, args) in [
        (
            "run",
            &["run", "-b", "acme", "--no-resolve", "--", "/usr/bin/true"][..],
        ),
        (
            "ci run",
            &[
                "ci",
                "run",
                "-b",
                "acme",
                "--no-resolve",
                "--",
                "/usr/bin/true",
            ][..],
        ),
    ] {
        let err = delegated(args);
        assert!(
            err.contains(&format!("locus {command} cannot select binding `acme`")),
            "{err}"
        );
        assert!(err.contains("is bound to `personal`"), "{err}");
        assert!(
            err.contains(&format!("`locus {command} -b personal -- <command>`")),
            "{err}"
        );
        assert!(err.contains("`unset LOCUS_SESSION_ID`"), "{err}");
    }

    // Flags that would widen the delegated session's authority.
    for (command, flag, args) in [
        (
            "run",
            "--force",
            &[
                "run",
                "-b",
                "personal",
                "--no-resolve",
                "--force",
                "--",
                "/usr/bin/true",
            ][..],
        ),
        (
            "run",
            "--share-pin",
            &[
                "run",
                "-b",
                "personal",
                "--no-resolve",
                "--share-pin",
                "--",
                "/usr/bin/true",
            ][..],
        ),
        (
            "ci run",
            "--force",
            &[
                "ci",
                "run",
                "-b",
                "personal",
                "--no-resolve",
                "--force",
                "--",
                "/usr/bin/true",
            ][..],
        ),
    ] {
        let err = delegated(args);
        assert!(
            err.contains(&format!(
                "locus {command} {flag} is unavailable inside a delegated session"
            )),
            "{err}"
        );
        assert!(err.contains("cannot widen their own authority"), "{err}");
        assert!(err.contains(&format!("re-run without `{flag}`")), "{err}");
        assert!(err.contains("`unset LOCUS_SESSION_ID`"), "{err}");
    }
}

#[test]
fn flag_conflicts_and_bad_flag_values_name_exact_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());
    let run =
        |args: &[&str]| stderr_str(&run_locus(home.path(), cwd.path(), Some(&cap), &[], args));

    let rewrite = run(&["pin", "personal", "--rewrite-configs", "--dry-run"]);
    assert!(
        rewrite.contains("`--rewrite-configs` cannot be combined with `--dry-run`"),
        "{rewrite}"
    );
    assert!(rewrite.contains("a dry run writes nothing"), "{rewrite}");
    assert!(
        rewrite.contains("`locus pin <alias> --dry-run`"),
        "{rewrite}"
    );
    assert!(
        rewrite.contains("`locus pin <alias> --rewrite-configs`"),
        "{rewrite}"
    );

    let both = run(&["agent", "setup", "--apply", "--dry-run"]);
    assert!(
        both.contains("pass only one of --apply or --dry-run: one writes AI client configs"),
        "{both}"
    );
    assert!(both.contains("`locus agent setup --dry-run`"), "{both}");
    assert!(both.contains("`locus agent setup --apply`"), "{both}");

    for bad in ["0s", "soon"] {
        let interval = run(&["watch", "--once", "--interval", bad]);
        assert!(
            interval.contains(&format!("invalid --interval '{bad}'")),
            "{interval}"
        );
        assert!(interval.contains("at least 1s"), "{interval}");
        assert!(
            interval.contains("`locus watch --interval 30s`"),
            "{interval}"
        );
    }

    // `--scope` without a community adapter, against both an initialized
    // home and (dry run) an uninitialized one.
    let fresh = tempfile::tempdir().unwrap();
    let fresh_home = fresh.path().join("home");
    let add = [
        "binding",
        "add",
        "scoped",
        "--tenant",
        "t",
        "--provider",
        "github",
        "--account",
        "a",
        "--credential-ref",
        "env:SCOPED_TOKEN",
        "--non-interactive",
        "--scope",
        "team=core",
    ];
    let mut add_dry = add.to_vec();
    add_dry.push("--dry-run");
    for err in [
        run(&add),
        stderr_str(&run_locus(&fresh_home, cwd.path(), None, &[], &add_dry)),
    ] {
        assert!(err.contains("`--scope` requires `--from-adapter`"), "{err}");
        assert!(err.contains("signed contract"), "{err}");
        assert!(err.contains("`--from-adapter <id>`"), "{err}");
        assert!(err.contains("`locus adapter install <id>`"), "{err}");
    }

    let mut from_adapter = add_dry[..add_dry.len() - 3].to_vec();
    from_adapter.extend(["--from-adapter", "community-x", "--dry-run"]);
    let uninit_adapter = stderr_str(&run_locus(
        &fresh_home,
        cwd.path(),
        None,
        &[],
        &from_adapter,
    ));
    assert!(
        uninit_adapter.contains("is not initialized"),
        "{uninit_adapter}"
    );
    assert!(uninit_adapter.contains("`locus init`"), "{uninit_adapter}");
    assert!(
        uninit_adapter.contains("`locus adapter install <id>`"),
        "{uninit_adapter}"
    );

    // A dry run never bootstraps the home, so it says how to create one.
    let uninit = stderr_str(&run_locus(
        &fresh_home,
        cwd.path(),
        None,
        &[],
        &["binding", "rm", "personal", "--dry-run"],
    ));
    assert!(uninit.contains("is not initialized"), "{uninit}");
    assert!(uninit.contains("no Locus home to plan against"), "{uninit}");
    assert!(uninit.contains("run `locus init` first"), "{uninit}");
    assert!(uninit.contains("`locus init --dry-run`"), "{uninit}");
    assert!(!fresh_home.exists(), "dry run created the home");
}

#[test]
fn graph_export_and_import_errors_name_exact_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let init = run_locus(home.path(), cwd.path(), None, &[], &["init"]);
    assert!(init.status.success(), "{init:?}");
    let cap = common::read_cap(home.path());
    let cap = cap.trim();
    let graph = |home: &Path, cap: &str, passphrase: &str, args: &[&str]| {
        run_locus(
            home,
            cwd.path(),
            Some(cap),
            &[("LOCUS_GRAPH_PASSPHRASE", passphrase)],
            args,
        )
    };

    let empty = stderr_str(&graph(home.path(), cap, "pw-one", &["graph", "export"]));
    assert!(empty.contains("no bindings to export"), "{empty}");
    assert!(empty.contains("`locus binding add <alias>`"), "{empty}");
    assert!(empty.contains("`locus graph export`"), "{empty}");

    let missing = stderr_str(&graph(
        home.path(),
        cap,
        "pw-one",
        &["graph", "import", "absent.locusgraph"],
    ));
    assert!(
        missing.contains("cannot read graph file absent.locusgraph"),
        "{missing}"
    );
    assert!(
        missing.contains("`locus graph export --out <file>`"),
        "{missing}"
    );

    std::fs::write(cwd.path().join("notes.txt"), "not a graph").unwrap();
    let foreign = stderr_str(&graph(
        home.path(),
        cap,
        "pw-one",
        &["graph", "import", "notes.txt"],
    ));
    assert!(foreign.contains("not a Locus graph file"), "{foreign}");
    assert!(
        foreign.contains("`locus graph export --out <file>`"),
        "{foreign}"
    );

    // A real export, imported with the wrong passphrase.
    let source = tempfile::tempdir().unwrap();
    let source_cap = init_samples(source.path(), cwd.path());
    let exported = graph(
        source.path(),
        &source_cap,
        "pw-one",
        &["graph", "export", "--out", "team.locusgraph"],
    );
    assert!(
        exported.status.success(),
        "graph export failed: {}",
        String::from_utf8_lossy(&exported.stderr)
    );
    let wrong = stderr_str(&graph(
        home.path(),
        cap,
        "pw-two",
        &["graph", "import", "team.locusgraph"],
    ));
    assert!(
        wrong.contains("graph decrypt failed: wrong passphrase or corrupt file"),
        "{wrong}"
    );
    assert!(wrong.contains("LOCUS_GRAPH_PASSPHRASE"), "{wrong}");
    assert!(wrong.contains("`locus graph import <file>`"), "{wrong}");
    assert!(
        !wrong.contains("pw-one") && !wrong.contains("pw-two"),
        "{wrong}"
    );
}

#[test]
fn approval_wait_grant_and_engagement_errors_name_exact_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());
    let run = |args: &[&str]| run_locus(home.path(), cwd.path(), Some(&cap), &[], args);
    let approvals = home.path().join("approvals");
    std::fs::create_dir_all(&approvals).unwrap();
    for id in ["appr_pending", "appr_denied"] {
        let rec = serde_json::json!({
            "id": id,
            "tool": "github.delete_repo",
            "binding": "personal",
            "args_digest": "00".repeat(32),
            "created_at": "2024-01-01T00:00:00Z",
            "status": "pending",
            "session_id": "ses_fixture",
        });
        std::fs::write(
            approvals.join(format!("{id}.json")),
            serde_json::to_string_pretty(&rec).unwrap(),
        )
        .unwrap();
    }

    let timeout = stderr_str(&run(&[
        "approve",
        "wait",
        "appr_pending",
        "--timeout",
        "1",
        "--interval-ms",
        "50",
    ]));
    assert!(
        timeout.contains("timeout after 1s waiting for approval appr_pending"),
        "{timeout}"
    );
    assert!(timeout.contains("status=pending, grants 0/"), "{timeout}");
    assert!(
        timeout.contains("`locus approve status appr_pending`"),
        "{timeout}"
    );
    assert!(
        timeout.contains("`locus approve grant appr_pending`"),
        "{timeout}"
    );
    assert!(
        timeout.contains("`locus approve wait appr_pending --timeout 10m`"),
        "{timeout}"
    );

    let denied = run(&["approve", "deny", "appr_denied"]);
    assert!(
        denied.status.success(),
        "approve deny failed: {}",
        String::from_utf8_lossy(&denied.stderr)
    );
    for args in [
        &["approve", "wait", "appr_denied", "--timeout", "1"][..],
        &["approve", "grant", "appr_denied", "--as", "reviewer"][..],
    ] {
        let err = stderr_str(&run(args));
        assert!(err.contains("approval appr_denied was denied"), "{err}");
        assert!(
            err.contains("a denied approval is final and cannot be granted"),
            "{err}"
        );
        assert!(err.contains("`locus approve list`"), "{err}");
    }

    let engagement = stderr_str(&run(&[
        "engagement",
        "init",
        "personal",
        "--tenant",
        "someone",
        "--no-readme",
    ]));
    assert!(
        engagement.contains("binding 'personal' already exists; nothing written"),
        "{engagement}"
    );
    assert!(
        engagement.contains("`locus binding show personal`"),
        "{engagement}"
    );
    assert!(
        engagement.contains("`locus engagement init personal --tenant <tenant> --force`"),
        "{engagement}"
    );
}

#[test]
fn onboard_plan_errors_and_default_ttl_name_exact_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());
    let onboard_yes = || {
        stderr_str(&run_locus(
            home.path(),
            cwd.path(),
            Some(&cap),
            &[],
            &["onboard", "--yes"],
        ))
    };

    // No saved plan at all: say how to build one.
    let empty = onboard_yes();
    assert!(empty.contains("no explicitly reviewed bindings"), "{empty}");
    assert!(empty.contains("`locus onboard`"), "{empty}");
    assert!(empty.contains("`locus binding add`"), "{empty}");

    let plan_path = home.path().join("onboard-plan.json");

    // Plan written by a different schema version: name both versions and the reset.
    std::fs::write(&plan_path, r#"{"version":2}"#).unwrap();
    let schema = onboard_yes();
    assert!(schema.contains("version 2"), "{schema}");
    assert!(schema.contains("`locus onboard --reset`"), "{schema}");

    // A phm: reference in a saved plan: name the binding, the ref, and the fix.
    let plan = |credential_ref: &str| {
        format!(
            r#"{{"version":1,"bindings":[{{"alias":"acme","tenant":"acme","provider":"github","account":"acct","credential_ref":"{credential_ref}"}}]}}"#
        )
    };
    std::fs::write(&plan_path, plan("phm:GH_TOKEN")).unwrap();
    let phm = onboard_yes();
    assert!(phm.contains("binding `acme`"), "{phm}");
    assert!(phm.contains("phm:GH_TOKEN"), "{phm}");
    assert!(phm.contains("`env:VAR_NAME`"), "{phm}");
    assert!(phm.contains("`locus onboard --reset`"), "{phm}");

    // A plan binding that collides with a different existing (sample) binding.
    std::fs::write(&plan_path, plan("env:OTHER_TOKEN")).unwrap();
    let differs = onboard_yes();
    assert!(
        differs.contains("binding `acme` already exists"),
        "{differs}"
    );
    assert!(differs.contains("`locus binding show acme`"), "{differs}");
    assert!(
        differs.contains("`locus binding rm acme --yes`"),
        "{differs}"
    );
    assert!(differs.contains("`locus onboard --reset`"), "{differs}");

    // --default-ttl errors name the flag the user typed, once.
    let ttl = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &[
            "binding",
            "add",
            "ttlcase",
            "--tenant",
            "acme",
            "--provider",
            "github",
            "--account",
            "acct",
            "--credential-ref",
            "env:GH_TOKEN",
            "--default-ttl",
            "abc",
            "--non-interactive",
        ],
    ));
    assert!(ttl.contains("invalid --default-ttl 'abc'"), "{ttl}");
    assert!(ttl.contains("--default-ttl 2h"), "{ttl}");
    assert!(!ttl.contains("--ttl 'abc'"), "{ttl}");
    assert_eq!(ttl.matches("invalid").count(), 1, "{ttl}");
}

#[test]
fn unusable_locus_home_names_the_path_and_fix_once() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    // A regular file as the parent: creating the home fails even as root.
    let file = tmp.path().join("not-a-dir");
    std::fs::write(&file, "").unwrap();
    let home = file.join("lh");
    let err = stderr_str(&run_locus(&home, cwd.path(), None, &[], &["init"]));
    assert!(err.contains("cannot use Locus home"), "{err}");
    assert!(err.contains(&home.display().to_string()), "{err}");
    assert!(err.contains("`ls -ld "), "{err}");
    assert!(err.contains("`export LOCUS_HOME="), "{err}");
    assert!(err.contains("`locus init`"), "{err}");
    // The OS reason appears once, not repeated by the error chain.
    let reason = err
        .split("cannot use Locus home ")
        .nth(1)
        .and_then(|rest| rest.split(" — ").next())
        .and_then(|head| head.split(": ").nth(1))
        .unwrap_or_else(|| panic!("no OS reason in {err}"))
        .to_string();
    assert_eq!(err.matches(reason.as_str()).count(), 1, "{err}");
}

#[test]
fn binding_policy_typos_name_the_field_not_credentials() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let _cap = init_samples(home.path(), cwd.path());
    let path = home.path().join("bindings/acme.toml");
    let original = std::fs::read_to_string(&path).unwrap();
    assert!(original.contains("max_ttl = \"8h\""), "{original}");
    let show = |home: &Path| {
        stderr_str(&run_locus(
            home,
            cwd.path(),
            None,
            &[],
            &["binding", "show", "acme"],
        ))
    };

    // policy.max_ttl used to surface only at `enter`, as a bare "invalid ttl: 8x".
    std::fs::write(
        &path,
        original.replace("max_ttl = \"8h\"", "max_ttl = \"8x\""),
    )
    .unwrap();
    let err = show(home.path());
    assert!(
        err.contains("binding 'acme' has invalid policy.max_ttl '8x': use 30m / 8h / 1d"),
        "{err}"
    );
    assert!(err.contains("`$LOCUS_HOME/bindings/acme.toml`"), "{err}");
    assert!(err.contains("`locus doctor`"), "{err}");

    // A policy typo used to be reported as "invalid credential configuration".
    std::fs::write(
        &path,
        original.replace(
            "max_ttl = \"8h\"",
            "max_ttl = \"8h\"\ndefault_ttl = \"soon\"",
        ),
    )
    .unwrap();
    let err = show(home.path());
    assert!(err.contains("invalid policy.default_ttl 'soon'"), "{err}");
    assert!(!err.contains("credential"), "{err}");

    // No providers at all is named as such, with the recreate command.
    let no_providers = original
        .split("[[binding.providers]]")
        .next()
        .unwrap()
        .to_string();
    std::fs::write(&path, no_providers).unwrap();
    let err = show(home.path());
    assert!(
        err.contains("binding 'acme' declares no providers"),
        "{err}"
    );
    assert!(err.contains("`locus binding add acme --force`"), "{err}");
    assert!(!err.contains("credential"), "{err}");
}

#[test]
fn capability_mismatch_and_dead_anchor_name_exact_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let _cap = init_samples(home.path(), cwd.path());
    let other = "a".repeat(64);

    // The dry-run plan and the real refusal share one message.
    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&other),
        &[],
        &["capability", "persist", "--dry-run"],
    ));
    assert!(
        err.contains("refusing to overwrite the persisted control capability at"),
        "{err}"
    );
    assert!(
        err.contains("control_capability with a different value"),
        "{err}"
    );
    assert!(err.contains("`eval \"$(locus hook zsh)\"`"), "{err}");
    assert!(err.contains("`locus capability unpersist`"), "{err}");
    assert!(!err.contains(&other), "capability value leaked: {err}");

    // The broker init started refuses the other capability. This used to
    // claim no broker existed and send the operator to `locus enter`.
    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&other),
        &[("LOCUS_AUTHORITY_BROKER_START_TIMEOUT_MS", "500")],
        &["capability", "persist"],
    ));
    assert!(
        err.contains("is running but refused this shell's control capability"),
        "{err}"
    );
    assert!(err.contains("`eval \"$(locus hook zsh)\"`"), "{err}");
    assert!(!err.contains("supervised `locus exec`"), "{err}");
    assert!(!err.contains(&other), "capability value leaked: {err}");
}

#[test]
fn usage_errors_end_with_a_hint_naming_the_command_to_type() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    for (args, needle) in [
        (
            &["run", "--", "true"][..],
            "locus run --binding <alias> -- <cmd>",
        ),
        (&["exec"], "locus exec -- <cmd>"),
        (&["hook"], "locus hook zsh"),
        (&["workspace", "init"], "locus workspace --default <alias>"),
        (&["binding", "show"], "locus binding show <alias>"),
        (&["bogus"], "locus --help"),
        (&["graph", "show"], "locus graph list | export --out <file>"),
        (&["agent", "list"], "locus agent doctor"),
        (&["verify", "claim"], "locus verify claim --text"),
        (&["ci", "mint"], "locus ci mint --binding <alias>"),
        (&["renew", "--ttl", "2h"], "locus enter <alias> --ttl 2h"),
        (
            &["adapter", "trust", "add", "zz"],
            "locus adapter trust add --id <id> --ed25519-pub",
        ),
        (
            &["approve", "nope"],
            "`locus approve list` (then `locus approve grant <id>",
        ),
    ] {
        let out = run_locus(home.path(), cwd.path(), None, &[], args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let err = stderr_str(&out);
        let hint_line = err.lines().find(|l| l.trim_start().starts_with("hint:"));
        assert!(
            hint_line.is_some_and(|l| l.contains(needle)),
            "{args:?}: want hint containing {needle:?}:\n{err}"
        );
    }

    // --json carries the same hint in the one-line envelope.
    let out = run_locus(home.path(), cwd.path(), None, &[], &["--json", "hook"]);
    assert_eq!(out.status.code(), Some(2));
    let doc: Value = serde_json::from_slice(&out.stderr).expect("valid JSON");
    assert!(
        doc["error"].as_str().unwrap().contains("hint: try `eval"),
        "{doc}"
    );

    // Help is not an error and gets no hint.
    let out = run_locus(home.path(), cwd.path(), None, &[], &["hook", "--help"]);
    assert!(out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("hint:"));
}

#[test]
fn serve_port_busy_watch_unhealthy_and_webhook_errors_name_exact_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());

    // Occupied port on `locus serve --port <busy>`.
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = occupied.local_addr().unwrap().port().to_string();
    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[("RUST_BACKTRACE", "1")],
        &["serve", "--port", &port],
    ));
    assert!(err.contains("already in use"), "{err}");
    assert!(err.contains("`locus serve --port <port>`"), "{err}");
    drop(occupied);

    // Unpinned `locus watch --once --require-ok` names what happened and the next command.
    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[("RUST_BACKTRACE", "1")],
        &["watch", "--once", "--require-ok"],
    ));
    assert!(err.contains("watch session_ok=false"), "{err}");
    assert!(
        err.contains("`locus ") && err.contains("`locus doctor`"),
        "{err}"
    );

    // Non-http(s) webhook scheme refuses without leaking query tokens.
    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &[
            "events",
            "export",
            "--sink",
            "webhook",
            "--url",
            "ftp://hooks.example.com/in?token=secret123",
        ],
    ));
    assert!(
        err.contains("`locus events export --sink webhook --url https://<host>/...`"),
        "{err}"
    );
    assert!(
        !err.contains("secret123"),
        "webhook query token leaked: {err}"
    );

    // `locus adapter registry export --sign` without a key names the exact flag example.
    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["adapter", "registry", "export", "--sign"],
    ));
    assert!(
        err.contains("`locus adapter registry export --sign --key <ed25519-key-file>`"),
        "{err}"
    );
}

#[test]
fn approval_id_timeout_touchid_setup_and_rewrite_errors_name_exact_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());

    // Invalid approval id points to `locus approve list`.
    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["approve", "status", "../escape"],
    ));
    assert!(err.contains("`locus approve list`"), "{err}");

    // Overflowing `--timeout` on `locus approve wait` gives a runnable duration example.
    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &[
            "approve",
            "wait",
            "appr_deadbeef",
            "--timeout",
            "9999999999999999999",
        ],
    ));
    assert!(
        err.contains("`locus approve wait appr_deadbeef --timeout 5m`"),
        "{err}"
    );

    // Invalid LOCUS_TOUCHID_MOCK and cancelled Touch ID give actionable commands.
    let approval_path = home.path().join("approvals/appr_deadbeef.json");
    std::fs::create_dir_all(approval_path.parent().unwrap()).unwrap();
    let rec = serde_json::json!({
        "id": "appr_deadbeef",
        "binding": "personal",
        "tool": "github.merge_pr",
        "args_digest": "0".repeat(64),
        "created_at": "2026-01-01T00:00:00Z",
        "status": "pending",
        "session_id": "ses_fixture",
        "grants": []
    });
    std::fs::write(&approval_path, serde_json::to_string(&rec).unwrap()).unwrap();

    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[("LOCUS_TOUCHID_MOCK", "bogus")],
        &["approve", "grant", "appr_deadbeef", "--touchid"],
    ));
    assert!(err.contains("`unset LOCUS_TOUCHID_MOCK`"), "{err}");

    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[("LOCUS_TOUCHID_MOCK", "cancel")],
        &["approve", "grant", "appr_deadbeef", "--touchid"],
    ));
    assert!(
        err.contains("`locus approve grant appr_deadbeef --touchid`"),
        "{err}"
    );

    // Malformed Codex TOML and Cursor JSON configs name the exact setup re-run + --print.
    let codex_cfg = home.path().join(".codex/config.toml");
    std::fs::create_dir_all(codex_cfg.parent().unwrap()).unwrap();
    std::fs::write(&codex_cfg, "not valid = [toml\n").unwrap();
    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["setup", "--client", "codex"],
    ));
    assert!(err.contains("`locus setup --client codex`"), "{err}");
    assert!(
        err.contains("`locus setup --client codex --print`"),
        "{err}"
    );

    let cursor_cfg = cwd.path().join(".cursor/mcp.json");
    std::fs::create_dir_all(cursor_cfg.parent().unwrap()).unwrap();
    std::fs::write(&cursor_cfg, "{not json").unwrap();
    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["setup", "--client", "cursor"],
    ));
    assert!(err.contains("`locus setup --client <client>`"), "{err}");
    assert!(err.contains("`--print`"), "{err}");

    // `locus pin --rewrite-configs` on malformed ~/.codex/config.toml names why and how to retry.
    let err = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["pin", "personal", "--rewrite-configs"],
    ));
    assert!(
        err.contains("`locus pin <alias> --rewrite-configs`")
            || err.contains("cargo install --locked --path crates/locus-cli"),
        "{err}"
    );
}

#[test]
fn child_spawn_not_found_does_not_duplicate_os_error_text() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());

    let out = run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[("RUST_BACKTRACE", "1")],
        &[
            "run",
            "--binding",
            "personal",
            "--no-resolve",
            "--",
            "/nonexistent-locus-errmsg-cmd",
        ],
    );
    assert_eq!(out.status.code(), Some(127));
    let err = stderr_str(&out);
    assert!(err.contains("command not found (exit 127)"), "{err}");
    assert!(err.contains("`locus exec -- sh -c '<cmd>'`"), "{err}");
    assert!(
        !err.contains("os error 2"),
        "raw OS cause should not be duplicated after actionable message: {err}"
    );
}

#[test]
fn graph_passphrase_and_mistyped_command_errors_name_the_command_to_type() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());

    // No passphrase: each verb names its own fix, never the other one's.
    let import = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["graph", "import", "team.locusgraph"],
    ));
    assert!(
        import.contains("locus graph import <file>`") && !import.contains("graph export"),
        "{import}"
    );
    let export = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["graph", "export"],
    ));
    assert!(
        export.contains("locus graph export --out <file>`"),
        "{export}"
    );

    // Mistyped commands end with the exact command to type instead.
    for (args, fix) in [
        (&["setup", "claude"][..], "locus setup --client claude"),
        (&["approve", "nope"], "locus approve list"),
        (&["binding", "ls"], "locus binding list"),
        (&["upstream", "show"], "locus upstream list"),
        (&["offboard"], "locus offboard <alias>"),
    ] {
        let err = stderr_str(&run_locus(home.path(), cwd.path(), Some(&cap), &[], args));
        assert!(
            err.contains("  hint: try `") && err.contains(fix),
            "{args:?}: {err}"
        );
    }
}

/// Paths the operator typed: a failed read or write names the path, the
/// reason in words and the command to re-run, never a bare `os error`.
#[test]
fn operator_supplied_paths_name_the_path_the_reason_and_the_rerun_command() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());
    std::fs::create_dir(cwd.path().join("adir")).unwrap();
    std::fs::write(cwd.path().join("afile"), "x").unwrap();
    std::fs::write(cwd.path().join("bad.toml"), "not toml [").unwrap();
    std::fs::write(cwd.path().join("bad.json"), "{").unwrap();
    std::fs::write(cwd.path().join("badkey"), "SECRETISH-not-a-key!").unwrap();
    let run = |env: &[(&str, &str)], args: &[&str]| {
        stderr_str(&run_locus(home.path(), cwd.path(), Some(&cap), env, args))
    };

    // Reads: missing file, directory, and a file of the wrong kind.
    for (args, what, rerun) in [
        (
            &["adapter", "verify", "--path", "missing.toml"][..],
            "cannot read adapter manifest missing.toml: no such file or directory",
            "`locus adapter verify --path <file>`",
        ),
        (
            &["adapter", "verify", "--path", "adir"],
            "cannot read adapter manifest adir: that path is a directory, not a file",
            "`locus adapter verify --path <file>`",
        ),
        (
            &["adapter", "verify", "--path", "bad.toml"],
            "bad.toml is not an adapter manifest",
            "`locus adapter verify` without --path",
        ),
        (
            &["adapter", "verify-manifest", "missing.json"],
            "cannot read release manifest missing.json: no such file or directory",
            "`locus adapter verify-manifest <file>`",
        ),
        (
            &["adapter", "verify-manifest", "adir"],
            "cannot read release manifest adir: that path is a directory, not a file",
            "`locus adapter verify-manifest <file>`",
        ),
        (
            &["adapter", "verify-manifest", "bad.json"],
            "bad.json is not a Locus release manifest",
            "`locus adapter registry export --out <file>`",
        ),
        (
            &["adapter", "registry", "export", "--sign", "--key", "nokey"],
            "cannot read signing key file nokey: no such file or directory",
            "`locus adapter registry export --sign --key <ed25519-key-file>`",
        ),
    ] {
        let err = run(&[], args);
        assert!(err.contains(what) && err.contains(rerun), "{args:?}: {err}");
        assert!(!err.contains("os error"), "{args:?}: {err}");
    }

    // A signing key of the wrong shape names its source (file or variable)
    // and how to make one; the key material is never echoed.
    let export_sign = ["adapter", "registry", "export", "--sign"];
    for (env, args, source) in [
        (
            &[][..],
            &[&export_sign[..], &["--key", "badkey"]].concat()[..],
            "badkey",
        ),
        (
            &[("LOCUS_REGISTRY_SIGNING_KEY", "SECRETISH!")],
            &export_sign[..],
            "LOCUS_REGISTRY_SIGNING_KEY",
        ),
    ] {
        let err = run(env, args);
        assert!(
            err.contains(&format!("{source} does not hold a usable signing key"))
                && err.contains("`openssl rand -base64 32 > <ed25519-key-file>`")
                && err.contains("`locus adapter registry export --sign --key <ed25519-key-file>`"),
            "{err}"
        );
        assert!(!err.contains("SECRETISH"), "key material echoed: {err}");
    }

    // Writes: every `--out` names the path, why, and its own command.
    for (args, rerun) in [
        (
            &["adapter", "registry", "export", "--out"][..],
            "`locus adapter registry export --out <file>`",
        ),
        (
            &["forensics", "export", "--out"],
            "`locus forensics export --out <file>`",
        ),
        (
            &["events", "export", "--out"],
            "`locus events export --out <file>`",
        ),
        (
            &["graph", "export", "--out"],
            "`locus graph export --out <file>`",
        ),
    ] {
        let env = [("LOCUS_GRAPH_PASSPHRASE", "test-passphrase")];
        let err = run(&env, &[args, &["adir"]].concat());
        assert!(
            err.contains("adir: that path is a directory, not a file") && err.contains(rerun),
            "{args:?}: {err}"
        );
        assert!(!err.contains("os error"), "{args:?}: {err}");
        // A file where a parent directory should be.
        let nested = Path::new("afile").join("out");
        let err = run(&env, &[args, &[nested.to_str().unwrap()]].concat());
        assert!(
            err.contains(&format!("{}: ", nested.display())) && err.contains(rerun),
            "{args:?}: {err}"
        );
        if args[0] != "graph" {
            assert!(
                err.contains("afile is a file, not a directory"),
                "{args:?}: {err}"
            );
        }
    }
    // A missing parent directory is created rather than refused.
    let nested = Path::new("new").join("dir").join("m.json");
    let ok = run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &[
            "adapter",
            "registry",
            "export",
            "--out",
            nested.to_str().unwrap(),
        ],
    );
    assert!(ok.status.success(), "{ok:?}");
    assert!(cwd.path().join(&nested).is_file());
}

/// A missing binding is "not found" (with the known aliases), not "unreadable".
#[test]
fn migrate_credential_refs_on_a_missing_binding_says_not_found() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());
    let run =
        |args: &[&str]| stderr_str(&run_locus(home.path(), cwd.path(), Some(&cap), &[], args));

    for args in [
        &["binding", "migrate-credential-refs", "ghost"][..],
        &["binding", "migrate-credential-refs", "ghost", "--write"],
        &["--dry-run", "binding", "migrate-credential-refs", "ghost"],
    ] {
        let err = run(args);
        assert!(
            err.contains("binding not found: ghost")
                && err.contains("acme, personal")
                && err.contains("`locus binding list`"),
            "{args:?}: {err}"
        );
        assert!(!err.contains("unreadable"), "{args:?}: {err}");
    }
}

#[test]
fn dry_run_plan_refusals_name_the_exact_fix_command() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let _cap = init_samples(home.path(), cwd.path());

    let trust = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        None,
        &[],
        &[
            "--dry-run",
            "adapter",
            "trust",
            "add",
            "--id",
            "a:b",
            "--ed25519-pub",
            "x",
        ],
    ));
    assert!(trust.contains("invalid trust key id"), "{trust}");
    assert!(
        trust.contains("`locus adapter trust add --id acme-publisher --ed25519-pub"),
        "{trust}"
    );

    let renew = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        None,
        &[("LOCUS_SESSION_ID", "abc")],
        &["--dry-run", "renew"],
    ));
    assert!(renew.contains("delegated session"), "{renew}");
    assert!(renew.contains("`unset LOCUS_SESSION_ID`"), "{renew}");
}

#[test]
fn approved_record_damaged_graph_and_empty_plan_field_name_exact_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());
    let run = |env: &[(&str, &str)], args: &[&str]| {
        stderr_str(&run_locus(home.path(), cwd.path(), Some(&cap), env, args))
    };

    // An approval record that already says "approved" (hand-edited, or from an
    // older release) is not a grant: say so and how to get a real one.
    let approvals = home.path().join("approvals");
    std::fs::create_dir_all(&approvals).unwrap();
    let rec = serde_json::json!({
        "id": "appr_stale",
        "tool": "github.delete_repo",
        "binding": "personal",
        "args_digest": "00".repeat(32),
        "created_at": "2024-01-01T00:00:00Z",
        "status": "approved",
        "session_id": "ses_fixture",
    });
    std::fs::write(approvals.join("appr_stale.json"), rec.to_string()).unwrap();
    let grant = run(&[], &["approve", "grant", "appr_stale", "--as", "reviewer"]);
    assert!(
        grant.contains("approval appr_stale is already marked approved"),
        "{grant}"
    );
    let wait = run(&[], &["approve", "wait", "appr_stale", "--timeout", "1"]);
    assert!(
        wait.contains("approval appr_stale is marked approved but is not a usable grant"),
        "{wait}"
    );
    for err in [&grant, &wait] {
        assert!(err.contains("local advisory grants only"), "{err}");
        assert!(err.contains("`locus approve status appr_stale`"), "{err}");
        assert!(err.contains("re-run the tool call"), "{err}");
    }

    // A graph file cut off after its header.
    std::fs::write(cwd.path().join("cut.locusgraph"), "LOCUSGRAPH1\nAAAA").unwrap();
    let damaged = run(
        &[("LOCUS_GRAPH_PASSPHRASE", "pw-one")],
        &["graph", "import", "cut.locusgraph"],
    );
    assert!(
        damaged.contains("graph file is damaged (its payload is too short)"),
        "{damaged}"
    );
    assert!(
        damaged.contains("`locus graph export --out <file>`"),
        "{damaged}"
    );
    assert!(!damaged.contains("pw-one"), "{damaged}");

    // A saved onboard plan with a blank provider.
    std::fs::write(
        home.path().join("onboard-plan.json"),
        r#"{"version":1,"bindings":[{"alias":"acme","tenant":"acme","provider":" ","account":"acct","credential_ref":"env:ACME_TOKEN"}]}"#,
    )
    .unwrap();
    let blank = run(&[], &["onboard", "--yes"]);
    assert!(
        blank.contains("onboard binding has an empty provider"),
        "{blank}"
    );
    assert!(blank.contains("nothing was written"), "{blank}");
    assert!(blank.contains("`locus onboard --reset`"), "{blank}");
}

#[cfg(unix)]
#[test]
fn unsafe_and_corrupt_seal_keys_name_the_file_and_the_recovery_works() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());
    let run = |args: &[&str]| run_locus(home.path(), cwd.path(), Some(&cap), &[], args);
    // Locus reports the key where it reads it: under the canonical home.
    let key = std::fs::canonicalize(home.path())
        .unwrap()
        .join("daemon.key");
    let p = key.display().to_string();

    // Group/other readable: a plan refuses to trust it and gives the chmod.
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
    let loose = stderr_str(&run(&["enter", "personal", "--dry-run"]));
    assert!(
        loose.contains(&format!("seal key {p} is readable by group or others")),
        "{loose}"
    );
    assert!(loose.contains(&format!("`chmod 600 {p}`")), "{loose}");
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let ok = run(&["enter", "personal", "--dry-run"]);
    assert!(ok.status.success(), "{ok:?}");

    // Corrupt: with and without --dry-run the error names the file and the
    // three commands that recover, and never quotes the file's content.
    let original = std::fs::read_to_string(&key).unwrap();
    std::fs::write(&key, "Q".repeat(64)).unwrap();
    for args in [
        &["enter", "personal"][..],
        &["enter", "personal", "--dry-run"][..],
    ] {
        let corrupt = stderr_str(&run(args));
        assert!(
            corrupt.contains(&format!("seal key {p} is corrupt")),
            "{corrupt}"
        );
        assert!(corrupt.contains(&format!("`mv {p} {p}.bad`")), "{corrupt}");
        assert!(corrupt.contains("`locus init`"), "{corrupt}");
        assert!(corrupt.contains("`locus enter <alias>`"), "{corrupt}");
        assert!(
            !corrupt.contains("QQ") && !corrupt.contains("'Q'"),
            "{corrupt}"
        );
    }

    // The printed recovery works as written.
    std::fs::rename(&key, format!("{p}.bad")).unwrap();
    let init = run(&["init"]);
    assert!(init.status.success(), "{init:?}");
    let minted = std::fs::read_to_string(&key).unwrap();
    assert_eq!(minted.trim().len(), 64);
    assert_ne!(minted.trim(), original.trim());
    let enter = run(&["enter", "personal"]);
    assert!(enter.status.success(), "{enter:?}");
}

#[test]
fn damaged_state_files_stale_session_env_and_bad_inputs_name_the_fix() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());
    let run = |env: &[(&str, &str)], args: &[&str]| {
        stderr_str(&run_locus(home.path(), cwd.path(), Some(&cap), env, args))
    };

    // A corrupt approval record names the file and never quotes its content.
    let approvals = home.path().join("approvals");
    std::fs::create_dir_all(&approvals).unwrap();
    std::fs::write(approvals.join("appr_bad.json"), r#"{"tok-leak": nope}"#).unwrap();
    for args in [
        &["approve", "status", "appr_bad"][..],
        &["approve", "grant", "appr_bad", "--as", "me"][..],
    ] {
        let err = run(&[], args);
        assert!(err.contains("approval record "), "{err}");
        assert!(
            err.contains("appr_bad.json is not valid JSON (line 1, column"),
            "{err}"
        );
        assert!(err.contains("`rm "), "{err}");
        assert!(err.contains("`locus approve list`"), "{err}");
        assert!(!err.contains("tok-leak") && !err.contains("json:"), "{err}");
    }

    // A corrupt engagement record.
    let eng = home.path().join("engagements");
    std::fs::create_dir_all(&eng).unwrap();
    std::fs::write(eng.join("personal.json"), "{\"a\":").unwrap();
    let err = run(&[], &["engagement", "close", "personal"]);
    assert!(err.contains("engagement record "), "{err}");
    assert!(err.contains("is cut off"), "{err}");
    assert!(
        err.contains("`locus engagement init personal --tenant <tenant> --force`"),
        "{err}"
    );

    // A binding with a TOML syntax error names the line, not the content.
    std::fs::write(
        home.path().join("bindings").join("broken.toml"),
        "alias = \"broken\"\ncredential_ref = [oops-secret\n",
    )
    .unwrap();
    let err = run(&[], &["binding", "show", "broken"]);
    assert!(err.contains("TOML syntax error on line 2"), "{err}");
    assert!(!err.contains("oops-secret"), "{err}");
    // Valid TOML that is not a binding says so instead of "failed to parse".
    std::fs::write(home.path().join("bindings").join("broken.toml"), "x = 1\n").unwrap();
    let err = run(&[], &["binding", "show", "broken"]);
    assert!(
        err.contains("valid but its tables or fields are not a binding"),
        "{err}"
    );
    std::fs::remove_file(home.path().join("bindings").join("broken.toml")).unwrap();

    // A bad registry trust key says what a good one looks like.
    let err = run(
        &[],
        &[
            "adapter",
            "trust",
            "add",
            "--id",
            "r",
            "--ed25519-pub",
            "zz",
        ],
    );
    assert!(
        err.contains("registry trust key `r` is not valid base64"),
        "{err}"
    );
    assert!(
        err.contains("32-byte ed25519 public key as standard base64"),
        "{err}"
    );
    let short = "AAAA"; // valid base64, 3 bytes
    let err = run(
        &[],
        &[
            "adapter",
            "trust",
            "add",
            "--id",
            "r",
            "--ed25519-pub",
            short,
        ],
    );
    assert!(
        err.contains("decodes to 3 bytes but an ed25519 public key is 32"),
        "{err}"
    );

    // Unknown grant points at the list; workspace warning gives a command that works.
    let ok = run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["mcp", "revoke", "grant_nope"],
    );
    assert!(
        String::from_utf8_lossy(&ok.stdout).contains("`locus mcp list`"),
        "{ok:?}"
    );
    let ws = run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["workspace", "--default", "ghost"],
    );
    let ws_err = String::from_utf8_lossy(&ws.stderr);
    assert!(
        ws_err.contains(
            "--tenant <tenant> --provider github --account <account> --credential-ref env:VAR"
        ),
        "{ws_err}"
    );
    assert!(!ws_err.contains("phm:"), "{ws_err}");
    std::fs::remove_file(cwd.path().join(".locus.toml")).unwrap();

    // A corrupt pin file names the file; a stale LOCUS_SESSION_ID says unset it.
    let pinned = run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["enter", "personal"],
    );
    assert!(pinned.status.success(), "{pinned:?}");
    let stale = run(&[("LOCUS_SESSION_ID", "ses_gone")], &["whoami"]);
    assert!(stale.contains("no active pin"), "{stale}");
    assert!(
        stale.contains("LOCUS_SESSION_ID=ses_gone is set"),
        "{stale}"
    );
    assert!(stale.contains("`unset LOCUS_SESSION_ID`"), "{stale}");
    let active = home.path().join("sessions").join("active.json");
    std::fs::write(&active, "{bad").unwrap();
    let err = run(&[], &["whoami"]);
    assert!(err.contains("session file "), "{err}");
    assert!(err.contains("active.json is not valid JSON"), "{err}");
    assert!(
        err.contains("`locus leave --force`, then `locus enter <alias>`"),
        "{err}"
    );
    assert!(!err.contains("json:"), "{err}");
}

#[test]
fn renew_of_a_selected_session_and_blank_approval_principal_name_exact_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cap = init_samples(home.path(), cwd.path());

    // `locus renew` extends the `locus enter` pin, never a CI / run session.
    let renew = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[("LOCUS_SESSION_ID", "ses_ci")],
        &["renew"],
    ));
    assert!(
        renew.contains("cannot renew: LOCUS_SESSION_ID selects a CI or run session"),
        "{renew}"
    );
    assert!(
        renew.contains("`unset LOCUS_SESSION_ID`, then `locus renew`"),
        "{renew}"
    );

    // A blank `--as` label is refused before the approval record is touched.
    let approvals = home.path().join("approvals");
    std::fs::create_dir_all(&approvals).unwrap();
    let record = serde_json::json!({
        "id": "appr_pending",
        "tool": "github.delete_repo",
        "binding": "personal",
        "args_digest": "00".repeat(32),
        "created_at": "2024-01-01T00:00:00Z",
        "status": "pending",
        "session_id": "ses_fixture",
    })
    .to_string();
    let path = approvals.join("appr_pending.json");
    std::fs::write(&path, &record).unwrap();
    let blank = stderr_str(&run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["approve", "grant", "appr_pending", "--as", " "],
    ));
    assert!(
        blank.contains("principal is required: the approval label is blank"),
        "{blank}"
    );
    assert!(
        blank.contains("`locus approve grant <id> --as <name>`"),
        "{blank}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), record);
}

#[test]
fn missing_capability_does_not_send_control_commands_to_exec_and_unset_env_names_the_fix() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    init_samples(home.path(), cwd.path());

    // `leave` needs the operator capability; the error already carries its fix.
    // The generic "use a supervised `locus exec`" tail is wrong advice here.
    for args in [&["leave"][..], &["renew"], &["enter", "personal"]] {
        let err = stderr_str(&run_locus(home.path(), cwd.path(), None, &[], args));
        assert!(err.contains("fix (fresh setup): locus quickstart"), "{err}");
        assert!(
            !err.contains("explicit supervised"),
            "{args:?} must not be told to use `locus exec`:\n{err}"
        );
    }

    // An unset env: credential names the shell, the variable list and the next command.
    let cap = common::read_cap(home.path()).trim().to_string();
    let out = run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[],
        &["enter", "personal"],
    );
    assert!(out.status.success(), "{out:?}");
    let out = run_locus(
        home.path(),
        cwd.path(),
        Some(&cap),
        &[("GH_TOKEN", ""), ("VERCEL_TOKEN", "")],
        &["exec", "--", "true"],
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("export one of the env= variables in the shell that launches locus")
            && err.contains("`locus doctor`"),
        "{err}"
    );
    assert!(!err.contains("supply the value"), "{err}");
}

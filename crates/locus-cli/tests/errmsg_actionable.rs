//! User-visible errors name what happened, why, and the exact command to fix it.
//! Stack traces are suppressed by default (even with `RUST_BACKTRACE=1`) and
//! shown only under `--debug`.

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
    std::fs::read_to_string(home.join("control_capability"))
        .unwrap()
        .trim()
        .to_string()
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
fn not_pinned_names_what_why_and_fix_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let err = stderr_str(&run_locus(home.path(), cwd.path(), None, &[], &["whoami"]));
    assert!(err.contains("no active pin"), "{err}");
    assert!(err.contains("no binding is pinned"), "{err}");
    assert!(err.contains("`locus enter <alias>`"), "{err}");
    assert!(err.contains("`locus binding list`"), "{err}");
    assert!(err.contains("`locus quickstart`"), "{err}");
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

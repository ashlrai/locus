//! Behavior contracts for three user-facing commands that had no end-to-end
//! coverage: `locus upstream`, `locus completion` and `locus renew`.
#![cfg(unix)]

use serde_json::Value;
use std::process::{Command, Output};

fn locus(home: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_locus"))
        .args(args)
        .env_remove("LOCUS_CONTROL_CAPABILITY")
        .env_remove("LOCUS_SESSION_ID")
        .env("LOCUS_HOME", home)
        .env("NO_COLOR", "1")
        .current_dir(home)
        .output()
        .unwrap()
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

// ------------------------------------------------------------- upstream

#[test]
fn upstream_list_json_is_runnable_recipes_with_unique_ids() {
    let home = tempfile::tempdir().unwrap();
    let o = locus(home.path(), &["upstream", "list", "--json"]);
    assert!(o.status.success(), "{}", err(&o));
    let v: Value = serde_json::from_str(&out(&o)).unwrap();
    let recipes = v.as_array().unwrap();
    assert!(!recipes.is_empty());
    let mut ids = std::collections::BTreeSet::new();
    for r in recipes {
        let id = r["id"].as_str().unwrap();
        assert!(ids.insert(id.to_string()), "duplicate recipe id {id}");
        assert!(!r["command"].as_str().unwrap().is_empty(), "{id}");
        assert!(r["args"].is_array(), "{id}");
    }
}

#[test]
fn upstream_list_text_shows_every_recipe_with_a_pasteable_snippet() {
    let home = tempfile::tempdir().unwrap();
    let json: Value =
        serde_json::from_str(&out(&locus(home.path(), &["upstream", "list", "--json"]))).unwrap();
    let text = out(&locus(home.path(), &["upstream", "list"]));
    for r in json.as_array().unwrap() {
        let id = r["id"].as_str().unwrap();
        assert!(
            text.contains(&format!("upstream = {{ recipe = \"{id}\"")),
            "no snippet for {id}"
        );
    }
    assert!(text.contains("locus upstream suggest"));
}

#[test]
fn upstream_suggest_ignores_case_and_padding_and_matches_list_entries() {
    let home = tempfile::tempdir().unwrap();
    let all: Value =
        serde_json::from_str(&out(&locus(home.path(), &["upstream", "list", "--json"]))).unwrap();
    let plain = out(&locus(
        home.path(),
        &["upstream", "suggest", "github", "--json"],
    ));
    let loud = out(&locus(
        home.path(),
        &["upstream", "suggest", "  GitHub ", "--json"],
    ));
    assert_eq!(plain, loud);
    let picked: Value = serde_json::from_str(&plain).unwrap();
    let picked = picked.as_array().unwrap();
    assert!(!picked.is_empty());
    for r in picked {
        assert!(all.as_array().unwrap().contains(r), "{}", r["id"]);
    }
}

#[test]
fn upstream_suggest_unknown_provider_is_empty_not_an_error() {
    let home = tempfile::tempdir().unwrap();
    let o = locus(
        home.path(),
        &["upstream", "suggest", "no-such-provider", "--json"],
    );
    assert!(o.status.success());
    assert_eq!(out(&o).trim(), "[]");
    let o = locus(home.path(), &["upstream", "suggest", "no-such-provider"]);
    assert!(o.status.success());
    assert!(out(&o).contains("locus upstream list"), "{}", out(&o));
}

#[test]
fn upstream_suggest_blank_provider_fails_with_a_clear_message() {
    let home = tempfile::tempdir().unwrap();
    for blank in ["", "  "] {
        let o = locus(home.path(), &["upstream", "suggest", blank]);
        assert_eq!(o.status.code(), Some(1));
        let e = err(&o);
        assert!(e.contains("provider must be non-empty"), "{e}");
        assert!(e.contains("locus upstream list"), "{e}");
        assert!(!e.contains("``"), "empty backticks leak into message: {e}");
    }
}

// ----------------------------------------------------------- completion

#[test]
fn completion_emits_a_plain_script_for_every_shell_naming_every_command() {
    let home = tempfile::tempdir().unwrap();
    let help = out(&locus(home.path(), &["--help"]));
    // Top-level commands come from the "Commands:" table of `--help`.
    let commands: Vec<&str> = help
        .lines()
        .skip_while(|l| !l.starts_with("Commands:"))
        .skip(1)
        .take_while(|l| l.starts_with("  ") && !l.trim().is_empty())
        .filter_map(|l| l.split_whitespace().next())
        .filter(|c| *c != "help")
        .collect();
    assert!(commands.contains(&"renew") && commands.contains(&"upstream"));
    for shell in ["bash", "zsh", "fish", "elvish", "powershell"] {
        let o = locus(home.path(), &["completion", shell]);
        assert!(o.status.success(), "{shell}: {}", err(&o));
        let script = out(&o);
        assert!(!script.contains('\x1b'), "{shell}: ANSI in script");
        for c in &commands {
            assert!(script.contains(c), "{shell} completion misses `{c}`");
        }
    }
}

#[test]
fn completion_rejects_unknown_shell_with_usage_exit() {
    let home = tempfile::tempdir().unwrap();
    let o = locus(home.path(), &["completion", "nushell"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(out(&o).is_empty());
    assert!(err(&o).contains("possible values"));
}

// ---------------------------------------------------------------- renew

/// Quickstart pins `personal` under a supervising shell (the broker dies with
/// it), so everything that needs the live pin runs inside one `sh -c`.
fn in_pinned_shell(home: &std::path::Path, script: &str) -> Output {
    let full = format!(
        "\"$LOCUS_BIN\" quickstart >/dev/null 2>&1 || exit 90; \
         LOCUS_CONTROL_CAPABILITY=$(cat \"$LOCUS_HOME/control_capability\"); \
         export LOCUS_CONTROL_CAPABILITY; {script}"
    );
    Command::new("sh")
        .args(["-c", &full])
        .env_remove("LOCUS_SESSION_ID")
        .env("LOCUS_BIN", env!("CARGO_BIN_EXE_locus"))
        .env("LOCUS_HOME", home)
        .env("NO_COLOR", "1")
        .current_dir(home)
        .output()
        .unwrap()
}

#[test]
fn renew_without_a_pin_fails_closed_with_enter_hint() {
    let home = tempfile::tempdir().unwrap();
    assert!(locus(home.path(), &["init", "--with-samples"])
        .status
        .success());
    let o = locus(home.path(), &["renew"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(out(&o).is_empty());
    assert!(err(&o).contains("locus quickstart"), "{}", err(&o));
}

#[test]
fn renew_is_refused_unless_the_binding_opts_in() {
    let home = tempfile::tempdir().unwrap();
    let o = in_pinned_shell(home.path(), "\"$LOCUS_BIN\" renew --json");
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    let v: Value = serde_json::from_str(out(&o).trim()).unwrap();
    assert_eq!(v["schema"], "locus.error.v1");
    let msg = v["error"].as_str().unwrap();
    assert!(
        msg.contains("renew is disabled") && msg.contains("max_session_lifetime"),
        "{msg}"
    );
}

/// Give the sample `personal` binding the `max_session_lifetime` renew needs.
fn opt_in_to_renew(home: &std::path::Path) {
    assert!(locus(home, &["init", "--with-samples"]).status.success());
    let path = home.join("bindings/personal.toml");
    let toml = std::fs::read_to_string(&path).unwrap();
    assert!(toml.contains("max_ttl = \"12h\""));
    std::fs::write(
        &path,
        toml.replace(
            "max_ttl = \"12h\"",
            "max_ttl = \"12h\"\nmax_session_lifetime = \"24h\"",
        ),
    )
    .unwrap();
}

/// Re-pin short of the 12h cap so there is room to extend.
const REPIN_30M: &str =
    "\"$LOCUS_BIN\" leave >/dev/null && \"$LOCUS_BIN\" enter personal --ttl 30m >/dev/null";

#[test]
fn renew_json_extends_a_live_pin_within_its_lifetime_cap() {
    let home = tempfile::tempdir().unwrap();
    opt_in_to_renew(home.path());
    let o = in_pinned_shell(
        home.path(),
        &format!("{REPIN_30M} && \"$LOCUS_BIN\" renew --json && \"$LOCUS_BIN\" status --json"),
    );
    assert!(o.status.success(), "{}\n{}", out(&o), err(&o));
    let text = out(&o);
    let mut lines = text.lines();
    let v: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(v["renewed"], true);
    assert_eq!(v["binding"], "personal");
    let parse = |k: &str| {
        chrono::DateTime::parse_from_rfc3339(v[k].as_str().unwrap())
            .unwrap_or_else(|_| panic!("{k} not rfc3339"))
    };
    assert!(parse("expires_at") > parse("previous_expires_at"));
    assert!(parse("expires_at") <= parse("lifetime_ends_at"));
    assert!(v["capped_by"].is_string());
    // The renewed pin is still sealed and healthy.
    let status: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(status["ok"], true);
    assert_eq!(status["seal_ok"], true);
    assert_eq!(status["session_id"], v["session_id"]);
}

#[test]
fn renew_text_reports_binding_expiry_and_lifetime_end() {
    let home = tempfile::tempdir().unwrap();
    opt_in_to_renew(home.path());
    let o = in_pinned_shell(home.path(), &format!("{REPIN_30M} && \"$LOCUS_BIN\" renew"));
    assert!(o.status.success(), "{}\n{}", out(&o), err(&o));
    let text = out(&o);
    assert!(text.contains("renewed personal"), "{text}");
    assert!(
        text.contains("expires") && text.contains("capped by"),
        "{text}"
    );
    assert!(text.contains("lifetime ends") && text.contains("locus enter personal"));
}

#[test]
fn renew_at_the_cap_refuses_instead_of_pretending_to_extend() {
    let home = tempfile::tempdir().unwrap();
    opt_in_to_renew(home.path());
    // quickstart pins at the full 12h max_ttl, so there is nothing to add.
    let o = in_pinned_shell(home.path(), "\"$LOCUS_BIN\" renew --json");
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    let v: Value = serde_json::from_str(out(&o).trim()).unwrap();
    assert!(
        v["error"].as_str().unwrap().contains("renew again later"),
        "{v}"
    );
}

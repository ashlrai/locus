//! E2E behavior contracts for three daily-use surfaces that had only string or
//! error-text coverage:
//!
//! - `locus hook bash|zsh`: evaluated in a real shell, it exports the persisted
//!   control capability from where Locus stores it, keeps one the shell
//!   already carries, renders the prompt token for the live pin, registers
//!   auto-enter once, and auto-enters the workspace default only when opted in.
//! - `locus run`: the child acts as the requested binding while the global pin
//!   is untouched; the temporary session is removed on every exit path;
//!   `--share-pin` is the only way it replaces the global pin.
//! - `locus binding list`: rows sorted by file, value-free, `pinned` only on
//!   the live pin, `[]` on an empty store, fails closed on a malformed file.
//!
//! The authority broker is supervised by the shell that pinned, so every step
//! that needs the live pin runs inside one shell script. The control
//! capability is compared inside the shell and never printed.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;
use common::{stderr, stdout};

/// Directory holding the freshly built `locus`, first on PATH so the hook's
/// bare `locus` calls never reach an installed copy.
fn bin_dir() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_locus"))
        .parent()
        .unwrap()
        .to_path_buf()
}

/// Whether the named shell is installed. Runners without zsh (stock Ubuntu)
/// skip the zsh legs instead of failing on a missing binary; bash always runs.
fn has_shell(sh: &str) -> bool {
    let found = Command::new(sh)
        .args(["-c", "exit 0"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !found {
        eprintln!("skipping {sh} leg: {sh} is not installed");
    }
    found
}

/// Run `script` under `shell` with a scrubbed environment: a temporary HOME,
/// LOCUS_HOME only when given, and no inherited pin, capability or prompt hook.
fn shell(shell: &str, home: &Path, locus_home: Option<&Path>, script: &str) -> Output {
    let mut cmd = Command::new(shell);
    if shell == "zsh" {
        cmd.arg("-f"); // no rc files
    } else {
        cmd.args(["--noprofile", "--norc"]);
    }
    cmd.arg("-c")
        .arg(script)
        .env_clear()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin_dir().display()),
        )
        .env("HOME", home)
        .env("NO_COLOR", "1")
        .current_dir(home);
    if let Some(tmp) = std::env::var_os("TMPDIR") {
        cmd.env("TMPDIR", tmp);
    }
    if let Some(lh) = locus_home {
        cmd.env("LOCUS_HOME", lh);
    }
    cmd.output().expect("shell runs")
}

/// Quickstart (pins `personal` from the sample bindings), then load the hook.
fn pinned_prelude(sh: &str) -> String {
    format!("locus quickstart >/dev/null 2>&1 || exit 90\neval \"$(locus hook {sh})\" || exit 91\n")
}

/// Shell snippet: `cap=match` iff the exported capability equals the file.
const CAP_CHECK: &str = r#"_f="${LOCUS_HOME:-$HOME/.locus}/control_capability"
if [ -n "${LOCUS_CONTROL_CAPABILITY:-}" ] && [ "$LOCUS_CONTROL_CAPABILITY" = "$(cat "$_f")" ]; then echo cap=match; else echo cap=mismatch; fi
"#;

fn lines(o: &Output) -> Vec<String> {
    stdout(o).lines().map(str::to_owned).collect()
}

fn assert_ok(o: &Output) {
    assert!(
        o.status.success(),
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        o.status.code(),
        stdout(o),
        stderr(o)
    );
}

// ------------------------------------------------------------------ hook

#[test]
fn bash_hook_exports_capability_from_locus_home_and_renders_pin_prompt() {
    let home = tempfile::tempdir().unwrap();
    let lh = home.path().join("store");
    let script = format!(
        "{}{CAP_CHECK}echo \"prompt=$(_locus_prompt)\"\n\
         locus leave >/dev/null 2>&1 || exit 92\n\
         echo \"prompt=$(_locus_prompt)\"\n",
        pinned_prelude("bash")
    );
    let o = shell("bash", home.path(), Some(&lh), &script);
    assert_ok(&o);
    let out = lines(&o);
    assert_eq!(out[0], "cap=match", "{out:?}");
    // Readline-wrapped ANSI (cyan healthy pin, then red unpinned).
    assert_eq!(
        out[1],
        "prompt=\u{1}\u{1b}[0;36m\u{2}[locus:personal:personal]\u{1}\u{1b}[0m\u{2}"
    );
    assert_eq!(
        out[2],
        "prompt=\u{1}\u{1b}[0;31m\u{2}[locus:enter]\u{1}\u{1b}[0m\u{2}"
    );
}

#[test]
fn hook_falls_back_to_home_dot_locus_when_locus_home_is_unset() {
    for sh in ["bash", "zsh"] {
        if !has_shell(sh) {
            continue;
        }
        let home = tempfile::tempdir().unwrap();
        let script = format!("{}{CAP_CHECK}", pinned_prelude(sh));
        let o = shell(sh, home.path(), None, &script);
        assert_ok(&o);
        assert_eq!(lines(&o), ["cap=match"], "{sh}");
        assert!(home.path().join(".locus/control_capability").is_file());
    }
}

#[test]
fn hook_keeps_a_capability_the_shell_already_carries() {
    let home = tempfile::tempdir().unwrap();
    let lh = home.path().join("store");
    let script = "locus init >/dev/null 2>&1 || exit 90\n\
                  export LOCUS_CONTROL_CAPABILITY=operator-supplied\n\
                  eval \"$(locus hook bash)\"\n\
                  [ \"$LOCUS_CONTROL_CAPABILITY\" = operator-supplied ] && echo kept || echo replaced\n";
    let o = shell("bash", home.path(), Some(&lh), script);
    assert_ok(&o);
    assert_eq!(lines(&o), ["kept"]);
}

#[test]
fn bash_hook_registers_auto_enter_once_and_keeps_existing_prompt_command() {
    let home = tempfile::tempdir().unwrap();
    let lh = home.path().join("store");
    let script = "PROMPT_COMMAND=user_cmd\n\
                  eval \"$(locus hook bash)\"\n\
                  eval \"$(locus hook bash)\"\n\
                  echo \"pc=$PROMPT_COMMAND\"\n";
    let o = shell("bash", home.path(), Some(&lh), script);
    assert_ok(&o);
    assert_eq!(lines(&o), ["pc=_locus_auto_enter_on_cd;user_cmd"]);
}

#[test]
fn zsh_hook_auto_enters_workspace_default_on_cd_only_when_opted_in() {
    if !has_shell("zsh") {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let lh = home.path().join("store");
    let client = home.path().join("client");
    std::fs::create_dir(&client).unwrap();
    let script = format!(
        "{}eval \"$(locus hook zsh)\"\n\
         (cd client && locus workspace --default acme >/dev/null 2>&1) || exit 92\n\
         echo \"chpwd=${{#chpwd_functions[@]}}\"\n\
         cd client; locus status --oneline; cd ..\n\
         LOCUS_AUTO_ENTER=1\n\
         cd client; locus status --oneline\n\
         echo \"prompt=$(_locus_prompt)\"\n",
        pinned_prelude("zsh")
    );
    let o = shell("zsh", home.path(), Some(&lh), &script);
    assert_ok(&o);
    assert_eq!(
        lines(&o),
        [
            // Evaluating the hook twice still registers one chpwd hook.
            "chpwd=1",
            // Default off: changing into the workspace keeps the pin.
            "personal:personal",
            // Opted in: the chpwd hook entered the workspace default.
            "acme:acme-corp",
            "prompt=%F{cyan}[locus:acme:acme-corp]%f",
        ]
    );
}

// ------------------------------------------------------------------- run

/// Count of temporary `run-*.json` sessions left in the store.
const RUN_LEFT: &str = "echo \"run_left=$(ls \"$LOCUS_HOME/sessions\" | grep -c '^run-')\"\n";

#[test]
fn run_child_acts_as_binding_and_every_exit_path_leaves_global_pin_and_no_session() {
    let home = tempfile::tempdir().unwrap();
    let lh = home.path().join("store");
    let script = format!(
        "{p}\
         locus run -b acme -- sh -c 'echo \"child=$LOCUS_BINDING/$LOCUS_TENANT\"' 2>/dev/null; echo rc=$?\n\
         locus status --oneline\n{RUN_LEFT}\
         locus run -b acme -- sh -c 'exit 5' 2>/dev/null; echo rc=$?\n\
         locus status --oneline\n{RUN_LEFT}\
         locus run -b acme --strict-creds -- sh -c 'echo must-not-start' 2>/dev/null; echo rc=$?\n\
         locus status --oneline\n{RUN_LEFT}\
         locus run -b acme -- locus-no-such-command 2>/dev/null; echo rc=$?\n\
         locus status --oneline\n{RUN_LEFT}",
        p = pinned_prelude("bash")
    );
    let o = shell("bash", home.path(), Some(&lh), &script);
    assert_ok(&o);
    assert_eq!(
        lines(&o),
        [
            "child=acme/acme-corp",
            "rc=0",
            "personal:personal",
            "run_left=0",
            // The child's own code comes back; cleanup still ran.
            "rc=5",
            "personal:personal",
            "run_left=0",
            // --strict-creds refuses before the child starts (sample env refs
            // are unset in this scrubbed shell).
            "rc=1",
            "personal:personal",
            "run_left=0",
            "rc=127",
            "personal:personal",
            "run_left=0",
        ]
    );
}

#[test]
fn run_without_a_global_pin_leaves_none_and_share_pin_replaces_it() {
    let home = tempfile::tempdir().unwrap();
    let lh = home.path().join("store");
    let script = format!(
        "{p}locus leave >/dev/null 2>&1 || exit 92\n\
         locus run -b acme -- true 2>/dev/null; echo rc=$?\n\
         locus status --oneline\n{RUN_LEFT}\
         locus run -b acme --share-pin -- sh -c 'echo \"child=$LOCUS_BINDING\"' 2>/dev/null; echo rc=$?\n\
         locus status --oneline\n{RUN_LEFT}",
        p = pinned_prelude("bash")
    );
    let o = shell("bash", home.path(), Some(&lh), &script);
    assert_ok(&o);
    assert_eq!(
        lines(&o),
        [
            "rc=0",
            "unpinned",
            "run_left=0",
            "child=acme",
            "rc=0",
            "acme:acme-corp",
            "run_left=0",
        ]
    );
}

// ---------------------------------------------------------- binding list

fn locus(lh: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_locus"))
        .args(args)
        .env("LOCUS_HOME", lh)
        .env("NO_COLOR", "1")
        .env_remove("LOCUS_CONTROL_CAPABILITY")
        .env_remove("LOCUS_SESSION_ID")
        .current_dir(lh.parent().unwrap())
        .output()
        .expect("locus runs")
}

#[test]
fn binding_list_on_an_empty_store_is_an_empty_array_and_a_next_step() {
    let home = tempfile::tempdir().unwrap();
    let lh = home.path().join("store");
    assert_ok(&locus(&lh, &["init"]));
    let o = locus(&lh, &["--json", "binding", "list"]);
    assert_ok(&o);
    assert_eq!(stdout(&o).trim(), "[]");
    let o = locus(&lh, &["binding", "list"]);
    assert_ok(&o);
    assert!(
        stdout(&o).contains("no bindings — try `locus init --with-samples`"),
        "{}",
        stdout(&o)
    );
}

#[test]
fn binding_list_json_rows_are_sorted_value_free_and_mark_only_the_live_pin() {
    let home = tempfile::tempdir().unwrap();
    let lh = home.path().join("store");
    // `--json binding list` from inside the pinning shell sees the live pin.
    let script = format!("{}locus --json binding list\n", pinned_prelude("bash"));
    let o = shell("bash", home.path(), Some(&lh), &script);
    assert_ok(&o);
    let text = stdout(&o);
    // Bare array (documented unstamped list shape), no credential material.
    let rows: Vec<serde_json::Value> = serde_json::from_str(&text).expect("JSON array");
    assert!(!text.contains("credential"), "{text}");
    assert!(!text.contains("env:"), "{text}");
    let summary: Vec<(String, String, bool)> = rows
        .iter()
        .map(|r| {
            let mut keys: Vec<&str> = r.as_object().unwrap().keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                [
                    "alias",
                    "description",
                    "id",
                    "pinned",
                    "providers",
                    "tenant"
                ],
                "{r}"
            );
            assert!(r["providers"].as_array().is_some_and(|p| !p.is_empty()));
            (
                r["alias"].as_str().unwrap().to_owned(),
                r["tenant"].as_str().unwrap().to_owned(),
                r["pinned"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("acme".into(), "acme-corp".into(), false),
            ("personal".into(), "personal".into(), true),
        ]
    );
}

#[test]
fn binding_list_ignores_non_toml_files_and_fails_closed_on_a_malformed_binding() {
    let home = tempfile::tempdir().unwrap();
    let lh = home.path().join("store");
    assert_ok(&locus(&lh, &["init", "--with-samples"]));
    std::fs::write(lh.join("bindings/README.md"), "notes, not a binding\n").unwrap();
    let o = locus(&lh, &["--json", "binding", "list"]);
    assert_ok(&o);
    let rows: Vec<serde_json::Value> = serde_json::from_str(&stdout(&o)).unwrap();
    assert_eq!(rows.len(), 2);

    // A broken binding must never be silently dropped from the list.
    std::fs::write(lh.join("bindings/zeta.toml"), "not [valid\n").unwrap();
    let o = locus(&lh, &["binding", "list"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stdout(&o).is_empty(), "{}", stdout(&o));
    let err = stderr(&o);
    assert!(err.contains("binding 'zeta' is malformed"), "{err}");
    assert!(err.contains("locus doctor"), "{err}");
}

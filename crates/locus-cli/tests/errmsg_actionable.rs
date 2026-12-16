//! User-visible errors name what happened and the exact command to fix it.
use std::process::Command;

fn locus_stderr(args: &[&str]) -> String {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_locus"))
        .args(args)
        .env("LOCUS_HOME", home.path())
        .env_remove("LOCUS_CONTROL_CAPABILITY")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(!out.status.success());
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn binding_rm_without_yes_names_the_exact_command() {
    let err = locus_stderr(&["binding", "rm", "foo"]);
    assert!(err.contains("re-run `locus binding rm foo --yes`"), "{err}");
    assert!(err.contains("`locus binding show foo`"), "{err}");
    assert!(!err.contains("stack backtrace"), "{err}");
}

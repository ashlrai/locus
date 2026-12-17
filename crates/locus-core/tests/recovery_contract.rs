//! Public contract of the pin-recovery hints: the exact line a stuck operator
//! is told to paste, per `$SHELL`, and that an untrusted alias can never reach
//! it.

use locus_core::recovery::{
    dead_broker_recovery, hook_eval_command, is_plain_alias, is_stale_pin_error,
    recovery_for_error, stale_pin_recovery, user_hook_eval_command, ALIAS_PLACEHOLDER,
};
use locus_core::LocusError;
use std::sync::Mutex;

/// `SHELL` is process-global; tests that set it must not interleave.
static SHELL_ENV: Mutex<()> = Mutex::new(());

#[test]
fn hints_follow_the_users_shell_and_never_interpolate_a_hostile_alias() {
    let _guard = SHELL_ENV.lock().unwrap_or_else(|e| e.into_inner());
    for (shell, hook) in [
        (Some("/bin/zsh"), "eval \"$(locus hook zsh)\""),
        (Some("/usr/bin/fish"), "locus hook fish | source"),
        (Some("/bin/bash"), "eval \"$(locus hook bash)\""),
        (Some("/bin/dash"), "eval \"$(locus hook bash)\""),
        (None, "eval \"$(locus hook bash)\""),
    ] {
        match shell {
            Some(s) => std::env::set_var("SHELL", s),
            None => std::env::remove_var("SHELL"),
        }
        assert_eq!(user_hook_eval_command(), hook, "SHELL={shell:?}");
        assert_eq!(
            stale_pin_recovery(Some("acme")),
            format!("{hook}; locus leave --force; locus enter acme")
        );
        let dead = dead_broker_recovery(Some("acme"));
        assert!(
            dead.starts_with(&format!("{hook}; locus enter acme #")),
            "{dead}"
        );
        // The dead-broker fallback is a comment: a failed enter must not run `leave --force`.
        assert!(!dead.contains("; locus leave --force"), "{dead}");

        for bad in ["a; rm -rf ~", "$(id)", "a b", "", "`x`"] {
            for line in [
                stale_pin_recovery(Some(bad)),
                dead_broker_recovery(Some(bad)),
            ] {
                assert!(line.contains(ALIAS_PLACEHOLDER), "{line}");
                assert!(!line.contains(bad) || bad.is_empty(), "{line}");
            }
        }
    }
    assert_eq!(hook_eval_command("zsh"), "eval \"$(locus hook zsh)\"");
    assert_eq!(hook_eval_command("fish"), "locus hook fish | source");
}

#[test]
fn error_class_picks_between_enter_and_forced_teardown() {
    let _guard = SHELL_ENV.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("SHELL", "/bin/bash");
    let dead = [
        LocusError::AuthorityAnchorMismatch,
        LocusError::AuthorityAnchorUnavailable("gone".into()),
    ];
    for e in &dead {
        assert!(is_stale_pin_error(e));
        let line = recovery_for_error(e, Some("acme"));
        assert!(line.contains("locus enter acme #"), "{line}");
    }
    let json_err = serde_json::from_str::<serde_json::Value>("{").unwrap_err();
    for e in [
        LocusError::InvalidSeal,
        LocusError::LegacySessionSeal,
        LocusError::SessionExpired("2026-01-01T00:00:00Z".into()),
        LocusError::Json(json_err),
    ] {
        assert!(is_stale_pin_error(&e), "{e:?}");
        assert_eq!(
            recovery_for_error(&e, Some("acme")),
            "eval \"$(locus hook bash)\"; locus leave --force; locus enter acme"
        );
    }
    assert!(!is_stale_pin_error(&LocusError::NotPinned));
}

#[test]
fn plain_alias_boundaries() {
    assert!(is_plain_alias(&"a".repeat(64)));
    assert!(!is_plain_alias(&"a".repeat(65)));
    assert!(is_plain_alias("acme.prod_1-x"));
    for bad in ["", "a/b", "a\n", "a'b", "a\"b", "é", "a|b", "a&b", "a>b"] {
        assert!(!is_plain_alias(bad), "{bad:?}");
    }
}

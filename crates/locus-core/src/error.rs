use std::path::{Path, PathBuf};

use thiserror::Error;

/// The generic "use a supervised boundary" advice only fits messages that name
/// no command of their own; control-plane refusals (`leave`, `renew`, `enter`)
/// already carry their fix and must not be sent to `locus exec`.
fn executor_fix_suffix(msg: &str) -> &'static str {
    if msg.contains("`locus ") || msg.contains("locus quickstart") {
        ""
    } else {
        "; use an explicit supervised `locus exec`, `locus run`, or `locus ci run` boundary"
    }
}

#[derive(Debug, Error)]
pub enum LocusError {
    #[error("{}", CHILD_RSS_STOPPED_MSG)]
    ChildRssStopped,

    #[error("{0}")]
    Message(String),

    #[error("Phantom credential integration unsupported: trusted-terminal reveal cannot be used by Locus; use an explicitly supplied env:VAR reference until a supported scoped bridge is available; no Phantom credential was retrieved")]
    PhantomCredentialIntegrationUnsupported,

    #[error(
        "binding not found: {0} — no binding with that alias or id exists in $LOCUS_HOME/bindings; \
         list aliases with `locus binding list` or create one with `locus binding add {add}`",
        add = crate::recovery::alias_or_placeholder(.0)
    )]
    BindingNotFound(String),

    #[error(
        "no active pin: no binding is pinned for this session — run `locus enter <alias>` first \
         (list aliases with `locus binding list`, or run `locus quickstart` for a fresh setup)"
    )]
    NotPinned,

    #[error("invalid session seal: the pin file was edited, is unreadable, or was sealed by another key; clear it with `locus leave --force`, then `locus enter <alias>`")]
    InvalidSeal,

    #[error("legacy session seal is incomplete (pinned by an older locus); human re-pin required: `locus leave --force`, then `locus enter <alias>`")]
    LegacySessionSeal,

    #[error("binding authority mismatch: {0}; human re-pin required: `locus enter <alias>` (if refused, `locus leave --force` first)")]
    BindingAuthorityMismatch(String),

    #[error("session authority anchor unavailable: {0}; human re-pin required: {fix}", fix = REPIN_FIX)]
    AuthorityAnchorUnavailable(String),

    #[error("session authority generation is stale or unknown (the shell that pinned exited or the pin was replaced); human re-pin required: {fix}", fix = REPIN_FIX)]
    AuthorityAnchorMismatch,

    #[error("executor authority unavailable: {0}{suffix}", suffix = executor_fix_suffix(.0))]
    ExecutorAuthorityUnavailable(String),

    #[error(
        "session expired at {0}; clear it with `locus leave --force`, then `locus enter <alias>`"
    )]
    SessionExpired(String),

    /// Active pin was frozen after binding drift — human must re-pin.
    #[error("session_frozen: re-pin ({0}); the binding changed under the active pin. Review it with `locus binding show <alias>`, then `locus enter <alias>`")]
    SessionFrozen(String),

    /// The workspace's `.locus.toml` `allowed_bindings` excludes this binding.
    #[error(
        "binding `{alias}` is not allowed in this workspace ({policy} allows: {allowed}); \
         enter an allowed binding, add `{alias}` to allowed_bindings in {policy}, or pass --force",
        policy = .policy.display(),
        allowed = allowed_list(.allowed)
    )]
    BindingNotAllowed {
        alias: String,
        /// Path of the `.locus.toml` that refused it.
        policy: PathBuf,
        allowed: Vec<String>,
    },

    // The wrapped errors below are deliberately NOT `#[source]`/`#[from]`:
    // the Display already carries the inner text, and a source would make
    // anyhow's `{:#}` chain print it twice ("io: Permission denied: Permission
    // denied"). `From` impls are written out below instead.
    #[error("io: {0}")]
    Io(std::io::Error),

    #[error("{}", toml_summary(.0))]
    TomlDe(toml::de::Error),

    #[error("toml serialize: {0}")]
    TomlSer(toml::ser::Error),

    #[error("json: {0}")]
    Json(serde_json::Error),
}

/// A worker child exceeded its memory cap and was stopped. Names the cap knob.
pub const CHILD_RSS_STOPPED_MSG: &str = "worker stopped: the provider child process exceeded its memory (RSS) cap; \
raise `child_rss_cap_bytes` in the workspace `.locus.toml` (bytes) and retry the call, or check the provider for a runaway query";

/// Fix for a dead or stale broker generation. `locus enter` replaces such a
/// pin in place, so the hint is enter-first (no `leave --force`); the CLI
/// appends an alias- and shell-specific recipe, with the force-clear fallback,
/// when it knows the active alias. Agents cannot pin: this is operator text.
const REPIN_FIX: &str = "run `locus enter <alias>` from an operator shell";

impl From<std::io::Error> for LocusError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<toml::de::Error> for LocusError {
    fn from(e: toml::de::Error) -> Self {
        Self::TomlDe(e)
    }
}

impl From<toml::ser::Error> for LocusError {
    fn from(e: toml::ser::Error) -> Self {
        Self::TomlSer(e)
    }
}

impl From<serde_json::Error> for LocusError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}

pub type Result<T> = std::result::Result<T, LocusError>;

impl LocusError {
    pub fn msg(s: impl Into<String>) -> Self {
        Self::Message(s.into())
    }

    /// Allowlist refusal naming the policy file and what it does allow.
    pub fn binding_not_allowed(alias: &str, policy: &Path, allowed: &[String]) -> Self {
        Self::BindingNotAllowed {
            alias: alias.to_string(),
            policy: policy.to_path_buf(),
            allowed: allowed.to_vec(),
        }
    }
}

impl LocusError {
    /// A state file Locus owns that failed to read or parse. Names the file,
    /// says what is wrong without echoing any of its content (serde errors can
    /// quote values), and gives the command that recovers. `err` is a
    /// `serde_json` error for the parse case, `None` for an unreadable file.
    pub fn damaged_state(
        what: &str,
        path: &Path,
        read_err: Option<&std::io::Error>,
        parse_err: Option<&serde_json::Error>,
        fix: &str,
    ) -> Self {
        let why = match (read_err, parse_err) {
            (Some(io), _) => format!("could not be read: {}", io_reason(io)),
            (None, Some(e)) if e.is_eof() => format!(
                "is cut off (JSON ends early at line {}, column {})",
                e.line(),
                e.column()
            ),
            (None, Some(e)) if e.is_data() => {
                "has the wrong fields or values for this release".to_string()
            }
            (None, Some(e)) => format!(
                "is not valid JSON (line {}, column {})",
                e.line(),
                e.column()
            ),
            (None, None) => "is unreadable".to_string(),
        };
        Self::msg(format!(
            "{what} {} {why}; Locus fails closed on it — {fix}",
            path.display()
        ))
    }
}

/// One line: `TOML parse error at line 1, column 22: invalid array, expected `]``.
/// toml's own Display appends a multi-line excerpt of the source; that breaks
/// the one-line `error:` contract and can echo file content (a value pasted
/// into the wrong file) into terminals and logs, so it is dropped here.
fn toml_summary(e: &toml::de::Error) -> String {
    let display = e.to_string();
    let at = display
        .lines()
        .next()
        .filter(|line| line.starts_with("TOML parse error"))
        .unwrap_or("TOML parse error");
    let what: Vec<&str> = e
        .message()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if what.is_empty() {
        at.to_string()
    } else {
        format!("{at}: {}", what.join(", "))
    }
}

/// `Permission denied`, not `Permission denied (os error 13)`.
pub(crate) fn io_reason(e: &std::io::Error) -> String {
    let s = e.to_string();
    match s.split_once(" (os error") {
        Some((head, _)) => head.to_string(),
        None => s,
    }
}

fn allowed_list(allowed: &[String]) -> String {
    if allowed.is_empty() {
        "none".into()
    } else {
        allowed.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binding_not_allowed_lists_policy_aliases_and_overrides() {
        let err = LocusError::binding_not_allowed(
            "personal",
            Path::new("/w/.locus.toml"),
            &["acme".into(), "acme-ro".into()],
        );
        assert_eq!(
            err.to_string(),
            "binding `personal` is not allowed in this workspace (/w/.locus.toml allows: acme, acme-ro); \
             enter an allowed binding, add `personal` to allowed_bindings in /w/.locus.toml, or pass --force"
        );
    }

    #[test]
    fn damaged_state_names_file_and_fix_without_quoting_content() {
        let bad = serde_json::from_str::<serde_json::Value>("{\"secret-ish\": nope}").unwrap_err();
        let err = LocusError::damaged_state(
            "session file",
            Path::new("/h/sessions/active.json"),
            None,
            Some(&bad),
            "run `locus leave --force`",
        )
        .to_string();
        assert!(
            err.contains("session file /h/sessions/active.json is not valid JSON (line 1, column"),
            "{err}"
        );
        assert!(err.contains("run `locus leave --force`"), "{err}");
        assert!(
            !err.contains("secret-ish") && !err.contains("nope"),
            "{err}"
        );

        let cut = serde_json::from_str::<serde_json::Value>("{\"a\":").unwrap_err();
        let err =
            LocusError::damaged_state("x", Path::new("/p"), None, Some(&cut), "fix").to_string();
        assert!(err.contains("is cut off"), "{err}");

        let io = std::io::Error::from_raw_os_error(13);
        let err =
            LocusError::damaged_state("x", Path::new("/p"), Some(&io), None, "fix").to_string();
        assert!(
            err.contains("could not be read: Permission denied;"),
            "{err}"
        );
        assert!(!err.contains("os error"), "{err}");
    }

    #[test]
    fn binding_not_allowed_with_empty_list_says_none() {
        let err = LocusError::binding_not_allowed("x", Path::new("/w/.locus.toml"), &[]);
        assert!(err.to_string().contains("allows: none"), "{err}");
    }

    #[test]
    fn pin_errors_name_the_command_that_fixes_them() {
        for (err, needle) in [
            (
                LocusError::InvalidSeal,
                "`locus leave --force`, then `locus enter <alias>`",
            ),
            (
                LocusError::LegacySessionSeal,
                "`locus leave --force`, then `locus enter <alias>`",
            ),
            (
                LocusError::BindingAuthorityMismatch("x".into()),
                "`locus enter <alias>` (if refused, `locus leave --force` first)",
            ),
            (
                LocusError::SessionFrozen("drift".into()),
                "`locus binding show <alias>`",
            ),
            (
                LocusError::AuthorityAnchorUnavailable("no supervised broker".into()),
                "human re-pin required: run `locus enter <alias>` from an operator shell",
            ),
            (
                LocusError::AuthorityAnchorMismatch,
                "human re-pin required: run `locus enter <alias>` from an operator shell",
            ),
        ] {
            let text = err.to_string();
            assert!(text.contains(needle), "{text}");
        }
        assert!(LocusError::LegacySessionSeal
            .to_string()
            .contains("human re-pin required"));
    }

    #[test]
    fn wrapped_errors_do_not_repeat_their_cause_in_the_chain() {
        // anyhow's `{:#}` prints Display then every `source()`; a source here
        // would print "io: Permission denied: Permission denied".
        let io = LocusError::from(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Permission denied (os error 13)",
        ));
        assert_eq!(io.to_string(), "io: Permission denied (os error 13)");
        let json = LocusError::from(serde_json::from_str::<u8>("x").unwrap_err());
        let toml = LocusError::from(toml::from_str::<toml::Value>("[").unwrap_err());
        for err in [&io, &json, &toml] {
            assert!(std::error::Error::source(err).is_none(), "{err}");
        }
    }

    #[test]
    fn toml_parse_errors_are_one_line_without_a_source_excerpt() {
        let src = "token = \"do-not-echo\" trailing\n";
        let err = LocusError::from(toml::from_str::<toml::Value>(src).unwrap_err()).to_string();
        assert!(err.starts_with("TOML parse error at line "), "{err}");
        assert!(err.contains("expected"), "{err}");
        assert!(!err.contains('\n'), "{err}");
        assert!(!err.contains("do-not-echo"), "{err}");
        assert!(!err.contains(" | "), "{err}");
    }

    #[test]
    fn session_expired_names_leave_force_then_enter() {
        let err = LocusError::SessionExpired("2026-10-16T00:00:00+00:00".into());
        assert_eq!(
            err.to_string(),
            "session expired at 2026-10-16T00:00:00+00:00; clear it with `locus leave --force`, then `locus enter <alias>`"
        );
    }

    #[test]
    fn not_pinned_and_binding_not_found_name_fix_commands_safely() {
        let np = LocusError::NotPinned.to_string();
        assert!(np.contains("no binding is pinned"), "{np}");
        assert!(np.contains("`locus enter <alias>`"), "{np}");
        assert!(np.contains("`locus binding list`"), "{np}");
        assert!(np.contains("`locus quickstart`"), "{np}");

        let plain = LocusError::BindingNotFound("acme".into()).to_string();
        assert!(plain.contains("binding not found: acme"), "{plain}");
        assert!(plain.contains("`locus binding list`"), "{plain}");
        assert!(plain.contains("`locus binding add acme`"), "{plain}");

        let hostile = LocusError::BindingNotFound("$(id)".into()).to_string();
        assert!(hostile.contains("`locus binding add <alias>`"), "{hostile}");
        assert!(!hostile.contains("`locus binding add $(id)`"), "{hostile}");
    }

    #[test]
    fn empty_graph_passphrase_names_the_env_var() {
        let graph = crate::graph::decrypt_graph(b"x", "")
            .err()
            .unwrap()
            .to_string();
        assert!(graph.contains("LOCUS_GRAPH_PASSPHRASE"), "{graph}");
    }
}

#[cfg(test)]
mod executor_fix_suffix_tests {
    use super::LocusError;

    #[test]
    fn generic_boundary_advice_only_when_the_message_names_no_command() {
        let bare = LocusError::ExecutorAuthorityUnavailable("no executor".into()).to_string();
        assert!(bare.ends_with("`locus ci run` boundary"), "{bare}");
        let own_fix = LocusError::ExecutorAuthorityUnavailable(
            "capability empty; run `locus quickstart`".into(),
        )
        .to_string();
        assert!(!own_fix.contains("explicit supervised"), "{own_fix}");
    }
}

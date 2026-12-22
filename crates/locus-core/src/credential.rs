//! CredentialRef resolution.
//!
//! Formats:
//! - `phm:NAME`     — retained reference; resolution requires an unavailable scoped bridge
//! - `env:VAR`      — read from process environment
//! - `test:VALUE`   — compiled unit tests only; release binaries always reject it
//!
//! Values are held in `Zeroizing<String>` and must only be injected into
//! worker env maps — never returned over MCP or printed to agent-facing stdout.

use crate::error::{LocusError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// Process-lifetime cache of `phantom --version` success.
///
/// Doctor, agent report, forensics, and the dashboard all need to know whether
/// Phantom is on PATH. Shelling out on every probe is slow (and dashboard polls
/// `/api/doctor` often). Probe once per process; result is sticky for the life
/// of the binary.
pub fn phantom_on_path() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(probe_phantom_version)
}

/// Hard deadline for the `phantom --version` PATH probe. Same fail-closed
/// treatment as any metadata probe: a wedged binary must never hang doctor,
/// verify, or the dashboard poll — probe failure just means "not on PATH".
const PHANTOM_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// True when some PATH entry holds a file named `phantom`. A spawn can only
/// succeed if this does, so the cheap stat walk lets the common "Phantom not
/// installed" case skip the fork/exec attempt (and its reader thread) entirely.
fn phantom_file_on_path() -> bool {
    crate::isolation::find_on_path("phantom").is_some()
}

fn probe_phantom_version() -> bool {
    if !phantom_file_on_path() {
        return false;
    }
    let mut cmd = Command::new("phantom");
    cmd.arg("--version");
    run_capture_stdout_with_deadline(cmd, PHANTOM_PROBE_TIMEOUT, "phantom --version")
        .map(|(status, _)| status.success())
        .unwrap_or(false)
}

/// Parsed credential reference (no secret material).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CredentialRef {
    /// Phantom vault secret name.
    Phantom { name: String },
    /// Environment variable in the parent process.
    Env { var: String },
    /// Test-only plaintext (gated).
    Test { value: String },
    /// Unrecognized / unsupported scheme.
    Unknown { raw: String },
}

impl CredentialRef {
    pub fn parse(raw: &str) -> Self {
        let raw = raw.trim();
        if let Some(rest) = raw.strip_prefix("phm:") {
            return Self::Phantom {
                name: rest.to_string(),
            };
        }
        if let Some(rest) = raw.strip_prefix("env:") {
            return Self::Env {
                var: rest.to_string(),
            };
        }
        if let Some(rest) = raw.strip_prefix("test:") {
            return Self::Test {
                value: rest.to_string(),
            };
        }
        Self::Unknown {
            raw: raw.to_string(),
        }
    }

    /// Parse and validate a reference accepted in a binding.
    ///
    /// Only explicit supported schemes are accepted. `test:` is compiled out
    /// of production acceptance and cannot be enabled by environment.
    pub fn validate(raw: &str) -> Result<Self> {
        if raw != raw.trim() {
            return Err(invalid_ref_because(
                "it has leading or trailing whitespace (often a copy-paste artifact); remove it",
            ));
        }
        let parsed = Self::parse(raw);
        // Each refusal names the scheme rule that failed; none echoes `raw`,
        // which may be a token pasted where a pointer belongs.
        match &parsed {
            Self::Phantom { name } if valid_phantom_name(name) => Ok(parsed),
            Self::Phantom { .. } => Err(invalid_ref_because(
                "`phm:` must be followed by an UPPER_SNAKE_CASE Phantom name (e.g. `phm:GITHUB_TOKEN`); \
                 Locus cannot resolve `phm:` refs yet, so use `env:VAR` to run with the credential",
            )),
            Self::Env { var } if is_env_var_name(var) => Ok(parsed),
            Self::Env { .. } => Err(invalid_ref_because(
                "`env:` must be followed by an environment variable name (letters, digits, '_'; not starting with a digit)",
            )),
            Self::Test { value } if value.is_empty() => Err(invalid_ref()),
            Self::Test { .. } if cfg!(test) => Ok(parsed),
            Self::Test { .. } => Err(invalid_ref_because(
                "`test:` refs exist only for Locus's own unit tests and release binaries reject them; use `env:VAR`",
            )),
            Self::Unknown { raw } if raw.is_empty() => {
                Err(invalid_ref_because("it is empty; pass a pointer"))
            }
            Self::Unknown { .. } => Err(invalid_ref()),
        }
    }

    /// Safe source label for agent-facing metadata. Never includes the ref name.
    pub fn source(&self) -> &'static str {
        match self {
            Self::Phantom { .. } => "phantom",
            Self::Env { .. } => "environment",
            Self::Test { .. } => "test",
            Self::Unknown { .. } => "unsupported",
        }
    }

    /// Presence probe: whether the credential is usable in this process.
    ///
    /// For `env:` refs, check existence and UTF-8 validity (exactly what
    /// [`resolve`] accepts), then zeroize the environment value's owned copy.
    pub fn present(&self) -> bool {
        match self {
            // A stored Phantom ref alone is never usable — no scoped bridge exists.
            Self::Phantom { .. } => false,
            Self::Env { var } => std::env::var_os(var).is_some_and(|value| {
                let present = value.to_str().is_some();
                let _value = Zeroizing::new(value.into_encoded_bytes());
                present
            }),
            // Inline plaintext; production binaries reject `test:` at validation.
            Self::Test { .. } => cfg!(test),
            Self::Unknown { .. } => false,
        }
    }
}

/// Agent-safe credential metadata. `present` reports whether the credential is
/// usable in this process. The reference name/value is absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialMetadata {
    pub present: bool,
    pub source: String,
}

pub fn credential_metadata(raw: &str) -> CredentialMetadata {
    let parsed = CredentialRef::parse(raw);
    CredentialMetadata {
        // A reference by itself does not mean its credential can be used.
        // Presence is a probe only; the reporting path retains no secret (#173).
        present: parsed.present(),
        source: parsed.source().to_string(),
    }
}

/// Safe resolution failure metadata. Locator names and provider stderr are absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialResolutionIssue {
    pub provider: String,
    pub source: String,
    pub code: String,
}

impl fmt::Display for CredentialResolutionIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "provider={} source={} code={}",
            self.provider, self.source, self.code
        )
    }
}

#[derive(Debug)]
pub struct ResolvedBindingSecrets {
    pub env: BTreeMap<String, Zeroizing<String>>,
    pub issues: Vec<CredentialResolutionIssue>,
}

/// Normalize a provider name for diagnostics: lowercase `[A-Za-z0-9_-]{1,64}`,
/// anything else becomes `unknown`. The single label used by every
/// [`CredentialResolutionIssue::provider`] — callers that match issues back to
/// bindings must normalize with this same function.
pub fn safe_provider_label(provider: &str) -> String {
    if !provider.is_empty()
        && provider.len() <= 64
        && provider
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        provider.to_ascii_lowercase()
    } else {
        "unknown".into()
    }
}

/// Phantom Secrets name grammar, shared by reference validation and metadata probes.
/// Names are identifiers, never secret values or command-line fragments.
pub fn valid_phantom_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 256
        && (bytes[0].is_ascii_uppercase() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
}

/// Environment variable name grammar `[A-Za-z_][A-Za-z0-9_]*`, no length cap.
/// The one implementation; callers that bound the length add their own cap.
pub(crate) fn is_env_var_name(name: &str) -> bool {
    let b = name.as_bytes();
    matches!(b.first(), Some(c) if *c == b'_' || c.is_ascii_alphabetic())
        && b.iter().all(|c| *c == b'_' || c.is_ascii_alphanumeric())
}

fn invalid_ref() -> LocusError {
    LocusError::msg(
        "invalid credential_ref: bindings store credential pointers, never raw tokens — \
         use explicit `env:VAR` (supported for resolution) or `phm:NAME` (e.g. `--credential-ref env:GH_TOKEN`)",
    )
}

/// A ref with a known scheme (or none at all) that breaks one specific rule.
fn invalid_ref_because(why: &str) -> LocusError {
    LocusError::msg(format!(
        "invalid credential_ref: {why} — e.g. `--credential-ref env:GH_TOKEN`"
    ))
}

/// Convert only a conservative legacy bare Phantom name. Unsafe input is never returned.
pub fn migrate_legacy_phantom_ref(raw: &str) -> Option<String> {
    if valid_phantom_name(raw) {
        Some(format!("phm:{raw}"))
    } else {
        None
    }
}

/// Resolve a credential ref to a secret value.
///
/// # Safety
/// Caller must not log or serialize the returned value into agent context.
pub fn resolve(cred: &CredentialRef) -> Result<Zeroizing<String>> {
    match cred {
        CredentialRef::Phantom { .. } => Err(LocusError::PhantomCredentialIntegrationUnsupported),
        CredentialRef::Env { var } => {
            let v = std::env::var(var).map_err(|_| {
                LocusError::msg(
                    "credential unavailable (source=environment): the referenced env:VAR variable is not set — \
                     export it in the environment before running `locus exec`, or inspect setup with `locus doctor`",
                )
            })?;
            Ok(Zeroizing::new(v))
        }
        CredentialRef::Test { value } => {
            if !cfg!(test) {
                return Err(LocusError::msg(
                    "credential source unsupported: `test:` references only exist inside \
                     compiled unit tests and production binaries reject them — replace \
                     it with a supported `env:VAR` reference (`locus binding show <alias>` \
                     to inspect, then edit $LOCUS_HOME/bindings/<alias>.toml or re-run \
                     `locus binding add <alias> --credential-ref env:VAR --force`)",
                ));
            }
            Ok(Zeroizing::new(value.clone()))
        }
        CredentialRef::Unknown { .. } => Err(invalid_ref()),
    }
}

/// Preflight only operations that request credential resolution.
/// Reference parsing/storage remains available for migration and metadata.
pub fn ensure_binding_credential_resolution_supported(
    binding: &crate::binding::Binding,
) -> Result<()> {
    if binding.providers.iter().any(|provider| {
        matches!(
            CredentialRef::parse(&provider.credential_ref),
            CredentialRef::Phantom { .. }
        )
    }) {
        return Err(LocusError::PhantomCredentialIntegrationUnsupported);
    }
    Ok(())
}

/// Map provider → standard env var names that receive the resolved secret.
pub fn inject_keys_for_provider(provider: &str) -> &'static [&'static str] {
    match provider.to_ascii_lowercase().as_str() {
        "supabase" => &["SUPABASE_ACCESS_TOKEN"],
        "github" => &["GH_TOKEN", "GITHUB_TOKEN", "GITHUB_PERSONAL_ACCESS_TOKEN"],
        "vercel" => &["VERCEL_TOKEN"],
        "cloudflare" => &["CLOUDFLARE_API_TOKEN"],
        "aws" => crate::adapters::aws::CREDENTIAL_ENV_KEYS,
        "resend" => &["RESEND_API_KEY"],
        "stripe" => &["STRIPE_API_KEY", "STRIPE_SECRET_KEY"],
        "openai" => &["OPENAI_API_KEY"],
        "anthropic" => &["ANTHROPIC_API_KEY"],
        "xai" => &["XAI_API_KEY"],
        _ => &[],
    }
}

/// Custom keys come only from a verified community contract and supported env refs.
pub fn inject_keys_for_binding_provider(
    provider: &crate::binding::ProviderBinding,
) -> Result<Vec<String>> {
    let Some(manifest) = provider.verified_community_adapter()? else {
        return Ok(inject_keys_for_provider(&provider.provider)
            .iter()
            .map(|key| (*key).to_owned())
            .collect());
    };
    let Some(key) = manifest.credential_env.as_deref() else {
        return Ok(Vec::new());
    };
    let prefix = format!(
        "{}_",
        provider.provider.to_ascii_uppercase().replace('-', "_")
    );
    let suffix = key.strip_prefix(&prefix).unwrap_or("");
    let source = CredentialRef::validate(&provider.credential_ref)?;
    let supported_source = matches!(&source, CredentialRef::Env { var }
        if ![
            crate::authority_anchor::CONTROL_CAPABILITY_ENV,
            crate::authority_anchor::EXECUTOR_CAPABILITY_ENV,
            "LOCUS_SEAL",
            crate::adapter_registry::LOCUS_ADAPTER_TRUST_KEYS_ENV,
            "LOCUS_REGISTRY_SIGNING_KEY",
        ].iter().any(|reserved| var.eq_ignore_ascii_case(reserved)));
    if !is_env_var_name(key)
        || key != key.to_ascii_uppercase()
        || !matches!(suffix, "API_KEY" | "TOKEN" | "ACCESS_TOKEN" | "SECRET_KEY")
        || key.starts_with("LOCUS_")
        || !supported_source
    {
        return Err(LocusError::msg(
            "community credential mapping requires a provider-local key and supported env \
             reference — the adapter's credential_env must be an all-caps `<PROVIDER>_API_KEY|\
             TOKEN|ACCESS_TOKEN|SECRET_KEY` name that is not a reserved LOCUS_* variable, and \
             the binding's credential_ref must be `env:VAR`; inspect both with \
             `locus binding show <alias>` and `locus adapter verify`",
        ));
    }
    Ok(vec![key.to_string()])
}

/// Report unsupported Phantom credential references without invoking the
/// binary or opening a vault. Installation/name presence cannot prove that
/// a scoped credential bridge is available.
pub fn collect_unresolved_phm_refs(
    store: &crate::store::Store,
) -> Result<Vec<CredentialResolutionIssue>> {
    Ok(unresolved_phm_refs(&store.load_bindings()?))
}

/// [`collect_unresolved_phm_refs`] over already-loaded bindings, so doctor
/// reads and parses each binding file once.
pub(crate) fn unresolved_phm_refs(
    bindings: &[crate::binding::Binding],
) -> Vec<CredentialResolutionIssue> {
    let mut unresolved = Vec::new();
    for binding in bindings {
        for provider in &binding.providers {
            if matches!(
                CredentialRef::parse(&provider.credential_ref),
                CredentialRef::Phantom { .. }
            ) {
                unresolved.push(CredentialResolutionIssue {
                    provider: safe_provider_label(&provider.provider),
                    source: "phantom".into(),
                    code: "unsupported-integration".into(),
                });
            }
        }
    }
    unresolved.sort_by(|a, b| a.provider.cmp(&b.provider));
    unresolved.dedup_by(|a, b| a.provider == b.provider);
    unresolved
}

/// Cap on concurrent stdout-reader helper threads (short-lived readers plus
/// any left behind after a deadline kill by a grandchild that escaped the
/// process-group kill and still holds the pipe). At the cap, new
/// deadline-guarded children are refused (fail closed) — a repeatedly wedged
/// phantom can never accumulate unbounded blocked threads.
const MAX_LIVE_READERS: usize = 16;

static LIVE_READERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// RAII slot in the live-reader budget; held by the reader thread for its
/// whole life so the count stays honest even for detached threads.
struct ReaderSlot;

impl ReaderSlot {
    fn try_acquire() -> Option<Self> {
        use std::sync::atomic::Ordering;
        let prev = LIVE_READERS.fetch_add(1, Ordering::SeqCst);
        if prev >= MAX_LIVE_READERS {
            LIVE_READERS.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Self)
    }
}

impl Drop for ReaderSlot {
    fn drop(&mut self) {
        LIVE_READERS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(all(test, unix))]
fn live_reader_count() -> usize {
    LIVE_READERS.load(std::sync::atomic::Ordering::SeqCst)
}

/// Kill the child and (on Unix) its whole process group — a wrapper shell
/// that forked the real binary would otherwise leave a grandchild holding
/// the stdout pipe open forever. The child was made its own process-group
/// leader at spawn (`setpgid` in `pre_exec`).
fn kill_child_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // Negative pid targets the process group. Best-effort: if setpgid
        // failed at spawn this is a no-op and the plain kill below applies.
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Bounded reap of the stdout reader thread after the child tree was killed:
/// the group kill closes the pipe in the overwhelmingly common case, so the
/// thread finishes almost immediately — join it. A pathological survivor
/// (grandchild that re-set its own process group) leaves the thread detached;
/// its [`ReaderSlot`] keeps the live count honest and [`MAX_LIVE_READERS`]
/// bounds accumulation (fail closed at the cap).
fn reap_reader_bounded(reader: std::thread::JoinHandle<Vec<u8>>) {
    let deadline = Instant::now() + Duration::from_millis(500);
    while !reader.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if reader.is_finished() {
        let _ = reader.join();
    }
}

/// Run `cmd` capturing stdout, hard-killing the child (and, on Unix, its
/// process group) at `timeout` — std `try_wait` poll loop with a small sleep.
/// Stdout is drained on a helper thread so a full pipe can never block the
/// child before the deadline check; the thread budget is capped so timeouts
/// can never leak unbounded blocked readers.
fn run_capture_stdout_with_deadline(
    mut cmd: Command,
    timeout: Duration,
    label: &str,
) -> Result<(std::process::ExitStatus, Vec<u8>)> {
    let Some(slot) = ReaderSlot::try_acquire() else {
        return Err(LocusError::msg(format!(
            "cannot run {label}: helper thread budget exhausted (wedged children?) — \
             retry the command; if it persists, restart the `locus` process"
        )));
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Own process group so the deadline kill takes out grandchildren too
        // (the stdout pipe then closes and the reader thread exits instead of
        // blocking forever).
        unsafe {
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            let fix = if e.kind() == std::io::ErrorKind::NotFound {
                " — the program is not installed or not on PATH; install it, or use an explicit \
                 `env:VAR` credential reference, which needs no helper"
            } else {
                ""
            };
            LocusError::msg(format!(
                "cannot run {label}: {}{fix}",
                crate::error::io_reason(&e)
            ))
        })?;
    let stdout_pipe = child.stdout.take();
    let reader = match std::thread::Builder::new()
        .name(format!("locus-cred-reader ({label})"))
        .spawn(move || {
            let _slot = slot;
            let mut buf = Vec::new();
            if let Some(mut out) = stdout_pipe {
                use std::io::Read;
                let _ = out.read_to_end(&mut buf);
            }
            buf
        }) {
        Ok(handle) => handle,
        Err(e) => {
            kill_child_tree(&mut child);
            return Err(LocusError::msg(format!(
                "cannot run {label}: {e} — retry the command"
            )));
        }
    };

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = reader.join().unwrap_or_default();
                return Ok((status, stdout));
            }
            Ok(None) if Instant::now() >= deadline => {
                kill_child_tree(&mut child);
                reap_reader_bounded(reader);
                return Err(LocusError::msg(format!(
                    "{label} timed out after {timeout:?} — child killed; run it by hand to see why it hangs, then retry"
                )));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                kill_child_tree(&mut child);
                reap_reader_bounded(reader);
                return Err(LocusError::msg(format!("cannot run {label}: {e}")));
            }
        }
    }
}

/// Resolve all provider credentials for a binding into env var injections.
/// Returns map of env_key → secret. Values must not be logged.
pub fn resolve_binding_secrets(binding: &crate::binding::Binding) -> ResolvedBindingSecrets {
    let mut out = BTreeMap::new();
    let mut issues = Vec::new();
    for p in &binding.providers {
        let cred = CredentialRef::parse(&p.credential_ref);
        let keys = match inject_keys_for_binding_provider(p) {
            Ok(keys) if !keys.is_empty() => keys,
            Ok(_) => {
                issues.push(CredentialResolutionIssue {
                    provider: safe_provider_label(&p.provider),
                    source: cred.source().into(),
                    code: "unsupported-mapping".into(),
                });
                continue;
            }
            Err(_) => {
                issues.push(CredentialResolutionIssue {
                    provider: safe_provider_label(&p.provider),
                    source: cred.source().into(),
                    code: "invalid-adapter-contract".into(),
                });
                continue;
            }
        };
        let value = match resolve(&cred) {
            Ok(v) => v,
            Err(error) => {
                issues.push(CredentialResolutionIssue {
                    provider: safe_provider_label(&p.provider),
                    source: cred.source().into(),
                    code: if matches!(error, LocusError::PhantomCredentialIntegrationUnsupported) {
                        "unsupported-integration"
                    } else {
                        "unavailable"
                    }
                    .into(),
                });
                continue;
            }
        };
        if value.is_empty()
            && p.upstream
                .as_ref()
                .is_some_and(|upstream| upstream.community_adapter.is_some())
        {
            issues.push(CredentialResolutionIssue {
                provider: safe_provider_label(&p.provider),
                source: cred.source().into(),
                code: "unavailable".into(),
            });
            continue;
        }
        if p.provider.eq_ignore_ascii_case("aws") {
            match crate::adapters::aws::credential_env(&value) {
                Ok(env) => out.extend(env),
                Err(_) => issues.push(CredentialResolutionIssue {
                    provider: safe_provider_label(&p.provider),
                    source: cred.source().into(),
                    code: "invalid-credential-bundle".into(),
                }),
            }
        } else {
            for key in keys {
                out.insert(key, Zeroizing::new(value.as_str().to_string()));
            }
        }
    }
    ResolvedBindingSecrets { env: out, issues }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_var_name_grammar_is_uncapped_ascii_identifier() {
        for ok in ["A", "_", "_1", "a1", "GH_TOKEN", &"A".repeat(256)] {
            assert!(is_env_var_name(ok), "{ok}");
        }
        for bad in ["", "1A", "A-B", "A B", "A=B", "A*", "\u{e9}", "A\u{e9}"] {
            assert!(!is_env_var_name(bad), "{bad}");
        }
        // Callers bound the length themselves: inherit-env at 64 bytes.
        assert!(crate::inherit_env::is_exact_name(&"A".repeat(64)));
        assert!(!crate::inherit_env::is_exact_name(&"A".repeat(65)));
    }

    #[test]
    fn phantom_names_match_vault_grammar_and_migration() {
        for name in ["A", "_", "FAKE_FIXTURE_123", &"A".repeat(256)] {
            assert!(CredentialRef::validate(&format!("phm:{name}")).is_ok());
            assert_eq!(
                migrate_legacy_phantom_ref(name),
                Some(format!("phm:{name}"))
            );
        }
        for name in ["", "lower", "1ABC", "A-B", "A.B", "A B", &"A".repeat(257)] {
            assert!(CredentialRef::validate(&format!("phm:{name}")).is_err());
            assert!(migrate_legacy_phantom_ref(name).is_none());
        }
    }

    #[test]
    fn parse_formats() {
        assert_eq!(
            CredentialRef::parse("phm:FOO"),
            CredentialRef::Phantom { name: "FOO".into() }
        );
        assert_eq!(
            CredentialRef::parse("env:BAR"),
            CredentialRef::Env { var: "BAR".into() }
        );
        assert!(matches!(
            CredentialRef::parse("BARE"),
            CredentialRef::Unknown { .. }
        ));
    }

    #[test]
    fn validation_rejects_bare_tokens_and_bad_explicit_refs_without_echoing_them() {
        for raw in ["sk_live_canary_secret", "ghp_canary_secret", "oauth:token"] {
            let err = CredentialRef::validate(raw).unwrap_err().to_string();
            assert!(!err.contains(raw), "validation error leaked candidate ref");
        }
        for raw in ["phm:", "env:NOT-A-VAR", " env:GOOD"] {
            assert!(CredentialRef::validate(raw).is_err());
        }
    }

    #[test]
    fn validation_names_the_rule_each_bad_ref_breaks() {
        for (raw, rule) in [
            (" env:GOOD", "leading or trailing whitespace"),
            (
                "env:9-canary-x",
                "`env:` must be followed by an environment variable name",
            ),
            ("phm:lower-canary", "UPPER_SNAKE_CASE Phantom name"),
            ("", "it is empty"),
            ("sk_live_canary_secret", "never raw tokens"),
        ] {
            let err = CredentialRef::validate(raw).unwrap_err().to_string();
            assert!(err.starts_with("invalid credential_ref: "), "{err}");
            assert!(err.contains(rule), "{raw:?}: {err}");
            assert!(err.contains("--credential-ref env:GH_TOKEN"), "{err}");
            for leaked in ["9-canary-x", "lower-canary", "canary_secret"] {
                assert!(!err.contains(leaked), "echoed the candidate ref: {err}");
            }
        }
    }

    #[test]
    fn metadata_never_contains_reference_name_or_value() {
        let metadata = credential_metadata("phm:TOP_SECRET_CANARY");
        let json = serde_json::to_string(&metadata).unwrap();
        assert_eq!(metadata.source, "phantom");
        assert!(!metadata.present);
        assert!(!json.contains("TOP_SECRET_CANARY"));
    }

    #[test]
    fn metadata_present_tracks_environment_resolution() {
        if !crate::test_support::run_in_isolated_process(
            module_path!(),
            "metadata_present_tracks_environment_resolution",
        ) {
            return;
        }
        const VAR: &str = "LOCUS_TEST_METADATA_CREDENTIAL";
        std::env::remove_var(VAR);
        let missing = credential_metadata(&format!("env:{VAR}"));
        assert_eq!(missing.source, "environment");
        assert!(!missing.present);

        std::env::set_var(VAR, "metadata-test-value");
        let available = credential_metadata(&format!("env:{VAR}"));
        assert!(available.present);
        let json = serde_json::to_string(&available).unwrap();
        assert!(!json.contains("metadata-test-value"));
    }

    #[cfg(unix)]
    #[test]
    fn metadata_reports_non_unicode_environment_credential_as_unavailable() {
        use std::os::unix::ffi::OsStringExt;

        if !crate::test_support::run_in_isolated_process(
            module_path!(),
            "metadata_reports_non_unicode_environment_credential_as_unavailable",
        ) {
            return;
        }
        const VAR: &str = "LOCUS_TEST_METADATA_NON_UNICODE";
        std::env::set_var(VAR, std::ffi::OsString::from_vec(vec![0xff]));
        let metadata = credential_metadata(&format!("env:{VAR}"));
        assert_eq!(metadata.source, "environment");
        assert!(!metadata.present);
    }

    #[test]
    fn resolve_env_and_test() {
        if !crate::test_support::run_in_isolated_process(module_path!(), "resolve_env_and_test") {
            return;
        }
        std::env::set_var("LOCUS_TEST_SECRET_XYZ", "s3cret");
        let v = resolve(&CredentialRef::Env {
            var: "LOCUS_TEST_SECRET_XYZ".into(),
        })
        .unwrap();
        assert_eq!(v.as_str(), "s3cret");

        assert!(CredentialRef::validate("test:tval").is_ok());
        let v = resolve(&CredentialRef::Test {
            value: "tval".into(),
        })
        .unwrap();
        assert_eq!(v.as_str(), "tval");
    }

    #[test]
    fn legacy_migration_accepts_only_conservative_bare_names() {
        assert_eq!(
            migrate_legacy_phantom_ref("GH_TOKEN_ACME").as_deref(),
            Some("phm:GH_TOKEN_ACME")
        );
        for unsafe_raw in [
            "ghp_secret_value",
            "ghp_secret/value",
            " name",
            "name:other",
            "name\nnext",
        ] {
            assert!(migrate_legacy_phantom_ref(unsafe_raw).is_none());
        }
    }

    #[test]
    fn inject_keys() {
        assert!(inject_keys_for_provider("supabase").contains(&"SUPABASE_ACCESS_TOKEN"));
        assert!(inject_keys_for_provider("github").contains(&"GH_TOKEN"));
    }

    #[test]
    fn aws_bundle_resolution_uses_adapter_mapping() {
        let mut binding = phm_binding(
            r#"test:{"AWS_ACCESS_KEY_ID":"fake-id","AWS_SECRET_ACCESS_KEY":"fake-secret","AWS_SESSION_TOKEN":"fake-session"}"#,
        );
        binding.providers[0].provider = "aws".into();
        let resolved = resolve_binding_secrets(&binding);
        assert!(resolved.issues.is_empty());
        assert!(resolved.env.len() == 3);
        assert!(resolved.env["AWS_ACCESS_KEY_ID"].as_str() == "fake-id");
        assert!(resolved.env["AWS_SECRET_ACCESS_KEY"].as_str() == "fake-secret");
        assert!(resolved.env["AWS_SESSION_TOKEN"].as_str() == "fake-session");
        assert!(resolved
            .env
            .keys()
            .all(|key| inject_keys_for_provider("aws").contains(&key.as_str())));
    }

    #[test]
    fn invalid_aws_bundle_withholds_every_credential() {
        let mut binding = phm_binding(
            r#"test:{"AWS_ACCESS_KEY_ID":"fake-id","AWS_SECRET_ACCESS_KEY":"fake-secret","unexpected":"canary"}"#,
        );
        binding.providers[0].provider = "aws".into();
        let resolved = resolve_binding_secrets(&binding);
        assert!(resolved.env.is_empty());
        assert!(resolved.issues.len() == 1);
        assert_eq!(resolved.issues[0].code, "invalid-credential-bundle");
        let diagnostics = serde_json::to_string(&resolved.issues).unwrap();
        for input in ["fake-id", "fake-secret", "canary", "unexpected"] {
            assert!(!diagnostics.contains(input));
        }
    }

    #[test]
    fn aws_scalar_resolution_keeps_legacy_secret_key_only() {
        let mut binding = phm_binding("test:fake-legacy-secret");
        binding.providers[0].provider = "aws".into();
        let resolved = resolve_binding_secrets(&binding);
        assert!(resolved.issues.is_empty());
        assert!(resolved.env.len() == 1);
        assert!(resolved.env["AWS_SECRET_ACCESS_KEY"].as_str() == "fake-legacy-secret");
    }

    fn phm_binding(credential_ref: &str) -> crate::binding::Binding {
        crate::binding::Binding::from_body(crate::binding::BindingBody {
            id: "bnd_cred".into(),
            alias: "cred".into(),
            tenant: "tenant".into(),
            principal: None,
            description: None,
            policy: crate::binding::Policy::default(),
            providers: vec![crate::binding::ProviderBinding {
                provider: "github".into(),
                account: "acct".into(),
                credential_ref: credential_ref.into(),
                scope: crate::binding::Scope::default(),
                upstream: None,
            }],
        })
    }

    // These read-only credential fixtures do not authorize control mutations
    // or start an authority broker. Store loading still validates the TOML.
    fn write_binding_fixture(store: &crate::store::Store, binding: &crate::binding::Binding) {
        std::fs::write(
            store.bindings_dir().join(format!("{}.toml", binding.alias)),
            binding.to_toml().unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn collect_unresolved_phm_refs_reports_when_phantom_missing() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(dir.path()).unwrap();
        write_binding_fixture(&store, &phm_binding("phm:CRED_TEST_MISSING_CANARY"));

        let issues = collect_unresolved_phm_refs(&store).unwrap();
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].provider, "github");
        assert_eq!(issues[0].source, "phantom");
        assert_eq!(issues[0].code, "unsupported-integration");
        // Locator names never leak into the metadata.
        let json = serde_json::to_string(&issues).unwrap();
        assert!(!json.contains("CRED_TEST_MISSING_CANARY"), "{json}");
    }

    #[test]
    fn collect_unresolved_phm_refs_empty_without_phm_refs() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(dir.path()).unwrap();
        write_binding_fixture(&store, &phm_binding("env:SOME_VAR"));
        // No phm refs → empty result and no `phantom list` shell-out.
        assert!(collect_unresolved_phm_refs(&store).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn deadline_runner_kills_slow_child_and_errors() {
        let start = Instant::now();
        let mut cmd = Command::new("sleep");
        cmd.arg("5");
        let result =
            run_capture_stdout_with_deadline(cmd, Duration::from_millis(150), "phantom list");
        let err = result.expect_err("slow child must produce an error");
        assert!(
            err.to_string().contains("phantom list timed out"),
            "timeout error must name the operation: {err}"
        );
        assert!(err.to_string().contains("run it by hand"), "{err}");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "deadline runner must not wait for the child's natural exit"
        );
    }

    /// Regression: a killed wrapper whose grandchild still holds the stdout
    /// pipe must not leak a permanently-blocked reader thread — the process-
    /// group kill closes the pipe and the reader exits promptly.
    #[cfg(unix)]
    #[test]
    fn deadline_runner_group_kills_grandchildren_and_reaps_reader() {
        let start = Instant::now();
        let mut cmd = Command::new("/bin/sh");
        // The backgrounded grandchild inherits stdout; without the group kill
        // it would hold the read pipe open for 30s after the child is killed.
        cmd.arg("-c").arg("sleep 30 & exec sleep 30");
        let err = run_capture_stdout_with_deadline(cmd, Duration::from_millis(150), "phantom list")
            .expect_err("wedged child must time out");
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(5));

        // The reader thread exits once the group kill closes the pipe; the
        // live count drains back to its idle level (other tests' readers are
        // all short-lived too).
        let deadline = Instant::now() + Duration::from_secs(5);
        while live_reader_count() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            live_reader_count(),
            0,
            "reader thread leaked after group kill"
        );
    }

    #[cfg(unix)]
    #[test]
    fn deadline_runner_captures_stdout_of_fast_child() {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("printf 'A\\nB\\n'");
        let (status, out) =
            run_capture_stdout_with_deadline(cmd, Duration::from_secs(5), "phantom list").unwrap();
        assert!(status.success());
        assert_eq!(String::from_utf8_lossy(&out), "A\nB\n");
    }

    #[test]
    fn deadline_runner_spawn_failure_keeps_the_os_reason() {
        let err = run_capture_stdout_with_deadline(
            Command::new("locus-definitely-not-a-real-binary"),
            Duration::from_secs(5),
            "phantom list",
        )
        .expect_err("missing binary must fail");
        let msg = err.to_string();
        assert!(msg.contains("cannot run phantom list"), "{msg}");
        assert!(
            msg.contains("No such file") || msg.contains("not found") || msg.contains("os error"),
            "spawn error must keep the OS reason, not just the label: {msg}"
        );
        assert!(!msg.contains("os error"), "{msg}");
        assert!(
            msg.contains("not on PATH") && msg.contains("`env:VAR`"),
            "{msg}"
        );
    }

    /// Run `f` with a fake `phantom` executable (with the given script body)
    /// prepended to PATH. Callers must already run in an isolated test process
    /// via `crate::test_support::run_in_isolated_process`.
    #[cfg(unix)]
    fn with_fake_phantom<T>(script_body: &str, f: impl FnOnce() -> T) -> T {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("phantom");
        crate::test_support::write_executable_script(
            &bin,
            &format!("#!/bin/sh\n{script_body}\n"),
            0o755,
        );
        let old_path = std::env::var_os("PATH");
        std::env::set_var(
            "PATH",
            format!(
                "{}:{}",
                dir.path().display(),
                old_path
                    .as_deref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default()
            ),
        );
        f()
    }

    #[cfg(unix)]
    #[test]
    fn phantom_resolution_fails_before_binary_invocation() {
        if !crate::test_support::run_in_isolated_process(
            module_path!(),
            "phantom_resolution_fails_before_binary_invocation",
        ) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("phantom-invoked");
        let script = format!("printf invoked > '{}'", marker.display());
        with_fake_phantom(&script, || {
            let error = resolve(&CredentialRef::Phantom {
                name: "REFERENCE_NAME_CANARY".into(),
            })
            .expect_err("no supported scoped bridge exists");
            assert!(matches!(
                error,
                LocusError::PhantomCredentialIntegrationUnsupported
            ));
            let message = error.to_string();
            assert!(message.contains("env:VAR"));
            assert!(!message.contains("REFERENCE_NAME_CANARY"));
            assert!(
                !marker.exists(),
                "unsupported resolution must not invoke phantom"
            );
        });
    }

    #[test]
    fn binding_preflight_and_safe_issue_metadata_reject_phantom_without_ambient_fallback() {
        let binding = phm_binding("phm:REFERENCE_NAME_CANARY");
        assert!(matches!(
            ensure_binding_credential_resolution_supported(&binding),
            Err(LocusError::PhantomCredentialIntegrationUnsupported)
        ));
        let resolved = resolve_binding_secrets(&binding);
        assert!(resolved.env.is_empty());
        assert_eq!(resolved.issues.len(), 1);
        assert_eq!(resolved.issues[0].code, "unsupported-integration");
        assert!(!serde_json::to_string(&resolved.issues)
            .unwrap()
            .contains("REFERENCE_NAME_CANARY"));
        ensure_binding_credential_resolution_supported(&phm_binding("env:UNUSED")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn doctor_flags_unsupported_integration_even_with_phantom_installed_without_invocation() {
        if !crate::test_support::run_in_isolated_process(
            module_path!(),
            "doctor_flags_unsupported_integration_even_with_phantom_installed_without_invocation",
        ) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("phantom-invoked");
        let script = format!("printf invoked > '{}'", marker.display());
        let store = crate::store::Store::open(dir.path().join("store")).unwrap();
        write_binding_fixture(&store, &phm_binding("phm:REFERENCE_NAME_CANARY"));
        with_fake_phantom(&script, || {
            let issues = collect_unresolved_phm_refs(&store).unwrap();
            assert_eq!(issues.len(), 1);
            assert_eq!(issues[0].code, "unsupported-integration");
            assert!(!marker.exists());
        });
    }

    #[test]
    fn phantom_probe_deadline_stays_bounded() {
        assert_eq!(PHANTOM_PROBE_TIMEOUT, Duration::from_secs(2));
    }
}

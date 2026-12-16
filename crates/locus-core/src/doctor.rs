//! `locus doctor` — single-pane "am I safe to act?" report.
//!
//! Pure assembly over [`Store`] + external facts (Phantom PATH, cwd). Never
//! includes secret values — only aliases, digests, counts, and issue codes.

use crate::config::{AutopinStatus, LocusConfig};
use crate::credential::CredentialResolutionIssue;
use crate::store::{ApprovalsHealth, AuditEvent, RuntimeDrift, Store};
use crate::verify::{
    count_low_confidence_audit_signals, doctor_low_confidence_message,
    DOCTOR_LOW_CONFIDENCE_AUDIT_SCAN,
};
use crate::VERSION;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::path::Path;

// Re-export so consumers can depend on doctor::AutopinStatus shape via report.
pub use crate::config::AutopinStatus as DoctorAutopinStatus;

/// Overall mission-control verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum DoctorVerdict {
    Safe,
    Warn,
    Unsafe,
}

impl DoctorVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Safe => "SAFE",
            Self::Warn => "WARN",
            Self::Unsafe => "UNSAFE",
        }
    }

    /// Process exit code: SAFE=0, WARN=1, UNSAFE=2.
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Safe => 0,
            Self::Warn => 1,
            Self::Unsafe => 2,
        }
    }

    fn escalate(self, other: Self) -> Self {
        use DoctorVerdict::*;
        match (self, other) {
            (Unsafe, _) | (_, Unsafe) => Unsafe,
            (Warn, _) | (_, Warn) => Warn,
            _ => Safe,
        }
    }
}

/// Severity of one doctor finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueSeverity {
    /// Posture information; never escalates the verdict (stays SAFE).
    Info,
    Warn,
    Unsafe,
}

/// One structured issue line (machine + human).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DoctorIssue {
    pub severity: IssueSeverity,
    /// Stable machine code (e.g. `invalid_seal`, `unresolved_phm`).
    pub code: String,
    pub message: String,
}

/// Active pin slice for doctor JSON.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DoctorPin {
    pub alias: String,
    pub tenant: String,
    pub binding_id: String,
    pub expires_at: String,
    /// Seconds until expiry (0 when already expired). Additive field.
    #[serde(default)]
    pub expires_in_secs: i64,
    /// Runtime-verified pin health (seal + backing + expiry, with the
    /// authority anchor counted as healthy when its check could not run for
    /// lack of a control capability — see `authority_anchor_verified` for the
    /// honest verification status).
    pub seal_ok: bool,
    /// Whether the authority anchor was actually verified (additive field).
    /// `Some(false)` with `seal_ok=true` means verification was **skipped**
    /// (no control capability in this environment — surfaced as the Warn
    /// finding `executor_authority_unavailable`), not that it passed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority_anchor_verified: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    pub expired: bool,
}

/// Workspace discovery for doctor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceStatus {
    pub found: bool,
    /// False when a workspace policy file was encountered but could not be read or parsed.
    pub valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_binding: Option<String>,
    pub allowed_bindings: Vec<String>,
    pub require_pin: bool,
    /// When found: whether the active pin (if any) is on the allowlist.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin_allowed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Recent audit summary (no secret material).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AuditSummary {
    pub path: String,
    pub total: usize,
    /// Last N ops (newest first).
    pub last: Vec<AuditEvent>,
    /// Count of scope_freeze events among the scanned tail.
    pub scope_freeze: usize,
    /// Count of deny / approval.deny events among the scanned tail.
    pub deny: usize,
}

/// Near-miss counters (scope freeze + require_approval blocks) over a time window.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NearMissSummary {
    pub window_hours: u32,
    pub count: usize,
    pub scope_freeze: usize,
    pub require_approval: usize,
}

/// Near miss: an audit op blocked by a scope freeze.
pub fn is_scope_freeze_near_miss(op: &str) -> bool {
    op.contains("scope_freeze")
}

pub fn is_require_approval_near_miss(op: &str) -> bool {
    op.contains("require_approval")
        || op == "mcp.require_approval"
        || op.ends_with(".require_approval")
}

/// Count near-miss events in the last `window_hours` hours.
pub fn count_near_misses(
    events: &[AuditEvent],
    window_hours: u32,
    binding: Option<&str>,
) -> NearMissSummary {
    let cutoff = Utc::now() - Duration::hours(i64::from(window_hours));
    let mut scope_freeze = 0usize;
    let mut require_approval = 0usize;
    for ev in events {
        if let Some(b) = binding {
            if ev.binding != b {
                continue;
            }
        }
        // Classify by op first: the RFC 3339 parse is the costly step and
        // almost no event on a large log is a near miss.
        let freeze = is_scope_freeze_near_miss(&ev.op);
        let approval = is_require_approval_near_miss(&ev.op);
        if !(freeze || approval) || !event_in_near_miss_window(&ev.ts, cutoff) {
            continue;
        }
        scope_freeze += usize::from(freeze);
        require_approval += usize::from(approval);
    }
    NearMissSummary {
        window_hours,
        count: scope_freeze + require_approval,
        scope_freeze,
        require_approval,
    }
}

fn event_in_near_miss_window(ts: &str, cutoff: DateTime<Utc>) -> bool {
    match DateTime::parse_from_rfc3339(ts) {
        Ok(dt) => dt.with_timezone(&Utc) >= cutoff,
        // Unparseable timestamps: exclude from windowed counts.
        Err(_) => false,
    }
}

/// External facts the CLI gathers (Phantom is out-of-process).
#[derive(Debug, Clone, Default)]
pub struct DoctorExternal {
    pub phantom_on_path: bool,
    pub unresolved_phm: Vec<CredentialResolutionIssue>,
    /// Working directory for workspace walk (defaults applied by caller).
    pub cwd: Option<std::path::PathBuf>,
}

/// Full doctor report — stable JSON schema for mission-control.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub version: String,
    pub home: String,
    pub seal_ok: bool,
    pub bindings: usize,
    /// Backward-compatible alias of active pin (or null).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned: Option<String>,
    /// Active pin detail when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin: Option<DoctorPin>,
    /// Seal verification of active session when pinned.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin_seal_ok: Option<bool>,
    pub runtime: RuntimeDrift,
    pub approvals: ApprovalsHealth,
    pub pending_approvals: usize,
    pub dual_control_waiting: usize,
    pub phantom_on_path: bool,
    pub unresolved_phm: Vec<CredentialResolutionIssue>,
    pub autopin: AutopinStatus,
    pub workspace: WorkspaceStatus,
    pub audit: AuditSummary,
    /// Near-miss count (scope_freeze + require_approval blocks) in the last 24h.
    pub near_miss_count: usize,
    /// Structured near-miss breakdown (same window as `near_miss_count`).
    pub near_miss: NearMissSummary,
    /// Multi-tenant MCP grant health (present only when grants exist).
    /// Values-free: counts + public grant metadata only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_multi_tenant: Option<McpMultiTenantHealth>,
    /// Structured issues with severity.
    pub findings: Vec<DoctorIssue>,
    /// Flat message list (same order as findings) for older consumers.
    pub issues: Vec<String>,
    pub verdict: DoctorVerdict,
    /// True only when verdict is SAFE.
    pub ok: bool,
}

/// Values-free multi-tenant MCP grant health for `locus doctor`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpMultiTenantHealth {
    /// Live (unexpired, unrevoked) grants.
    pub active_grants: usize,
    /// Expired grant files still on disk (revoke or ignore — gates refuse them).
    pub expired_unswept: usize,
    /// Grant files still marked revoked (delete step failed mid-revoke).
    pub revoked_leftovers: usize,
    /// Active grant count per binding alias (surfaces same-alias double-mints).
    pub grants_by_binding: std::collections::BTreeMap<String, usize>,
}

/// Gather real external facts: Phantom PATH probe + unresolved `phm:` refs.
///
/// Shared by CLI and MCP surfaces so doctor verdicts and `session_ok` agree
/// across transports (`locus verify session --json` == `locus_verify_session`).
pub fn gather_doctor_external(
    store: &Store,
    cwd: std::path::PathBuf,
) -> crate::Result<DoctorExternal> {
    let phantom = crate::credential::phantom_on_path();
    // An invalid binding file is reported by build_doctor_report as an UNSAFE
    // `binding_invalid` finding; do not abort the diagnostic here (the MCP
    // `locus_doctor` tool reaches doctor through this helper).
    // The scan fails only when the binding store cannot be listed.
    let unresolved_phm =
        crate::credential::collect_unresolved_phm_refs(store, phantom).unwrap_or_default();
    Ok(DoctorExternal {
        phantom_on_path: phantom,
        unresolved_phm,
        cwd: Some(cwd),
    })
}

impl DoctorReport {
    /// Append a finding after construction, re-deriving `issues`, `verdict`,
    /// and `ok`. Used by operator-facing surfaces (CLI doctor/quickstart) to
    /// attach environment checks — e.g. `LOCUS_CONTROL_CAPABILITY` — that do
    /// not apply to executor-restricted transports like locus-mcp.
    pub fn push_finding(&mut self, severity: IssueSeverity, code: &str, message: String) {
        let escalate = match severity {
            IssueSeverity::Unsafe => DoctorVerdict::Unsafe,
            IssueSeverity::Warn => DoctorVerdict::Warn,
            IssueSeverity::Info => DoctorVerdict::Safe,
        };
        self.issues.push(message.clone());
        self.findings.push(DoctorIssue {
            severity,
            code: code.into(),
            message,
        });
        self.verdict = self.verdict.escalate(escalate);
        self.ok = self.verdict == DoctorVerdict::Safe;
    }
}

/// Operator-shell findings for `LOCUS_CONTROL_CAPABILITY` readiness.
///
/// Only meaningful where the operator is expected to hold control authority
/// (the CLI shell) — agent transports legitimately run without the capability
/// and must not attach these. Messages carry exact fix commands, never bearer
/// values.
pub fn control_capability_findings(
    status: &crate::authority_anchor::ControlCapabilityStatus,
    home: &Path,
) -> Vec<DoctorIssue> {
    let mut out = Vec::new();
    let mut push = |code: &str, message: String| {
        out.push(DoctorIssue {
            severity: IssueSeverity::Warn,
            code: code.into(),
            message,
        });
    };
    let file = crate::authority_anchor::control_capability_file(home);

    if status.env_present && !status.env_valid {
        push(
            "control_capability_invalid",
            "LOCUS_CONTROL_CAPABILITY is set but invalid (need 32 bytes as 64 lowercase hex) — \
             mint a valid one: export LOCUS_CONTROL_CAPABILITY=\"$(openssl rand -hex 32)\""
                .into(),
        );
    } else if !status.satisfied() {
        if status.persisted_valid {
            push(
                "control_capability_not_exported",
                format!(
                    "control capability persisted at {} but LOCUS_CONTROL_CAPABILITY is not \
                     exported — run: {}  (or export \
                     LOCUS_CONTROL_CAPABILITY=\"$(cat {})\")",
                    file.display(),
                    crate::recovery::user_hook_eval_command(),
                    file.display()
                ),
            );
        } else {
            push(
                "control_capability_missing",
                format!(
                    "LOCUS_CONTROL_CAPABILITY is not set — control commands (init/enter/pin/leave) \
                     will fail. Fix: locus quickstart (mints + persists one), or: export \
                     LOCUS_CONTROL_CAPABILITY=\"$(openssl rand -hex 32)\"; then persist for new \
                     shells with {}",
                    crate::recovery::user_hook_eval_command()
                ),
            );
        }
    }

    if status.persisted && !status.persisted_valid {
        push(
            "control_capability_file_invalid",
            format!(
                "persisted control capability at {} is invalid (expected 64 lowercase hex) — \
                 delete it deliberately, then re-mint via locus quickstart",
                file.display()
            ),
        );
    }
    if status.persisted && !status.persisted_permissions_ok {
        push(
            "control_capability_file_permissions",
            format!(
                "persisted control capability at {} is readable by group/other — fix: chmod 600 {}",
                file.display(),
                file.display()
            ),
        );
    }
    if status.matches_persisted == Some(false) {
        push(
            "control_capability_mismatch",
            format!(
                "LOCUS_CONTROL_CAPABILITY does not match the persisted capability at {} — control \
                 operations may be refused. Locus never silently replaces a capability: export \
                 the persisted value ({}) or deliberately remove the stale side",
                file.display(),
                crate::recovery::user_hook_eval_command()
            ),
        );
    }
    // Posture note (default trade-off, not a defect): a persisted capability
    // makes control authority ambient for same-user processes.
    if status.persisted && status.persisted_valid {
        out.push(DoctorIssue {
            severity: IssueSeverity::Info,
            code: "control_capability_persisted".into(),
            message: "control capability persisted — same-user processes can run control \
                      commands; use locus capability unpersist + shell export for strict posture"
                .into(),
        });
    }
    out
}

/// True when the runtime authority-anchor check failed *only* because this
/// process had no control/executor capability to authenticate the check with
/// (`executor_authority_unavailable`) — the check never ran, rather than ran
/// and mismatched.
///
/// Read-only contexts (doctor) must treat that as an environment gap — report
/// `control_capability_not_exported` and leave the pin intact — never as pin
/// tamper. Distinguishing rule, fail closed on ambiguity:
/// - capability **absent** from the environment → the anchor client errors
///   before contacting the broker (`executor_authority_unavailable`) and
///   `control_env_present` is false → not tamper evidence;
/// - capability **present but wrong/tampered** → it authenticates against the
///   live anchor and surfaces as `authority_anchor_mismatch` /
///   `authority_anchor_unavailable` (or is present-but-malformed, i.e.
///   `control_env_present` is true) → stays fail-closed (UNSAFE), and the
///   store freeze path for real binding drift is untouched.
fn anchor_unverified_due_to_absent_capability(
    issues: &[String],
    control_env_present: bool,
) -> bool {
    if control_env_present {
        return false;
    }
    let could_not_authenticate = issues.iter().any(|i| i == "executor_authority_unavailable");
    let anchor_or_seal_evidence = issues.iter().any(|i| {
        i == "authority_anchor_mismatch"
            || i == "authority_anchor_unavailable"
            || i == "invalid_seal"
    });
    could_not_authenticate && !anchor_or_seal_evidence
}

/// Build a complete doctor report from the store + external facts.
pub fn build_doctor_report(store: &Store, external: DoctorExternal) -> crate::Result<DoctorReport> {
    let home = store.home().display().to_string();
    let seal_ok = store.seal_key().is_ok();
    // A malformed or unreadable binding file makes `list_bindings` fail
    // closed. Doctor is the tool an operator reaches for in exactly that
    // state, so report it as an UNSAFE finding instead of aborting.
    let (binding_summaries, binding_store_error) = match store.list_bindings() {
        Ok(list) => (list, None),
        Err(err) => (Vec::new(), Some(err)),
    };
    let bindings = binding_summaries.len();
    // Freeze on drift first so findings reflect the frozen session state.
    //
    // A wedged active session (corrupt/unreadable file, invalid backing, seal
    // key trouble) must not abort the diagnostic: doctor is exactly the tool
    // an operator reaches for in that state. Report the wedge as a finding
    // that names the recovery (`locus leave --force`) and keep going —
    // provider access stays blocked by the data-plane gates regardless of
    // what doctor prints.
    let (runtime, active, session_wedge) = match store.check_drift_and_freeze() {
        Ok(runtime) => match store.active_session() {
            Ok(active) => (runtime, active, None),
            Err(err) => (RuntimeDrift::wedged(&err.to_string()), None, Some(err)),
        },
        Err(err) => (RuntimeDrift::wedged(&err.to_string()), None, Some(err)),
    };
    let approvals = store.approvals_health()?;
    let pending = store.pending_approvals()?;
    let pending_approvals = pending.len();
    let dual_control_waiting = count_dual_control_waiting(store, &pending);

    // A missing operator capability in this (read-only) process means the
    // anchor check could not authenticate itself — an environment gap
    // (`control_capability_not_exported` already covers it), not evidence of
    // pin tamper. A wrong or tampered capability reaches the live anchor and
    // fails as `authority_anchor_mismatch` / `authority_anchor_unavailable`,
    // which stay fail-closed (UNSAFE) below.
    let capability_status = crate::authority_anchor::control_capability_status(store.home());
    let anchor_capability_absent = !runtime.authority_anchor_ok
        && anchor_unverified_due_to_absent_capability(
            &runtime.issues,
            capability_status.env_present,
        );

    let mut pin_seal_ok: Option<bool> = None;
    let mut pin: Option<DoctorPin> = None;
    if let Some(ref sess) = active {
        let runtime_verified = runtime.seal_ok
            && (runtime.authority_anchor_ok || anchor_capability_absent)
            && runtime.backing_ok
            && !sess.is_expired();
        pin_seal_ok = Some(runtime_verified);
        pin = Some(DoctorPin {
            alias: sess.binding_alias.clone(),
            tenant: sess.tenant.clone(),
            binding_id: sess.binding_id.clone(),
            expires_at: sess.expires_at.to_rfc3339(),
            expires_in_secs: (sess.expires_at - Utc::now()).num_seconds().max(0),
            seal_ok: runtime_verified,
            // Honest verification status: true only when the anchor check
            // actually ran and passed. A capability-absent skip keeps
            // `seal_ok=true` (no false UNSAFE) but reports `Some(false)` here
            // alongside the `executor_authority_unavailable` Warn finding.
            authority_anchor_verified: Some(runtime.authority_anchor_ok),
            principal: sess.principal.clone(),
            client: sess.client.clone(),
            expired: sess.is_expired(),
        });
    }

    let config_path = store.config_path();
    // A config.toml that exists but cannot be read or parsed must be a
    // finding, not a silent fallback to defaults: the operator's autopin and
    // client settings would vanish without a signal.
    let (cfg_opt, config_error) = match LocusConfig::load(&config_path) {
        Ok(cfg) => (cfg, None),
        // Collapse to one line: TOML parse errors render as multi-line source
        // snippets, and a finding must stay one line in the human pane.
        Err(err) => (None, Some(one_line(&err.to_string()))),
    };
    let autopin = AutopinStatus::from_config(&config_path, cfg_opt.as_ref());

    let cwd = external.cwd.clone().unwrap_or_else(|| {
        std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf())
    });
    let workspace = workspace_status(
        store,
        &cwd,
        active.as_ref().map(|s| s.binding_alias.as_str()),
    );

    // One read + parse of the audit log feeds both the summary and the
    // near-miss scan (the log is the largest file doctor touches). Only the
    // `detail` is only read for the tail the low-confidence scan inspects
    // (which also covers the 5 shown events); the rest are counted by op/ts.
    let all_events = store.read_audit_events_light(DOCTOR_LOW_CONFIDENCE_AUDIT_SCAN)?;
    let audit = audit_summary(store, &all_events, 5, 50);
    let near_miss = count_near_misses(&all_events, 24, None);
    let near_miss_count = near_miss.count;

    let mut findings: Vec<DoctorIssue> = Vec::new();

    // Wedged active session: report + name the recovery instead of dying.
    // WARN (not UNSAFE) because provider access is already blocked fail-closed
    // by every data-plane gate; the finding exists to route the operator to
    // the teardown hatch.
    if let Some(ref err) = session_wedge {
        findings.push(issue(
            IssueSeverity::Warn,
            "stale_session",
            format!(
                "active session is wedged ({err}) — clear it with `locus leave --force`, \
                 then re-pin: locus enter <alias>"
            ),
        ));
    }

    // ── Unsafe ────────────────────────────────────────────────────────────
    if let Some(ref err) = binding_store_error {
        findings.push(issue(
            IssueSeverity::Unsafe,
            "binding_invalid",
            format!(
                "{err} — fix or remove the file in {}; `locus binding list` \
                 fails closed until then",
                store.bindings_dir().display()
            ),
        ));
    }
    let migration_readiness = crate::credential_migration::migration_readiness(store);
    if !migration_readiness.ready() {
        findings.push(issue(
            IssueSeverity::Unsafe,
            "credential_migration_incomplete",
            format!(
                "credential migration reconciliation required (pending={}, invalid={}, scan_failed={})",
                migration_readiness.pending,
                migration_readiness.invalid,
                migration_readiness.scan_failed
            ),
        ));
    }
    if !seal_ok {
        findings.push(issue(
            IssueSeverity::Unsafe,
            "seal_key",
            "seal key missing or unreadable",
        ));
    }
    // Why the pin's authority anchor is gone, when Locus can tell (e.g. the
    // pinning shell exited or exec'd into another program). Diagnostic only.
    // Alias for recovery hints only (the recipe drops anything not alias-shaped).
    let active_alias = active.as_ref().map(|sess| sess.binding_alias.clone());
    let anchor_loss = if runtime.authority_anchor_ok {
        None
    } else {
        active
            .as_ref()
            .and_then(|sess| sess.authority_anchor.as_ref())
            .and_then(|lease| {
                crate::authority_anchor::anchor_loss_reason(store.home(), &lease.epoch)
            })
    };
    if let Some(false) = pin_seal_ok {
        // Same stable code and UNSAFE severity either way; only the wording
        // distinguishes a failed seal HMAC (possible tamper) from an intact
        // seal whose authority anchor, backing, or expiry failed.
        let message = if runtime.seal_ok {
            "active pin unverified: session seal is intact but its authority anchor, backing, \
             or expiry check failed — see the accompanying findings for details"
        } else {
            "active pin seal invalid (session file may be tampered) — \
             clear it with `locus leave --force`, then re-pin"
        };
        findings.push(issue(IssueSeverity::Unsafe, "invalid_seal", message));
    }
    for tag in &runtime.issues {
        match tag.as_str() {
            "not_pinned" => {}
            "invalid_seal" => {
                if !findings.iter().any(|f| f.code == "invalid_seal") {
                    findings.push(issue(
                        IssueSeverity::Unsafe,
                        "invalid_seal",
                        "runtime drift: invalid_seal",
                    ));
                }
            }
            "binding_id_drift" | "tenant_drift" | "binding_missing" | "providers_drift"
            | "namespace_drift" => {
                findings.push(issue(
                    IssueSeverity::Unsafe,
                    tag,
                    format!("runtime drift: {tag}"),
                ));
            }
            "session_frozen" => {
                findings.push(issue(
                    IssueSeverity::Unsafe,
                    "session_frozen",
                    "session_frozen: re-pin — binding drifted under active pin",
                ));
            }
            "session_expired" => {
                findings.push(issue(
                    IssueSeverity::Warn,
                    "session_expired",
                    format!(
                        "active pin is expired — `locus pin`/`enter` refuse it until cleared; \
                         human: {}",
                        crate::recovery::stale_pin_recovery(active_alias.as_deref())
                    ),
                ));
            }
            "executor_authority_unavailable" if anchor_capability_absent => {
                findings.push(issue(
                    IssueSeverity::Warn,
                    "executor_authority_unavailable",
                    format!(
                        "authority anchor unverified: no control capability in this environment \
                         (read-only check; pin left intact) — {} and re-run doctor to verify the \
                         anchor",
                        crate::recovery::user_hook_eval_command()
                    ),
                ));
            }
            // A dead supervisor/broker permits direct re-entry; retain forced
            // teardown as a manual fallback for an invalid or unreadable pin.
            "authority_anchor_unavailable" => {
                let cause = anchor_loss
                    .as_deref()
                    .map(|reason| format!("authority broker retired: {reason}"))
                    .unwrap_or_else(|| "supervisor/broker gone?".into());
                findings.push(issue(
                    IssueSeverity::Warn,
                    "anchor_unavailable",
                    format!(
                        "session authority anchor unavailable ({cause}) — human re-pin \
                         required: {}",
                        crate::recovery::dead_broker_recovery(active_alias.as_deref())
                    ),
                ));
            }
            // Already covered by the dedicated stale_session finding above.
            "stale_session" => {}
            unreadable if unreadable.starts_with("session_unreadable:") => {}
            other => {
                findings.push(issue(
                    IssueSeverity::Warn,
                    other,
                    format!("runtime drift: {other}"),
                ));
            }
        }
    }
    // Expiring-soon pin (auto-leave TTL): warn in the final 5 minutes so the
    // operator can re-pin before fail-closed expiry cuts tool access mid-task.
    if let Some(ref p) = pin {
        if !p.expired && p.expires_in_secs > 0 && p.expires_in_secs < 300 {
            findings.push(issue(
                IssueSeverity::Warn,
                "pin_expiring",
                format!(
                    "active pin '{}' expires in {} — re-pin: locus enter {} (or set policy.default_ttl)",
                    p.alias,
                    human_remaining(p.expires_in_secs),
                    p.alias
                ),
            ));
        }
    }
    if approvals.exists && !approvals.writable {
        findings.push(issue(
            IssueSeverity::Unsafe,
            "approvals_not_writable",
            format!("approvals dir not writable: {}", approvals.dir),
        ));
    }
    if approvals.corrupt > 0 {
        findings.push(issue(
            IssueSeverity::Unsafe,
            "approvals_corrupt",
            format!(
                "approvals: {} corrupt record(s) in {}",
                approvals.corrupt, approvals.dir
            ),
        ));
    }

    // ── Warn ──────────────────────────────────────────────────────────────
    if bindings == 0 && binding_store_error.is_none() {
        findings.push(issue(
            IssueSeverity::Warn,
            "no_bindings",
            "no bindings configured (locus init --with-samples)",
        ));
    }
    if !approvals.exists {
        findings.push(issue(
            IssueSeverity::Warn,
            "approvals_missing",
            format!(
                "approvals dir missing: {} (created on first require_approval block)",
                approvals.dir
            ),
        ));
    }
    if !external.phantom_on_path {
        findings.push(issue(
            IssueSeverity::Warn,
            "phantom_missing",
            "phantom not on PATH (install Phantom Secrets for Phantom credential references)",
        ));
    }
    if !external.unresolved_phm.is_empty() {
        findings.push(issue(
            IssueSeverity::Warn,
            "unresolved_phm",
            format!(
                "unavailable credentials: {}",
                external
                    .unresolved_phm
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    if let Some(ref err) = config_error {
        findings.push(issue(
            IssueSeverity::Warn,
            "config_unreadable",
            format!(
                "config.toml cannot be read ({err}). Autopin and client settings in it are \
                 ignored and defaults are in effect. Fix: repair or delete {}, then re-run \
                 `locus doctor`",
                config_path.display()
            ),
        ));
    }
    if !autopin.ok {
        findings.push(issue(
            IssueSeverity::Warn,
            "autopin_invalid",
            autopin
                .note
                .clone()
                .unwrap_or_else(|| "autopin misconfigured".into()),
        ));
    }
    // Aliases starting with "locus" collide with the control-tool namespace:
    // the MCP gate never routes `locus*__tool` names, so such a binding is
    // silently unreachable from agents. New saves are rejected; flag legacy
    // files created by hand.
    for summary in &binding_summaries {
        if summary.alias.starts_with("locus") {
            findings.push(issue(
                IssueSeverity::Warn,
                "reserved_alias",
                format!(
                    "binding alias '{}' starts with reserved prefix 'locus' — its tools cannot be \
                     routed through the MCP gate; rename the binding file under bindings/",
                    summary.alias
                ),
            ));
        }
    }
    if !workspace.valid {
        findings.push(issue(
            IssueSeverity::Unsafe,
            "workspace_policy_invalid",
            workspace
                .error
                .clone()
                .unwrap_or_else(|| "workspace policy is invalid".into()),
        ));
    }
    if workspace.require_pin && active.is_none() {
        findings.push(issue(
            IssueSeverity::Warn,
            "require_pin",
            "workspace require_pin=true but no active pin",
        ));
    }
    if let Some(false) = workspace.pin_allowed {
        findings.push(issue(
            IssueSeverity::Warn,
            "workspace_allowlist",
            "active pin is outside workspace allowed_bindings (was force-pinned?)",
        ));
    }
    if pending_approvals > 0 {
        findings.push(issue(
            IssueSeverity::Warn,
            "pending_approvals",
            format!("{pending_approvals} pending approval(s)"),
        ));
    }
    if dual_control_waiting > 0 {
        findings.push(issue(
            IssueSeverity::Warn,
            "dual_control_waiting",
            format!(
                "{dual_control_waiting} dual-control approval(s) have exactly one externally authenticated principal and await a second"
            ),
        ));
    }
    if approvals.untrusted_approved > 0 {
        findings.push(issue(
            IssueSeverity::Unsafe,
            "untrusted_approved",
            format!(
                "{} approved-looking approval record(s) lack independently authenticated authority",
                approvals.untrusted_approved
            ),
        ));
    }
    if approvals.expired_grants > 0 {
        findings.push(issue(
            IssueSeverity::Warn,
            "expired_authenticated_grants",
            format!(
                "{} externally authenticated approval grant(s) expired",
                approvals.expired_grants
            ),
        ));
    }
    if audit.scope_freeze > 0 {
        findings.push(issue(
            IssueSeverity::Warn,
            "recent_scope_freeze",
            format!(
                "{} scope_freeze event(s) in recent audit tail",
                audit.scope_freeze
            ),
        ));
    }
    if audit.deny > 0 {
        findings.push(issue(
            IssueSeverity::Warn,
            "recent_deny",
            format!("{} deny event(s) in recent audit tail", audit.deny),
        ));
    }
    if near_miss_count > 0 {
        findings.push(issue(
            IssueSeverity::Warn,
            "near_miss",
            format!(
                "{near_miss_count} near-miss event(s) in last 24h (scope_freeze={}, require_approval={})",
                near_miss.scope_freeze, near_miss.require_approval
            ),
        ));
    }
    // Light M5 verification-plane signal: many recent audit details look ungrounded
    // (numbers / URLs / versions). Optional WARN — never escalates to UNSAFE alone.
    let low_conf_audit =
        count_low_confidence_audit_signals(&all_events, DOCTOR_LOW_CONFIDENCE_AUDIT_SCAN);
    if let Some(msg) = doctor_low_confidence_message(low_conf_audit) {
        findings.push(issue(IssueSeverity::Warn, "ungrounded_claims", msg));
    }

    // Multi-tenant MCP grants: one values-free section, only when any exist.
    let mcp_multi_tenant = match store.list_mcp_grants() {
        Ok(grants) if !grants.is_empty() => {
            let mut by_binding = std::collections::BTreeMap::new();
            let mut active_grants = 0usize;
            let mut expired_unswept = 0usize;
            let mut revoked_leftovers = 0usize;
            for g in &grants {
                if g.revoked {
                    revoked_leftovers += 1;
                } else if g.is_expired() {
                    expired_unswept += 1;
                } else {
                    active_grants += 1;
                    *by_binding.entry(g.binding_alias.clone()).or_insert(0) += 1;
                }
            }
            if expired_unswept > 0 {
                findings.push(issue(
                    IssueSeverity::Warn,
                    "mcp_grants_expired_unswept",
                    format!(
                        "{expired_unswept} expired MCP grant file(s) on disk — `locus mcp revoke` to sweep (gates already refuse them)"
                    ),
                ));
            }
            Some(McpMultiTenantHealth {
                active_grants,
                expired_unswept,
                revoked_leftovers,
                grants_by_binding: by_binding,
            })
        }
        _ => None,
    };

    let mut verdict = DoctorVerdict::Safe;
    for f in &findings {
        let v = match f.severity {
            IssueSeverity::Unsafe => DoctorVerdict::Unsafe,
            IssueSeverity::Warn => DoctorVerdict::Warn,
            IssueSeverity::Info => DoctorVerdict::Safe,
        };
        verdict = verdict.escalate(v);
    }

    let issues: Vec<String> = findings.iter().map(|f| f.message.clone()).collect();

    Ok(DoctorReport {
        version: VERSION.to_string(),
        home,
        seal_ok,
        bindings,
        pinned: active.as_ref().map(|a| a.binding_alias.clone()),
        pin,
        pin_seal_ok,
        runtime,
        approvals,
        pending_approvals,
        dual_control_waiting,
        phantom_on_path: external.phantom_on_path,
        unresolved_phm: external.unresolved_phm,
        autopin,
        workspace,
        audit,
        near_miss_count,
        near_miss,
        mcp_multi_tenant,
        findings,
        issues,
        verdict,
        ok: verdict == DoctorVerdict::Safe,
    })
}

/// Collapse a message to a single line (parser errors carry source snippets).
fn one_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// "4m59s" / "45s" — short remaining-time label for findings.
fn human_remaining(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs % 60 == 0 {
        format!("{}m", secs / 60)
    } else {
        format!("{}m{}s", secs / 60, secs % 60)
    }
}

fn issue(
    severity: IssueSeverity,
    code: impl Into<String>,
    message: impl Into<String>,
) -> DoctorIssue {
    DoctorIssue {
        severity,
        code: code.into(),
        message: message.into(),
    }
}

fn count_dual_control_waiting(store: &Store, pending: &[crate::approval::ApprovalRecord]) -> usize {
    pending
        .iter()
        .filter(|rec| {
            store.tool_requires_dual_control(&rec.binding, &rec.tool)
                && rec.authoritative_grant_count() == 1
        })
        .count()
}

fn workspace_status(store: &Store, cwd: &Path, active_alias: Option<&str>) -> WorkspaceStatus {
    match store.workspace_for(cwd) {
        Ok(Some((path, cfg))) => {
            let pin_allowed = active_alias.map(|a| cfg.allows(a));
            WorkspaceStatus {
                found: true,
                valid: true,
                path: Some(path.display().to_string()),
                default_binding: cfg.default_binding.clone(),
                allowed_bindings: cfg.allowed_bindings.clone(),
                require_pin: cfg.require_pin,
                pin_allowed,
                error: None,
            }
        }
        Ok(None) => WorkspaceStatus {
            found: false,
            valid: true,
            path: None,
            default_binding: None,
            allowed_bindings: Vec::new(),
            require_pin: false,
            pin_allowed: None,
            error: None,
        },
        Err(e) => WorkspaceStatus {
            found: true,
            valid: false,
            path: None,
            default_binding: None,
            allowed_bindings: Vec::new(),
            require_pin: false,
            pin_allowed: None,
            error: Some(e.to_string()),
        },
    }
}

fn audit_summary(
    store: &Store,
    events: &[AuditEvent],
    last_n: usize,
    scan_n: usize,
) -> AuditSummary {
    let total = events.len();
    let scan_start = total.saturating_sub(scan_n);
    let scanned = &events[scan_start..];
    let mut scope_freeze = 0usize;
    let mut deny = 0usize;
    for ev in scanned {
        if is_scope_freeze_op(&ev.op) {
            scope_freeze += 1;
        }
        if is_deny_op(&ev.op) {
            deny += 1;
        }
    }
    let last: Vec<AuditEvent> = events.iter().rev().take(last_n).cloned().collect();
    AuditSummary {
        path: store.audit_path().display().to_string(),
        total,
        last,
        scope_freeze,
        deny,
    }
}

fn is_scope_freeze_op(op: &str) -> bool {
    op.contains("scope_freeze")
}

fn is_deny_op(op: &str) -> bool {
    if is_advisory_op(op) {
        return false;
    }
    op == "approval.deny"
        || op.ends_with(".deny")
        || op.contains("denied")
        || op.contains("policy.deny")
        || op == "mcp.deny"
}

/// Advisory-by-design audit kinds: expected, benign refusals that must never
/// feed the `recent_deny` counter. The MCP auto-pin probe audits
/// `session.auto_pin_denied` on every startup by design (auto-pin never
/// grants authority), so counting it as a denial turns routine agent startup
/// into a scary `[recent_deny]` warning. Real policy denials
/// (`approval.deny`, `*.deny`, `policy.deny`, `mcp.deny`) and scope-freeze
/// events remain counted.
fn is_advisory_op(op: &str) -> bool {
    op == "session.auto_pin_denied" || op == "approval.advisory"
}

/// Filter helpers for `locus events`.
pub fn filter_audit_events(
    events: &[AuditEvent],
    last: usize,
    op_substr: Option<&str>,
    binding: Option<&str>,
) -> Vec<AuditEvent> {
    let mut filtered: Vec<AuditEvent> = events
        .iter()
        .filter(|e| {
            if let Some(op) = op_substr {
                // Exact match or substring for convenience (scope_freeze)
                if e.op != op && !e.op.contains(op) {
                    return false;
                }
            }
            if let Some(b) = binding {
                if e.binding != b {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect();
    if filtered.len() > last {
        filtered = filtered.split_off(filtered.len() - last);
    }
    filtered
}

/// Schema keys expected in doctor JSON (mission-control contract).
pub const DOCTOR_JSON_KEYS: &[&str] = &[
    "version",
    "home",
    "seal_ok",
    "bindings",
    "runtime",
    "approvals",
    "pending_approvals",
    "dual_control_waiting",
    "phantom_on_path",
    "unresolved_phm",
    "autopin",
    "workspace",
    "audit",
    "near_miss_count",
    "near_miss",
    "findings",
    "issues",
    "verdict",
    "ok",
];

/// Validate a serialized doctor report has the stable mission-control keys.
pub fn doctor_json_has_stable_keys(value: &serde_json::Value) -> Result<(), Vec<String>> {
    let obj = match value.as_object() {
        Some(o) => o,
        None => return Err(vec!["root is not an object".into()]),
    };
    let mut missing = Vec::new();
    for k in DOCTOR_JSON_KEYS {
        if !obj.contains_key(*k) {
            missing.push((*k).to_string());
        }
    }
    if let Some(ws) = obj.get("workspace") {
        for k in ["found", "valid", "allowed_bindings", "require_pin"] {
            if ws.get(k).is_none() {
                missing.push(format!("workspace.{k}"));
            }
        }
    }
    if let Some(au) = obj.get("audit") {
        for k in ["path", "total", "last", "scope_freeze", "deny"] {
            if au.get(k).is_none() {
                missing.push(format!("audit.{k}"));
            }
        }
    }
    if let Some(ap) = obj.get("approvals") {
        for k in [
            "dir",
            "exists",
            "writable",
            "total",
            "pending",
            "approved_valid",
            "expired_grants",
            "untrusted_approved",
            "denied",
            "corrupt",
            "approval_authority",
            "authoritative_path_enabled",
            "ok",
        ] {
            if ap.get(k).is_none() {
                missing.push(format!("approvals.{k}"));
            }
        }
    }
    if let Some(nm) = obj.get("near_miss") {
        for k in ["window_hours", "count", "scope_freeze", "require_approval"] {
            if nm.get(k).is_none() {
                missing.push(format!("near_miss.{k}"));
            }
        }
    }
    if let Some(ap) = obj.get("autopin") {
        for k in [
            "path",
            "present",
            "remote_autopin_enabled",
            "remote_rules",
            "ok",
        ] {
            if ap.get(k).is_none() {
                missing.push(format!("autopin.{k}"));
            }
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(missing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binding::{Binding, BindingBody, Policy, ProviderBinding, Scope};
    use crate::store::Store;
    use tempfile::tempdir;

    fn sample_binding(alias: &str, tenant: &str) -> Binding {
        Binding::from_body(BindingBody {
            id: format!("bnd_{alias}"),
            alias: alias.into(),
            tenant: tenant.into(),
            principal: None,
            description: None,
            policy: Policy {
                dual_control: vec!["*.delete*".into()],
                require_approval: vec!["*.delete*".into()],
                ..Policy::default()
            },
            providers: vec![ProviderBinding {
                provider: "github".into(),
                account: alias.into(),
                credential_ref: "env:GH_TOKEN".into(),
                scope: Scope::default(),
                upstream: None,
            }],
        })
    }

    #[test]
    fn reserved_locus_alias_is_flagged() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        // Simulate a hand-written legacy binding file (save_binding rejects these).
        let b = sample_binding("locusx", "acme-corp");
        std::fs::write(
            store.bindings_dir().join("locusx.toml"),
            b.to_toml().unwrap(),
        )
        .unwrap();

        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        let flagged: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.code == "reserved_alias")
            .collect();
        assert_eq!(flagged.len(), 1);
        assert!(flagged[0].message.contains("locusx"));
        assert_eq!(report.verdict, DoctorVerdict::Warn);
    }

    #[test]
    fn push_finding_re_escalates_verdict() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let mut report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        assert_eq!(report.verdict, DoctorVerdict::Safe);
        assert!(report.ok);

        // Info never escalates: SAFE stays SAFE.
        report.push_finding(
            IssueSeverity::Info,
            "control_capability_persisted",
            "posture".into(),
        );
        assert_eq!(report.verdict, DoctorVerdict::Safe);
        assert!(report.ok);

        report.push_finding(
            IssueSeverity::Warn,
            "control_capability_missing",
            "test".into(),
        );
        assert_eq!(report.verdict, DoctorVerdict::Warn);
        assert!(!report.ok);
        assert_eq!(report.findings.len(), report.issues.len());

        report.push_finding(IssueSeverity::Unsafe, "x", "y".into());
        assert_eq!(report.verdict, DoctorVerdict::Unsafe);
    }

    #[test]
    fn absent_capability_is_environment_gap_not_tamper_evidence() {
        let s = |tags: &[&str]| tags.iter().map(|t| (*t).to_string()).collect::<Vec<_>>();

        // Regression: doctor against a healthy pin with LOCUS_CONTROL_CAPABILITY
        // absent must read as "anchor unverified (env gap)", never as seal
        // tamper — the anchor check errored before it could authenticate.
        let absent_only = s(&["executor_authority_unavailable"]);
        assert!(anchor_unverified_due_to_absent_capability(
            &absent_only,
            false
        ));

        // Capability present (even malformed → same error tag) stays
        // fail-closed: present-but-wrong is not "absent".
        assert!(!anchor_unverified_due_to_absent_capability(
            &absent_only,
            true
        ));

        // Any authenticated anchor/seal evidence keeps the tamper verdict,
        // capability absent or not.
        for tamper in [
            "authority_anchor_mismatch",
            "authority_anchor_unavailable",
            "invalid_seal",
        ] {
            let mixed = s(&["executor_authority_unavailable", tamper]);
            assert!(
                !anchor_unverified_due_to_absent_capability(&mixed, false),
                "{tamper} must stay fail-closed"
            );
        }

        // Binding drift alongside absence: the seal verdict is still not
        // "tampered" (drift keeps its own UNSAFE finding + freeze path in the
        // store, which requires an authenticated anchor).
        let drift = s(&["executor_authority_unavailable", "providers_drift"]);
        assert!(anchor_unverified_due_to_absent_capability(&drift, false));

        // No anchor failure at all → nothing to excuse.
        assert!(!anchor_unverified_due_to_absent_capability(&s(&[]), false));
    }

    #[test]
    fn control_capability_findings_cover_all_states() {
        use crate::authority_anchor::ControlCapabilityStatus;
        let home = Path::new("/tmp/locus-test-home");
        let base = ControlCapabilityStatus {
            env_present: false,
            env_valid: false,
            persisted: false,
            persisted_valid: false,
            persisted_permissions_ok: true,
            matches_persisted: None,
            test_fallback: false,
        };

        // Missing everywhere → actionable missing finding.
        let f = control_capability_findings(&base, home);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].code, "control_capability_missing");
        assert!(f[0].message.contains("openssl rand -hex 32"));

        // Persisted but not exported → hook hint, includes the file path,
        // plus the ambient-authority posture info.
        let s = ControlCapabilityStatus {
            persisted: true,
            persisted_valid: true,
            ..base.clone()
        };
        let f = control_capability_findings(&s, home);
        assert_eq!(f[0].code, "control_capability_not_exported");
        assert!(f[0].message.contains("control_capability"));
        assert_eq!(f[1].code, "control_capability_persisted");
        assert_eq!(f[1].severity, IssueSeverity::Info);

        // Invalid env value.
        let s = ControlCapabilityStatus {
            env_present: true,
            ..base.clone()
        };
        let f = control_capability_findings(&s, home);
        assert_eq!(f[0].code, "control_capability_invalid");

        // Mismatch env vs persisted (both individually valid).
        let s = ControlCapabilityStatus {
            env_present: true,
            env_valid: true,
            persisted: true,
            persisted_valid: true,
            matches_persisted: Some(false),
            ..base.clone()
        };
        let f = control_capability_findings(&s, home);
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].code, "control_capability_mismatch");
        assert!(f[0].message.contains("never silently replaces"));
        assert_eq!(f[1].code, "control_capability_persisted");

        // Healthy default posture: env valid + matching persisted → only the
        // INFO posture note (never a warning; persistence is the default).
        let s = ControlCapabilityStatus {
            env_present: true,
            env_valid: true,
            persisted: true,
            persisted_valid: true,
            matches_persisted: Some(true),
            ..base.clone()
        };
        let f = control_capability_findings(&s, home);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].code, "control_capability_persisted");
        assert_eq!(f[0].severity, IssueSeverity::Info);
        assert!(f[0].message.contains("locus capability unpersist"));

        // Strict posture: env-only, nothing persisted → no findings at all.
        let s = ControlCapabilityStatus {
            env_present: true,
            env_valid: true,
            ..base.clone()
        };
        assert!(control_capability_findings(&s, home).is_empty());

        // Test-harness fallback alone is satisfied → no missing finding.
        let s = ControlCapabilityStatus {
            test_fallback: true,
            ..base
        };
        assert!(control_capability_findings(&s, home).is_empty());
    }

    #[test]
    fn doctor_json_schema_stable_unpinned() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        let v = serde_json::to_value(&report).unwrap();
        doctor_json_has_stable_keys(&v).expect("stable keys");
        assert_eq!(report.verdict, DoctorVerdict::Warn); // no bindings
        assert!(!report.ok);
        assert_eq!(report.verdict.exit_code(), 1);
        assert!(report.pin.is_none());
        assert_eq!(report.pending_approvals, 0);
        assert_eq!(report.dual_control_waiting, 0);
        assert_eq!(report.near_miss_count, 0);
        assert_eq!(report.near_miss.count, 0);
    }

    #[test]
    fn pin_expiring_warns_under_5m_only() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        let external = || DoctorExternal {
            phantom_on_path: true,
            unresolved_phm: Vec::new(),
            cwd: Some(dir.path().to_path_buf()),
        };

        // 10m remaining → no pin_expiring finding.
        store
            .pin_with_ttl("acme", dir.path(), None, false, Some(Duration::minutes(10)))
            .unwrap();
        let report = build_doctor_report(&store, external()).unwrap();
        assert!(
            !report.findings.iter().any(|f| f.code == "pin_expiring"),
            "10m left must not warn: {:?}",
            report.findings
        );

        // 2m remaining → Warn finding with remediation, expires_in_secs in (0, 300].
        store
            .pin_with_ttl("acme", dir.path(), None, false, Some(Duration::minutes(2)))
            .unwrap();
        let report = build_doctor_report(&store, external()).unwrap();
        let f = report
            .findings
            .iter()
            .find(|f| f.code == "pin_expiring")
            .expect("pin_expiring finding");
        assert_eq!(f.severity, IssueSeverity::Warn);
        assert!(f.message.contains("locus enter acme"), "{}", f.message);
        let pin = report.pin.expect("pin slice");
        assert!(pin.expires_in_secs > 0 && pin.expires_in_secs <= 300);
        assert!(!pin.expired);
        assert_ne!(report.verdict, DoctorVerdict::Unsafe);
    }

    #[test]
    fn doctor_expired_pin_names_force_leave_recovery() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        // Authentic but expired — `locus pin`/`enter` refuse it (SessionExpired)
        // until `locus leave --force` clears it.
        let path = store.active_session_path();
        let mut s: crate::Session =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        s.pinned_at = Utc::now() - Duration::hours(2);
        s.expires_at = Utc::now() - Duration::minutes(5);
        s.reseal(&store.seal_key().unwrap());
        std::fs::write(&path, serde_json::to_vec(&s).unwrap()).unwrap();

        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        let f = report
            .findings
            .iter()
            .find(|f| f.code == "session_expired")
            .expect("session_expired finding");
        assert!(f.message.contains("locus leave --force"), "{}", f.message);
        assert!(f.message.contains("locus enter acme"), "{}", f.message);
        assert!(!f.message.contains("locus pin acme"), "{}", f.message);
    }

    #[test]
    fn doctor_safe_when_pinned_and_clean() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();

        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        let v = serde_json::to_value(&report).unwrap();
        doctor_json_has_stable_keys(&v).expect("stable keys");
        assert_eq!(report.pinned.as_deref(), Some("acme"));
        assert_eq!(
            report.pin.as_ref().map(|p| p.tenant.as_str()),
            Some("acme-corp")
        );
        assert_eq!(report.pin_seal_ok, Some(true));
        // The anchor check actually ran here (runtime.ok) — verified.
        assert_eq!(
            report.pin.as_ref().unwrap().authority_anchor_verified,
            Some(true)
        );
        assert!(report.seal_ok);
        assert!(report.runtime.ok);
        assert_ne!(report.verdict, DoctorVerdict::Unsafe);
        // Clean env with env: creds + phantom on path + approvals dir → SAFE
        // (audit may have pin events but no scope_freeze/deny)
        assert_eq!(
            report.verdict,
            DoctorVerdict::Safe,
            "issues={:?}",
            report.issues
        );
        assert!(report.ok);
        assert_eq!(report.verdict.exit_code(), 0);
    }

    #[test]
    fn doctor_reports_wedged_session_instead_of_dying() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();

        // Wedge the store: active.json is not even parseable. Previously this
        // made doctor exit with a bare error (the state that forced operators
        // to hand-delete sessions/active.json).
        std::fs::write(store.active_session_path(), "{ not json").unwrap();
        assert!(store.active_session().is_err());

        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .expect("doctor must report on a wedged store, not die");

        let finding = report
            .findings
            .iter()
            .find(|f| f.code == "stale_session")
            .expect("stale_session finding");
        assert_eq!(finding.severity, IssueSeverity::Warn);
        assert!(
            finding.message.contains("locus leave --force"),
            "recovery hint missing: {}",
            finding.message
        );
        assert!(report.runtime.issues.iter().any(|i| i == "stale_session"));
        assert!(!report.runtime.ok);
        // Fail closed overall: never SAFE on a wedged session.
        assert_ne!(report.verdict, DoctorVerdict::Safe);
        // Stable JSON contract still holds for the degraded report.
        let v = serde_json::to_value(&report).unwrap();
        doctor_json_has_stable_keys(&v).expect("stable keys");
    }

    #[test]
    fn doctor_names_enter_first_when_anchor_unavailable() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        // Supervisor/broker gone: the session's authority anchor can no longer
        // be validated (or revalidates under a fresh epoch and mismatches).
        std::fs::remove_dir_all(dir.path().join("runtime")).unwrap();

        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .expect("doctor must report on an anchor-unavailable pin, not die");

        let finding = report
            .findings
            .iter()
            .find(|f| f.code == "anchor_unavailable")
            .expect("anchor_unavailable finding");
        assert_eq!(finding.severity, IssueSeverity::Warn);
        assert!(
            finding
                .message
                .contains("locus enter acme # If enter refuses an invalid or unreadable pin, run: locus leave --force && locus enter acme"),
            "recovery hint missing: {}",
            finding.message
        );
        assert!(report
            .runtime
            .issues
            .iter()
            .any(|i| i == "authority_anchor_unavailable"));
        // Provider trust remains fail-closed: the pin is not verified.
        assert_eq!(report.pin_seal_ok, Some(false));
        assert_ne!(report.verdict, DoctorVerdict::Safe);
    }

    /// Regression: a pin whose broker retired because the pinning shell
    /// exec'd into the reader (`bash -c '...; node reader.mjs'`) must be named
    /// as such — not reported as "session file may be tampered".
    #[test]
    fn doctor_names_broker_retirement_cause_without_claiming_tamper() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let epoch = store
            .active_session()
            .unwrap()
            .unwrap()
            .authority_anchor
            .unwrap()
            .epoch;
        std::fs::remove_dir_all(dir.path().join("runtime")).unwrap();
        std::fs::create_dir_all(dir.path().join("runtime")).unwrap();
        crate::authority_anchor::record_broker_retirement(
            dir.path(),
            &epoch,
            "supervising process (pid 42) replaced itself (exec) from /usr/bin/bash with /usr/bin/node",
        );

        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        let anchor = report
            .findings
            .iter()
            .find(|f| f.code == "anchor_unavailable")
            .expect("anchor_unavailable finding");
        assert!(
            anchor.message.contains("replaced itself (exec)"),
            "cause missing: {}",
            anchor.message
        );
        // Still fail closed with the stable code, but honest wording: the
        // seal HMAC itself verified.
        assert!(report.runtime.seal_ok);
        let pin = report
            .findings
            .iter()
            .find(|f| f.code == "invalid_seal")
            .expect("unverified pin stays an UNSAFE invalid_seal finding");
        assert_eq!(pin.severity, IssueSeverity::Unsafe);
        assert!(!pin.message.contains("tampered"), "{}", pin.message);
        assert_eq!(report.pin_seal_ok, Some(false));
        assert_eq!(report.verdict, DoctorVerdict::Unsafe);
    }

    #[test]
    fn doctor_unsafe_on_seal_tamper() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let path = store.active_session_path();
        let raw = std::fs::read_to_string(&path).unwrap();
        let mut sess: crate::session::Session = serde_json::from_str(&raw).unwrap();
        sess.binding_id = "bnd_evil".into();
        std::fs::write(&path, serde_json::to_string(&sess).unwrap()).unwrap();

        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        assert_eq!(report.verdict, DoctorVerdict::Unsafe);
        assert_eq!(report.verdict.exit_code(), 2);
        assert!(!report.ok);
        assert!(report
            .findings
            .iter()
            .any(|f| f.code == "invalid_seal" || f.severity == IssueSeverity::Unsafe));
    }

    #[test]
    fn doctor_workspace_require_pin_warn() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        std::fs::write(
            dir.path().join(".locus.toml"),
            r#"
version = 1
default_binding = "acme"
allowed_bindings = ["acme"]
require_pin = true
"#,
        )
        .unwrap();

        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        assert!(report.workspace.found);
        assert!(report.workspace.require_pin);
        assert!(report.findings.iter().any(|f| f.code == "require_pin"));
        assert_eq!(report.verdict, DoctorVerdict::Warn);
    }

    /// The shared external-facts helper (used by the MCP `locus_doctor` tool)
    /// must not abort on a malformed binding either, or the report below is
    /// unreachable from MCP.
    #[test]
    fn gather_doctor_external_tolerates_malformed_binding_file() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        std::fs::write(store.bindings_dir().join("broken.toml"), "garbage [[").unwrap();

        let external = gather_doctor_external(&store, dir.path().to_path_buf())
            .expect("gathering external facts must not abort on a malformed binding");
        let report = build_doctor_report(&store, external).unwrap();
        assert_eq!(report.verdict, DoctorVerdict::Unsafe);
        assert!(report.findings.iter().any(|f| f.code == "binding_invalid"));
    }

    #[test]
    fn doctor_reports_malformed_binding_file_instead_of_aborting() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        std::fs::write(store.bindings_dir().join("broken.toml"), "garbage [[").unwrap();

        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .expect("doctor must report, not abort, on a malformed binding file");
        assert_eq!(report.verdict, DoctorVerdict::Unsafe);
        assert_eq!(report.verdict.exit_code(), 2);
        let finding = report
            .findings
            .iter()
            .find(|f| f.code == "binding_invalid")
            .expect("binding_invalid finding");
        assert!(finding.message.contains("'broken'"), "{}", finding.message);
        assert!(
            finding
                .message
                .contains(&store.bindings_dir().display().to_string()),
            "{}",
            finding.message
        );
        // Not misreported as an empty store.
        assert!(!report.findings.iter().any(|f| f.code == "no_bindings"));
    }

    #[test]
    fn doctor_is_unsafe_for_malformed_workspace_policy() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        std::fs::write(dir.path().join(".locus.toml"), "allowed_bindings = [").unwrap();

        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        assert_eq!(report.verdict, DoctorVerdict::Unsafe);
        assert!(!report.ok);
        assert!(report.workspace.found);
        assert!(!report.workspace.valid);
        assert!(report
            .findings
            .iter()
            .any(|finding| finding.code == "workspace_policy_invalid"));
    }

    #[cfg(unix)]
    #[test]
    fn doctor_is_unsafe_for_broken_workspace_link() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let store = Store::open(dir.path().join("locus-home")).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        symlink("missing-policy.toml", project.join(".locus.toml")).unwrap();

        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(project),
            },
        )
        .unwrap();
        assert_eq!(report.verdict, DoctorVerdict::Unsafe);
        assert!(!report.workspace.valid);
        assert!(report
            .findings
            .iter()
            .any(|finding| finding.code == "workspace_policy_invalid"));
    }

    #[test]
    fn doctor_autopin_status() {
        use crate::config::AutopinConfig;
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        // Write enabled autopin with no remotes → warn
        let cfg = LocusConfig {
            autopin: AutopinConfig {
                enabled: true,
                remotes: vec![],
            },
            ..Default::default()
        };
        store.save_config(&cfg).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();

        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        assert!(report.autopin.present);
        assert!(report.autopin.remote_autopin_enabled);
        assert_eq!(report.autopin.remote_rules, 0);
        assert!(!report.autopin.ok);
        assert!(report.findings.iter().any(|f| f.code == "autopin_invalid"));
    }

    #[test]
    fn doctor_warns_when_config_toml_is_unreadable() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        // A config.toml that exists but is not valid TOML used to fall back to
        // defaults silently. The operator's autopin and client settings
        // vanished with no finding.
        std::fs::write(store.config_path(), "autopin.enabled = ").unwrap();

        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        let finding = report
            .findings
            .iter()
            .find(|f| f.code == "config_unreadable")
            .expect("config_unreadable finding");
        assert_eq!(finding.severity, IssueSeverity::Warn);
        // One line per finding even though the TOML error is multi-line.
        assert_eq!(finding.message.lines().count(), 1, "{}", finding.message);
        // Plain-words fix line: names the file, the effect, and the one command.
        assert!(
            finding.message.contains("defaults are in effect"),
            "{}",
            finding.message
        );
        assert!(
            finding
                .message
                .contains(&store.config_path().display().to_string()),
            "{}",
            finding.message
        );
        assert!(
            finding.message.contains("locus doctor"),
            "fix line must name the one command: {}",
            finding.message
        );
        assert_eq!(report.verdict, DoctorVerdict::Warn);
        let v = serde_json::to_value(&report).unwrap();
        doctor_json_has_stable_keys(&v).expect("stable keys");
    }

    /// Read-denied config (permissions) takes the same finding as a parse
    /// error. Skipped when raw reads succeed anyway (for example, running as root).
    #[cfg(unix)]
    #[test]
    fn doctor_warns_when_config_toml_is_read_denied() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        let path = store.config_path();
        std::fs::write(&path, "clients.auto_pin = \"cwd\"\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_to_string(&path).is_ok() {
            return; // environment ignores the mode (root); parse branch is covered above
        }

        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        let finding = report
            .findings
            .iter()
            .find(|f| f.code == "config_unreadable")
            .expect("config_unreadable finding");
        assert_eq!(finding.severity, IssueSeverity::Warn);
        assert!(
            finding
                .message
                .contains(&store.config_path().display().to_string()),
            "{}",
            finding.message
        );
        // The healthy slice is not fabricated from a file we could not read.
        assert_eq!(report.autopin.auto_pin, None);
    }

    #[test]
    fn doctor_stays_clean_when_config_toml_is_valid_or_absent() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let external = || DoctorExternal {
            phantom_on_path: true,
            unresolved_phm: Vec::new(),
            cwd: Some(dir.path().to_path_buf()),
        };

        // Absent config: no finding (defaults are a valid state).
        let report = build_doctor_report(&store, external()).unwrap();
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.code == "config_unreadable"),
            "{:?}",
            report.findings
        );

        // Valid config with autopin rules: parsed and reported, no finding.
        store
            .save_config(&LocusConfig {
                autopin: crate::config::AutopinConfig {
                    enabled: true,
                    remotes: vec![crate::config::AutopinRemote {
                        match_pattern: "github.com/acme-corp".into(),
                        binding: "acme".into(),
                    }],
                },
                ..Default::default()
            })
            .unwrap();
        let report = build_doctor_report(&store, external()).unwrap();
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.code == "config_unreadable"),
            "{:?}",
            report.findings
        );
        assert!(report.autopin.present);
        assert!(report.autopin.remote_autopin_enabled);
        assert_eq!(report.autopin.remote_rules, 1);
    }

    #[test]
    fn filter_audit_events_last_and_op() {
        let events = vec![
            AuditEvent {
                ts: "1".into(),
                op: "pin".into(),
                binding: "a".into(),
                detail: None,
            },
            AuditEvent {
                ts: "2".into(),
                op: "mcp.scope_freeze".into(),
                binding: "a".into(),
                detail: None,
            },
            AuditEvent {
                ts: "3".into(),
                op: "approval.deny".into(),
                binding: "b".into(),
                detail: None,
            },
        ];
        let f = filter_audit_events(&events, 10, Some("scope_freeze"), None);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].op, "mcp.scope_freeze");
        let f2 = filter_audit_events(&events, 1, None, None);
        assert_eq!(f2.len(), 1);
        assert_eq!(f2[0].op, "approval.deny");
        let f3 = filter_audit_events(&events, 10, None, Some("b"));
        assert_eq!(f3.len(), 1);
        assert_eq!(f3[0].binding, "b");
    }

    #[test]
    fn advisory_ops_are_not_denials() {
        // Advisory-by-design refusals never count.
        assert!(!is_deny_op("session.auto_pin_denied"));
        assert!(!is_deny_op("approval.advisory"));
        // Real denials stay counted.
        assert!(is_deny_op("approval.deny"));
        assert!(is_deny_op("mcp.deny"));
        assert!(is_deny_op("policy.deny"));
        assert!(is_deny_op("provider.tool.deny"));
        assert!(is_deny_op("exec.denied_by_policy"));
        // Scope-freeze stays in its own counter, not deny.
        assert!(is_scope_freeze_op("mcp.scope_freeze"));
        assert!(!is_deny_op("mcp.scope_freeze"));
    }

    #[test]
    fn recent_deny_ignores_auto_pin_probe_but_counts_real_denials() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();

        // Benign advisory auto-pin probes (audited on every MCP startup with
        // auto-pin knobs set) must not produce a [recent_deny] warning.
        store
            .audit("session.auto_pin_denied", "acme", None)
            .unwrap();
        store
            .audit("session.auto_pin_denied", "acme", None)
            .unwrap();
        let external = || DoctorExternal {
            phantom_on_path: true,
            unresolved_phm: Vec::new(),
            cwd: Some(dir.path().to_path_buf()),
        };
        let report = build_doctor_report(&store, external()).unwrap();
        assert_eq!(report.audit.deny, 0, "advisory probe counted as denial");
        assert!(
            !report.findings.iter().any(|f| f.code == "recent_deny"),
            "advisory auto-pin probe must not trigger recent_deny"
        );

        // A real denial still trips the warning.
        store.audit("approval.deny", "acme", None).unwrap();
        let report = build_doctor_report(&store, external()).unwrap();
        assert_eq!(report.audit.deny, 1);
        assert!(report.findings.iter().any(|f| f.code == "recent_deny"));
    }

    #[test]
    fn ungrounded_claims_scan_covers_the_whole_recent_window_not_just_the_tail() {
        // Five URL-bearing events followed by benign ones: the scan window is
        // 50 events, so the finding must fire even though none of the last 5
        // events carries a URL (their `detail` used to be the only one read).
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for i in 0..5 {
            store
                .audit(
                    "tool.call",
                    "acme",
                    Some(serde_json::json!({"url": format!("https://example.test/{i}")})),
                )
                .unwrap();
        }
        for _ in 0..10 {
            store
                .audit("tool.call", "acme", Some(serde_json::json!({"ok": true})))
                .unwrap();
        }
        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        assert!(report
            .findings
            .iter()
            .any(|f| f.code == "ungrounded_claims"));
    }

    #[test]
    fn near_miss_count_last_24h() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        store
            .audit(
                "mcp.scope_freeze",
                "acme",
                Some(serde_json::json!({"tool": "x"})),
            )
            .unwrap();
        store
            .audit(
                "mcp.require_approval",
                "acme",
                Some(serde_json::json!({"tool": "y"})),
            )
            .unwrap();

        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        assert!(report.near_miss_count >= 2);
        assert!(report.near_miss.scope_freeze >= 1);
        assert!(report.near_miss.require_approval >= 1);
        assert!(report.findings.iter().any(|f| f.code == "near_miss"));
        assert_eq!(report.verdict, DoctorVerdict::Warn);
    }

    #[test]
    fn live_doctor_report_validates_against_published_schema() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();

        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        let instance = serde_json::to_value(report).unwrap();
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../schema/doctor.schema.json")).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let errors: Vec<String> = validator
            .iter_errors(&instance)
            .map(|error| error.to_string())
            .collect();
        assert!(
            errors.is_empty(),
            "live doctor JSON violated schema: {}\n{}",
            errors.join("\n"),
            serde_json::to_string_pretty(&instance).unwrap()
        );
        assert_eq!(
            instance["approvals"]["approval_authority"],
            "local_advisory"
        );
        assert_eq!(instance["approvals"]["authoritative_path_enabled"], false);
    }

    #[test]
    fn doctor_report_with_every_control_capability_finding_validates_against_schema() {
        // Regression: the CLI attaches `control_capability_persisted` with
        // severity `info` (the default quickstart posture), which the
        // published schema used to reject (it allowed only warn|unsafe).
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        // Persisted but not exported: one warn finding plus the info note.
        let status = crate::authority_anchor::ControlCapabilityStatus {
            env_present: false,
            env_valid: false,
            persisted: true,
            persisted_valid: true,
            persisted_permissions_ok: true,
            matches_persisted: None,
            test_fallback: false,
        };
        for f in control_capability_findings(&status, dir.path()) {
            report.push_finding(f.severity, &f.code, f.message);
        }
        let instance = serde_json::to_value(&report).unwrap();
        let severities: Vec<&str> = instance["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["severity"].as_str())
            .collect();
        assert!(severities.contains(&"info"), "{severities:?}");
        assert!(severities.contains(&"warn"), "{severities:?}");
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../schema/doctor.schema.json")).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let errors: Vec<String> = validator
            .iter_errors(&instance)
            .map(|error| error.to_string())
            .collect();
        assert!(
            errors.is_empty(),
            "doctor JSON with an info finding violated schema: {}",
            errors.join("\n")
        );
    }

    #[test]
    fn advisory_labels_do_not_count_as_waiting_for_second_principal() {
        use crate::adapters::{call_tool_gated, ApprovalGate};
        use serde_json::json;

        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        let session = store.pin("acme", dir.path(), None, false).unwrap();
        let binding = store.load_binding("acme").unwrap();
        let gate = ApprovalGate {
            store: &store,
            session_id: &session.session_id,
            principal: Some("agent"),
        };
        let blocked = call_tool_gated(
            &binding,
            "github.delete_repo",
            &json!({ "name": "x" }),
            Some(gate),
        )
        .unwrap();
        let id = blocked.content["approval_id"].as_str().unwrap();
        store.grant_approval(id, None, "alice").unwrap();
        store.grant_approval(id, None, "bob").unwrap();

        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        assert!(report.pending_approvals >= 1);
        assert_eq!(report.dual_control_waiting, 0);
        assert!(!report
            .findings
            .iter()
            .any(|f| f.code == "dual_control_waiting"));
        assert!(report
            .findings
            .iter()
            .any(|f| f.code == "pending_approvals"));
    }

    #[test]
    fn approved_looking_unverified_record_is_blocking_not_expired() {
        use crate::adapters::{call_tool_gated, ApprovalGate};
        use crate::approval::{ApprovalAuthority, ApprovalGrant, ApprovalStatus};
        use serde_json::json;

        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        let session = store.pin("acme", dir.path(), None, false).unwrap();
        let binding = store.load_binding("acme").unwrap();
        let blocked = call_tool_gated(
            &binding,
            "github.delete_repo",
            &json!({ "name": "x" }),
            Some(ApprovalGate {
                store: &store,
                session_id: &session.session_id,
                principal: Some("agent"),
            }),
        )
        .unwrap();
        let id = blocked.content["approval_id"].as_str().unwrap();
        let mut forged = store.load_approval(id).unwrap();
        forged.status = ApprovalStatus::Approved;
        forged.granted_at = Some(Utc::now());
        forged.expires_at = Some(Utc::now() + Duration::minutes(15));
        forged.grants.push(ApprovalGrant {
            principal: "forged".into(),
            granted_at: Utc::now(),
            authority: ApprovalAuthority::ExternalAuthenticated,
            envelope_id: Some("unsigned-envelope".into()),
        });
        std::fs::write(
            store.approvals_dir().join(format!("{id}.json")),
            serde_json::to_string_pretty(&forged).unwrap(),
        )
        .unwrap();

        let report = build_doctor_report(
            &store,
            DoctorExternal {
                phantom_on_path: true,
                unresolved_phm: Vec::new(),
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        assert_eq!(report.approvals.approved_valid, 0);
        assert_eq!(report.approvals.untrusted_approved, 1);
        assert_eq!(report.approvals.expired_grants, 0);
        assert_eq!(report.verdict, DoctorVerdict::Unsafe);
        assert!(report
            .findings
            .iter()
            .any(|finding| finding.code == "untrusted_approved"
                && finding.severity == IssueSeverity::Unsafe));
    }
}

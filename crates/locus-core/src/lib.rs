//! Locus core — identity plane primitives for multi-account agents.
//!
//! # Invariants
//!
//! - A session is sealed to exactly one Binding (exclusive mode).
//! - Unbound sessions have no provider surface.
//! - Isolated exec env contains only the pinned binding's providers.
//! - Credential refs and values never live in MCP responses; only safe source
//!   metadata is exposed, and resolved values stay inside worker env maps.

pub mod adapter_registry;
pub mod adapter_trust;
pub mod adapters;
pub mod agent_report;
pub mod approval;
mod authority_anchor;
pub mod autopin;
pub mod autopin_suggest;
mod autopin_write;
pub mod binding;
pub mod budget;
pub mod config;
pub mod credential;
pub mod credential_audit;
mod credential_migration;
pub mod doctor;
pub mod doctor_fix;
pub mod engagement;
pub mod error;
pub mod events;
pub mod forensics;
pub mod fs_atomic;
pub mod fs_scan;
pub mod gateway;
pub mod graph;
pub mod http_sessions;
pub mod inherit_env;
pub mod isolation;
pub mod loopback;
pub mod marketplace;
pub mod offboard;
pub mod onboard;
pub mod peers;
pub mod pin_history;
pub mod policy;
pub mod recipes;
pub mod recovery;
pub mod seal;
pub mod session;
pub mod siem_export;
pub mod store;
pub mod swarm;
pub mod ticket;
pub mod time;
pub mod verify;
pub mod workers;
pub mod workspace;

// PR CI runs the core `sandbox` filter. Share the actual Phantom/Locus scan
// regressions here so unreadable paths stay fatal before merge, without a
// Phantom installation or a production dependency from core to the CLI.
#[cfg(test)]
#[path = "../../locus-cli/tests/fail_closed_unreadable.rs"]
mod sandbox_fail_closed_unreadable;

#[cfg(test)]
pub(crate) mod test_support;

pub use adapter_registry::{
    build_release_manifest, builtin_manifest, ed25519_public_key_b64, list_adapters,
    parse_ed25519_signing_key, parse_manifest, parse_release_manifest, release_manifest_json,
    sign_release_manifest, verify_manifest_with_keys, verify_release_manifest_with_keys,
    EntryVerifyStatus, RegistryTrustKey, LOCUS_REGISTRY_SIGNING_KEY_ENV,
};
pub use adapter_trust::{
    adapter_trust_keys_path, add_ed25519_trust_key, list_trust_keys_file,
    list_trust_keys_with_origin, load_merged_trust_keys, TrustKeyListing, TrustKeyOrigin,
};
pub use adapters::{
    call_tool, call_tool_gated, control_tool, control_tools, enforce_policy, known_providers,
    tools_for_binding, validate_control_args, AdapterTool, ApprovalGate,
};
pub use agent_report::{
    agent_md_content, agent_md_path, agent_report_from_doctor, client_mcp_config,
    compute_safe_next, mcp_agent_env, probe_agent_options, probe_mcp_registered, verify_session,
    workspace_stub_toml, AgentReport, AgentStatus, ClientMcpConfig, McpRegistered,
    SessionVerificationPack,
};
pub use approval::notifications_enabled;
pub use approval::{
    args_digest, escape_applescript, external_approval_authority_enabled,
    format_dual_control_progress, format_grants_progress, required_grant_count, ApprovalRecord,
    ApprovalStatus, EXTERNAL_APPROVAL_AUTHORITY_BLOCKER,
};
pub use authority_anchor::{
    capability_overwrite_refused, control_capability_file, control_capability_status,
    mint_ephemeral_control_capability, mint_persisted_control_capability,
    persist_control_capability, read_persisted_control_capability, restrict_validation_to_executor,
    run_authority_anchor_server_if_requested, unpersist_control_capability,
    ControlCapabilityStatus, CONTROL_CAPABILITY_ENV, EXECUTOR_CAPABILITY_ENV,
};
pub use binding::{
    nearest_alias, validate_name_component, Binding, BindingBody, Policy, PolicyRule,
    ProviderBinding, Scope, UpstreamSpec,
};
pub use config::{env_bool, env_truthy, load_config, LocusConfig, NotifyConfig};
pub use credential::{
    collect_unresolved_phm_refs, credential_metadata, migrate_legacy_phantom_ref, phantom_on_path,
    resolve, safe_provider_label, CredentialRef, CredentialResolutionIssue,
};
pub use doctor::{
    build_doctor_report, control_capability_findings, filter_audit_events, gather_doctor_external,
    DoctorExternal, DoctorReport, DoctorVerdict, IssueSeverity,
};
pub use error::{LocusError, Result};
pub use events::{
    export_content_type, export_events, post_audit_webhook, resolve_audit_webhook_url,
    webhook_url_safe_label, EventsExportFormat, EventsExportOptions, EventsExportSink,
    AUDIT_WEBHOOK_URL_ENV,
};
pub use forensics::{export_forensics_pack, ForensicsExportOptions, DEFAULT_AUDIT_LAST};
pub use graph::{
    decrypt_graph, default_export_filename, encrypt_graph, resolve_passphrase, GraphEnvelope,
    GraphMeta, ENV_PASSPHRASE as GRAPH_PASSPHRASE_ENV, MAGIC as GRAPH_MAGIC,
};
pub use isolation::{
    build_ci_env_map, build_isolated_env, build_isolated_env_for_provider_opts,
    build_isolated_env_opts, ci_secrets_allowed, find_executable_on_path, find_file_in_paths,
    find_on_path, is_executable_file, is_runtime_env_key, IsolatedEnv,
};
pub use offboard::{apply as offboard_apply, inventory as offboard_inventory, OffboardOutcome};
pub use onboard::steps;
pub use onboard::{detect_ambient_candidates, OnboardPlan, PlannedBinding};
pub use recipes::{all_recipes, recipe_toml_snippet, suggest_for_provider};
pub use seal::{constant_time_eq, SealKey};
pub use session::{
    parse_ttl, split_namespaced_tool, PinSource, Session, SessionAuthority, SessionBackingType,
    SessionMode,
};
pub use store::{
    approvals_dir, audit_events_path, bindings_dir, cwd, env_selected_session_id,
    explicit_session_selected, is_safe_mcp_grant_id, list_approvals_in, locus_home,
    parse_mcp_grant_token, renew_bounds, renew_identity_check, scan_audit_ops, seal_key_path,
    sessions_dir, AuditEvent, CredentialRefMigration, McpGrant, McpGrantAuthError, PinnedBindings,
    ResolvedSession, RuntimeDrift, Store, Whoami,
};
pub use swarm::SwarmGraph;
pub use verify::verify_claim;
pub use workers::{
    CompositeWorkerManager, McpStdioBackend, McpStdioConfig, SyntheticBackend, WorkerManager,
};
pub use workspace::{find_workspace, path_entry_exists, stage_file_replace, WorkspaceConfig};

/// Crate version for `locus --version` / doctor.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

//! Locus CLI — identity plane for coding agents.
//!
//! ```text
//! locus pin acme
//! locus whoami
//! locus exec -- gh pr list
//! locus leave
//! ```

// Must stay first: shadows `println!` / `print!` for every module below.
#[macro_use]
mod stdout;

mod cmd_doctor;
mod cmd_status;
mod config_rewrite;
mod cred_diag;
mod dry_run;
#[cfg(all(test, unix))]
mod exec_perf;
mod exit;
mod fleet_denials;
mod fleet_feed;
mod fleet_outcomes;
mod fleet_preflight;
mod handshake;
mod json_out;
mod local_time;
mod phantom_preflight;
mod phm_names;
mod plans;
mod serve;
mod swarm_serve;

use anyhow::{anyhow, bail, Context, Result};
use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::{generate, Shell};
use colored::Colorize;
use locus_core::{
    adapter_trust_keys_path, add_ed25519_trust_key, agent_md_content, agent_md_path,
    agent_report_from_doctor, all_recipes, bindings_dir, build_ci_env_map, build_doctor_report,
    build_isolated_env_opts, build_release_manifest, builtin_manifest, ci_secrets_allowed,
    client_mcp_config, cwd, default_export_filename, export_content_type, export_events,
    export_forensics_pack, find_workspace, known_providers, list_adapters,
    list_trust_keys_with_origin, load_merged_trust_keys, mcp_agent_env, migrate_legacy_phantom_ref,
    parse_ed25519_signing_key, parse_manifest, parse_release_manifest, parse_ttl, phantom_on_path,
    post_audit_webhook, probe_agent_options, probe_mcp_registered, recipe_toml_snippet,
    release_manifest_json, resolve_audit_webhook_url, resolve_passphrase, seal_key_path,
    sign_release_manifest, suggest_for_provider, validate_name_component, verify_claim,
    verify_manifest_with_keys, verify_release_manifest_with_keys, verify_session,
    workspace_stub_toml, AgentStatus, Binding, BindingBody, ClientMcpConfig, CredentialRef,
    CredentialResolutionIssue, DoctorExternal, DoctorVerdict, EntryVerifyStatus,
    EventsExportFormat, EventsExportOptions, EventsExportSink, ForensicsExportOptions, IsolatedEnv,
    LocusError, McpRegistered, Policy, ProviderBinding, ResolvedSession, Scope, Session, Store,
    TrustKeyOrigin, WorkspaceConfig, AUDIT_WEBHOOK_URL_ENV, LOCUS_REGISTRY_SIGNING_KEY_ENV,
    VERSION,
};
use serde_json::json;
use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Parser, Debug)]
#[command(
    name = "locus",
    version = VERSION,
    about = "Identity plane for coding agents — wrong account, impossible.",
    long_about = "Pin a Binding (tenant × providers × credentials × policy).\n\
Every CLI exec and MCP tool call is hard-scoped to that pin.\n\
Sibling to Phantom Secrets: Phantom protects secrets in context;\n\
Locus protects which identity acts.\n\n\
Commands are grouped (in display order):\n  \
  Setup         init · quickstart · setup · agent · capability · autopin · client · doctor · watch · workspace · hook · mcp · engagement · graph · goal · verify · upstream · adapter · onboard · offboard\n  \
  Daily use     enter · switch · pin · leave · renew · whoami · fleet-feed · fleet-denials · fleet-outcomes · fleet-preflight · status · exec · run · binding\n  \
  CI            ci mint · ci env · ci run\n  \
  Approvals     approve · notify\n  \
  Audit         events · forensics\n  \
  Local UI      serve · dashboard\n  \
  Maintenance   completion · topic · version\n\n\
Topic help:  locus topic <name>  or  locus help topic <name>\n  \
  Topics: dashboard · forensics · serve · goal · verify · agent · mcp · upstream · adapter · http · agent-contract"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    /// Emit machine-readable JSON where applicable (versioned: `schema` key)
    #[arg(long, global = true)]
    json: bool,

    /// Print the planned changes of a mutating command without writing
    /// (read-only commands accept it and change nothing; see `locus topic agent-contract`)
    #[arg(long, global = true)]
    dry_run: bool,

    /// Include the full error chain and stack backtrace on failure
    #[arg(long, global = true)]
    debug: bool,
}

#[derive(Subcommand, Debug)]
enum Commands {
    // ───────────────────────────── Setup ─────────────────────────────
    /// Initialize ~/.locus (or LOCUS_HOME)
    #[command(next_help_heading = "Setup")]
    Init {
        /// Also write a sample personal + acme binding pair
        #[arg(long)]
        with_samples: bool,
        /// Strict posture: mint the control capability to this process env only
        /// (prints the export line for your shell profile; never writes the file)
        #[arg(long)]
        no_persist_capability: bool,
    },

    /// First 60 seconds: init samples if needed, enter workspace default, whoami + doctor
    #[command(next_help_heading = "Setup")]
    Quickstart {
        /// Strict posture: mint the control capability to this process env only
        /// (prints the export line for your shell profile; never writes the file)
        #[arg(long)]
        no_persist_capability: bool,
    },

    /// Guided refs-only tenant setup; detection never grants or pins identity
    #[command(next_help_heading = "Setup")]
    Onboard {
        #[arg(long)]
        detect_only: bool,
        /// Apply only the explicitly reviewed saved plan; never auto-accept candidates
        #[arg(long)]
        yes: bool,
        /// Remove the saved refs-only plan before starting
        #[arg(long)]
        reset: bool,
    },

    /// Operator control-capability posture: status / persist / unpersist
    #[command(next_help_heading = "Setup", subcommand)]
    Capability(CapabilityCmd),

    /// Learned bindings from local pin history (suggest; --apply needs the control capability)
    #[command(next_help_heading = "Setup", subcommand)]
    Autopin(AutopinCmd),

    /// Register locus-mcp with an AI client config
    #[command(next_help_heading = "Setup")]
    Setup {
        /// Client: claude | cursor | codex | grok | gemini | generic (generic prints an entry to paste)
        #[arg(long, default_value = "claude")]
        client: String,
        /// Print config JSON instead of writing
        #[arg(long)]
        print: bool,
        /// Path to locus-mcp binary (default: same dir as locus, or PATH)
        #[arg(long)]
        mcp_bin: Option<String>,
    },

    /// Health check for the local control plane
    ///
    /// Exits 0 for SAFE or setup advisories only, 1 for actionable warnings or
    /// a refused Phantom preflight, and 2 for UNSAFE. Findings stay visible.
    ///
    /// `--fix` previews safe repairs (stale workspace allowlist entries, a
    /// stale `default_binding`, legacy bare Phantom names) and writes nothing.
    /// Add `--apply` to make them; every changed file is backed up first.
    #[command(next_help_heading = "Setup")]
    Doctor {
        /// Preview repairs for stale workspace entries and legacy refs (writes nothing)
        #[arg(long)]
        fix: bool,
        /// With --fix: apply the previewed repairs, backing up each file first
        #[arg(long, requires = "fix")]
        apply: bool,
    },

    /// Continuous session heartbeat for hub (verify_session each tick)
    ///
    /// Each poll runs the same pack as `locus verify session` (doctor + whoami +
    /// safe_next + session_ok), not drift alone. With `--json`, prints one NDJSON
    /// object per tick for hub consumers. Freezes the pin on binding drift.
    ///
    /// Exit: with `--require-ok`, fail closed when `session_ok` is false.
    /// With `--once` only, fail when pin was present/expected and session is not ok
    /// (unpinned still exits 0 unless `--require-ok`).
    #[command(next_help_heading = "Setup")]
    Watch {
        /// Poll interval (e.g. 5s, 30s, 1m). Default: 5s
        #[arg(long, default_value = "5s")]
        interval: String,
        /// Exit after one check
        #[arg(long)]
        once: bool,
        /// Fail closed: exit non-zero whenever session_ok is false
        #[arg(long)]
        require_ok: bool,
    },

    /// Write a .locus.toml in the current directory
    #[command(next_help_heading = "Setup")]
    Workspace {
        /// Default binding alias
        #[arg(long)]
        default: String,
        /// Allowed binding aliases (comma-separated)
        #[arg(long)]
        allow: Option<String>,
        /// Require pin before work
        #[arg(long)]
        require_pin: bool,
        /// Overwrite existing .locus.toml
        #[arg(long)]
        force: bool,
    },

    /// Shell hook snippet (prints eval-able code)
    #[command(next_help_heading = "Setup")]
    Hook {
        /// Shell: zsh | bash | fish
        shell: String,
    },

    /// Run the locus-mcp stdio server, or manage multi-tenant MCP grants
    ///
    /// Without `--supervised`, locus-mcp inherits this environment; launched
    /// by a client it has no executor capability and serves control tools
    /// only. `--supervised` grants the active pin's executor capability (the
    /// grant `locus exec` makes, with no credential values in the server env)
    /// so the pinned provider tools are served. It needs
    /// `LOCUS_CONTROL_CAPABILITY` and a live pin in the launching environment,
    /// and falls back to control tools only otherwise.
    #[command(next_help_heading = "Setup", args_conflicts_with_subcommands = true)]
    Mcp {
        /// Grant the active pin's executor capability to the locus-mcp child
        #[arg(long)]
        supervised: bool,
        /// Route only these pinned upstream providers (repeatable; implies --supervised)
        #[arg(long, value_name = "PROVIDER")]
        route: Vec<String>,
        /// Path to locus-mcp binary (default: same dir as locus, or PATH)
        #[arg(long)]
        mcp_bin: Option<String>,
        #[command(subcommand)]
        cmd: Option<McpCmd>,
    },

    // ─────────────────────────── Daily use ───────────────────────────
    /// Enter a client context (pin + shell-friendly status)
    ///
    /// Same resolution as `pin`: explicit alias, else workspace default, else
    /// opt-in git-remote autopin (`[autopin]` in config.toml).
    #[command(next_help_heading = "Daily use")]
    Enter {
        /// Binding alias or id (default: workspace / autopin)
        alias: Option<String>,
        /// Allow bindings outside workspace allowlist
        #[arg(long)]
        force: bool,
        /// Client label recorded on the session (claude, cursor, cli)
        #[arg(long)]
        client: Option<String>,
        /// Auto-expire this pin after DUR (e.g. 30m, 2h; min 1m, max 24h;
        /// capped by the binding's policy.max_ttl)
        #[arg(long, value_name = "DUR")]
        ttl: Option<String>,
        /// Print `export LOCUS_*=…` lines for eval
        #[arg(long)]
        exports: bool,
    },

    /// One-shot switch: leave the active pin (if any) and enter ALIAS
    ///
    /// Same fail-closed paths and errors as `leave` + `enter`. A target that
    /// `enter` would refuse (unknown alias, outside the workspace allowlist)
    /// is refused *before* the current pin is dropped. Audits normally via
    /// the underlying leave/pin operations.
    #[command(next_help_heading = "Daily use")]
    Switch {
        /// Binding alias or id to switch to
        alias: String,
        /// Allow bindings outside workspace allowlist
        #[arg(long)]
        force: bool,
        /// Client label recorded on the session (claude, cursor, cli)
        #[arg(long)]
        client: Option<String>,
        /// Auto-expire the new pin after DUR (e.g. 30m, 2h; min 1m, max 24h;
        /// capped by the binding's policy.max_ttl)
        #[arg(long, value_name = "DUR")]
        ttl: Option<String>,
    },

    /// Pin the current session to a binding
    #[command(next_help_heading = "Daily use")]
    Pin {
        /// Binding alias or id (default: .locus.toml default_binding, then autopin)
        alias: Option<String>,
        /// Allow bindings outside workspace allowlist
        #[arg(long)]
        force: bool,
        /// Client label recorded on the session (claude, cursor, cli)
        #[arg(long)]
        client: Option<String>,
        /// Experimental namespaced multi-binding (comma-separated aliases).
        /// Tools appear as `alias__tool` in locus-mcp. e.g. `--ns personal,acme`
        #[arg(long = "ns")]
        ns: Option<String>,
        /// Replace npx Locus MCP entries in supported user configs with the native binary
        #[arg(long)]
        rewrite_configs: bool,
        /// Auto-expire this pin after DUR (e.g. 30m, 2h; min 1m, max 24h;
        /// capped by the binding's policy.max_ttl)
        #[arg(long, value_name = "DUR")]
        ttl: Option<String>,
    },

    /// Leave the active pin (clear identity) and suggest re-enter
    #[command(next_help_heading = "Daily use")]
    Leave {
        /// Force-clear a wedged session: tears down sessions/active.json even
        /// when the seal is invalid or the supervisor/authority anchor is
        /// gone. Requires the control capability (like normal leave), verified
        /// against the live broker or the persisted operator capability;
        /// deletes session state only — never mints anything.
        #[arg(long)]
        force: bool,

        /// With --force when no verifier is reachable (authority broker gone
        /// AND no persisted operator capability, e.g. after `locus init
        /// --no-persist-capability`): explicitly acknowledge tearing down
        /// without capability verification. Never overrides a live broker's
        /// refusal or a mismatching persisted capability.
        #[arg(long, requires = "force")]
        no_verifier: bool,
    },

    /// Extend the live pin's expiry without a re-pin (opt-in per binding).
    ///
    /// Only a live, unexpired, current-generation pin on an unchanged
    /// binding. New expiry is at most now + policy.max_ttl and never past
    /// pinned_at + policy.max_session_lifetime; renew is refused when that
    /// field is unset. Past the bound a human `locus enter` is required.
    #[command(next_help_heading = "Daily use")]
    Renew,

    /// Manage client engagements (init / close)
    #[command(next_help_heading = "Setup", subcommand)]
    Engagement(EngagementCmd),

    /// Encrypted binding-graph share (bindings + workspace templates, no secrets)
    #[command(next_help_heading = "Setup", subcommand)]
    Graph(GraphCmd),

    /// Show who you are acting as (active pin)
    #[command(next_help_heading = "Daily use")]
    Whoami,

    /// Credential-free JSON pin and session health for workbench resource nodes
    #[command(next_help_heading = "Daily use")]
    FleetFeed,

    /// Value-free JSON denials from the latest 100 audit records; poll with cursor
    FleetDenials {
        /// Number of parsed audit records already consumed (reset after log replacement)
        #[arg(long)]
        cursor: Option<usize>,
    },

    /// Value-free JSON outcomes of recent `exec` / `ci run` calls, plus pending approvals
    FleetOutcomes,

    /// Read-only JSON launch readiness for unattended `locus exec -- gh`
    FleetPreflight,

    /// Short status line for prompts / CI
    #[command(next_help_heading = "Daily use")]
    Status {
        /// One-line machine form: `unpinned` or `alias:tenant`
        #[arg(long)]
        oneline: bool,
    },

    /// AI-native setup + identity readiness (setup / doctor / report)
    #[command(next_help_heading = "Setup", subcommand)]
    Agent(AgentCmd),

    /// Northstar goal progress (`GOALS.md` or embedded milestones)
    #[command(next_help_heading = "Setup", subcommand)]
    Goal(GoalCmd),

    /// Verification plane — score claims / session pack before acting (M5)
    ///
    /// `locus verify claim --text "…"` returns
    /// `{ claim, confidence, needs_tool, suggestion, signals, grounding? }`.
    /// `locus verify session` packs doctor + whoami + safe_next for hub.
    /// No ML — pure heuristics for hub/agent extension. See docs/verification-plane.md.
    #[command(next_help_heading = "Setup", subcommand)]
    Verify(VerifyCmd),

    /// Run a command with only the pinned binding's identity surface
    #[command(next_help_heading = "Daily use")]
    Exec {
        /// Route gh, vercel, supabase, or aws using only its pinned provider credential
        #[arg(long = "for", value_name = "CLI", conflicts_with = "no_resolve")]
        for_cli: Option<String>,
        /// Do not resolve credentials; fail before effects if an upstream can resolve them
        #[arg(long)]
        no_resolve: bool,
        /// Fail if any credential_ref cannot be resolved
        #[arg(long)]
        strict_creds: bool,
        /// Refuse (exit 1, child never starts) unless the pinned binding is this alias
        #[arg(long, value_name = "ALIAS")]
        expect: Option<String>,
        /// Command and args (after `--`)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        cmd: Vec<String>,
    },

    /// One-shot: run a command under a temporary pin (global pin unchanged)
    #[command(next_help_heading = "Daily use")]
    Run {
        /// Binding alias to pin for this child only
        #[arg(short = 'b', long = "binding")]
        binding: String,
        /// Also update active.json (default: temporary session only)
        #[arg(long)]
        share_pin: bool,
        /// Do not resolve credentials; fail before effects if an upstream can resolve them
        #[arg(long)]
        no_resolve: bool,
        /// Fail if any credential_ref cannot be resolved
        #[arg(long)]
        strict_creds: bool,
        /// Allow bindings outside workspace allowlist
        #[arg(long)]
        force: bool,
        /// Command and args (after `--`)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        cmd: Vec<String>,
    },

    /// Manage bindings
    #[command(next_help_heading = "Daily use", subcommand)]
    Binding(BindingCmd),

    /// Guided client onboarding — walk through adding a client binding
    #[command(next_help_heading = "Setup", subcommand)]
    Client(ClientCmd),

    /// Offboard a client: remove its binding, approvals, pin history and grants
    ///
    /// Default prints a `locus.plan.v1` plan of every local record the
    /// client's alias owns and writes nothing; `--apply` performs the
    /// removals under the operator control capability. Audit events and
    /// audit archives are kept (evidence, not operable state); the offboard
    /// itself is audited as `client.offboard`. Workspace `.locus.toml`
    /// files and Phantom secrets are never touched.
    #[command(next_help_heading = "Setup")]
    Offboard {
        /// Client binding alias to offboard
        alias: String,
        /// Perform the removals (default: print the plan only)
        #[arg(long)]
        apply: bool,
    },

    /// Built-in upstream MCP recipes (command/args for common servers)
    ///
    /// Bindings may set `upstream = { recipe = "github-mcp" }` instead of
    /// hand-writing command/args. See also `docs/workers.md`.
    #[command(next_help_heading = "Setup", subcommand)]
    Upstream(UpstreamCmd),

    /// Built-in adapter registry catalog (manifest list + signature verify)
    ///
    /// Discovery surface for `adapters/manifest.toml` — not a plugin loader.
    /// See `docs/adapter-sdk.md` and `schema/adapter-manifest.schema.json`.
    #[command(next_help_heading = "Setup", subcommand)]
    Adapter(AdapterCmd),

    /// CI / ephemeral pin minting (short-lived sealed sessions)
    ///
    /// Mints sealed sessions under `sessions/ci-*.json` without touching
    /// `active.json`. Children should set `LOCUS_SESSION_ID` (exported by
    /// `ci mint` / `ci env` / `ci run`) so `require_active` and locus-mcp
    /// resolve the ephemeral pin.
    #[command(next_help_heading = "CI", subcommand)]
    Ci(CiCmd),

    // ────────────────────────── Approvals ────────────────────────────
    /// Manage advisory review labels and blocked external authorization records
    #[command(next_help_heading = "Approvals", subcommand)]
    Approve(ApproveCmd),

    /// Desktop approval banners (OFF by default — opt in explicitly)
    #[command(next_help_heading = "Approvals", subcommand)]
    Notify(NotifyCmd),

    // ──────────────────────────── Audit ──────────────────────────────
    /// Read recent local audit events (`$LOCUS_HOME/audit/events.jsonl`)
    ///
    /// Subcommand: `locus events export [--otlp] [--out file] [--sink webhook]`
    /// for fleet pulse / OTLP / optional SIEM webhook. See docs/observability.md.
    #[command(next_help_heading = "Audit")]
    Events {
        /// Max events from the end of the log (`--limit` also accepted)
        #[arg(long, alias = "limit", default_value_t = 50)]
        last: usize,
        /// Filter by op (exact or substring, e.g. `session.pin`, `scope_freeze`)
        #[arg(long)]
        op: Option<String>,
        /// Filter by binding alias
        #[arg(long)]
        binding: Option<String>,
        #[command(subcommand)]
        action: Option<EventsAction>,
    },

    /// Export a shareable forensics pack (no secrets)
    #[command(next_help_heading = "Audit", subcommand)]
    Forensics(ForensicsCmd),

    // ────────────────────────── Local UI ─────────────────────────────
    /// Serve the dashboard or a grant-scoped swarm MCP broker (127.0.0.1 only)
    ///
    /// Endpoints: GET /api/status|whoami|bindings|approvals|doctor|events
    /// and POST /api/approve/{id}/grant. Never returns resolved secrets.
    /// Optional auth: LOCUS_DASHBOARD_TOKEN or --token.
    /// With --swarm, serve MCP instead; requires LOCUS_CONTROL_CAPABILITY
    /// and LOCUS_MCP_HTTP_TOKEN. Graph node grants narrow the MCP tool surface.
    #[command(next_help_heading = "Local UI")]
    Serve {
        /// TCP port (bound to 127.0.0.1 only)
        #[arg(long, default_value_t = serve::DEFAULT_PORT)]
        port: u16,
        /// Shared secret for /api/* (env: LOCUS_DASHBOARD_TOKEN)
        #[arg(long, env = "LOCUS_DASHBOARD_TOKEN", conflicts_with = "swarm")]
        token: Option<String>,
        /// Open the default browser after bind
        #[arg(long, conflicts_with = "swarm")]
        open: bool,
        /// Serve a grant-scoped swarm MCP broker using this graph JSON
        #[arg(long, value_name = "GRAPH_JSON")]
        swarm: Option<PathBuf>,
        /// Swarm server binary (default: locus-mcp next to locus, or PATH)
        #[arg(long, requires = "swarm")]
        mcp_bin: Option<String>,
    },

    /// Open the local identity dashboard (serve + browser)
    ///
    /// Shortcut for `locus serve --open`. Shows active pin, whoami, bindings,
    /// pending approvals, doctor verdict, and recent audit.
    #[command(next_help_heading = "Local UI")]
    Dashboard {
        /// TCP port (bound to 127.0.0.1 only)
        #[arg(long, default_value_t = serve::DEFAULT_PORT)]
        port: u16,
        /// Shared secret for /api/* (env: LOCUS_DASHBOARD_TOKEN)
        #[arg(long, env = "LOCUS_DASHBOARD_TOKEN")]
        token: Option<String>,
        /// Do not open a browser (just print the URL and serve)
        #[arg(long)]
        no_open: bool,
    },

    // ───────────────────────── Maintenance ───────────────────────────
    /// Generate shell completions (bash | zsh | fish | elvish | powershell)
    ///
    /// Writes the script to stdout. Install it once (Homebrew installs bash/zsh/fish for you):
    ///   zsh:   mkdir -p ~/.zfunc && locus completion zsh > ~/.zfunc/_locus
    ///          then in ~/.zshrc, before compinit: fpath=(~/.zfunc $fpath)
    ///   bash:  mkdir -p ~/.local/share/bash-completion/completions
    ///          locus completion bash > ~/.local/share/bash-completion/completions/locus
    ///   fish:  locus completion fish > ~/.config/fish/completions/locus.fish
    ///   pwsh:  add `locus completion powershell | Out-String | Invoke-Expression` to $PROFILE
    /// Open a new shell afterwards. See docs/shell-completions.md.
    #[command(next_help_heading = "Maintenance", verbatim_doc_comment)]
    Completion {
        /// Target shell
        shell: Shell,
    },

    /// Extended help for product surfaces (dashboard, forensics, serve, goal, verify, …)
    ///
    /// Also available as `locus help topic <name>`.
    #[command(next_help_heading = "Maintenance", visible_alias = "help-topic")]
    Topic {
        /// Topic name (omit to list topics)
        name: Option<String>,
    },

    /// Print version (also available as `locus --version`)
    #[command(next_help_heading = "Maintenance")]
    Version,
}

#[derive(Subcommand, Debug)]
enum AutopinCmd {
    /// Suggest this repo's usual binding from local pin history (matched by keyed remote hash)
    ///
    /// Deterministic: score = pins minus pin_mismatch refusals per alias; a
    /// suggestion needs a score of at least 3 and a strict lead. Prints
    /// evidence only (aliases, counts, last seen), never the remote URL.
    Suggest {
        /// Write the suggestion as default_binding in .locus.toml (requires LOCUS_CONTROL_CAPABILITY)
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand, Debug)]
enum CapabilityCmd {
    /// Where control authority lives right now (env / persisted / neither) — never prints the value
    Status,
    /// Persist this shell's LOCUS_CONTROL_CAPABILITY to $LOCUS_HOME/control_capability (0600)
    Persist,
    /// Remove the persisted file (strict posture) — prints the export line so you keep a copy
    Unpersist,
}

#[derive(Subcommand, Debug)]
enum GoalCmd {
    /// Print northstar progress from GOALS.md (or embedded milestones)
    ///
    /// Walks parents of cwd for `GOALS.md`, parses `- [x]` / `- [ ]` checkboxes
    /// under milestone sections, and prints done/remaining counts. Falls back
    /// to an embedded summary when no file is found.
    Status,
}

#[derive(Subcommand, Debug)]
enum VerifyCmd {
    /// Score a free-text claim for tool grounding / confidence
    ///
    /// Heuristic stub (no ML): numbers, URLs, versions, currency ($), percentages,
    /// or absolute language (always/never) ⇒ needs_tool + low confidence.
    /// Identity language + active pin attaches whoami grounding.
    Claim {
        /// Claim text to score
        #[arg(long)]
        text: String,
    },
    /// Pack doctor + whoami + safe_next as one JSON object for hub heartbeats
    ///
    /// Machine contract: `{ kind: "session", version, whoami?, doctor, safe_next, session_ok }`.
    /// Never includes secrets. Exits nonzero when `session_ok` is false.
    /// Prefer `--json` for hub gates.
    Session,
}

#[derive(Subcommand, Debug)]
enum AgentCmd {
    /// Wire Locus into AI clients (MCP + agent guidance)
    ///
    /// Requires `--apply` or `--dry-run`. Registers locus-mcp with
    /// `LOCUS_AUTO_PIN=cwd` + `LOCUS_CLIENT=<client>` (never `LOCUS_NOTIFY=1`).
    Setup {
        /// Client: claude | cursor | codex | grok | gemini | all | generic (generic prints an entry to paste)
        #[arg(long, default_value = "all")]
        client: String,
        /// Claude Code scope: project (.mcp.json) | user (all projects, via the
        /// claude CLI — `claude mcp add-json … --scope user`; requires `claude`
        /// on PATH)
        #[arg(long, default_value = "project", value_parser = ["project", "user"])]
        claude_scope: String,
        /// Apply changes (write MCP configs, AGENT.md, optional workspace stub);
        /// preview them with the global `--dry-run`
        #[arg(long)]
        apply: bool,
        /// Write a project `.locus.toml` stub if missing
        #[arg(long)]
        workspace: bool,
        /// Path to locus-mcp binary (default: same dir as locus, or PATH)
        #[arg(long)]
        mcp_bin: Option<String>,
    },
    /// Human-readable identity-plane readiness for AI agents
    ///
    /// Exit codes: ready=0, protected=1, unsafe=2.
    Doctor,
    /// Hub JSON readiness report (version / ready / status / pin / mcp / doctor / commands)
    ///
    /// Prefer `--json`. Never includes secret values. Exit codes: ready=0,
    /// protected=1, unsafe=2.
    Report {
        /// Emit JSON (hub contract). Also available as global `--json`.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum McpCmd {
    /// Mint a multi-tenant MCP grant (sealed session + bearer token)
    ///
    /// Prints `lmt_<grant_id>.<secret>` exactly once — only the token's HMAC
    /// is stored at rest. Serve with `locus-mcp --http --multi-tenant`; the
    /// client presents the token as `X-Locus-Tenant-Token` on every request.
    Mint {
        /// Binding alias to bind the grant to
        #[arg(short = 'b', long = "binding")]
        binding: String,
        /// Grant TTL (e.g. 15m, 1h; min 1s, max 24h). Capped by binding max_ttl.
        #[arg(long, default_value = "1h")]
        ttl: String,
        /// Free-form operator label (shown in `locus mcp list`)
        #[arg(long)]
        label: Option<String>,
        /// Allow bindings outside workspace allowlist
        #[arg(long)]
        force: bool,
        /// Emit JSON (mint always prints JSON; flag kept for consistency)
        #[arg(long)]
        json: bool,
    },
    /// List grants (operator-only; there is deliberately NO HTTP enumeration)
    List {
        /// Emit JSON
        #[arg(long)]
        json: bool,
    },
    /// Revoke grants: by id, per binding, or all
    Revoke {
        /// Grant id to revoke
        grant_id: Option<String>,
        /// Revoke every grant for this binding alias
        #[arg(short = 'b', long = "binding")]
        binding: Option<String>,
        /// Revoke every grant
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand, Debug)]
enum CiCmd {
    /// Mint a short-lived sealed CI session (JSON by default)
    ///
    /// Writes `sessions/ci-<id>.json`. Does not update active.json.
    /// Env map includes LOCUS_* + frozen scopes — never secrets unless
    /// `--resolve` **and** `LOCUS_CI_ALLOW_SECRETS=1`.
    Mint {
        /// Binding alias to mint against
        #[arg(short = 'b', long = "binding")]
        binding: String,
        /// Session TTL (e.g. 15m, 1h; min 1s, max 24h). Capped by binding max_ttl.
        #[arg(long, default_value = "15m")]
        ttl: String,
        /// Allow bindings outside workspace allowlist
        #[arg(long)]
        force: bool,
        /// Include resolved secrets in env map (requires LOCUS_CI_ALLOW_SECRETS=1)
        #[arg(long)]
        resolve: bool,
    },
    /// Print `export FOO=bar` lines for a freshly minted CI session
    Env {
        /// Binding alias
        #[arg(short = 'b', long = "binding")]
        binding: String,
        /// Session TTL (e.g. 15m, 1h; min 1s, max 24h). Capped by binding max_ttl.
        #[arg(long, default_value = "15m")]
        ttl: String,
        /// Allow bindings outside workspace allowlist
        #[arg(long)]
        force: bool,
        /// Include resolved secrets (requires LOCUS_CI_ALLOW_SECRETS=1)
        #[arg(long)]
        resolve: bool,
    },
    /// Mint a temporary CI session, run a command under it, then clean up
    Run {
        /// Binding alias
        #[arg(short = 'b', long = "binding")]
        binding: String,
        /// Session TTL (e.g. 15m, 1h; min 1s, max 24h). Capped by binding max_ttl.
        #[arg(long, default_value = "15m")]
        ttl: String,
        /// Allow bindings outside workspace allowlist
        #[arg(long)]
        force: bool,
        /// Do not resolve credentials; fail before effects if an upstream can resolve them
        #[arg(long)]
        no_resolve: bool,
        /// Fail if any credential_ref cannot be resolved
        #[arg(long)]
        strict_creds: bool,
        /// Command and args (after `--`)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        cmd: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
enum GraphCmd {
    /// Export bindings (+ workspace templates) to an encrypted `.locusgraph` file
    ///
    /// Passphrase: `LOCUS_GRAPH_PASSPHRASE` or interactive prompt (TTY only).
    /// Never includes secret values — CredentialRefs only.
    Export {
        /// Binding aliases to export (comma-separated). Default: all bindings.
        #[arg(long, value_delimiter = ',')]
        bindings: Option<Vec<String>>,
        /// Output path (default: `locus-graph-<timestamp>.locusgraph` in cwd)
        #[arg(long, short = 'o')]
        out: Option<PathBuf>,
    },
    /// Import an encrypted `.locusgraph` file into the local store
    Import {
        /// Path to `.locusgraph` file
        path: PathBuf,
        /// Overwrite existing bindings / workspace templates
        #[arg(long)]
        force: bool,
    },
    /// List local shareable graph surface (bindings + workspace templates)
    List,
}

#[derive(Subcommand, Debug)]
enum EngagementCmd {
    /// Create a client binding + optional workspace/README (phm: stubs only)
    Init {
        /// Binding alias (e.g. acme)
        alias: String,
        /// Tenant name (e.g. acme-corp)
        #[arg(long)]
        tenant: String,
        /// Write `.locus.toml` in cwd with allowlist + require_pin
        #[arg(long)]
        workspace: bool,
        /// Skip writing `.locus/README.md`
        #[arg(long)]
        no_readme: bool,
        /// Overwrite existing binding / workspace
        #[arg(long)]
        force: bool,
    },
    /// Close an engagement (metadata + optional audit archive; never deletes vault secrets)
    Close {
        /// Binding alias
        alias: String,
        /// Archive audit events for this binding to `$LOCUS_HOME/archives/`
        #[arg(long)]
        archive: bool,
    },
}

#[derive(Subcommand, Debug)]
enum EventsAction {
    /// Export audit events as JSON lines (fleet pulse), SIEM NDJSON or OTLP logs JSON
    Export {
        /// Max events from the end of the log (`--limit` also accepted)
        #[arg(long, alias = "limit", default_value_t = 200)]
        last: usize,
        /// Filter by op (exact or substring)
        #[arg(long)]
        op: Option<String>,
        /// Filter by binding alias
        #[arg(long)]
        binding: Option<String>,
        /// Only events at or after this time — RFC3339 or YYYY-MM-DD
        #[arg(long, value_name = "TS")]
        since: Option<String>,
        /// Output format: `fleet` (default), `ndjson` (SIEM), `otlp`
        #[arg(long, value_enum, conflicts_with = "otlp")]
        format: Option<CliEventsExportFormat>,
        /// Emit OTLP-compatible Logs JSON (alias for `--format otlp`)
        #[arg(long)]
        otlp: bool,
        /// Write to file (default: stdout when sink=local)
        #[arg(long, short = 'o')]
        out: Option<PathBuf>,
        /// OTLP service.name attribute (default: locus)
        #[arg(long, default_value = "locus")]
        service_name: String,
        /// Export destination: `local` (stdout/`--out`) or `webhook` (HTTP POST)
        #[arg(long, value_enum, default_value_t = CliEventsExportSink::Local)]
        sink: CliEventsExportSink,
        /// Webhook URL when `--sink webhook` (env: `LOCUS_AUDIT_WEBHOOK_URL`)
        #[arg(long)]
        url: Option<String>,
    },
}

/// CLI mirror of [`EventsExportSink`] (clap ValueEnum).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, clap::ValueEnum)]
enum CliEventsExportSink {
    /// Stdout or `--out` file
    #[default]
    Local,
    /// POST redacted body to `--url` / `LOCUS_AUDIT_WEBHOOK_URL` (fail soft if unset)
    Webhook,
}

impl From<CliEventsExportSink> for EventsExportSink {
    fn from(s: CliEventsExportSink) -> Self {
        match s {
            CliEventsExportSink::Local => EventsExportSink::Local,
            CliEventsExportSink::Webhook => EventsExportSink::Webhook,
        }
    }
}

/// CLI mirror of the `events export --format` choices (clap ValueEnum).
#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
enum CliEventsExportFormat {
    /// Fleet-pulse JSON lines, schema `locus.audit.v1` (default)
    Fleet,
    /// SIEM NDJSON, schema `locus.siem.v1` — stable fields, deep redaction
    Ndjson,
    /// OTLP-compatible Logs JSON document (same as `--otlp`)
    Otlp,
}

impl From<CliEventsExportFormat> for EventsExportFormat {
    fn from(f: CliEventsExportFormat) -> Self {
        match f {
            CliEventsExportFormat::Fleet => EventsExportFormat::JsonLines,
            CliEventsExportFormat::Ndjson => EventsExportFormat::Siem,
            CliEventsExportFormat::Otlp => EventsExportFormat::Otlp,
        }
    }
}

#[derive(Subcommand, Debug)]
enum ForensicsCmd {
    /// Export pin, bindings, audit tail, doctor, pending approvals (no secrets)
    Export {
        /// Filter audit / approvals / bindings to this alias
        #[arg(long)]
        binding: Option<String>,
        /// Max audit events to include (default: 200)
        #[arg(long, default_value_t = 200)]
        last: usize,
        /// Write pack JSON to this path (default: stdout when --json, else pack.json)
        #[arg(long, short = 'o')]
        out: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
enum ApproveCmd {
    /// List pending approval requests
    #[command(visible_alias = "pending")]
    List {
        /// Max rows (default: 50)
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Record a non-authoritative local advisory label
    Grant {
        /// Approval id (`appr_…`)
        id: String,
        /// Local review label (default: LOCUS_PRINCIPAL or $USER)
        #[arg(long = "as")]
        as_principal: Option<String>,
        /// Reserved external-authority TTL (1s..24h); local advisory records ignore it
        #[arg(long)]
        ttl: Option<String>,
        /// macOS: blocking confirmation before recording advisory evidence.
        /// Not a biometric or identity API and never establishes authority.
        /// Tests: set `LOCUS_TOUCHID_MOCK=ok` or `cancel`.
        #[arg(long)]
        touchid: bool,
    },
    /// Show status of one approval (grants, dual-control progress)
    Status {
        /// Approval id (`appr_…`)
        id: String,
    },
    /// Poll until approved, denied, or timeout (for scripts / CI)
    Wait {
        /// Approval id (`appr_…`)
        id: String,
        /// How long to wait: bare seconds or 90s / 2m / 1h (default: 120)
        #[arg(long, default_value = "120", value_parser = parse_wait_timeout)]
        timeout: u64,
        /// Poll interval in milliseconds (default: 500)
        #[arg(long, default_value_t = 500)]
        interval_ms: u64,
    },
    /// Deny a pending approval
    Deny {
        /// Approval id (`appr_…`)
        id: String,
    },
}

#[derive(Subcommand, Debug)]
enum NotifyCmd {
    /// Show whether desktop banners are enabled (default: off)
    Status,
    /// Enable silent macOS banners for *new* pending approvals
    On,
    /// Disable desktop banners (default)
    Off,
}

#[derive(Subcommand, Debug)]
enum UpstreamCmd {
    /// List built-in upstream MCP recipes
    List,
    /// Suggest recipes for a provider (e.g. github, supabase, filesystem)
    Suggest {
        /// Provider id (github, supabase, demo, …)
        provider: String,
    },
}

#[derive(Subcommand, Debug)]
enum AdapterCmd {
    /// Search configured community indexes (summaries are untrusted until install)
    Search { query: Option<String> },
    /// Install a trusted full-envelope community adapter; upstream executes code
    Install {
        id: String,
        #[arg(long)]
        yes: bool,
    },
    /// Remove a community adapter installation
    Uninstall {
        id: String,
        #[arg(long)]
        yes: bool,
    },
    /// List built-in provider adapters from the registry catalog
    List,
    /// Verify adapter manifest signatures (soft by default; fail-closed with --require-signed)
    Verify {
        /// Path to a manifest.toml (default: embedded built-in catalog)
        #[arg(long)]
        path: Option<PathBuf>,
        /// Fail closed if any entry is unsigned, unknown-key, invalid, or malformed
        #[arg(long)]
        require_signed: bool,
    },
    /// Manage local adapter registry trust pins (`$LOCUS_HOME/trust/adapter-keys.toml`)
    #[command(subcommand)]
    Trust(AdapterTrustCmd),
    /// Export a canonical release manifest of the built-in adapter set
    #[command(subcommand)]
    Registry(AdapterRegistryCmd),
    /// Verify a release manifest signature (trust store) + adapter-set match (fail closed)
    VerifyManifest {
        /// Path to a locus-adapters-<tag>.json release manifest
        file: PathBuf,
        /// Permit a manifest with NO signature (drift check only).
        /// A present-but-untrusted/invalid signature still fails.
        #[arg(long)]
        allow_unsigned: bool,
    },
}

#[derive(Subcommand, Debug)]
enum AdapterRegistryCmd {
    #[command(subcommand)]
    Index(AdapterIndexCmd),
    /// Export the canonical registry manifest JSON (unsigned unless --sign)
    Export {
        /// Write to this file instead of stdout
        #[arg(long)]
        out: Option<PathBuf>,
        /// Sign with an operator ed25519 key (requires --key or LOCUS_REGISTRY_SIGNING_KEY)
        #[arg(long)]
        sign: bool,
        /// Path to the ed25519 signing key file (base64 or 64-hex of the 32-byte seed)
        #[arg(long, requires = "sign")]
        key: Option<PathBuf>,
        /// Key id recorded as `signed_by` (must match a pinned trust key id at verify time)
        #[arg(long, default_value = "root", requires = "sign")]
        key_id: String,
    },
}

#[derive(Subcommand, Debug)]
enum AdapterIndexCmd {
    Add {
        url: String,
        #[arg(long)]
        name: Option<String>,
    },
    List,
    Remove {
        name: String,
    },
}

#[derive(Subcommand, Debug)]
enum AdapterTrustCmd {
    /// List trusted registry keys (file store + LOCUS_ADAPTER_TRUST_KEYS overlay)
    List,
    /// Pin an ed25519 public trust key under `$LOCUS_HOME/trust/adapter-keys.toml` (mode 0600)
    Add {
        /// Key id recorded in manifest `signed_by` (e.g. `root`)
        #[arg(long)]
        id: String,
        /// Standard base64 of the 32-byte ed25519 verifying key
        #[arg(long = "ed25519-pub")]
        ed25519_pub: String,
    },
}

#[derive(Subcommand, Debug)]
// Parsed once at startup; boxing BindingAddArgs would cost clap::Args impls.
#[allow(clippy::large_enum_variant)]
enum BindingCmd {
    /// List configured bindings
    List,
    /// Show one binding
    Show { alias: String },
    /// Convert conservative legacy bare Phantom names to explicit `phm:` refs
    MigrateCredentialRefs {
        alias: String,
        /// Persist the migration; default is a dry run
        #[arg(long)]
        write: bool,
    },
    /// Create a binding (flags-first; prompts only for missing values on a TTY)
    Add(BindingAddArgs),
    /// Remove a binding file
    Rm {
        alias: String,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
enum ClientCmd {
    /// Walk through adding a client binding (interactive; every prompt has a flag for scripting)
    Add(BindingAddArgs),
}

/// Shared flags for `locus binding add` and `locus client add`. Every prompt
/// has a flag so the flow stays scriptable; values are only prompted for when
/// missing and stdin is a TTY.
#[derive(clap::Args, Debug, Clone, Default)]
struct BindingAddArgs {
    /// Binding alias (e.g. cash-margin)
    alias: Option<String>,
    /// Use a currently trusted installed community executable envelope
    #[arg(long)]
    from_adapter: Option<String>,
    /// Frozen custom scalar selector, KEY=VALUE (repeatable, community adapters only)
    #[arg(long)]
    scope: Vec<String>,
    /// Tenant label (defaults to the alias when prompted)
    #[arg(long)]
    tenant: Option<String>,
    /// Provider: supabase | github | vercel | cloudflare | aws | resend | stripe | custom
    #[arg(long)]
    provider: Option<String>,
    /// Provider account label (e.g. cmp-prod)
    #[arg(long)]
    account: Option<String>,
    /// Credential pointer — phm:NAME or env:VAR (never the raw secret)
    #[arg(long)]
    credential_ref: Option<String>,
    /// Provider scope: Supabase project ref / Vercel project id
    #[arg(long)]
    project_ref: Option<String>,
    /// Provider scope: Vercel team id
    #[arg(long)]
    team_id: Option<String>,
    /// Provider scope: AWS / Stripe / Cloudflare account id
    #[arg(long)]
    account_id: Option<String>,
    /// Provider scope: GitHub org
    #[arg(long)]
    org: Option<String>,
    /// Provider scope: comma-separated GitHub repo allowlist
    #[arg(long)]
    repos: Option<String>,
    /// Freeze the scope read-only
    #[arg(long)]
    read_only: bool,
    #[arg(long)]
    description: Option<String>,
    /// Default pin TTL written to policy.default_ttl (e.g. 2h; min 1m, max 24h)
    #[arg(long, value_name = "DUR")]
    default_ttl: Option<String>,
    /// Prompt through every value even when flags are present
    #[arg(long)]
    guided: bool,
    /// Never prompt — fail listing the missing flags instead
    #[arg(long)]
    non_interactive: bool,
    /// Validate and print the binding TOML without writing (the global
    /// `--dry-run`; set by dispatch)
    #[arg(skip)]
    dry_run: bool,
    /// Replace an existing binding with the same alias
    #[arg(long)]
    force: bool,
}

/// Stack for the thread that runs the CLI. clap's derive builds every
/// `Commands` variant inside one `augment_subcommands` frame (about 850 KB
/// in debug builds), which overflows the 1 MB main-thread stack Windows gives
/// a process (`STATUS_STACK_OVERFLOW`, 0xc00000fd, on `locus --help`).
/// Running on a thread with an explicit stack makes the limit the same on
/// every platform instead of depending on the OS default.
const MAIN_THREAD_STACK_BYTES: usize = 16 * 1024 * 1024;

fn main() {
    let cli = std::thread::Builder::new()
        .name("locus-main".into())
        .stack_size(MAIN_THREAD_STACK_BYTES)
        .spawn(cli_main)
        .expect("failed to start the locus main thread");
    if let Err(panic) = cli.join() {
        std::panic::resume_unwind(panic);
    }
}

fn cli_main() {
    if std::env::var_os("LOCUS_EXEC_TRACE").is_some() {
        let _ = EXEC_TRACE_ORIGIN.set(std::time::Instant::now());
    }
    if let Some(result) = locus_core::run_authority_anchor_server_if_requested() {
        if let Err(error) = result {
            eprintln!("authority anchor error: {error}");
            exit::ExitCode::Failure.exit();
        }
        return;
    }
    // Companion handshake (docs/ashlr-handshake.md): before clap and the
    // store, so it never needs a subcommand and reads no bindings.
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if handshake::answer_if_requested(&argv, env!("CARGO_PKG_VERSION")) {
        return;
    }
    let json_errors = argv_has_flag(&argv, "--json");
    let debug_errors = argv_has_flag(&argv, "--debug");
    JSON_ERRORS.store(json_errors, std::sync::atomic::Ordering::Relaxed);
    DEBUG_ERRORS.store(debug_errors, std::sync::atomic::Ordering::Relaxed);
    if debug_errors {
        // Capture backtraces on anyhow errors only when --debug is explicitly requested.
        env::set_var("RUST_LIB_BACKTRACE", "1");
    }
    // A closed stdout (`locus doctor | head -1`) exits 141 instead of panicking.
    match stdout::catch_stdout_closed(run) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            let e = stale_pin_recovery_fallback(e);
            let debug = DEBUG_ERRORS.load(std::sync::atomic::Ordering::Relaxed);
            if JSON_ERRORS.load(std::sync::atomic::Ordering::Relaxed) {
                if stdout::catch_stdout_closed(|| emit_json_error(&e, error_exit_code(&e), debug))
                    .is_err()
                {
                    exit::ExitCode::StdoutClosed.exit();
                }
            } else {
                eprintln!(
                    "{} {}",
                    "error:".red().bold(),
                    format_human_error(&e, debug)
                );
            }
            error_exit_code(&e).exit();
        }
        Err(()) => exit::ExitCode::StdoutClosed.exit(),
    }
}

/// A child command (`exec`, `run`, `ci run`, `mcp --supervised`) that could
/// not be started at all. Carries the shell exit code for the failure.
#[derive(Debug)]
struct ChildSpawnError {
    program: String,
    source: std::io::Error,
}

impl ChildSpawnError {
    /// 127 when the program is not found, 126 when it exists but cannot be
    /// executed (the POSIX shell convention), 1 for any other spawn failure.
    fn exit_code(&self) -> exit::ExitCode {
        match self.source.kind() {
            std::io::ErrorKind::NotFound => exit::ExitCode::NotFound,
            std::io::ErrorKind::PermissionDenied => exit::ExitCode::CannotExecute,
            _ => exit::ExitCode::Failure,
        }
    }
}

/// A usage error found after parsing (e.g. `--dry-run` on a command that
/// cannot plan). Exits [`exit::ExitCode::Usage`] like clap's own errors.
#[derive(Debug)]
struct UsageError(String);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UsageError {}

/// Exit code for a command that returned an error. A child that never
/// started exits like a shell would (127 not found, 126 not executable), so
/// callers can tell it apart from the child's own exit 1.
fn error_exit_code(e: &anyhow::Error) -> exit::ExitCode {
    if let Some(spawn) = e.downcast_ref::<ChildSpawnError>() {
        return spawn.exit_code();
    }
    if e.downcast_ref::<UsageError>().is_some() {
        return exit::ExitCode::Usage;
    }
    exit::ExitCode::Failure
}

impl std::fmt::Display for ChildSpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let program = &self.program;
        match self.source.kind() {
            std::io::ErrorKind::NotFound => write!(
                f,
                "spawn {program}: command not found (exit 127). The child runs with the isolated env's PATH; check the name, pass an absolute path, or run `locus exec -- sh -c '<cmd>'` for shell builtins"
            ),
            std::io::ErrorKind::PermissionDenied => write!(
                f,
                "spawn {program}: permission denied (exit 126); the file is not executable (try `chmod +x {program}`) or is a directory"
            ),
            _ => write!(f, "spawn {program}: {}", self.source),
        }
    }
}

// Deliberately omit `source()` (same reason as `LocusError::Io`): `Display`
// already formats the OS error cleanly, whereas `source()` would cause
// `format!("{e:#}")` to append the raw OS error a second time.
impl std::error::Error for ChildSpawnError {}

/// Run a prepared child to completion; a spawn failure becomes a
/// [`ChildSpawnError`] so `main` exits 127/126 instead of a bare 1.
fn run_child(child: &mut Command, program: &str) -> Result<std::process::ExitStatus> {
    child.status().map_err(|source| {
        anyhow::Error::new(ChildSpawnError {
            program: program.to_string(),
            source,
        })
    })
}

/// Audit fields for a child run: its exit code (127/126 when it never
/// started) and, when the spawn failed, why. A child that cannot start is
/// still audited, and the run's temporary session still cleaned up.
fn child_audit_fields(spawned: &Result<std::process::ExitStatus>) -> (Option<i32>, Option<String>) {
    match spawned {
        Ok(status) => (status.code(), None),
        Err(e) => (
            Some(
                e.downcast_ref::<ChildSpawnError>()
                    .map_or(1, |s| s.exit_code().code()),
            ),
            Some(e.to_string()),
        ),
    }
}

/// Exit code to propagate for a finished child: its own code, or
/// `128 + signal` when a signal killed it (shell convention), never a bare 1.
fn child_exit_code(status: &std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    1
}

/// After a child's spawn + audit record: surface the spawn error, then exit
/// with the child's own code when it is non-zero. `Ok` only on exit 0.
fn finish_child_run(spawned: Result<std::process::ExitStatus>) -> Result<()> {
    let status = spawned?;
    if !status.success() {
        std::process::exit(child_exit_code(&status));
    }
    Ok(())
}

/// `env_clear` + the isolated vars (+ an optional executor grant) — the one
/// way a credential-bearing child env is applied to a command.
fn apply_isolated_child_env<K: AsRef<std::ffi::OsStr>, V: AsRef<std::ffi::OsStr>>(
    child: &mut Command,
    vars: impl IntoIterator<Item = (K, V)>,
    executor_capability: Option<&str>,
) {
    child.env_clear();
    for (k, v) in vars {
        child.env(k, v);
    }
    if let Some(cap) = executor_capability {
        child.env(locus_core::EXECUTOR_CAPABILITY_ENV, cap);
    }
}

/// Run an isolated child ([`apply_isolated_child_env`], stdio inherited) to
/// completion, like [`run_child`].
///
/// On Unix a bare program name (`gh`, not `/usr/bin/gh`) is first looked up
/// on the child's own `PATH` ([`resolve_on_child_path`]) and spawned by that
/// absolute path, with `argv[0]` still the name as typed. Given a bare name
/// and a `PATH` that differs from the parent's, std cannot use
/// `posix_spawn`: it forks this multi-threaded process and runs `execvp` in
/// the child. On an Apple-silicon Mac that cost about 20 ms per `locus exec`;
/// spawning the absolute path takes about 3 ms. If spawning the resolved
/// path fails, nothing has run yet, and the bare name is spawned exactly as
/// before. `execvp` then decides: it runs a script without a `#!` line
/// through `/bin/sh`, moves past a match it cannot execute, and fails with
/// the same 127/126 errors as before.
fn run_isolated_child(
    program: &str,
    rest: &[String],
    iso: &IsolatedEnv,
    executor_capability: Option<&str>,
) -> Result<std::process::ExitStatus> {
    let command = |program: &std::ffi::OsStr| {
        let mut child = Command::new(program);
        child
            .args(rest)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        apply_isolated_child_env(&mut child, iso.vars.iter(), executor_capability);
        child
    };
    #[cfg(unix)]
    if let Some(resolved) = resolve_on_child_path(program, iso.vars.get("PATH").map(String::as_str))
    {
        use std::os::unix::process::CommandExt;
        let mut child = command(resolved.as_os_str());
        child.arg0(program);
        if let Ok(mut running) = child.spawn() {
            return running.wait().map_err(|source| {
                anyhow::Error::new(ChildSpawnError {
                    program: program.to_string(),
                    source,
                })
            });
        }
    }
    run_child(&mut command(program.as_ref()), program)
}

/// The file `execvp` would run for a bare `program` on the child's `path`:
/// the first entry holding a regular file this process may execute. `None`
/// whenever the answer is not certain, so the caller falls back to `execvp`
/// itself: `program` contains `/` (no lookup happens), `path` is unset
/// (`execvp` then uses a default search path), or an empty or relative
/// entry comes before the match (it names the child's working directory).
#[cfg(unix)]
fn resolve_on_child_path(program: &str, path: Option<&str>) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    if program.is_empty() || program.contains('/') || program.contains('\0') {
        return None;
    }
    for dir in path?.split(':') {
        let dir = Path::new(dir);
        if !dir.is_absolute() {
            return None;
        }
        let candidate = dir.join(program);
        if !candidate.is_file() {
            continue;
        }
        let Ok(c_path) = std::ffi::CString::new(candidate.as_os_str().as_bytes()) else {
            return None;
        };
        // SAFETY: `c_path` is a valid NUL-terminated string for the call.
        if unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } == 0 {
            return Some(candidate);
        }
    }
    None
}

#[cfg(all(test, unix))]
mod child_path_tests {
    use super::resolve_on_child_path;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    fn tool(dir: &Path, name: &str, mode: u32) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn first_executable_entry_wins_like_execvp() {
        let (a, b, c) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        tool(a.path(), "t", 0o644); // not executable: skipped
        std::fs::create_dir(b.path().join("t")).unwrap(); // a directory: skipped
        let want = tool(c.path(), "t", 0o755);
        let path = format!(
            "{}:{}:{}",
            a.path().display(),
            b.path().display(),
            c.path().display()
        );
        assert_eq!(resolve_on_child_path("t", Some(&path)), Some(want));
        assert_eq!(resolve_on_child_path("absent", Some(&path)), None);
    }

    #[test]
    fn defers_to_execvp_when_the_lookup_is_not_certain() {
        let dir = tempfile::tempdir().unwrap();
        tool(dir.path(), "t", 0o755);
        let abs = dir.path().display().to_string();
        // A path is never looked up; an unset PATH means execvp's default.
        assert_eq!(resolve_on_child_path("./t", Some(&abs)), None);
        assert_eq!(resolve_on_child_path("", Some(&abs)), None);
        assert_eq!(resolve_on_child_path("t", None), None);
        // An empty or relative entry before the match names the child's cwd.
        assert_eq!(resolve_on_child_path("t", Some(&format!(":{abs}"))), None);
        assert_eq!(
            resolve_on_child_path("t", Some(&format!("bin:{abs}"))),
            None
        );
        // After the match it is never reached.
        assert_eq!(
            resolve_on_child_path("t", Some(&format!("{abs}:bin"))),
            Some(dir.path().join("t"))
        );
    }
}

/// One stderr line per unresolved credential (never a value or locator).
fn warn_unresolved_credentials(cred_lines: &[String]) {
    for line in cred_lines {
        eprintln!(
            "{} unresolved credential, child runs without it (--strict-creds to fail): {}",
            "warn".yellow(),
            line
        );
    }
}

/// Set from CLI-owned arguments so early failures also report errors as JSON.
static JSON_ERRORS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Set when `--debug` is passed so error formatting includes cause chains and backtraces.
static DEBUG_ERRORS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Format a CLI error for human stderr: concise actionable text by default
/// (never a stack trace even if `RUST_BACKTRACE=1` is set), full `{e:?}` chain
/// plus stack backtrace only when `--debug` is requested.
fn format_human_error(e: &anyhow::Error, debug: bool) -> String {
    if debug {
        format!("{e:?}")
    } else {
        error_text(e)
    }
}

/// `{e:#}` plus a one-line fix when the root cause is a bare io/toml/json
/// failure whose text alone does not say what to do next.
fn error_text(e: &anyhow::Error) -> String {
    let text = format!("{e:#}");
    match raw_error_hint(e) {
        Some(hint) => format!("{text}\n  hint: {hint}"),
        None => text,
    }
}

fn raw_error_hint(e: &anyhow::Error) -> Option<String> {
    use std::io::ErrorKind;
    let hint = match e.downcast_ref::<locus_core::LocusError>()? {
        // A delegated-session variable makes Locus look only for that session;
        // "no active pin" alone sends the operator to re-pin, which cannot help.
        locus_core::LocusError::NotPinned => {
            let id = locus_core::env_selected_session_id()?;
            return Some(format!(
                "LOCUS_SESSION_ID={id} is set in this shell, so Locus ignores your `locus enter` pin and looks \
                 for that one session, which no longer exists (expired, or removed); run `unset LOCUS_SESSION_ID` to use your pin"
            ));
        }
        locus_core::LocusError::Io(io) => match io.kind() {
            ErrorKind::NotFound => {
                "a file or directory Locus needs is missing; run `locus doctor` to check $LOCUS_HOME, or `locus quickstart` for a fresh setup"
            }
            ErrorKind::PermissionDenied => {
                "Locus cannot read or write a path it needs under $LOCUS_HOME (default ~/.locus); \
                 check ownership with `ls -la \"${LOCUS_HOME:-$HOME/.locus}\"`, restore owner access with \
                 `chmod -R u+rwX \"${LOCUS_HOME:-$HOME/.locus}\"`, then run `locus doctor`"
            }
            _ => return None,
        },
        // Serialization failures are not operator-fixable; only parse errors get a hint.
        locus_core::LocusError::TomlDe(_) => {
            "a TOML file Locus reads is malformed at the line named above; `locus doctor` names the \
             config, binding and workspace files it cannot parse — fix that line or move the file aside"
        }
        locus_core::LocusError::Json(_) => {
            "a JSON state file is unreadable; run `locus doctor` to find it"
        }
        _ => return None,
    };
    Some(hint.to_string())
}

/// Machine-readable form of a top-level CLI error, matching the `ok` field the
/// success payloads carry. Same text as the human `error:` line (never secrets).
fn json_error_payload(e: &anyhow::Error, code: exit::ExitCode, debug: bool) -> serde_json::Value {
    let mut envelope = error_envelope(error_text(e), code);
    if debug {
        if let Some(obj) = envelope.as_object_mut() {
            obj.insert("debug".into(), json!(format!("{e:?}")));
        }
    }
    envelope
}

/// `locus.error.v1`: the one error shape every `--json` failure prints on stderr.
fn error_envelope(error: String, code: exit::ExitCode) -> serde_json::Value {
    json!({
        "schema": json_out::ERROR,
        "ok": false,
        "error": error,
        "exit_code": code.code(),
        "exit_code_name": code.name(),
    })
}

/// Keep diagnostics on stderr and supply a stdout document when the command
/// failed before emitting its report. Never append a second stdout document.
fn emit_json_error(e: &anyhow::Error, code: exit::ExitCode, debug: bool) {
    let payload = json_error_payload(e, code, debug);
    if !stdout::has_written() {
        println!("{payload}");
    }
    eprintln!("{payload}");
}

/// True when `flag` appears before any `--` (after it, arguments belong to the child).
fn argv_has_flag<S: AsRef<str>, I: IntoIterator<Item = S>>(args: I, flag: &str) -> bool {
    args.into_iter()
        .take_while(|a| a.as_ref() != "--")
        .any(|a| a.as_ref() == flag)
}

/// A usage error (unknown flag, missing argument, unknown subcommand) as the
/// one-line `{"ok":false,"error":...}` that every other `--json` failure
/// prints on stderr. Help and version output are not errors and pass through.
fn json_parse_error_payload(e: &clap::Error, hint: Option<&str>) -> Option<serde_json::Value> {
    use clap::error::ErrorKind;
    if matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) {
        return None;
    }
    let text = e.render().to_string();
    let mut error = String::new();
    for line in text.lines().map(str::trim).filter(|l| {
        !l.is_empty() && !l.starts_with("Usage:") && !l.starts_with("For more information")
    }) {
        let line = line.strip_prefix("error: ").unwrap_or(line);
        if !error.is_empty() {
            // A list after "were not provided:" continues the sentence.
            error.push_str(if error.ends_with(':') { " " } else { "; " });
        }
        error.push_str(line);
    }
    if let Some(hint) = hint {
        error.push_str(&format!("; hint: {hint}"));
    }
    let code = if e.exit_code() == exit::ExitCode::Usage.code() {
        exit::ExitCode::Usage
    } else {
        exit::ExitCode::Failure
    };
    Some(error_envelope(error, code))
}

/// Subcommand path named on the command line (`["binding", "show"]`), found by
/// walking clap's own command tree so flags and their values are skipped.
fn argv_command_path<S: AsRef<str>>(args: &[S]) -> Vec<String> {
    use clap::CommandFactory;
    let mut cmd = Cli::command();
    let mut path = Vec::new();
    for word in args
        .iter()
        .map(AsRef::as_ref)
        .take_while(|a| *a != "--")
        .filter(|a| !a.starts_with('-'))
    {
        match cmd.find_subcommand(word) {
            Some(sub) => {
                path.push(word.to_string());
                cmd = sub.clone();
            }
            // After the first subcommand a non-matching word is a value.
            None if !path.is_empty() => continue,
            None => break,
        }
    }
    path
}

/// The fix for a usage error: a runnable example for the commands people most
/// often mistype, otherwise where to find the usage. clap says what is wrong
/// (unknown flag, missing argument); this says what to type instead.
fn usage_hint<S: AsRef<str>>(args: &[S]) -> String {
    let path = argv_command_path(args);
    let example = match path.join(" ").as_str() {
        "" => return "run `locus --help` for every command, or `locus quickstart` for a fresh setup".into(),
        "run" => "locus run --binding <alias> -- <cmd> [args...]",
        "exec" => "locus exec -- <cmd> [args...]   (needs a pin: `locus enter <alias>`)",
        "ci run" => "locus ci run --binding <alias> -- <cmd> [args...]",
        "hook" => "eval \"$(locus hook zsh)\"   (shells: zsh, bash, fish)",
        "enter" | "pin" | "switch" => "locus enter <alias>   (`locus binding list` shows aliases)",
        "binding show" => "locus binding show <alias>   (`locus binding list` shows aliases)",
        "binding rm" => "locus binding rm <alias> --yes   (`locus binding list` shows aliases)",
        "binding add" => "locus binding add <alias> --tenant <tenant> --provider github --account <account> --credential-ref env:VAR",
        "workspace" => "locus workspace --default <alias>",
        "setup" => "locus setup --client claude   (claude|cursor|codex|grok|gemini|generic; --print previews)",
        "agent setup" => "locus agent setup --dry-run   (then --apply to write; --client claude|cursor|codex|grok|gemini|generic|all)",
        "approve" | "approve grant" | "approve deny" => "locus approve list   (then `locus approve grant <id> --as <label>` or `locus approve deny <id>`)",
        "renew" => "locus renew   (takes no flags; for a different TTL re-enter: `locus enter <alias> --ttl 2h`)",
        "leave" => "locus leave   (`--force` tears down a pin that no longer verifies)",
        "serve" => "locus serve --port 8750   (127.0.0.1 only; `--open` launches a browser)",
        "adapter trust add" => "locus adapter trust add --id <id> --ed25519-pub <base64-key>",
        "adapter registry index add" => "locus adapter registry index add <https-url> --name <name>",
        "mcp mint" => "locus mcp mint --binding <alias>   (`locus binding list` shows aliases)",
        "mcp revoke" => "locus mcp revoke <grant-id>",
        "graph export" => "LOCUS_GRAPH_PASSPHRASE=\"<passphrase>\" locus graph export --out <file>",
        "graph import" => "LOCUS_GRAPH_PASSPHRASE=\"<passphrase>\" locus graph import <file>",
        "offboard" => "locus offboard <alias>   (`locus binding list` shows aliases)",
        "binding" => "locus binding list | show <alias> | add <alias> ... | rm <alias> --yes",
        "graph" => "locus graph list | export --out <file> | import <file>",
        "agent" => "locus agent doctor   (also: `locus agent setup --dry-run`, `locus agent report`)",
        "capability" => "locus capability status   (also: persist | unpersist)",
        "mcp" => "locus mcp list   (also: mint --binding <alias> | revoke <grant-id>)",
        "verify" => "locus verify session   (or `locus verify claim --text \"<claim>\"`)",
        "verify claim" => "locus verify claim --text \"<claim>\"",
        "ci" => "locus ci run --binding <alias> -- <cmd> [args...]   (also: mint | env)",
        "ci mint" | "ci env" => "locus ci mint --binding <alias>   (`locus binding list` shows aliases)",
        "engagement" => "locus engagement init <alias> --tenant <tenant>   (or `locus engagement close <alias>`)",
        "engagement init" => "locus engagement init <alias> --tenant <tenant>",
        "forensics" => "locus forensics export",
        "notify" => "locus notify status   (also: on | off)",
        "autopin" => "locus autopin suggest",
        "goal" => "locus goal status",
        "upstream" => "locus upstream list",
        "adapter" => "locus adapter list",
        "doctor" => "locus doctor   (--fix repairs what it can; --json for machines)",
        _ => "",
    };
    if example.is_empty() {
        return format!("run `locus {} --help` for usage", path.join(" "));
    }
    // "cmd   (note)": quote only the command so a note's own `...` commands
    // are not nested inside the outer backticks.
    let (command, note) = match example.split_once("   (") {
        Some((command, note)) => (command, format!(" ({note}")),
        None => (example, String::new()),
    };
    format!(
        "try `{command}`{note}; `locus {} --help` has the rest",
        path.join(" ")
    )
}

/// Exit for a failed parse with clap's own exit code (2 for usage errors),
/// printing JSON instead of clap's prose when the argv asked for `--json`.
fn exit_on_parse_error<I: IntoIterator<Item = String>>(e: clap::Error, args: I) -> ! {
    let args: Vec<String> = args.into_iter().collect();
    let is_error = !matches!(
        e.kind(),
        clap::error::ErrorKind::DisplayHelp
            | clap::error::ErrorKind::DisplayVersion
            | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
    );
    let hint = is_error.then(|| usage_hint(&args));
    if argv_has_flag(&args, "--json") {
        if let Some(payload) = json_parse_error_payload(&e, hint.as_deref()) {
            println!("{payload}");
            eprintln!("{payload}");
            std::process::exit(e.exit_code());
        }
    }
    if let Some(hint) = hint {
        let _ = e.print();
        eprintln!("  hint: {hint}");
        std::process::exit(e.exit_code());
    }
    e.exit()
}

/// Commands that run a child or a server never had a `--dry-run` flag.
/// Before the global flag existed, `locus exec --dry-run -- cmd` reached
/// exec's own argument check (exit 1) and every other placement was clap's
/// "unexpected argument" (exit 2). Keep those exact results: for these
/// commands the flag is parsed as top-level only, and a top-level use is
/// reported the way clap reported it before.
fn argv_targets_unplannable(args: &[std::ffi::OsString]) -> bool {
    let mut words = args
        .iter()
        .skip(1)
        .filter_map(|a| a.to_str())
        .filter(|a| !a.starts_with('-'));
    // `locus help <cmd>` renders <cmd>'s help; inspect <cmd> so the flag is
    // hidden there exactly as `locus <cmd> --help` hides it.
    let target = match words.next() {
        Some("help") => words.next(),
        other => other,
    };
    match target {
        Some("exec" | "run" | "serve" | "dashboard") => true,
        // `mcp` alone is the server; `mcp mint/list/revoke` plan normally.
        Some("mcp") => {
            use clap::CommandFactory;
            let next = words.next();
            Cli::command()
                .find_subcommand("mcp")
                .is_none_or(|m| next.is_none_or(|w| m.find_subcommand(w).is_none()))
        }
        Some("ci") => words.next() == Some("run"),
        _ => false,
    }
}

fn parse_cli(args: Vec<std::ffi::OsString>) -> Result<Cli, clap::Error> {
    use clap::{CommandFactory, FromArgMatches};
    if !argv_targets_unplannable(&args) {
        return Cli::try_parse_from(args);
    }
    let bin = args
        .first()
        .and_then(|a| std::path::Path::new(a).file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("locus")
        .to_string();
    let mut cmd = Cli::command()
        .bin_name(bin)
        .mut_arg("dry_run", |a| a.global(false).hide(true));
    // Before the subcommand, clap rejected the unknown flag first, ahead
    // of any later error (such as a missing `--binding`).
    let top_level_dry_run = args
        .iter()
        .skip(1)
        .filter_map(|a| a.to_str())
        .take_while(|a| a.starts_with('-'))
        .any(|a| a == "--dry-run");
    if top_level_dry_run {
        return Err(cmd.error(
            clap::error::ErrorKind::UnknownArgument,
            "unexpected argument '--dry-run' found",
        ));
    }
    let matches = cmd.try_get_matches_from_mut(args)?;
    let cli = Cli::from_arg_matches(&matches)?;
    if cli.dry_run {
        return Err(cmd.error(
            clap::error::ErrorKind::UnknownArgument,
            "unexpected argument '--dry-run' found",
        ));
    }
    Ok(cli)
}

fn run() -> Result<()> {
    // Support `locus help topic <name>` without fighting clap's built-in help.
    {
        let argv: Vec<String> = env::args().collect();
        if argv.len() >= 3 && argv[1] == "help" && argv[2] == "topic" {
            let name = argv.get(3).cloned();
            let json = argv.iter().any(|a| a == "--json");
            return cmd_topic(name.as_deref(), json);
        }
    }

    let cli = match parse_cli(env::args_os().collect()) {
        Ok(cli) => cli,
        Err(e) => exit_on_parse_error(e, env::args().skip(1)),
    };
    let json = cli.json;
    let dry_run = cli.dry_run;
    DEBUG_ERRORS.store(cli.debug, std::sync::atomic::Ordering::Relaxed);
    if dry_run && dry_run_support(&cli.command) == DryRunSupport::Unsupported {
        return Err(UsageError(format!(
            "--dry-run is not supported by `locus {}`: it runs a child or a server rather than planning changes",
            unplannable_command_name(&cli.command)
        ))
        .into());
    }
    match cli.command {
        Commands::Init {
            with_samples,
            no_persist_capability,
        } => cmd_init(with_samples, !no_persist_capability, json, dry_run),
        Commands::Quickstart {
            no_persist_capability,
        } => cmd_quickstart(!no_persist_capability, json, dry_run),
        Commands::Capability(sub) => cmd_capability(sub, json, dry_run),
        Commands::Enter {
            alias,
            force,
            client,
            ttl,
            exports,
        } => cmd_enter(alias, force, client, exports, ttl, json, dry_run),
        Commands::Switch {
            alias,
            force,
            client,
            ttl,
        } => cmd_switch(alias, force, client, ttl, json, dry_run),
        Commands::Pin {
            alias,
            force,
            client,
            ns,
            ttl,
            rewrite_configs,
        } => cmd_pin(
            alias,
            client,
            ns,
            ttl,
            PinOptions {
                force,
                rewrite_configs,
                json,
                dry_run,
            },
        ),
        Commands::Leave { force, no_verifier } => cmd_leave(force, no_verifier, json, dry_run),
        Commands::Renew => cmd_renew(json, dry_run),
        Commands::Engagement(sub) => cmd_engagement(sub, json, dry_run),
        Commands::Graph(sub) => cmd_graph(sub, json, dry_run),
        Commands::Whoami => cmd_whoami(json),
        Commands::FleetFeed => fleet_feed::run(),
        Commands::FleetDenials { cursor } => fleet_denials::run(cursor),
        Commands::FleetOutcomes => fleet_outcomes::run(),
        Commands::FleetPreflight => fleet_preflight::run(),
        Commands::Autopin(AutopinCmd::Suggest { apply }) => {
            cmd_autopin_suggest(apply, json, dry_run)
        }
        Commands::Status { oneline } => cmd_status::run(oneline, json),
        Commands::Agent(sub) => cmd_agent(sub, json, dry_run),
        Commands::Goal(sub) => cmd_goal(sub, json),
        Commands::Verify(sub) => cmd_verify(sub, json),
        Commands::Exec {
            for_cli,
            no_resolve,
            strict_creds,
            expect,
            cmd,
        } => cmd_exec(
            cmd,
            !no_resolve,
            strict_creds,
            expect.as_deref(),
            for_cli.as_deref(),
        ),
        Commands::Run {
            binding,
            share_pin,
            no_resolve,
            strict_creds,
            force,
            cmd,
        } => cmd_run(binding, share_pin, cmd, !no_resolve, strict_creds, force),
        Commands::Ci(sub) => cmd_ci(sub, json, dry_run),
        Commands::Mcp {
            supervised,
            route,
            mcp_bin,
            cmd,
        } => match cmd {
            None => cmd_mcp(supervised || !route.is_empty(), mcp_bin, route),
            Some(sub) => cmd_mcp_sub(sub, json, dry_run),
        },
        Commands::Binding(sub) => cmd_binding(sub, json, dry_run),
        Commands::Client(sub) => cmd_client(sub, json, dry_run),
        Commands::Offboard { alias, apply } => cmd_offboard(&alias, apply, json, dry_run),
        Commands::Upstream(sub) => cmd_upstream(sub, json),
        Commands::Adapter(sub) => cmd_adapter(sub, json, dry_run),
        Commands::Onboard {
            detect_only,
            yes,
            reset,
        } => cmd_onboard(detect_only, yes, reset, json, dry_run),
        Commands::Workspace {
            default,
            allow,
            require_pin,
            force,
        } => cmd_workspace(default, allow, require_pin, force, json, dry_run),
        Commands::Doctor { fix: true, apply } => cmd_doctor_fix(json, apply, dry_run),
        Commands::Doctor { .. } => cmd_doctor::run(json),
        Commands::Watch {
            interval,
            once,
            require_ok,
        } => cmd_watch(&interval, once, require_ok, json),
        Commands::Hook { shell } => cmd_hook(&shell),
        Commands::Setup {
            client,
            print,
            mcp_bin,
        } => cmd_setup(&client, print, mcp_bin, json, dry_run),
        Commands::Approve(sub) => cmd_approve(sub, json, dry_run),
        Commands::Notify(sub) => cmd_notify(sub, json, dry_run),
        Commands::Events {
            last,
            op,
            binding,
            action,
        } => match action {
            Some(EventsAction::Export {
                last,
                op,
                binding,
                since,
                format,
                otlp,
                out,
                service_name,
                sink,
                url,
            }) => cmd_events_export(
                EventsExportArgs {
                    last,
                    op,
                    binding,
                    since,
                    format: format.map(Into::into),
                    otlp,
                    out,
                    service_name,
                    sink: sink.into(),
                    url,
                },
                json,
                dry_run,
            ),
            None => cmd_events(last, op, binding, json),
        },
        Commands::Forensics(sub) => cmd_forensics(sub, json, dry_run),
        Commands::Serve {
            port,
            token,
            open,
            swarm,
            mcp_bin,
        } => match swarm {
            Some(graph) => swarm_serve::run(port, &graph, mcp_bin),
            None => cmd_serve(port, token, open),
        },
        Commands::Dashboard {
            port,
            token,
            no_open,
        } => cmd_serve(port, token, !no_open),
        Commands::Completion { shell } => {
            let mut cmd = Cli::command();
            let mut buf = Vec::new();
            generate(shell, &mut cmd, "locus", &mut buf);
            stdout::write_stdout_bytes(&buf);
            Ok(())
        }
        Commands::Topic { name } => cmd_topic(name.as_deref(), json),
        Commands::Version => {
            if json {
                json_out::print_line(
                    json_out::VERSION,
                    &json!({ "version": VERSION, "name": "locus" }),
                )?;
            } else {
                println!("locus {VERSION}");
            }
            Ok(())
        }
    }
}

/// How a command treats the global `--dry-run`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DryRunSupport {
    /// Mutating: prints a `locus.plan.v1` plan and writes nothing.
    Plans,
    /// Never writes state; `--dry-run` is accepted and changes nothing.
    ReadOnly,
    /// Runs a child or a server; `--dry-run` is a usage error (exit 2).
    Unsupported,
}

/// Exhaustive on purpose: a new command does not compile until it says how
/// it treats `--dry-run`. `docs/agent-contract.md` lists the same table.
fn dry_run_support(cmd: &Commands) -> DryRunSupport {
    use DryRunSupport::{Plans, ReadOnly, Unsupported};
    match cmd {
        Commands::Init { .. }
        | Commands::Quickstart { .. }
        | Commands::Onboard { .. }
        | Commands::Setup { .. }
        | Commands::Workspace { .. }
        | Commands::Enter { .. }
        | Commands::Switch { .. }
        | Commands::Pin { .. }
        | Commands::Leave { .. }
        | Commands::Renew
        | Commands::Engagement(_)
        | Commands::Binding(BindingCmd::Add(_))
        | Commands::Binding(BindingCmd::Rm { .. })
        | Commands::Binding(BindingCmd::MigrateCredentialRefs { .. })
        | Commands::Client(_)
        | Commands::Offboard { .. }
        | Commands::Autopin(AutopinCmd::Suggest { apply: true })
        | Commands::Ci(CiCmd::Mint { .. })
        | Commands::Ci(CiCmd::Env { .. })
        | Commands::Forensics(_)
        | Commands::Agent(AgentCmd::Setup { .. })
        | Commands::Graph(GraphCmd::Export { .. })
        | Commands::Graph(GraphCmd::Import { .. })
        | Commands::Capability(CapabilityCmd::Persist)
        | Commands::Capability(CapabilityCmd::Unpersist)
        | Commands::Notify(NotifyCmd::On)
        | Commands::Notify(NotifyCmd::Off)
        | Commands::Approve(ApproveCmd::Grant { .. })
        | Commands::Approve(ApproveCmd::Deny { .. })
        | Commands::Events {
            action: Some(EventsAction::Export { .. }),
            ..
        } => Plans,
        Commands::Doctor { fix, .. } => {
            if *fix {
                Plans
            } else {
                ReadOnly
            }
        }
        Commands::Mcp { cmd, .. } => match cmd {
            None => Unsupported,
            Some(McpCmd::List { .. }) => ReadOnly,
            Some(McpCmd::Mint { .. } | McpCmd::Revoke { .. }) => Plans,
        },
        Commands::Adapter(sub) => adapter_dry_run_support(sub),
        Commands::FleetPreflight
        | Commands::FleetFeed
        | Commands::FleetDenials { .. }
        | Commands::FleetOutcomes
        | Commands::Whoami
        | Commands::Autopin(AutopinCmd::Suggest { apply: false })
        | Commands::Status { .. }
        | Commands::Watch { .. }
        | Commands::Hook { .. }
        | Commands::Goal(_)
        | Commands::Verify(_)
        | Commands::Upstream(_)
        | Commands::Completion { .. }
        | Commands::Topic { .. }
        | Commands::Version
        | Commands::Events { action: None, .. }
        | Commands::Agent(AgentCmd::Doctor | AgentCmd::Report { .. })
        | Commands::Binding(BindingCmd::List | BindingCmd::Show { .. })
        | Commands::Graph(GraphCmd::List)
        | Commands::Capability(CapabilityCmd::Status)
        | Commands::Notify(NotifyCmd::Status)
        | Commands::Approve(
            ApproveCmd::List { .. } | ApproveCmd::Status { .. } | ApproveCmd::Wait { .. },
        ) => ReadOnly,
        Commands::Exec { .. }
        | Commands::Run { .. }
        | Commands::Ci(CiCmd::Run { .. })
        | Commands::Serve { .. }
        | Commands::Dashboard { .. } => Unsupported,
    }
}

fn adapter_dry_run_support(sub: &AdapterCmd) -> DryRunSupport {
    match sub {
        AdapterCmd::Install { .. }
        | AdapterCmd::Uninstall { .. }
        | AdapterCmd::Trust(AdapterTrustCmd::Add { .. })
        | AdapterCmd::Registry(AdapterRegistryCmd::Export { .. })
        | AdapterCmd::Registry(AdapterRegistryCmd::Index(
            AdapterIndexCmd::Add { .. } | AdapterIndexCmd::Remove { .. },
        )) => DryRunSupport::Plans,
        AdapterCmd::Search { .. }
        | AdapterCmd::List
        | AdapterCmd::Verify { .. }
        | AdapterCmd::VerifyManifest { .. }
        | AdapterCmd::Trust(AdapterTrustCmd::List)
        | AdapterCmd::Registry(AdapterRegistryCmd::Index(AdapterIndexCmd::List)) => {
            DryRunSupport::ReadOnly
        }
    }
}

/// Name of a command that cannot plan, for the `--dry-run` usage error.
fn unplannable_command_name(cmd: &Commands) -> &'static str {
    match cmd {
        Commands::Exec { .. } => "exec",
        Commands::Run { .. } => "run",
        Commands::Ci(_) => "ci run",
        Commands::Serve { .. } => "serve",
        Commands::Dashboard { .. } => "dashboard",
        Commands::Mcp { .. } => "mcp",
        _ => "this command",
    }
}

/// Extended product-surface help (`locus topic <name>` / `locus help topic <name>`).
/// `locus topic agent-contract`: exit codes, schema ids and the `--dry-run`
/// and non-interactive rules, generated from the code that enforces them.
fn agent_contract_topic(json: bool) -> Result<()> {
    if json {
        return json_out::print(
            json_out::CONTRACT,
            &json!({
                "version": VERSION,
                "exit_codes": exit::ExitCode::ALL.iter().map(|c| json!({
                    "code": c.code(),
                    "name": c.name(),
                    "meaning": c.meaning(),
                })).collect::<Vec<_>>(),
                "schemas": json_out::CATALOGUE.iter().map(|(command, id)| json!({
                    "command": command,
                    "schema": id,
                })).collect::<Vec<_>>(),
                "dry_run": {
                    "flag": "--dry-run",
                    "plan_schema": json_out::PLAN,
                    "unsupported": ["exec", "run", "ci run", "mcp", "serve", "dashboard"],
                },
                "non_interactive_env": dry_run::NON_INTERACTIVE_ENV,
            }),
        );
    }
    println!(
        "{} {}",
        "topic".magenta().bold(),
        "agent-contract".cyan().bold()
    );
    println!();
    println!("Exit codes (exec/run/ci run pass the child's own code through):");
    println!();
    print!("{}", exit::ExitCode::markdown_table());
    println!();
    println!("JSON schemas: every object below starts with \"schema\": \"<id>\".");
    println!("The .vN suffix changes only when a field is removed, renamed or retyped.");
    println!();
    for (command, id) in json_out::CATALOGUE {
        println!("  {:44} {}", command, id.cyan());
    }
    println!();
    println!(
        "--dry-run: mutating commands print a {} plan and write nothing;",
        json_out::PLAN
    );
    println!("read-only commands accept it and change nothing; exec, run, ci run, mcp,");
    println!("serve and dashboard do not take it: they fail as before the flag existed");
    println!("(exec, run and ci run: exit 1 when placed where the child command begins;");
    println!("other placements and mcp/serve/dashboard: clap usage error, exit 2).");
    println!();
    println!("Non-interactive: prompts only when stdin is a terminal, --json is off,");
    println!(
        "and {} is unset, empty or 0. Otherwise missing input fails closed.",
        dry_run::NON_INTERACTIVE_ENV
    );
    println!("Machine form: locus topic agent-contract --json   Docs: docs/agent-contract.md");
    Ok(())
}

fn cmd_topic(name: Option<&str>, json: bool) -> Result<()> {
    if name.map(|n| n.trim().eq_ignore_ascii_case("agent-contract")) == Some(true) {
        return agent_contract_topic(json);
    }
    let topics: &[(&str, &str)] = &[
        (
            "dashboard",
            "Local identity dashboard — active pin, whoami, bindings, pending approvals,\n\
             doctor verdict, and recent audit. Loopback-only; never returns secrets.\n\n\
             Commands:\n\
               locus dashboard [--port 8750] [--token …] [--no-open]\n\
               locus serve [--port 8750] [--token …] [--open]\n\n\
             API (127.0.0.1):\n\
               GET  /api/health | /api/status | /api/whoami | /api/bindings\n\
               GET  /api/approvals | /api/doctor | /api/events\n\
               POST /api/approve/{id}/grant\n\n\
             Auth: LOCUS_DASHBOARD_TOKEN or --token (Bearer / X-Locus-Token).\n\
             UI: apps/dashboard/public/index.html (embedded in the binary).",
        ),
        (
            "forensics",
            "Shareable forensics pack — pin/session meta, binding summaries, audit tail,\n\
             doctor snapshot, pending approvals, near-miss, chain tip. No secret values.\n\n\
             Commands:\n\
               locus forensics export [--binding <alias>] [--last N] [--out pack.json]\n\
               locus forensics export --json            # stdout JSON\n\n\
             Pair with:\n\
               locus events --last N [--op …] [--binding …]\n\
               locus events export [--otlp] [--out file]  # fleet pulse / OTLP logs\n\
               locus events export --format ndjson --since 2026-08-09T00:00:00Z  # SIEM lines\n\
               locus events export --sink webhook [--url URL]  # SIEM webhook (or LOCUS_AUDIT_WEBHOOK_URL)",
        ),
        (
            "serve",
            "HTTP server for the local identity dashboard + JSON API, or a grant-scoped\n\
             swarm MCP broker (`--swarm`). Binds 127.0.0.1 only. Blocks until Ctrl-C.\n\n\
             Commands:\n\
               locus serve [--port 8750] [--token …] [--open]\n\
               locus serve --swarm <graph.json> [--port 8750] [--mcp-bin PATH]\n\
               locus dashboard   # serve + open browser (use --no-open to skip)\n\n\
             Health probe:\n\
               curl -s http://127.0.0.1:8750/api/health\n\n\
             See also: locus topic dashboard · docs/swarm-broker.md",
        ),
        (
            "goal",
            "Northstar goal loop — progress against GOALS.md milestones.\n\n\
             Commands:\n\
               locus goal status [--json]\n\n\
             Walks parents of cwd for GOALS.md, parses - [x] / - [ ] checkboxes under\n\
             milestone sections, prints done/remaining. Falls back to embedded milestones\n\
             when no file is found.\n\n\
             Related: GOALS.md · PLAN.md · docs/hub-integration.md",
        ),
        (
            "verify",
            "Verification plane — certain reasoning/action gates (M5 stubs).\n\n\
             Claim scoring (heuristic, no ML):\n\
               locus verify claim --text \"Deploy hits https://api.x/v2\" [--json]\n\
               → { claim, confidence, needs_tool, suggestion, signals, grounding? }\n\
               Signals: url, version, number, percentage, currency, absolute_language, identity\n\
               MCP: locus_verify_claim  { \"text\": \"…\" }\n\n\
             Session pack (hub heartbeat):\n\
               locus verify session [--json]\n\
               → { kind:\"session\", whoami?, doctor, safe_next, session_ok }\n\
               Exit 0 only when session_ok=true; JSON is still emitted on failure.\n\n\
             Continuous whoami / watch (hub stream):\n\
               locus watch [--once] [--require-ok] [--json] [--interval 5s]\n\
               Each tick: verify_session pack → NDJSON { kind:\"watch\", session_ok,\n\
               whoami?, doctor_verdict, safe_next, … }. --require-ok fails closed.\n\n\
             Identity gate checks:\n\
               locus whoami [--json]           # active pin + seal\n\
               locus doctor [--json]           # SAFE|WARN|UNSAFE (advisory-only WARN exits 0)\n\
               locus agent report --json       # hub contract (ready|protected|unsafe)\n\
               locus status --oneline          # unpinned | alias:tenant | frozen\n\n\
             Doctor may WARN (ungrounded_claims) when recent audit details look\n\
             like low-confidence factual claims (numbers/URLs/versions/currency/…).\n\n\
             Docs: docs/verification-plane.md · schema/doctor.schema.json\n\
             Isolation smoke: export LOCUS_HOME=/tmp/locus-verify && locus init --with-samples",
        ),
        (
            "agent",
            "AI-native setup + hub readiness.\n\n\
             Commands:\n\
               locus agent setup --apply|--dry-run [--client all|claude|cursor|codex|grok|gemini|generic]\n\
               locus agent setup --apply --client claude --claude-scope user  # via claude CLI\n\
               locus agent report --json       # hub gate (exit ready=0 protected=1 unsafe=2)\n\
               locus agent doctor              # human-readable ladder\n\n\
             MCP (when pinned):\n\
               resources: locus://session · locus://doctor · locus://bindings\n\
               prompt:    locus_context\n\
               tools:     locus_whoami first; descriptions tagged [locus:<alias|unpinned>]\n\n\
             REQUIRED_SERVERS = locus + phantom (integrations/phantom/).",
        ),
        (
            "mcp",
            "locus-mcp multiplexor — tools hard-scoped to the active pin.\n\n\
             Stdio (default for Claude Code / Cursor):\n\
               locus mcp --supervised        # pinned provider tools (needs pin + control capability)\n\
               locus mcp --route <provider>  # supervised, only selected pinned upstreams\n\
               locus mcp                     # control tools only\n\
               locus-mcp\n\
               locus setup --client claude|cursor|codex|grok|gemini|generic\n\
               locus agent setup --apply\n\n\
             Multi-tenant HTTP grants:\n\
               locus mcp mint --binding <alias> [--ttl 1h] [--label …]\n\
               locus mcp list\n\
               locus mcp revoke <grant_id>   # or --binding <alias> | --all\n\n\
             HTTP (CI / remote agents, loopback by default):\n\
               LOCUS_MCP_HTTP_TOKEN=… locus-mcp --http 127.0.0.1:8742\n\
               LOCUS_MCP_HTTP_TOKEN=… locus-mcp --http 127.0.0.1:8742 --multi-tenant\n\
               LOCUS_MCP_HTTP=1 LOCUS_MCP_HTTP_TOKEN=… locus-mcp\n\
               GET /health · GET /mcp (capabilities) · POST /mcp (JSON-RPC)\n\n\
             Upstream recipes (per-provider MCP children):\n\
               locus upstream list\n\
               locus upstream suggest github\n\
               locus upstream suggest vercel\n\
               upstream = { recipe = \"github-mcp\", resolve_secrets = true, sandbox = true }\n\n\
             Invariants: agents cannot pin; unpinned ⇒ control tools only; no secrets in results.\n\
             Docs: docs/mcp.md · docs/workers.md",
        ),
        (
            "upstream",
            "Built-in upstream MCP recipes for binding TOML.\n\n\
             Commands:\n\
               locus upstream list [--json]\n\
               locus upstream suggest <provider> [--json]\n\n\
             In a binding:\n\
               upstream = { recipe = \"github-official\", resolve_secrets = true, sandbox = false }  # Docker: high authority\n\
               upstream = { recipe = \"supabase-mcp\", resolve_secrets = true, sandbox = true }\n\
               upstream = { recipe = \"vercel-mcp\", sandbox = false }  # OAuth bridge: explicit unsandboxed\n\
               upstream = { recipe = \"filesystem-mcp\", args = [\"-y\", \"@modelcontextprotocol/server-filesystem\", \"/tmp/demo\"] }\n\
               upstream = { command = \"npx\", args = [\"-y\", \"@pkg\"] }  # explicit still works\n\n\
             Compatible recipe sandbox defaults survive command/args overrides.\n\
             Docker/OAuth bridge recipes require explicit sandbox=false and publish risk metadata.\n\
             Recipes: github-official · github-mcp · supabase-mcp · vercel-mcp · filesystem-mcp · everything-mcp\n\
             Source: adapters/recipes.toml · Docs: docs/workers.md · examples/upstream.binding.toml",
        ),
        (
            "adapter",
            "Built-in adapter registry catalog (discovery + signature verify).\n\n\
             Commands:\n\
               locus adapter list [--json]\n\
               locus adapter verify [--path FILE] [--require-signed] [--json]\n\
               locus adapter trust list [--json]\n\
               locus adapter trust add --id root --ed25519-pub <b64> [--json]\n\
               locus adapter registry export [--out FILE] [--sign --key <keyfile>] [--key-id ID]\n\
               locus adapter verify-manifest <file> [--allow-unsigned] [--json]\n\
               locus adapter search <query> [--json]\n\
               locus adapter install <name> [--yes] [--json]\n\
               locus adapter uninstall <name> [--yes] [--json]\n\
               locus adapter registry index add|list|remove\n\n\
             Catalog source: adapters/manifest.toml (embedded).\n\
             Schema:         schema/adapter-manifest.schema.json\n\
             Trust store:    $LOCUS_HOME/trust/adapter-keys.toml (mode 0600)\n\n\
             Per-entry optional fields:\n\
               signature = \"ed25519:<base64>\"       # preferred\n\
               signature = \"hmac-sha256:<hex>\"      # backcompat stand-in\n\
               signed_by = \"key-id\"\n\n\
             Trust keys (merged; env wins on same id):\n\
               1) $LOCUS_HOME/trust/adapter-keys.toml\n\
               2) LOCUS_ADAPTER_TRUST_KEYS=id:ed25519:<base64-pubkey>[,id:hmac-sha256:<64-hex>]\n\n\
             Soft verify (default): unsigned OK; invalid/malformed signatures fail.\n\
             --require-signed: fail closed unless every entry has a valid trusted signature\n\
             (ed25519 or hmac-sha256 when the key id is trusted).\n\n\
             Release manifests: `registry export` emits a canonical JSON of the built-in\n\
             adapter set (id, name, version, tools, sha256 digest); `--sign` uses an operator\n\
             ed25519 key from --key <file> or LOCUS_REGISTRY_SIGNING_KEY (never printed).\n\
             `verify-manifest` is fail closed: trusted signature required (unless\n\
             --allow-unsigned) AND this binary's adapter set must match exactly.\n\
             Not a plugin loader — in-tree ProviderAdapter registration is still manual.\n\
             Docs: docs/adapter-sdk.md · docs/adapters.md · docs/registry-trust.md · sibling: locus upstream (recipes)",
        ),
        (
            "http",
            "HTTP transports for Locus surfaces.\n\n\
             Dashboard API:\n\
               locus serve --port 8750\n\
               curl -s http://127.0.0.1:8750/api/health\n\n\
             MCP streamable-HTTP-lite (token required for /mcp):\n\
               LOCUS_MCP_HTTP_TOKEN=secret LOCUS_HOME=… locus-mcp --http 127.0.0.1:8742\n\
               # pin first on that LOCUS_HOME: locus pin <alias>\n\
               curl -s http://127.0.0.1:8742/health\n\
               curl -s -H \"Authorization: Bearer secret\" http://127.0.0.1:8742/mcp\n\
               curl -s -H \"Authorization: Bearer secret\" \\\n\
                 -H 'Content-Type: application/json' \\\n\
                 -H 'Accept: application/json, text/event-stream' \\\n\
                 -d '{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{…}}' \\\n\
                 http://127.0.0.1:8742/mcp\n\n\
             Remote: bind loopback + reverse proxy (TLS); set LOCUS_MCP_HTTP_ALLOW_REMOTE=1\n\
             only when necessary. Docs: docs/mcp.md § Remote deploy.\n\n\
             Env: LOCUS_MCP_HTTP · LOCUS_MCP_HTTP_ADDR · LOCUS_MCP_HTTP_TOKEN\n\
                    LOCUS_MCP_HTTP_ALLOW_REMOTE=1 (non-loopback; default refuses)\n\
                    LOCUS_HOME (store + pin for the multiplexor process)\n\
                    LOCUS_DASHBOARD_TOKEN (optional dashboard /api gate)",
        ),
    ];

    match name.map(str::trim).filter(|s| !s.is_empty()) {
        None => {
            println!("{}", "locus topic — product surface guides".bold());
            println!();
            println!("Usage:  locus topic <name>");
            println!("        locus help topic <name>");
            println!();
            println!("{}", "Topics:".bold());
            for (n, body) in topics {
                let first = body.lines().next().unwrap_or("");
                println!("  {:12} {}", n.cyan(), first);
            }
            println!(
                "  {:12} Exit codes, JSON schema ids, --dry-run and non-interactive rules",
                "agent-contract".cyan()
            );
            println!();
            println!("Also: locus help <command>  for clap flag help.");
            Ok(())
        }
        Some(n) => {
            let key = n.to_ascii_lowercase();
            if let Some((_, body)) = topics.iter().find(|(k, _)| *k == key) {
                println!("{} {}", "topic".magenta().bold(), key.cyan().bold());
                println!();
                println!("{body}");
                Ok(())
            } else {
                let mut names: Vec<&str> = topics.iter().map(|(k, _)| *k).collect();
                names.push("agent-contract");
                bail!(
                    "unknown topic '{n}': no help topic matches that name (available: {}) — \
                     run `locus topic` to list all topics or `locus topic <name>`",
                    names.join(", ")
                );
            }
        }
    }
}

fn store() -> Result<Store> {
    Store::open_default().context("open locus store")
}

/// Environment selection is a confinement signal, never an authority signal.
/// The selected session must exist and carry a valid store seal; run/CI/MCP
/// sessions remain delegated even if their descriptive client labels are edited.
/// Returns the resolved session so callers can reuse the seal verification
/// and broker validation `require_active_resolved` just paid for instead of
/// resolving and validating the same pin a second time in-process.
fn delegated_child_session(s: &Store) -> Result<Option<ResolvedSession>> {
    let selected = locus_core::explicit_session_selected();
    let resolved = match s.require_active_resolved() {
        Ok(resolved) => resolved,
        Err(_) if !selected && s.active_session()?.is_none() => return Ok(None),
        // Name the recovery here: `locus mcp --supervised` prints this error
        // on its own fallback line, which never reaches the top-level hatch.
        Err(error) => {
            return Err(wedged_session_recovery(anyhow::Error::new(error)))
                .context("verify selected session authority");
        }
    };
    if selected || resolved.session.is_delegated() {
        Ok(Some(resolved))
    } else {
        Ok(None)
    }
}

/// Control boundary for commands that overwrite `active.json` (`enter`,
/// `pin`): a pin whose broker generation died with its shell does not block
/// its own replacement (see `Store::require_local_control_to_replace_active`).
fn require_local_control_to_replace_pin(operation: &str) -> Result<()> {
    store()?
        .require_local_control_to_replace_active(operation)
        .map(|_| ())
        .map_err(Into::into)
}

fn require_local_control_boundary(operation: &str) -> Result<()> {
    store()?
        .require_local_control(operation)
        .map_err(Into::into)
}

/// Fresh-operator onboarding for `LOCUS_CONTROL_CAPABILITY` (init/quickstart only).
///
/// - env already set (valid or not): leave it alone — `control_auth` errors are
///   actionable, and silently replacing a mismatched capability is forbidden.
/// - persisted file exists: adopt it for this process (same trust boundary as
///   `eval "$(locus hook zsh)"`), reminding the operator to persist the export.
/// - nothing anywhere: mint + persist 0600 and adopt it — minting a NEW
///   capability for a store without one never weakens the gate (a live broker
///   under a different capability still refuses control, fail closed).
///
/// The bearer value is never printed; returned notes carry paths + commands only.
fn bootstrap_control_capability(s: &Store, persist: bool) -> Result<Option<String>> {
    if env::var_os(locus_core::CONTROL_CAPABILITY_ENV).is_some() {
        return Ok(None);
    }
    match bootstrap_control_capability_plan(s.home(), persist)? {
        Some((value, note)) => {
            env::set_var(locus_core::CONTROL_CAPABILITY_ENV, value);
            Ok(Some(note))
        }
        None => Ok(None),
    }
}

/// Env-free core of [`bootstrap_control_capability`]: decide the capability to
/// adopt for this process and the operator-facing note. Separated so the
/// no-persist path is testable without mutating process-global env state.
fn bootstrap_control_capability_plan(
    home: &Path,
    persist: bool,
) -> Result<Option<(String, String)>> {
    if let Some(value) = locus_core::read_persisted_control_capability(home)? {
        let mut note = format!(
            "adopted persisted control capability from {} for this run — persist for new shells: {}",
            locus_core::control_capability_file(home).display(),
            locus_core::recovery::user_hook_eval_command()
        );
        if !persist {
            note.push_str(" (already persisted; strict posture: locus capability unpersist)");
        }
        return Ok(Some((value, note)));
    }
    if persist {
        let value = locus_core::mint_persisted_control_capability(home)?;
        let note = format!(
            "minted control capability → {} (0600) — export in new shells: {}",
            locus_core::control_capability_file(home).display(),
            locus_core::recovery::user_hook_eval_command()
        );
        return Ok(Some((value, note)));
    }
    // Strict posture: env-only. The export line is the operator's only durable
    // copy — printing the bearer here is the explicit point of the flag.
    let value = locus_core::mint_ephemeral_control_capability();
    let note = format!(
        "minted control capability (env-only, NOT persisted) — add to your shell profile now or \
         this shell is its only copy: export {}=\"{}\"",
        locus_core::CONTROL_CAPABILITY_ENV,
        value
    );
    Ok(Some((value, note)))
}

/// `locus capability` — operator posture over the control capability.
///
/// `status` never prints the bearer value. `persist`/`unpersist` are the
/// explicit levers between the onboarding default (persisted 0600, ambient for
/// same-user processes) and the strict posture (shell-profile export only).
/// See SECURITY.md § Control-plane authority boundary.
fn cmd_capability(sub: CapabilityCmd, json: bool, dry_run: bool) -> Result<()> {
    if dry_run && !matches!(sub, CapabilityCmd::Status) {
        let s = dry_run::existing_store()?;
        let file = locus_core::control_capability_file(s.home());
        let mut plan = dry_run::Plan::new(match sub {
            CapabilityCmd::Persist => "locus capability persist",
            _ => "locus capability unpersist",
        });
        if matches!(sub, CapabilityCmd::Persist) {
            let value = env::var(locus_core::CONTROL_CAPABILITY_ENV)
                .map_err(|_| missing_control_capability_persist_error())?;
            // Mirror the real persist's local refusals: a malformed env
            // capability, or an existing file carrying a different value —
            // the real run never silently replaces one.
            if !locus_core::control_capability_status(s.home()).env_valid {
                bail!(
                    "{} is malformed (must be 32 bytes encoded as 64 lowercase hex chars) — \
                     fix it before persisting (check `locus capability status`)",
                    locus_core::CONTROL_CAPABILITY_ENV
                );
            }
            match locus_core::read_persisted_control_capability(s.home())? {
                Some(existing) if existing == value.trim() => {
                    plan.note("control capability already persisted — nothing to write");
                }
                Some(_) => return Err(locus_core::capability_overwrite_refused(s.home()).into()),
                None => {
                    plan.write_file(&file, Some("this shell's control capability, 0600".into()));
                }
            }
        } else if file.exists() {
            plan.delete_file(&file, Some("persisted control capability".into()))
                .note("the real run prints the export line so you keep a copy");
        } else {
            plan.note("nothing persisted — already strict");
        }
        plan.with("file", file.display().to_string());
        return plan.needs_control().emit(json);
    }
    let s = store()?;
    let home = s.home();
    match sub {
        CapabilityCmd::Status => {
            let status = locus_core::control_capability_status(home);
            let posture = capability_posture(&status);
            if json {
                json_out::print_line(
                    json_out::CAPABILITY_STATUS,
                    &json!({
                        "ok": true,
                        "posture": posture,
                        "env_present": status.env_present,
                        "env_valid": status.env_valid,
                        "persisted": status.persisted,
                        "persisted_valid": status.persisted_valid,
                        "persisted_permissions_ok": status.persisted_permissions_ok,
                        "matches_persisted": status.matches_persisted,
                        "file": locus_core::control_capability_file(home).display().to_string(),
                    }),
                )?;
            } else {
                println!(
                    "{} control capability  {}",
                    "locus".magenta().bold(),
                    posture.bold()
                );
                println!(
                    "  env        {}",
                    if status.env_valid {
                        "present (valid)".green().to_string()
                    } else if status.env_present {
                        "present but INVALID (need 64 lowercase hex)"
                            .red()
                            .to_string()
                    } else {
                        "not set".yellow().to_string()
                    }
                );
                let file = locus_core::control_capability_file(home);
                println!(
                    "  persisted  {}",
                    if status.persisted_valid {
                        format!("{} (0600)", file.display()).green().to_string()
                    } else if status.persisted {
                        format!("{} INVALID", file.display()).red().to_string()
                    } else {
                        "no".to_string()
                    }
                );
                if status.persisted && !status.persisted_permissions_ok {
                    println!(
                        "  {} file readable by group/other — fix: chmod 600 {}",
                        "!".red().bold(),
                        file.display()
                    );
                }
                if status.matches_persisted == Some(false) {
                    println!(
                        "  {} env does not match the persisted file",
                        "!".red().bold()
                    );
                }
                match posture {
                    "persisted" | "env+persisted" => println!(
                        "  {}",
                        "same-user processes can run control commands — strict posture: \
                         locus capability unpersist"
                            .dimmed()
                    ),
                    "env-only" => println!(
                        "  {}",
                        "strict posture — keep the export line in your shell profile".dimmed()
                    ),
                    _ => {}
                }
            }
            Ok(())
        }
        CapabilityCmd::Persist => {
            require_local_control_boundary("locus capability persist")?;
            let value = env::var(locus_core::CONTROL_CAPABILITY_ENV)
                .map_err(|_| missing_control_capability_persist_error())?;
            locus_core::persist_control_capability(home, &value)?;
            let file = locus_core::control_capability_file(home);
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "persisted": true,
                        "file": file.display().to_string(),
                    })
                );
            } else {
                println!(
                    "{} persisted control capability → {} (0600)",
                    "ok".green().bold(),
                    file.display()
                );
                println!(
                    "   {}",
                    format!(
                        "new shells pick it up via: {}",
                        locus_core::recovery::user_hook_eval_command()
                    )
                    .dimmed()
                );
            }
            Ok(())
        }
        CapabilityCmd::Unpersist => {
            require_local_control_boundary("locus capability unpersist")?;
            // Read the value BEFORE removal so the operator keeps a copy —
            // once the file is gone, live shells hold the only instances.
            let value = locus_core::read_persisted_control_capability(home)
                .ok()
                .flatten();
            let removed = locus_core::unpersist_control_capability(home)?;
            let file = locus_core::control_capability_file(home);
            let export_line =
                value.map(|v| format!("export {}=\"{}\"", locus_core::CONTROL_CAPABILITY_ENV, v));
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "removed": removed,
                        "file": file.display().to_string(),
                        "export_line": export_line,
                    })
                );
            } else if removed {
                println!("{} removed {}", "ok".green().bold(), file.display());
                if let Some(line) = export_line {
                    println!("   add to your shell profile now — this output is your only copy:");
                    println!("   {line}");
                } else {
                    println!(
                        "   {} the removed file was invalid; mint fresh: export {}=\"$(openssl rand -hex 32)\"",
                        "note:".yellow(),
                        locus_core::CONTROL_CAPABILITY_ENV
                    );
                }
            } else {
                println!(
                    "{} nothing persisted at {} — already strict",
                    "ok".green().bold(),
                    file.display()
                );
            }
            Ok(())
        }
    }
}

/// One-word posture label for `locus capability status` (never the value).
fn capability_posture(status: &locus_core::ControlCapabilityStatus) -> &'static str {
    match (status.env_valid, status.persisted) {
        (true, true) => "env+persisted",
        (true, false) => "env-only",
        (false, true) => "persisted",
        (false, false) => "absent",
    }
}

fn isolated_child_env(
    store: &Store,
    session: &Session,
    binding: &Binding,
    resolve_secrets: bool,
) -> IsolatedEnv {
    let mut isolated = build_isolated_env_opts(session, binding, resolve_secrets);
    isolated
        .vars
        .insert("LOCUS_HOME".into(), store.home().display().to_string());
    isolated
}

/// `$HOME`, falling back to the Locus home when unset (ambient-credential detection root).
fn user_home_or(locus_home: &Path) -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| locus_home.to_path_buf())
}

fn missing_control_capability_persist_error() -> anyhow::Error {
    anyhow!(
        "cannot persist control capability: {} is not set in this shell, so there is nothing to write — \
         run `locus init` (or `export {}=\"$(openssl rand -hex 32)\" && locus capability persist`); \
         inspect with `locus capability status`",
        locus_core::CONTROL_CAPABILITY_ENV,
        locus_core::CONTROL_CAPABILITY_ENV,
    )
}

/// Alias ergonomics for enter/pin: a bare BindingNotFound becomes a message
/// listing known aliases plus a nearest-match suggestion. Never alters the
/// fail-closed outcome — only the operator-facing text.
/// `Store::migrate_legacy_credential_refs`, except that an alias with no
/// binding file reads as "binding not found" (with the known aliases) instead
/// of the migration's fail-closed "unreadable".
fn migrate_credential_refs(
    s: &Store,
    alias: &str,
    write: bool,
) -> Result<locus_core::CredentialRefMigration> {
    if !s.bindings_dir().join(format!("{alias}.toml")).exists() {
        return Err(with_alias_suggestions(
            s,
            LocusError::BindingNotFound(alias.into()),
        ));
    }
    Ok(s.migrate_legacy_credential_refs(alias, write)?)
}

/// `.locus.toml` names a default binding this store does not have: one
/// message with the file, what exists, and the three ways out.
fn workspace_default_missing(s: &Store, policy: &Path, missing: &str) -> anyhow::Error {
    let known = s
        .list_bindings()
        .map(|list| list.into_iter().map(|b| b.alias).collect::<Vec<_>>())
        .unwrap_or_default();
    let known = if known.is_empty() {
        "none yet".to_string()
    } else {
        known.join(", ")
    };
    anyhow!(
        "{} sets default_binding = \"{missing}\", but no binding by that name exists here \
         (known aliases: {known}); create it with `locus binding add {}`, point the workspace \
         at an existing binding with `locus workspace --default <alias> --force`, or run \
         `locus enter <alias>`",
        policy.display(),
        locus_core::recovery::alias_or_placeholder(missing)
    )
}

fn with_alias_suggestions(s: &Store, err: locus_core::LocusError) -> anyhow::Error {
    if let locus_core::LocusError::BindingNotFound(missing) = &err {
        let add_alias = locus_core::recovery::alias_or_placeholder(missing);
        if let Ok(list) = s.list_bindings() {
            let aliases: Vec<String> = list.into_iter().map(|b| b.alias).collect();
            if aliases.is_empty() {
                return anyhow::anyhow!(
                    "binding not found: {missing} — no bindings exist yet in this store \
                     (run `locus init --with-samples` or `locus binding add {add_alias}`)"
                );
            }
            let mut msg = format!(
                "binding not found: {missing} — no binding with that alias or id exists \
                 (known aliases: {})",
                aliases.join(", ")
            );
            if let Some(best) = locus_core::nearest_alias(missing, &aliases) {
                msg.push_str(&format!(
                    " — did you mean `{best}`? Run `locus binding list` or create it with `locus binding add {add_alias}`"
                ));
            } else {
                msg.push_str(&format!(
                    "; list bindings with `locus binding list` or create it with `locus binding add {add_alias}`"
                ));
            }
            return anyhow::anyhow!(msg);
        }
    }
    err.into()
}

/// [`with_alias_suggestions`] for a bare `enter` / `pin`: when the missing
/// alias came from the workspace `default_binding`, say which `.locus.toml`
/// named it and how to fix either side. Text only; the refusal stands.
fn with_auto_alias_suggestions(
    s: &Store,
    cwd: &Path,
    err: locus_core::LocusError,
) -> anyhow::Error {
    let missing = match &err {
        locus_core::LocusError::BindingNotFound(missing) => Some(missing.clone()),
        _ => None,
    };
    if let Some(missing) = missing {
        if let Ok(Some((path, cfg))) = find_workspace(cwd) {
            if cfg.default_binding.as_deref() == Some(missing.as_str()) {
                // Replaces the generic not-found text rather than wrapping it:
                // the chain would repeat "create it with `locus binding add`".
                return workspace_default_missing(s, &path, &missing);
            }
        }
    }
    with_alias_suggestions(s, err)
}

/// Local identity dashboard HTTP server (blocks until Ctrl-C).
fn cmd_serve(port: u16, token: Option<String>, open_browser: bool) -> Result<()> {
    // Fail early if home is unreadable so users get a clear error before bind.
    let _ = store()?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("tokio runtime")?;
    rt.block_on(serve::run_serve(port, token, open_browser))
}

fn cmd_init(with_samples: bool, persist_capability: bool, json: bool, dry_run: bool) -> Result<()> {
    if dry_run {
        let home = locus_core::locus_home()?;
        return plans::plan_init("locus init", &home, with_samples, persist_capability).emit(json);
    }
    let s = store()?;
    // Mint/adopt the operator control capability BEFORE the control boundary,
    // or a fresh operator can never get past step zero.
    let capability_note = bootstrap_control_capability(&s, persist_capability)?;
    require_local_control_boundary("locus init")?;
    let config_written = ensure_default_config(&s)?;
    if with_samples {
        write_sample_bindings(&s)?;
    }
    if json {
        println!(
            "{}",
            serde_json::json!({
                "ok": true,
                "home": s.home().display().to_string(),
                "samples": with_samples,
                "config_written": config_written,
                "control_capability": capability_note,
            })
        );
    } else {
        println!("{} locus home {}", "ok".green().bold(), s.home().display());
        println!("   seal key {}", s.seal_key_path().display());
        if let Some(note) = &capability_note {
            println!("   capability {note}");
        }
        if config_written {
            println!(
                "   config   {}  {}",
                s.config_path().display(),
                "notify.enabled=false".dimmed()
            );
        } else {
            println!("   config   {}", s.config_path().display());
        }
        if with_samples {
            println!(
                "   samples  personal, acme  {}",
                "(edit placeholders)".dimmed()
            );
        }
        println!();
        println!("{}", "next (AI-native path):".bold());
        println!(
            "  {}  {}",
            "locus agent setup --apply".cyan(),
            "# wire locus-mcp into the agent".dimmed()
        );
        println!(
            "  {}  {}",
            "locus enter personal".cyan(),
            "# or: locus pin <alias> / workspace default".dimmed()
        );
        println!(
            "  {}  {}",
            "locus doctor".cyan(),
            "# SAFE | WARN | UNSAFE before tool use".dimmed()
        );
        println!(
            "  {}  {}",
            "locus whoami".cyan(),
            "# confirm tenant before mutations".dimmed()
        );
        println!();
        println!("{}", "also useful:".dimmed());
        println!("  {}", "locus binding list".dimmed());
        println!(
            "  {}",
            "locus quickstart          # first 60s bootstrap".dimmed()
        );
        let shell = env::var("SHELL").ok();
        println!(
            "  {}",
            format!(
                "{}  # prompt shows pin / frozen",
                locus_core::recovery::user_hook_eval_command()
            )
            .dimmed()
        );
        println!(
            "  {}",
            format!(
                "locus completion {} > …  # shell completions",
                locus_core::recovery::hook_shell(shell.as_deref())
            )
            .dimmed()
        );
    }
    Ok(())
}

/// Write `$LOCUS_HOME/config.toml` with `notify.enabled = false` if missing.
/// Returns true when a new file was created.
fn ensure_default_config(s: &Store) -> Result<bool> {
    let path = s.config_path();
    if path.exists() {
        return Ok(false);
    }
    // Explicit notify=false so first-run is quiet; comments for humans.
    let body = r#"# Locus home config — no secrets live here.
# Desktop approval banners are OFF by default (agent spam is worse than silence).
# Enable with: locus notify on   |   kill: locus notify off / LOCUS_QUIET=1

[notify]
enabled = false

# Optional shell/hook preference: cwd | none | last
# [clients]
# auto_pin = "cwd"

# Opt-in git-remote → binding auto-pin (off by default)
# [autopin]
# enabled = false
# [[autopin.remotes]]
# match = "github.com/acme-corp"
# binding = "acme"
"#;
    std::fs::write(&path, body).with_context(|| format!("write {}", path.display()))?;
    Ok(true)
}

fn write_sample_bindings(s: &Store) -> Result<()> {
    // Annotated TOML so first-run users know what to replace. Never raw secrets.
    let personal = r#"# Sample personal binding — REPLACE project_ref / team_id placeholders.
# CredentialRefs are explicit env:VAR pointers. Never put raw tokens here.
# Supply those variables outside agent context before supervised execution.
# phm: references currently require an unavailable scoped bridge.
# Try a credential-free smoke: locus exec --no-resolve -- true
# Then configure credentials and scopes before provider work.

[binding]
id = "bnd_personal"
alias = "personal"
tenant = "personal"
description = "Personal projects — sample; edit scopes before real use"

[binding.policy]
default = "allow"
max_ttl = "12h"

[[binding.providers]]
provider = "supabase"
account = "personal"
credential_ref = "env:LOCUS_SUPABASE_PERSONAL"
# project_ref is frozen on every tool call — set the real ref.
scope = { project_ref = "personal_ref_replace_me", read_only = false }

[[binding.providers]]
provider = "github"
account = "personal"
credential_ref = "env:LOCUS_GH_TOKEN_PERSONAL"
# Empty orgs/repos = no allowlist restriction (tighten for client work).
scope = { orgs = [], repos = [] }

[[binding.providers]]
provider = "vercel"
account = "personal"
credential_ref = "env:LOCUS_VERCEL_TOKEN_PERSONAL"
scope = { team_id = "team_personal_replace_me", env = ["preview", "production"] }
"#;

    let acme = r#"# Sample client binding (Acme) — REPLACE placeholders before real work.
# Client work: prefer read_only on prod Supabase; require_approval on delete/deploy.
# Switch: locus switch acme   |   leave: locus leave
# Dual-control / firm mode: docs/firm-mode.md

[binding]
id = "bnd_acme"
alias = "acme"
tenant = "acme-corp"
description = "Acme client engagement — sample"

[binding.policy]
default = "allow"
max_ttl = "8h"
# Closed external authorization is required; local approve labels are advisory only.
require_approval = ["*.delete*", "vercel.deploy.prod"]

[[binding.providers]]
provider = "supabase"
account = "acme-prod"
credential_ref = "env:LOCUS_SUPABASE_ACME"
scope = { project_ref = "acme_ref_replace_me", read_only = true }

[[binding.providers]]
provider = "github"
account = "acme-corp"
credential_ref = "env:LOCUS_GH_TOKEN_ACME"
# Frozen org/repo allowlist — model cannot reach outside.
scope = { orgs = ["acme-corp"], repos = ["acme-corp/*"] }

[[binding.providers]]
provider = "vercel"
account = "acme-team"
credential_ref = "env:LOCUS_VERCEL_TOKEN_ACME"
scope = { team_id = "team_acme_replace_me", projects = ["acme-web"], env = ["preview"] }
"#;

    // Prefer annotated files over re-serialize (preserves comments).
    write_annotated_binding(s, "personal", personal)?;
    write_annotated_binding(s, "acme", acme)?;
    Ok(())
}

fn write_annotated_binding(s: &Store, alias: &str, toml: &str) -> Result<()> {
    // Validate before write
    let b = Binding::parse_toml(toml).with_context(|| format!("validate sample {alias}"))?;
    b.validate()
        .with_context(|| format!("validate sample {alias}"))?;
    let path = s.bindings_dir().join(format!("{alias}.toml"));
    std::fs::write(&path, toml).with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

/// First 60 seconds: ensure home + samples, enter workspace default if unpinned, whoami + doctor.
fn cmd_quickstart(persist_capability: bool, json: bool, dry_run: bool) -> Result<()> {
    if dry_run {
        return plans::plan_quickstart(persist_capability, json);
    }
    let s = store()?;
    // Mint/adopt the operator control capability BEFORE the control boundary,
    // or a fresh operator can never get past step zero.
    let capability_note = bootstrap_control_capability(&s, persist_capability)?;
    require_local_control_boundary("locus quickstart")?;
    let config_written = ensure_default_config(&s)?;

    let mut actions: Vec<String> = Vec::new();
    if let Some(note) = &capability_note {
        actions.push(note.clone());
    }
    if config_written {
        actions.push("wrote config.toml (notify.enabled=false)".into());
    }

    let had_bindings = !s.list_bindings()?.is_empty();
    if !had_bindings {
        write_sample_bindings(&s)?;
        actions.push("wrote sample bindings personal, acme".into());
    }

    let mut entered: Option<(String, String)> = None;
    let mut enter_note: Option<String> = None;
    let pinned = s.active_session()?.is_some();
    if !pinned {
        let ws = find_workspace(&cwd())?;
        if let Some((_, ref cfg)) = ws {
            if cfg.default_binding.is_some() || !cfg.allowed_bindings.is_empty() {
                match s.pin_auto(&cwd(), Some("cli".into()), false) {
                    Ok(session) => {
                        entered = Some((session.binding_alias.clone(), session.tenant.clone()));
                        actions.push(format!(
                            "entered {} ({})",
                            session.binding_alias, session.tenant
                        ));
                    }
                    Err(e) => {
                        enter_note = Some(format!("enter skipped: {e:#}"));
                    }
                }
            } else {
                enter_note = Some(
                    "workspace has no default_binding — pin with `locus enter <alias>`".into(),
                );
            }
        } else if !s.list_bindings()?.is_empty() {
            // No .locus.toml: pin personal if sample exists, else first binding.
            let alias = if s.load_binding("personal").is_ok() {
                "personal".to_string()
            } else {
                s.list_bindings()?
                    .into_iter()
                    .next()
                    .map(|b| b.alias)
                    .unwrap_or_default()
            };
            if !alias.is_empty() {
                match s.pin(&alias, &cwd(), Some("cli".into()), false) {
                    Ok(session) => {
                        entered = Some((session.binding_alias.clone(), session.tenant.clone()));
                        actions.push(format!(
                            "pinned {} ({}) — no .locus.toml; used first/sample binding",
                            session.binding_alias, session.tenant
                        ));
                    }
                    Err(e) => {
                        enter_note = Some(format!("pin skipped: {e:#}"));
                    }
                }
            }
        }
    } else {
        actions.push("already pinned".into());
    }

    // Whoami surface
    let _ = s.check_drift_and_freeze();
    let whoami = s.whoami().ok();

    // Doctor (do not hard-exit here — quickstart should finish printing).
    // Same pack as `locus doctor`, including control-capability findings.
    let report = gather_doctor_report(&s)?;

    if json {
        println!(
            "{}",
            serde_json::json!({
                "ok": true,
                "home": s.home().display().to_string(),
                "actions": actions,
                "enter_note": enter_note,
                "entered": entered.as_ref().map(|(a, t)| json!({"binding": a, "tenant": t})),
                "whoami": whoami,
                "doctor": {
                    "verdict": match report.verdict {
                        DoctorVerdict::Safe => "safe",
                        DoctorVerdict::Warn => "warn",
                        DoctorVerdict::Unsafe => "unsafe",
                    },
                    "findings": report.findings.len(),
                },
            })
        );
        return Ok(());
    }

    println!(
        "{} quickstart  home={}",
        "ok".green().bold(),
        s.home().display()
    );
    for a in &actions {
        println!("   · {a}");
    }
    if let Some(note) = &enter_note {
        println!("   · {}", note.yellow());
    }

    println!();
    if let Some(ref w) = whoami {
        println!(
            "{} {}  tenant={}  session={}",
            "whoami".magenta().bold(),
            w.binding_alias.cyan().bold(),
            w.tenant.yellow(),
            w.session_id.dimmed()
        );
        if w.frozen {
            println!(
                "   frozen={}  — re-pin: {}",
                "YES".red().bold(),
                "locus leave && locus enter <alias>".cyan()
            );
        }
    } else {
        println!(
            "{}  {}  — run {}",
            "whoami".magenta().bold(),
            "unpinned".yellow(),
            "locus enter <alias>".cyan()
        );
    }

    println!();
    let verdict = match report.verdict {
        DoctorVerdict::Safe => "SAFE".green().bold().to_string(),
        DoctorVerdict::Warn => "WARN".yellow().bold().to_string(),
        DoctorVerdict::Unsafe => "UNSAFE".red().bold().to_string(),
    };
    println!(
        "{}  {}  bindings={}  findings={}",
        "doctor".magenta().bold(),
        verdict,
        report.bindings,
        report.findings.len()
    );
    for f in report.findings.iter().take(5) {
        let mark = match f.severity {
            locus_core::IssueSeverity::Unsafe => "!".red().bold().to_string(),
            locus_core::IssueSeverity::Warn => "!".yellow().to_string(),
            locus_core::IssueSeverity::Info => "i".dimmed().to_string(),
        };
        println!("   {mark} [{}] {}", f.code, f.message);
    }
    if report.findings.len() > 5 {
        println!(
            "   {} more — run {}",
            report.findings.len() - 5,
            "locus doctor".cyan()
        );
    }

    println!();
    println!("{}", "daily path:".bold());
    println!(
        "  {}  ·  {}  ·  {}",
        "locus enter <alias>".cyan(),
        "locus whoami".cyan(),
        "locus doctor".cyan()
    );
    println!(
        "  {}  ·  {}",
        "locus agent setup --apply".dimmed(),
        locus_core::recovery::user_hook_eval_command().dimmed()
    );

    // Soft exit: unsafe still signals; warn does not abort first-run UX
    match report.verdict {
        DoctorVerdict::Unsafe => exit::ExitCode::Unsafe.exit(),
        _ => Ok(()),
    }
}

fn cmd_enter(
    alias: Option<String>,
    force: bool,
    client: Option<String>,
    exports: bool,
    ttl: Option<String>,
    json: bool,
    dry_run: bool,
) -> Result<()> {
    if dry_run {
        let requested_ttl = ttl.as_deref().map(parse_pin_ttl).transpose()?;
        return plans::plan_pin(
            "locus enter",
            alias.as_deref(),
            None,
            force,
            requested_ttl,
            json,
        );
    }
    require_local_control_to_replace_pin("locus enter")
        .map_err(|e| wedged_session_recovery_for(e, alias.as_deref()))?;
    let s = store()?;
    let client = client.or_else(|| Some("cli".into()));
    let requested_ttl = ttl.as_deref().map(parse_pin_ttl).transpose()?;
    let session = match alias {
        Some(a) => s
            .pin_with_ttl(&a, &cwd(), client, force, requested_ttl)
            .map_err(|e| wedged_session_recovery_for(with_alias_suggestions(&s, e), Some(&a)))?,
        None => s
            .pin_auto_with_ttl(&cwd(), client, force, requested_ttl)
            .map_err(|e| wedged_session_recovery(with_auto_alias_suggestions(&s, &cwd(), e)))?,
    };
    let binding = s.load_binding(&session.binding_alias)?;
    let providers_n = binding.providers.len();
    // The store caps requests at policy.max_ttl silently; surface it here.
    // 5s slack avoids false "capped" warnings from pin-time skew.
    let granted = session.expires_at - session.pinned_at;
    let ttl_capped = requested_ttl.is_some_and(|req| granted + chrono::Duration::seconds(5) < req);

    if json {
        println!(
            "{}",
            serde_json::json!({
                "entered": true,
                "binding": session.binding_alias,
                "tenant": session.tenant,
                "session_id": session.session_id,
                "expires_at": session.expires_at.to_rfc3339(),
                "expires_in_secs": session.expires_in_secs(),
                "ttl_capped": ttl_capped,
                "providers": providers_n,
                "prompt": format!("[locus:{}:{}]", session.binding_alias, session.tenant),
            })
        );
        return Ok(());
    }

    if exports {
        println!("export LOCUS_BINDING={}", session.binding_alias);
        println!("export LOCUS_TENANT={}", session.tenant);
        println!("export LOCUS_SESSION={}", session.session_id);
        return Ok(());
    }

    println!(
        "{} entered {} ({})",
        "ok".green().bold(),
        session.binding_alias.cyan().bold(),
        session.tenant.yellow()
    );
    println!(
        "   prompt   {}",
        format!("[locus:{}:{}]", session.binding_alias, session.tenant).cyan()
    );
    println!("   session  {}", session.session_id.dimmed());
    println!(
        "   expires  {}  {}",
        session.expires_at.to_rfc3339().dimmed(),
        expiry_hint(session.expires_at).yellow()
    );
    if let (true, Some(req)) = (ttl_capped, requested_ttl) {
        println!(
            "   {} requested ttl {} capped to {} by policy.max_ttl on '{}'",
            "warning:".yellow().bold(),
            human_dur(req),
            human_dur(granted),
            session.binding_alias
        );
    }
    println!("   providers {}", providers_n);
    println!();
    println!(
        "   {}  ·  {}  ·  {}",
        "locus whoami".dimmed(),
        "locus exec --no-resolve -- true".dimmed(),
        "locus leave".dimmed()
    );
    Ok(())
}

/// Outcome of the one-shot `locus switch` flow (leave-if-pinned + enter).
#[derive(Debug)]
struct SwitchOutcome {
    /// The session that was left, when one was active.
    left: Option<Session>,
    /// The freshly pinned session.
    session: Session,
    providers_n: usize,
    /// TTL actually granted on the new pin.
    granted: chrono::Duration,
    /// True when the `--ttl` request was silently capped by policy.max_ttl.
    ttl_capped: bool,
}

/// Core of `locus switch <alias>`: leave-if-pinned + enter, fail closed.
///
/// Pre-flights the target with the same checks `enter` runs — binding
/// existence (with alias suggestions) and the workspace allowlist — BEFORE
/// leaving, so a target `enter` would refuse never drops the current pin.
/// The pin path then re-runs every check authoritatively: the pre-flight is
/// operator UX, not the gate. Audits normally via the underlying
/// `session.leave` + `session.pin` operations.
fn switch_flow(
    s: &Store,
    alias: &str,
    cwd: &Path,
    force: bool,
    client: Option<String>,
    requested_ttl: Option<chrono::Duration>,
) -> Result<SwitchOutcome> {
    // Pre-flight through the pin path's own read-only resolution: an
    // unknown target or a workspace-allowlist refusal fails (with
    // suggestions) before leaving.
    let target = s
        .resolve_pin(alias, cwd, force, None, requested_ttl)
        .map_err(|e| with_alias_suggestions(s, e))?
        .binding;
    // Leave-if-pinned: the normal leave path (audits session.leave, revokes
    // session authority, cleans the worker home). A wedged session fails
    // closed here exactly like `locus leave` would.
    let left = s
        .leave()
        .map_err(|e| wedged_session_recovery(anyhow::Error::new(e)))?;
    // Enter: the authoritative fail-closed path (allowlist, policy.max_ttl
    // cap, seal) — audits session.pin normally.
    let session = match s.pin_with_ttl(alias, cwd, client, force, requested_ttl) {
        Ok(session) => session,
        Err(e) => {
            let err = with_alias_suggestions(s, e);
            return Err(if left.is_some() {
                err.context(
                    "switch left the previous pin before enter failed — identity is now \
                     clear; re-pin with `locus enter <alias>`",
                )
            } else {
                err
            });
        }
    };
    // Surface a silent policy.max_ttl clamp (5s slack for pin-time skew).
    let granted = session.expires_at - session.pinned_at;
    let ttl_capped = requested_ttl.is_some_and(|req| granted + chrono::Duration::seconds(5) < req);
    Ok(SwitchOutcome {
        left,
        providers_n: target.providers.len(),
        session,
        granted,
        ttl_capped,
    })
}

/// `locus switch <alias>` — one-shot leave-if-pinned + enter + compact
/// identity block (replaces the leave → enter → whoami ritual).
fn cmd_switch(
    alias: String,
    force: bool,
    client: Option<String>,
    ttl: Option<String>,
    json: bool,
    dry_run: bool,
) -> Result<()> {
    if dry_run {
        let requested_ttl = ttl.as_deref().map(parse_pin_ttl).transpose()?;
        return plans::plan_pin(
            "locus switch",
            Some(&alias),
            None,
            force,
            requested_ttl,
            json,
        );
    }
    require_local_control_boundary("locus switch").map_err(wedged_session_recovery)?;
    let s = store()?;
    let client = client.or_else(|| Some("cli".into()));
    let requested_ttl = ttl.as_deref().map(parse_pin_ttl).transpose()?;
    let out = switch_flow(&s, &alias, &cwd(), force, client, requested_ttl)?;
    let session = &out.session;

    if json {
        println!(
            "{}",
            json!({
                "switched": true,
                "from": out.left.as_ref().map(|l| l.binding_alias.clone()),
                "binding": session.binding_alias,
                "tenant": session.tenant,
                "session_id": session.session_id,
                "expires_at": session.expires_at.to_rfc3339(),
                "expires_in_secs": session.expires_in_secs(),
                "ttl_capped": out.ttl_capped,
                "providers": out.providers_n,
                "prompt": format!("[locus:{}:{}]", session.binding_alias, session.tenant),
            })
        );
        return Ok(());
    }

    match &out.left {
        Some(prev) => println!(
            "{} switched {} -> {} ({})",
            "ok".green().bold(),
            prev.binding_alias.dimmed(),
            session.binding_alias.cyan().bold(),
            session.tenant.yellow()
        ),
        None => println!(
            "{} entered {} ({}) — no previous pin",
            "ok".green().bold(),
            session.binding_alias.cyan().bold(),
            session.tenant.yellow()
        ),
    }
    // Compact identity block: everything whoami would show for a fresh pin.
    println!(
        "   prompt   {}",
        format!("[locus:{}:{}]", session.binding_alias, session.tenant).cyan()
    );
    println!("   session  {}", session.session_id.dimmed());
    println!(
        "   expires  {}  {}",
        session.expires_at.to_rfc3339().dimmed(),
        expiry_hint(session.expires_at).yellow()
    );
    if let (true, Some(req)) = (out.ttl_capped, requested_ttl) {
        println!(
            "   {} requested ttl {} capped to {} by policy.max_ttl on '{}'",
            "warning:".yellow().bold(),
            human_dur(req),
            human_dur(out.granted),
            session.binding_alias
        );
    }
    println!("   providers {}", out.providers_n);
    Ok(())
}

struct PinOptions {
    force: bool,
    rewrite_configs: bool,
    json: bool,
    dry_run: bool,
}

fn cmd_pin(
    alias: Option<String>,
    client: Option<String>,
    ns: Option<String>,
    ttl: Option<String>,
    options: PinOptions,
) -> Result<()> {
    let PinOptions {
        force,
        rewrite_configs,
        json,
        dry_run,
    } = options;
    if rewrite_configs && dry_run {
        bail!(
            "`--rewrite-configs` cannot be combined with `--dry-run`: rewriting client configs is a write and a dry run writes nothing — \
             preview the pin with `locus pin <alias> --dry-run`, then apply with `locus pin <alias> --rewrite-configs`"
        );
    }
    let requested_ttl = ttl.as_deref().map(parse_pin_ttl).transpose()?;
    let ns_aliases = ns
        .as_deref()
        .map(|raw| namespaced_pin_aliases(alias.as_deref(), raw))
        .transpose()?;
    if dry_run {
        return match ns_aliases {
            Some(aliases) => plans::plan_pin(
                "locus pin --ns",
                Some(&aliases[0]),
                Some(aliases[1..].to_vec()),
                force,
                requested_ttl,
                json,
            ),
            None => plans::plan_pin(
                "locus pin",
                alias.as_deref(),
                None,
                force,
                requested_ttl,
                json,
            ),
        };
    }
    require_local_control_to_replace_pin("locus pin")
        .map_err(|e| wedged_session_recovery_for(e, alias.as_deref()))?;
    let rewrite = if rewrite_configs {
        Some(config_rewrite::prepare()?)
    } else {
        None
    };
    let s = store()?;
    let client = client.or_else(|| Some("cli".into()));
    let session = if let Some(aliases) = ns_aliases {
        s.pin_namespaced_with_ttl(&aliases, &cwd(), client, force, requested_ttl)
            .map_err(|e| wedged_session_recovery(with_alias_suggestions(&s, e)))?
    } else {
        match alias {
            Some(a) => s
                .pin_with_ttl(&a, &cwd(), client, force, requested_ttl)
                .map_err(|e| wedged_session_recovery(with_alias_suggestions(&s, e)))?,
            None => s
                .pin_auto_with_ttl(&cwd(), client, force, requested_ttl)
                .map_err(|e| wedged_session_recovery(with_auto_alias_suggestions(&s, &cwd(), e)))?,
        }
    };
    if let Some(rewrite) = rewrite {
        rewrite
            .apply()
            .context("pin succeeded, but config rewrite failed")?;
    }
    // Surface a silent policy.max_ttl clamp (5s slack for pin-time skew).
    let granted = session.expires_at - session.pinned_at;
    let ttl_capped = requested_ttl.is_some_and(|req| granted + chrono::Duration::seconds(5) < req);
    // Policy surface for the pinned binding (counts only — never secrets)
    let binding = s.load_binding(&session.binding_alias)?;
    let require_approval_n = binding.policy.require_approval.len();
    let dual_control_n = binding.policy.dual_control.len();
    let rules_n = binding.policy.rules.len();
    let dual_control_all = binding.policy.dual_control_all_approvals;
    let providers_n = binding.providers.len();

    if json {
        let mut v = serde_json::to_value(&session)?;
        if let Some(obj) = v.as_object_mut() {
            obj.insert(
                "policy".into(),
                json!({
                    "rules": rules_n,
                    "require_approval": require_approval_n,
                    "dual_control": dual_control_n,
                    "dual_control_all_approvals": dual_control_all,
                    "providers": providers_n,
                }),
            );
            obj.insert("expires_in_secs".into(), json!(session.expires_in_secs()));
            obj.insert("ttl_capped".into(), json!(ttl_capped));
        }
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        println!(
            "{} pinned {} ({})",
            "ok".green().bold(),
            session.binding_alias.cyan().bold(),
            session.tenant.dimmed()
        );
        println!("   session  {}", session.session_id);
        println!(
            "   expires  {}  {}",
            session.expires_at.to_rfc3339(),
            expiry_hint(session.expires_at).yellow()
        );
        if let (true, Some(req)) = (ttl_capped, requested_ttl) {
            println!(
                "   {} requested ttl {} capped to {} by policy.max_ttl on '{}'",
                "warning:".yellow().bold(),
                human_dur(req),
                human_dur(granted),
                session.binding_alias
            );
        }
        println!("   worker   {}", session.worker_home);
        if session.is_namespaced() {
            println!(
                "   mode     {}  namespaces={}",
                "namespaced".yellow(),
                session.all_aliases().join(",")
            );
        }
        println!(
            "   policy   rules={}  require_approval={}  dual_control={}{}",
            rules_n,
            require_approval_n,
            dual_control_n,
            if dual_control_all {
                "  dual_control_all_approvals=true"
            } else {
                ""
            }
        );
        println!("   providers {}", providers_n);
        println!();
        println!("   {}", "locus whoami".dimmed());
        println!("   {}", "locus exec --no-resolve -- true".dimmed());
        if session.is_namespaced() {
            println!(
                "   {}",
                "tools: alias__tool (e.g. acme__github.scope)".dimmed()
            );
        }
    }
    Ok(())
}

/// `locus pin [alias] --ns a,b`: primary first, deduplicated, at least two.
fn namespaced_pin_aliases(alias: Option<&str>, ns_raw: &str) -> Result<Vec<String>> {
    let mut aliases: Vec<String> = Vec::new();
    if let Some(a) = alias {
        aliases.push(a.to_string());
    }
    for part in ns_raw.split(',') {
        let p = part.trim();
        if !p.is_empty() && !aliases.iter().any(|x| x == p) {
            aliases.push(p.into());
        }
    }
    if aliases.len() < 2 {
        bail!(
            "namespaced pin refused: --ns requires at least two distinct bindings — \
             run `locus pin --ns personal,acme` (or `locus enter <alias>` for a single binding; \
             `locus binding list` shows aliases)"
        );
    }
    Ok(aliases)
}

const RECOVERY_HINT_PREFIX: &str = "recover (operator shell; control capability required): ";

/// Route wedged-session control errors to the recovery hatch.
///
/// When `leave` / `status` / `doctor` / `exec` fail closed on the ACTIVE
/// session — invalid or legacy seal, unavailable/stale authority anchor
/// (e.g. the pinning shell exited and took the broker with it), unparseable
/// session file — name the appropriate recovery. A dead broker permits
/// direct re-entry; invalid, expired, or unreadable pins require teardown.
/// Message only: the error itself still fails closed.
fn wedged_session_recovery(err: anyhow::Error) -> anyhow::Error {
    wedged_session_recovery_for(err, None)
}

/// [`wedged_session_recovery`] naming the binding to re-enter, when known.
fn wedged_session_recovery_for(err: anyhow::Error, alias: Option<&str>) -> anyhow::Error {
    let wedged = err
        .downcast_ref::<locus_core::LocusError>()
        .filter(|e| locus_core::recovery::is_stale_pin_error(e));
    if let Some(stale_err) = wedged {
        let alias = recovery_alias(alias);
        let recipe = locus_core::recovery::recovery_for_error(stale_err, alias.as_deref());
        anyhow!("{err:#}\n  {RECOVERY_HINT_PREFIX}{recipe}")
    } else {
        err
    }
}

/// Binding to name in a stale-pin recovery recipe: the requested alias only
/// when that binding exists (`locus pin nosuch` must not end its recipe with
/// `locus enter nosuch`, which would fail), else the stale pin's own binding,
/// else none (`<alias>`). Message only: never trusted for authority.
fn recovery_alias(requested: Option<&str>) -> Option<String> {
    let s = store().ok()?;
    if let Some(binding) = requested.and_then(|a| s.load_binding(a).ok()) {
        return Some(binding.alias);
    }
    active_alias_hint(&s)
}

/// Last-resort [`wedged_session_recovery`] for every command.
///
/// Control commands that are not pin commands (`workspace`, `binding add`,
/// `notify`, `init`, ...) fail closed on a stale pin through the shared
/// control gate, but used to print only "human re-pin required" with no way
/// out. Name the same recovery `enter` / `leave` / `status` print. Applies
/// only when an active session exists and the error chain carries a stale-pin
/// authority error (never a bare JSON error, which can come from anywhere).
/// Message only: the error itself still fails closed.
fn stale_pin_recovery_fallback(err: anyhow::Error) -> anyhow::Error {
    stale_pin_recovery_fallback_with_alias(err, || store().ok().and_then(|s| active_alias_hint(&s)))
}

fn stale_pin_recovery_fallback_with_alias(
    err: anyhow::Error,
    alias_hint: impl FnOnce() -> Option<String>,
) -> anyhow::Error {
    let stale = err.chain().find_map(|cause| {
        cause.downcast_ref::<locus_core::LocusError>().filter(|e| {
            locus_core::recovery::is_stale_pin_error(e)
                && !matches!(e, locus_core::LocusError::Json(_))
        })
    });
    let Some(stale_err) = stale else {
        return err;
    };
    if format!("{err:#}").contains(RECOVERY_HINT_PREFIX) {
        return err;
    }
    let Some(alias) = alias_hint() else {
        return err;
    };
    let recipe = locus_core::recovery::recovery_for_error(stale_err, Some(&alias));
    anyhow!("{err:#}\n  {RECOVERY_HINT_PREFIX}{recipe}")
}

#[cfg(test)]
mod actionable_error_tests {
    use super::*;

    #[test]
    fn usage_errors_show_an_example() {
        for usage in [EXEC_USAGE, CI_RUN_USAGE, RUN_USAGE] {
            assert!(
                usage.starts_with("no command given. Usage: locus "),
                "{usage}"
            );
            assert!(usage.contains("(example: locus "), "{usage}");
        }
    }

    #[test]
    fn registry_errors_name_the_fixing_command() {
        assert!(NO_INDEXES.contains("`locus adapter registry index add <HTTPS URL>`"));
        assert!(NO_TRUST_KEYS.contains("`locus adapter trust add`"));
        for (msg, cmd) in [
            (INSTALL_DECLINED, "`locus adapter install <id>`"),
            (REMOVAL_DECLINED, "`locus adapter uninstall <id>`"),
            (ALIAS_ABORTED, "`locus binding add`"),
            (WRITE_ABORTED, "`locus binding add`"),
        ] {
            assert!(msg.contains(cmd), "{msg}");
        }
    }

    #[test]
    fn pin_check_failure_says_nothing_ran_and_how_to_recover() {
        let msg = pin_check_failed_message(&["a".into(), "b".into()]);
        assert!(
            msg.starts_with("pin check failed before exec (a, b)"),
            "{msg}"
        );
        assert!(msg.contains("nothing was run"), "{msg}");
        assert!(msg.contains("`locus enter <alias>`"), "{msg}");
    }

    #[test]
    fn session_not_ready_names_whoami_and_enter() {
        let msg = verify_session_exit(false).unwrap_err().to_string();
        assert!(
            msg.contains("`locus whoami`") && msg.contains("`locus enter <alias>`"),
            "{msg}"
        );
    }
}

#[cfg(test)]
mod stale_pin_fallback_tests {
    use super::*;

    #[test]
    fn dead_broker_error_mentioning_force_still_gets_enter_first_hint() {
        let err = anyhow::Error::new(locus_core::LocusError::AuthorityAnchorUnavailable(
            "previous advice mentioned locus leave --force".into(),
        ));
        let message = format!(
            "{:#}",
            stale_pin_recovery_fallback_with_alias(err, || Some("personal".into()))
        );
        let hint = message.split_once(RECOVERY_HINT_PREFIX).unwrap().1;
        assert!(
            hint.find("locus enter personal").unwrap() < hint.find("locus leave --force").unwrap()
        );
        assert!(hint.contains("If enter refuses an invalid or unreadable pin"));
    }

    #[test]
    fn expired_pin_gets_force_first_hint_even_if_error_mentions_force() {
        let err = anyhow::Error::new(locus_core::LocusError::SessionExpired("yesterday".into()));
        let message = format!(
            "{:#}",
            stale_pin_recovery_fallback_with_alias(err, || Some("personal".into()))
        );
        let hint = message.split_once(RECOVERY_HINT_PREFIX).unwrap().1;
        assert!(
            hint.find("locus leave --force").unwrap() < hint.find("locus enter personal").unwrap()
        );
    }

    #[test]
    fn existing_hint_is_not_duplicated() {
        let err = anyhow::Error::new(locus_core::LocusError::AuthorityAnchorMismatch)
            .context(format!("{RECOVERY_HINT_PREFIX}already supplied"));
        let message = format!(
            "{:#}",
            stale_pin_recovery_fallback_with_alias(err, || panic!("hint already present"))
        );
        assert_eq!(message.matches(RECOVERY_HINT_PREFIX).count(), 1);
    }
}

/// Alias of the active session file, for recovery hints only (never trusted
/// for authority; the recipe builder drops anything not alias-shaped).
fn active_alias_hint(s: &Store) -> Option<String> {
    Some(s.active_session().ok().flatten()?.binding_alias)
}

/// Re-pin suggestion after `locus leave`: name the binding just left (a
/// hard-coded sample alias pointed at a binding the operator may not have).
fn repin_hint(left: Option<&str>) -> String {
    match left {
        Some(alias) => format!("locus enter {alias}  or  locus enter <alias>"),
        None => "locus enter <alias>  (aliases: locus binding list)".to_string(),
    }
}

fn cmd_leave(force: bool, no_verifier: bool, json: bool, dry_run: bool) -> Result<()> {
    if dry_run {
        return plans::plan_leave(force, json);
    }
    if force {
        return cmd_leave_force(no_verifier, json);
    }
    require_local_control_boundary("locus leave").map_err(wedged_session_recovery)?;
    let s = store()?;
    match s
        .leave()
        .map_err(|e| wedged_session_recovery(anyhow::Error::new(e)))?
    {
        None => {
            if json {
                println!("{}", serde_json::json!({ "left": false }));
            } else {
                println!("{} no active pin — already clear", "->".dimmed());
                println!("   re-pin: {}", repin_hint(None).cyan());
            }
        }
        Some(session) => {
            let expired = session.is_expired();
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "left": true,
                        "binding": session.binding_alias,
                        "tenant": session.tenant,
                        "session_id": session.session_id,
                        "expired": expired,
                    })
                );
            } else {
                if expired {
                    println!(
                        "{} pin had already expired at {}; cleared it",
                        "note:".yellow().bold(),
                        session.expires_at.to_rfc3339()
                    );
                }
                println!(
                    "{} left {} ({})",
                    "ok".green().bold(),
                    session.binding_alias.cyan().bold(),
                    session.session_id.dimmed()
                );
                println!(
                    "   identity cleared — no residual pin  {}",
                    "[locus:leave]".dimmed()
                );
                println!(
                    "   re-pin: {}",
                    repin_hint(Some(&session.binding_alias)).cyan()
                );
            }
        }
    }
    Ok(())
}

/// `locus renew`: extend the live pin within policy bounds.
fn cmd_renew(json: bool, dry_run: bool) -> Result<()> {
    if dry_run {
        return plans::plan_renew(json);
    }
    let s = store()?;
    let out = s.renew_active()?;
    let session = &out.session;
    if json {
        println!(
            "{}",
            serde_json::json!({
                "renewed": true,
                "binding": session.binding_alias,
                "tenant": session.tenant,
                "session_id": session.session_id,
                "pinned_at": session.pinned_at.to_rfc3339(),
                "previous_expires_at": out.previous_expires_at.to_rfc3339(),
                "expires_at": session.expires_at.to_rfc3339(),
                "expires_in_secs": session.expires_in_secs(),
                "lifetime_ends_at": out.lifetime_ends_at.to_rfc3339(),
                "capped_by": out.capped_by,
            })
        );
        return Ok(());
    }
    println!(
        "{} renewed {} ({})",
        "ok".green().bold(),
        session.binding_alias.cyan().bold(),
        session.session_id.dimmed()
    );
    println!(
        "   expires  {}  (was {}, capped by {})",
        session.expires_at.to_rfc3339(),
        out.previous_expires_at.to_rfc3339(),
        out.capped_by
    );
    println!(
        "   lifetime ends {}  (then a human `locus enter {}` is required)",
        out.lifetime_ends_at.to_rfc3339(),
        session.binding_alias
    );
    Ok(())
}

/// `locus leave --force` — tear down a wedged active session.
///
/// Deliberately skips [`require_local_control_boundary`] (which re-validates
/// the possibly-wedged session and would fail closed); the control capability
/// is still required and authenticated inside [`Store::force_leave`].
fn cmd_leave_force(no_verifier: bool, json: bool) -> Result<()> {
    let s = store()?;
    let reason = if no_verifier {
        "operator forced leave (locus leave --force --no-verifier)"
    } else {
        "operator forced leave (locus leave --force)"
    };
    let outcome = s.force_leave(reason, no_verifier)?;
    if json {
        println!(
            "{}",
            serde_json::json!({
                "left": outcome.cleared,
                "forced": true,
                "binding": outcome.binding_alias,
                "session_id": outcome.session_id,
                "diagnosis": outcome.diagnosis,
            })
        );
    } else if !outcome.cleared {
        println!("{} no active pin — already clear", "->".dimmed());
        println!("   re-pin: {}", repin_hint(None).cyan());
    } else {
        println!(
            "{} force-cleared active session{}{}",
            "ok".green().bold(),
            outcome
                .binding_alias
                .as_deref()
                .map(|a| format!(" for {}", a.cyan().bold()))
                .unwrap_or_default(),
            outcome
                .session_id
                .as_deref()
                .map(|id| format!(" ({})", id.dimmed()))
                .unwrap_or_default(),
        );
        if !outcome.diagnosis.is_empty() {
            println!(
                "   wedge diagnosis: {}  {}",
                outcome.diagnosis.join(", ").yellow(),
                "[locus:force_leave]".dimmed()
            );
        }
        println!(
            "   session state deleted — nothing minted; audit: {}",
            "session.force_leave".dimmed()
        );
        println!(
            "   re-pin: {}",
            repin_hint(outcome.binding_alias.as_deref()).cyan()
        );
    }
    Ok(())
}

/// Graph passphrase: `LOCUS_GRAPH_PASSPHRASE`, else a prompt only when interactive.
/// Never prompts when stdin is not a terminal, under `--json`, or with
/// `LOCUS_NON_INTERACTIVE` set.
///
/// `verb` is the command line the fix names, so an import failure never tells
/// the operator to run an export.
fn graph_passphrase(json: bool, verb: &str) -> Result<impl std::ops::Deref<Target = String>> {
    let in_env = env::var_os(locus_core::GRAPH_PASSPHRASE_ENV).is_some_and(|v| !v.is_empty());
    if !in_env && !dry_run::interactive(json) {
        bail!(
            "cannot encrypt or decrypt binding graph: {} is not set and prompting is disabled (non-interactive) — \
             run interactively in a terminal, or set it before running: `{}=\"<passphrase>\" locus {verb}`",
            locus_core::GRAPH_PASSPHRASE_ENV,
            locus_core::GRAPH_PASSPHRASE_ENV
        );
    }
    resolve_passphrase().context("graph passphrase")
}

fn cmd_graph(sub: GraphCmd, json: bool, dry_run: bool) -> Result<()> {
    if dry_run && !matches!(sub, GraphCmd::List) {
        return plans::plan_graph(sub, json);
    }
    let s = store()?;
    match sub {
        GraphCmd::List => {
            let entries = s.graph_list()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else if entries.is_empty() {
                println!("{} graph empty — add bindings first", "->".dimmed());
                println!("   {}", "locus binding add …".cyan());
            } else {
                println!(
                    "{} local graph surface (CredentialRefs only, no secrets)",
                    "graph".cyan().bold()
                );
                for e in &entries {
                    match e.kind.as_str() {
                        "binding" => {
                            let prov = e.providers.join(", ");
                            let sources = e
                                .credentials
                                .iter()
                                .map(|c| c.source.as_str())
                                .collect::<Vec<_>>()
                                .join(", ");
                            println!(
                                "  {} {}  tenant={}  providers=[{}]  credential_sources=[{}]",
                                "binding".green(),
                                e.name.bold(),
                                e.tenant.as_deref().unwrap_or("-"),
                                prov,
                                sources.dimmed()
                            );
                        }
                        "workspace" => {
                            let allow = e.allowed_bindings.join(", ");
                            println!(
                                "  {} {}  default={}  allow=[{}]",
                                "workspace".yellow(),
                                e.name.bold(),
                                e.default_binding.as_deref().unwrap_or("-"),
                                allow
                            );
                        }
                        other => {
                            println!("  {other} {}", e.name);
                        }
                    }
                }
                println!();
                println!(
                    "   export: {}  import: {}",
                    "locus graph export --out team.locusgraph".cyan(),
                    "locus graph import team.locusgraph".cyan()
                );
            }
            Ok(())
        }
        GraphCmd::Export { bindings, out } => {
            let passphrase = graph_passphrase(json, "graph export --out <file>")?;
            let out_path = out.unwrap_or_else(|| PathBuf::from(default_export_filename()));
            let aliases = bindings.as_deref();
            let result = s
                .graph_export(aliases, &out_path, passphrase.as_str())
                .context("graph export")?;
            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                println!(
                    "{} exported {} binding(s), {} workspace(s)",
                    "ok".green().bold(),
                    result.binding_aliases.len(),
                    result.workspace_names.len()
                );
                println!("   {}", result.path.cyan());
                println!(
                    "   bindings: {}",
                    result.binding_aliases.join(", ").dimmed()
                );
                if !result.workspace_names.is_empty() {
                    println!(
                        "   workspaces: {}",
                        result.workspace_names.join(", ").dimmed()
                    );
                }
                println!(
                    "   {}",
                    "secrets not included — importers must wire Phantom / env refs".dimmed()
                );
            }
            Ok(())
        }
        GraphCmd::Import { path, force } => {
            let passphrase = graph_passphrase(json, "graph import <file>")?;
            let result = s
                .graph_import(&path, passphrase.as_str(), force)
                .context("graph import")?;
            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                println!(
                    "{} imported {} binding(s), {} workspace(s)",
                    "ok".green().bold(),
                    result.bindings_imported.len(),
                    result.workspaces_imported.len()
                );
                if !result.bindings_imported.is_empty() {
                    println!(
                        "   bindings: {}",
                        result.bindings_imported.join(", ").cyan()
                    );
                }
                if !result.bindings_skipped.is_empty() {
                    println!(
                        "   skipped (exists, use --force): {}",
                        result.bindings_skipped.join(", ").yellow()
                    );
                }
                if !result.workspaces_imported.is_empty() {
                    println!(
                        "   workspaces: {}",
                        result.workspaces_imported.join(", ").cyan()
                    );
                }
                if !result.workspaces_skipped.is_empty() {
                    println!(
                        "   workspaces skipped: {}",
                        result.workspaces_skipped.join(", ").yellow()
                    );
                }
                println!(
                    "   {}",
                    "configure explicit env:VAR references before supervised execution; phm: resolution is unsupported".dimmed()
                );
            }
            Ok(())
        }
    }
}

fn cmd_engagement(sub: EngagementCmd, json: bool, dry_run: bool) -> Result<()> {
    if dry_run {
        return plans::plan_engagement(sub, json);
    }
    let s = store()?;
    match sub {
        EngagementCmd::Init {
            alias,
            tenant,
            workspace,
            no_readme,
            force,
        } => {
            let result =
                s.engagement_init(&alias, &tenant, &cwd(), workspace, !no_readme, force)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "alias": result.alias,
                        "tenant": result.tenant,
                        "binding_path": result.binding_path.display().to_string(),
                        "workspace_path": result.workspace_path.as_ref().map(|p| p.display().to_string()),
                        "readme_path": result.readme_path.as_ref().map(|p| p.display().to_string()),
                        "credentials": result.credentials,
                    })
                );
            } else {
                println!(
                    "{} engagement {} ({})",
                    "ok".green().bold(),
                    result.alias.cyan().bold(),
                    result.tenant.yellow()
                );
                println!("   binding   {}", result.binding_path.display());
                if let Some(wp) = &result.workspace_path {
                    println!("   workspace {}", wp.display());
                }
                if let Some(rp) = &result.readme_path {
                    println!("   readme    {}", rp.display());
                }
                println!("   credentials  locators retained only in the binding file");
                println!();
                println!("next:");
                println!(
                    "  edit scopes in {}",
                    result.binding_path.display().to_string().dimmed()
                );
                println!("  {}", format!("locus enter {}", result.alias).cyan());
                println!("  {}", "locus whoami".dimmed());
            }
            Ok(())
        }
        EngagementCmd::Close { alias, archive } => {
            let result = s.engagement_close(&alias, archive)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                println!(
                    "{} closed {} ({})",
                    "ok".green().bold(),
                    result.alias.cyan().bold(),
                    result.tenant.yellow()
                );
                println!("   closed_at {}", result.closed_at.dimmed());
                if result.left_session {
                    println!("   pin       left active session for this binding");
                }
                if let Some(ap) = &result.archive_path {
                    println!("   archive   {ap}");
                }
                println!();
                println!(
                    "{}",
                    "checklist (manual — Locus does not delete vault secrets):".bold()
                );
                for (i, item) in result.checklist.iter().enumerate() {
                    println!("   {}. {item}", i + 1);
                }
            }
            Ok(())
        }
    }
}

fn cmd_whoami(json: bool) -> Result<()> {
    let s = store()?;
    // Drift check (may freeze) + whoami in one pass over the pin.
    let w = match s.check_pin() {
        Ok(Some(pin)) => pin.whoami,
        Ok(None) => Err(locus_core::LocusError::NotPinned),
        Err(e) => Err(e),
    }
    .map_err(|e| {
        let alias = active_alias_hint(&s);
        wedged_session_recovery_for(anyhow::Error::new(e), alias.as_deref())
    })?;
    if json {
        return json_out::print(json_out::WHOAMI, &w);
    }
    println!(
        "{} {}  tenant={}  session={}",
        "locus".magenta().bold(),
        w.binding_alias.cyan().bold(),
        w.tenant.yellow(),
        w.session_id.dimmed()
    );
    if let Some(p) = &w.principal {
        println!("  principal {}", p);
    }
    println!(
        "  expires   {}  {}",
        w.expires_at,
        format!(
            "(in {})",
            human_dur(chrono::Duration::seconds(w.expires_in_secs))
        )
        .dimmed()
    );
    if w.expires_in_secs > 0 && w.expires_in_secs < 300 {
        println!(
            "            {}",
            format!(
                "expiring soon — re-pin: locus enter {} --ttl 2h",
                w.binding_alias
            )
            .yellow()
        );
    }
    println!(
        "  seal      {}",
        if w.seal_ok { "ok".green() } else { "BAD".red() }
    );
    if w.frozen {
        println!(
            "  frozen    {}  reason={}",
            "YES".red().bold(),
            w.frozen_reason.as_deref().unwrap_or("re-pin")
        );
        println!(
            "            {}",
            format!(
                "session_frozen: re-pin — run `locus enter {}`; if enter refuses, `locus leave --force` first",
                w.binding_alias
            )
            .yellow()
        );
    }
    if w.mode == "namespaced" || !w.namespaces.is_empty() {
        let mut all = vec![w.binding_alias.clone()];
        all.extend(w.namespaces.iter().cloned());
        println!(
            "  mode      {}  namespaces={}",
            "namespaced".yellow(),
            all.join(",")
        );
    }
    println!("  providers");
    for p in &w.providers {
        let mut bits = vec![format!("account={}", p.account)];
        if let Some(r) = &p.project_ref {
            bits.push(format!("project_ref={r}"));
        }
        if let Some(t) = &p.team_id {
            bits.push(format!("team_id={t}"));
        }
        if let Some(a) = &p.account_id {
            bits.push(format!("account_id={a}"));
        }
        if let Some(true) = p.read_only {
            bits.push("read_only".into());
        }
        if !p.orgs.is_empty() {
            bits.push(format!("orgs={}", p.orgs.join(",")));
        }
        println!(
            "    {}  {}  {}",
            p.provider.cyan(),
            bits.join("  ").dimmed(),
            format!("credential={}", p.credential.source).dimmed()
        );
    }
    Ok(())
}

/// `locus status` turns the pin's expiry line yellow below this many seconds.
const PIN_EXPIRY_WARN_SECS: i64 = 15 * 60;

/// Human form of a pin's remaining lifetime: `in 2h 05m`, `in 4m`, `now`.
fn pin_time_left(secs: i64) -> String {
    if secs <= 0 {
        return "now (expired)".into();
    }
    let (h, m) = (secs / 3600, (secs % 3600) / 60);
    match (h, m) {
        (0, 0) => "in under a minute".into(),
        (0, m) => format!("in {m}m"),
        (h, m) => format!("in {h}h {m:02}m"),
    }
}

/// Outcome of the verification `locus status` shares with `locus whoami`.
#[derive(Debug, Default)]
struct StatusPinCheck {
    /// Pin may be reported as usable (verified, or unverifiable only for
    /// lack of a control capability in this shell).
    usable: bool,
    /// The session authority anchor was actually checked and accepted.
    verified: bool,
    /// Why the pin is unusable or unverified (never secret-bearing).
    error: Option<String>,
    /// Operator remedy for `error`.
    recovery: Option<String>,
}

/// Run the checks `locus whoami` runs (seal + session authority anchor +
/// binding), so `status` never reports ok on a pin whoami refuses, e.g. one
/// whose broker died with the shell that pinned. A missing control
/// capability is the one gap that is reported as unverified rather than
/// invalid, matching `agent report`'s `status_oneline`.
fn status_pin_check(
    session: &Session,
    seal_ok: bool,
    whoami: locus_core::Result<locus_core::Whoami>,
) -> StatusPinCheck {
    use locus_core::recovery::{is_stale_pin_error, stale_pin_recovery};
    let alias = Some(session.binding_alias.as_str());
    if !seal_ok {
        return StatusPinCheck {
            error: Some(locus_core::LocusError::InvalidSeal.to_string()),
            recovery: Some(stale_pin_recovery(alias)),
            ..Default::default()
        };
    }
    match whoami {
        Ok(_) => StatusPinCheck {
            usable: true,
            verified: true,
            ..Default::default()
        },
        Err(locus_core::LocusError::ExecutorAuthorityUnavailable(_)) => StatusPinCheck {
            usable: true,
            verified: false,
            error: Some(
                "authority anchor not checked: no LOCUS_CONTROL_CAPABILITY in this shell".into(),
            ),
            recovery: Some(locus_core::recovery::hook_eval_command(
                locus_core::recovery::hook_shell(env::var("SHELL").ok().as_deref()),
            )),
        },
        Err(e) => StatusPinCheck {
            recovery: is_stale_pin_error(&e)
                .then(|| locus_core::recovery::recovery_for_error(&e, alias)),
            error: Some(e.to_string()),
            ..Default::default()
        },
    }
}

/// Refuse a child command that starts with `-`. clap hands everything from
/// the first unknown option onward to the trailing command, so a mistyped or
/// unsupported option (`locus exec --binding acme -- cmd`,
/// `locus run -b x --strict-cred -- cmd`) used to mint a session, write an
/// audit event and then fail to spawn `--binding` (exit 127). No executable
/// name starts with `-`, so nothing legitimate is refused.
fn reject_option_as_command(command: &str, args: &[String]) -> Result<()> {
    let Some(first) = args.first().filter(|a| a.starts_with('-')) else {
        return Ok(());
    };
    let hint = if command == "exec" && (first == "--binding" || first == "-b") {
        " `locus exec` always runs as the pinned binding; for another binding use \
         `locus run --binding <alias> -- <command>`."
            .to_string()
    } else {
        format!(" Check the spelling against `locus {command} --help`; options go before `--`.")
    };
    bail!("`{first}` is not a `locus {command}` option, and a command cannot start with `-`; nothing ran.{hint}");
}

/// Alias as shown in an `--expect` refusal: binding-alias characters only.
fn expect_label(alias: &str) -> String {
    if locus_core::recovery::is_plain_alias(alias) {
        alias.to_string()
    } else {
        "<invalid alias>".to_string()
    }
}

/// `locus exec --expect <alias>`: refuse unless the pinned binding is
/// `expected`. Runs after pin resolution and before any spawn, so the child
/// never starts on refusal. Only refuses, never widens access, and the text
/// names aliases only (never credential references).
fn check_expected_alias(s: &Store, pinned: Option<&str>, expected: &str) -> Result<()> {
    if pinned == Some(expected) {
        return Ok(());
    }
    let want = expect_label(expected);
    if let Ok(cwd) = std::env::current_dir() {
        let pinned_label = pinned.map(expect_label);
        locus_core::pin_history::record(
            s.home(),
            "pin_mismatch",
            pinned_label.as_deref(),
            Some(&want),
            &cwd,
        );
    }
    let mut msg = match pinned {
        Some(p) => format!(
            "pin_mismatch: expected binding '{want}' but '{}' is pinned; nothing was run. Run: locus enter {want}",
            expect_label(p)
        ),
        None => format!(
            "pin_mismatch: expected binding '{want}' but no binding is pinned; nothing was run. Run: locus enter {want}"
        ),
    };
    if let Ok(list) = s.list_bindings() {
        let aliases: Vec<String> = list.into_iter().map(|b| b.alias).collect();
        if !aliases.iter().any(|a| a == expected) {
            msg.push_str(&format!(
                " ('{want}' is not a known binding; known aliases: {})",
                aliases.join(", ")
            ));
            if let Some(best) = locus_core::nearest_alias(expected, &aliases) {
                msg.push_str(&format!("; did you mean `{best}`?"));
            }
        }
    }
    bail!(msg)
}

/// Process start, set only when `LOCUS_EXEC_TRACE` is present.
static EXEC_TRACE_ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Stderr phase timings for `locus exec`. Off unless `LOCUS_EXEC_TRACE` is set.
struct ExecTrace {
    enabled: bool,
    origin: std::time::Instant,
    last: std::time::Instant,
}

impl ExecTrace {
    fn new() -> Self {
        let enabled = std::env::var_os("LOCUS_EXEC_TRACE").is_some();
        let now = std::time::Instant::now();
        let origin = EXEC_TRACE_ORIGIN.get().copied().unwrap_or(now);
        Self {
            enabled,
            origin,
            last: origin,
        }
    }

    fn mark(&mut self, name: &str) {
        if !self.enabled {
            return;
        }
        let now = std::time::Instant::now();
        eprintln!(
            "locus_exec_phase {name} {:.3}",
            (now - self.last).as_secs_f64() * 1e3
        );
        self.last = now;
        if name == "audit" {
            eprintln!(
                "locus_exec_phase total {:.3}",
                (now - self.origin).as_secs_f64() * 1e3
            );
        }
    }
}

/// Stop `locus exec` before secret resolution when the drift check is not a
/// healthy pin. A frozen session keeps its existing error. Any other failure,
/// including a broker re-check that declined to freeze, is named here.
const EXEC_USAGE: &str =
    "no command given. Usage: locus exec -- <command> [args...]  (example: locus exec -- env)";
const CI_RUN_USAGE: &str = "no command given. Usage: locus ci run -b <alias> -- <command> [args...]  (example: locus ci run -b personal -- env)";
const RUN_USAGE: &str = "no command given. Usage: locus run -b <alias> -- <command> [args...]  (example: locus run -b personal -- env)";
const NO_INDEXES: &str =
    "no community indexes configured; add one with `locus adapter registry index add <HTTPS URL>`";
const INSTALL_DECLINED: &str = "installation declined; nothing was installed — re-run `locus adapter install <id>` to review again, or add `--yes` once you have read the command, args and sandbox policy";
const REMOVAL_DECLINED: &str = "removal declined; the adapter is still installed — re-run `locus adapter uninstall <id>` and answer y, or pass `--yes` to remove it";
const ALIAS_ABORTED: &str = "aborted — nothing written; re-run `locus binding add` and answer y to keep this alias, or choose a different alias";
const WRITE_ABORTED: &str = "aborted — nothing written; re-run `locus binding add` and answer y to write it (`--force` replaces an existing binding)";
const NO_TRUST_KEYS: &str = "install requires explicit trusted publisher trust keys and none is configured; add one with `locus adapter trust add` after verifying it out of band";

fn pin_check_failed_message(issues: &[String]) -> String {
    format!(
        "pin check failed before exec ({}); nothing was run. Run `locus status` to inspect the pin, then `locus enter <alias>` to re-pin",
        issues.join(", ")
    )
}

fn session_frozen_message(alias: &str, issues: &[String]) -> String {
    let safe = locus_core::recovery::alias_or_placeholder(alias);
    format!(
        "session_frozen: binding drifted under the active pin ({}); nothing was run — \
         review the binding with `locus binding show {safe}`, then re-pin with `locus enter {safe}`",
        issues.join(", ")
    )
}

fn delegated_resolve_refused(command: &str) -> anyhow::Error {
    anyhow!(
        "locus {command} cannot resolve credentials inside a delegated session: child or explicit `LOCUS_SESSION_ID` sessions cannot widen credential access — \
         re-run with `--no-resolve`, or run from an operator shell after `unset LOCUS_SESSION_ID`"
    )
}

/// A delegated session is bound to one binding and cannot select another.
fn delegated_binding_refused(command: &str, requested: &str, bound: &str) -> anyhow::Error {
    let bound = locus_core::recovery::alias_or_placeholder(bound);
    anyhow!(
        "locus {command} cannot select binding `{}`: this delegated session (child or explicit `LOCUS_SESSION_ID`) is bound to `{bound}` and cannot switch bindings — \
         re-run with `locus {command} -b {bound} -- <command>`, or run from an operator shell after `unset LOCUS_SESSION_ID`",
        locus_core::recovery::alias_or_placeholder(requested)
    )
}

/// `--force` / `--share-pin` would widen a delegated session's authority.
fn delegated_flag_refused(command: &str, flag: &str) -> anyhow::Error {
    anyhow!(
        "locus {command} {flag} is unavailable inside a delegated session: child or explicit `LOCUS_SESSION_ID` sessions cannot widen their own authority — \
         re-run without `{flag}`, or run from an operator shell after `unset LOCUS_SESSION_ID`"
    )
}

fn strict_creds_refused(alias: &str, cred_lines: &[String]) -> anyhow::Error {
    let safe = locus_core::recovery::alias_or_placeholder(alias);
    anyhow!(
        "credential resolve failed (--strict-creds): {} — child did not start; \
         export the referenced `env:VAR` credential(s) (inspect with `locus binding show {safe}` and `locus doctor`), \
         or re-run with `--no-resolve` when credentials are not needed",
        cred_lines.join("; ")
    )
}

fn refuse_exec_drift(drift: &locus_core::RuntimeDrift, alias: &str) -> Result<()> {
    if drift.frozen {
        bail!("{}", session_frozen_message(alias, &drift.issues));
    }
    if !drift.ok {
        bail!("{}", pin_check_failed_message(&drift.issues));
    }
    Ok(())
}

#[cfg(test)]
mod exec_drift_gate {
    use super::refuse_exec_drift;

    fn unfrozen_broker_refusal() -> locus_core::RuntimeDrift {
        serde_json::from_value(serde_json::json!({
            "pinned": true,
            "seal_ok": true,
            "authority_anchor_ok": false,
            "backing_ok": true,
            "binding_present": true,
            "binding_id_match": true,
            "tenant_match": true,
            "providers_match": false,
            "frozen": false,
            "expired": false,
            "providers": [],
            "issues": ["providers_drift", "authority_anchor_unavailable"],
            "ok": false
        }))
        .unwrap()
    }

    #[test]
    fn broker_recheck_failure_is_refused_before_exec() {
        let err = refuse_exec_drift(&unfrozen_broker_refusal(), "personal").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("pin check failed before exec"));
        assert!(msg.contains("providers_drift"));
        assert!(msg.contains("authority_anchor_unavailable"));
        assert!(!msg.contains("session_frozen"));
    }
}

/// Delegated or exact-session exec: no credential resolution, one child.
fn exec_delegated(
    s: &Store,
    resolved: &ResolvedSession,
    args: &[String],
    resolve_secrets: bool,
    expect: Option<&str>,
) -> Result<()> {
    let session = &resolved.session;
    if let Some(want) = expect {
        check_expected_alias(s, Some(&session.binding_alias), want)?;
    }
    if resolve_secrets {
        return Err(delegated_resolve_refused("exec"));
    }
    let binding = s.load_binding(&session.binding_alias)?;
    run_exact_session_child(
        s,
        resolved,
        &binding,
        args,
        ChildLaunchSurface::Exec,
        "session.exec.delegated",
    )
}

fn cmd_exec(
    cmd: Vec<String>,
    resolve_secrets: bool,
    strict_creds: bool,
    expect: Option<&str>,
    for_cli: Option<&str>,
) -> Result<()> {
    if cmd.is_empty() {
        bail!("{EXEC_USAGE}");
    }
    // Allow `locus exec -- foo` style; clap already collected trailing
    let mut args = cmd;
    if args.first().map(|s| s.as_str()) == Some("--") {
        args.remove(0);
    }
    if args.is_empty() {
        bail!("{EXEC_USAGE}");
    }
    reject_option_as_command("exec", &args)?;

    let mut trace = ExecTrace::new();
    trace.mark("args");

    let s = store()?;
    trace.mark("store_open");
    // An explicit session id is the delegated gate. It verifies the seal and
    // the broker once, and it refuses before --expect when that check fails.
    if locus_core::explicit_session_selected() {
        if let Some(resolved) = delegated_child_session(&s)? {
            return exec_delegated(&s, &resolved, &args, resolve_secrets, expect);
        }
    }
    let resolved = match s.require_active_resolved() {
        Ok(resolved) => resolved,
        Err(e) => {
            // Missing pin: --expect runs, then the usual "need active pin".
            // A pin file that fails the seal or the broker matches
            // `delegated_child_session`: the error is the authority failure,
            // and --expect does not run.
            if !locus_core::explicit_session_selected() && s.active_session()?.is_none() {
                if let Some(want) = expect {
                    check_expected_alias(&s, None, want)?;
                }
                // The store's "no active pin" text already names
                // `locus enter <alias>`; a context prefix would repeat it.
                return Err(wedged_session_recovery(anyhow::Error::new(e)));
            } else if !locus_core::explicit_session_selected() {
                return Err(e).context("verify selected session authority");
            }
            let recovery = wedged_session_recovery(anyhow::Error::new(e));
            // A plain "no pin" already says what to do; only prefix the other
            // refusals, which would otherwise read as a bare seal/broker error.
            return Err(match recovery.downcast_ref::<locus_core::LocusError>() {
                Some(locus_core::LocusError::NotPinned) => recovery,
                _ => recovery.context("need active pin for exec"),
            });
        }
    };
    trace.mark("pin_seal_broker");
    if resolved.session.is_delegated() {
        return exec_delegated(&s, &resolved, &args, resolve_secrets, expect);
    }
    if let Some(want) = expect {
        check_expected_alias(&s, Some(&resolved.session.binding_alias), want)?;
    }
    let binding = s.load_binding(&resolved.session.binding_alias)?;
    let route = for_cli
        .map(|cli| locus_core::adapters::CliRoute::resolve(&binding, cli, &args[0]))
        .transpose()?;
    let child_binding = route.as_ref().map_or(&binding, |route| route.binding());
    preflight_child_launch(child_binding, resolve_secrets, ChildLaunchSurface::Exec)?;
    trace.mark("binding_preflight");

    // Local drift against the binding just loaded. The seal and the broker
    // generation were checked in `require_active_resolved`. Freeze re-checks
    // the broker before it writes.
    let drift = s
        .check_drift_and_freeze_fresh(&resolved, &binding)
        .map_err(|e| wedged_session_recovery(anyhow::Error::new(e)))?;
    // Frozen is the drift write. A broker re-check that refuses to freeze
    // leaves `ok` false and `frozen` false; stop here instead of continuing
    // to secret resolution and hoping the executor grant rejects the lease.
    refuse_exec_drift(&drift, &resolved.session.binding_alias)?;
    trace.mark("drift");
    let session = &resolved.session;
    // Per-launch config roots prevent a previous CLI login or config file in
    // this session from contributing a second identity to a selected route.
    let route_home = route
        .as_ref()
        .map(|_| {
            tempfile::Builder::new()
                .prefix("cli-")
                .tempdir_in(&session.worker_home)
        })
        .transpose()
        .context("create private routed CLI home")?;
    let mut iso = if let Some(home) = &route_home {
        let mut child_session = session.clone();
        child_session.worker_home = home.path().display().to_string();
        locus_core::isolation::build_routed_cli_env(
            &child_session,
            &binding,
            &child_binding.providers[0],
        )
    } else {
        isolated_child_env(&s, session, child_binding, resolve_secrets)
    };
    if let Some(route) = &route {
        route.prepare_env(&mut iso)?;
    }
    let cred_lines = cred_diag::describe_unresolved(child_binding, &iso.secrets_failed);
    if strict_creds && !iso.secrets_failed.is_empty() {
        return Err(strict_creds_refused(&child_binding.alias, &cred_lines));
    }
    trace.mark("scrub_resolve");
    let executor_capability = s.grant_executor_capability(session)?;
    trace.mark("executor_grant");

    let program = &args[0];
    eprintln!(
        "{} exec as {} ({}) — scrubbed {} ambient · resolved {} secret(s)",
        "->".dimmed(),
        session.binding_alias.cyan(),
        session.tenant.dimmed(),
        iso.scrubbed.len(),
        iso.secrets_resolved
    );
    warn_unresolved_credentials(&cred_lines);

    // Verify operator launch authority above, but do not let a single-provider
    // CLI use that authority to start workers for sibling providers.
    let spawned = run_isolated_child(
        program,
        &args[1..],
        &iso,
        route.is_none().then_some(executor_capability.as_str()),
    );
    trace.mark("spawn_wait");
    let (exit, spawn_error) = child_audit_fields(&spawned);
    s.audit_via_broker(
        "session.exec",
        &session.binding_alias,
        Some(serde_json::json!({
            "cmd": args,
            "exit": exit,
            "spawn_error": spawn_error,
            "secrets_resolved": iso.secrets_resolved,
            // names only — never values
            "secrets_failed": iso.secrets_failed,
            "routed_provider": route.as_ref().map(|route| route.provider_name()),
        })),
    )?;
    trace.mark("audit");
    // process::exit below does not run destructors.
    drop(route_home);
    finish_child_run(spawned)
}

fn cmd_ci(sub: CiCmd, json: bool, dry_run: bool) -> Result<()> {
    if dry_run {
        let (command, binding, ttl, force, resolve) = match sub {
            CiCmd::Mint {
                binding,
                ttl,
                force,
                resolve,
            } => ("locus ci mint", binding, ttl, force, resolve),
            CiCmd::Env {
                binding,
                ttl,
                force,
                resolve,
            } => ("locus ci env", binding, ttl, force, resolve),
            CiCmd::Run { .. } => unreachable!("ci run rejects --dry-run before dispatch"),
        };
        return plans::plan_ci_mint(command, &binding, &ttl, force, resolve, json);
    }
    match sub {
        CiCmd::Mint {
            binding,
            ttl,
            force,
            resolve,
        } => cmd_ci_mint(binding, ttl, force, resolve),
        CiCmd::Env {
            binding,
            ttl,
            force,
            resolve,
        } => cmd_ci_env(binding, ttl, force, resolve),
        CiCmd::Run {
            binding,
            ttl,
            force,
            no_resolve,
            strict_creds,
            cmd,
        } => cmd_ci_run(binding, ttl, force, !no_resolve, strict_creds, cmd),
    }
}

/// Mint a CI session and print identity JSON (primary contract for pipelines).
fn cmd_ci_mint(binding_alias: String, ttl: String, force: bool, resolve: bool) -> Result<()> {
    require_local_control_boundary("locus ci mint")?;
    let s = store()?;
    let ttl_dur = parse_mint_ttl(&ttl)?;
    let (session, path) = s
        .create_ci_session(&binding_alias, &cwd(), force, Some(ttl_dur))
        .map_err(|e| with_alias_suggestions(&s, e))
        .with_context(|| format!("mint CI session for `{binding_alias}`"))?;
    let binding = s.load_binding(&session.binding_alias)?;

    if resolve && !ci_secrets_allowed() {
        eprintln!(
            "{} --resolve ignored: set LOCUS_CI_ALLOW_SECRETS=1 to include secrets",
            "warn".yellow()
        );
    }
    let mut env_map = build_ci_env_map(&session, &binding, resolve);
    env_map.insert(
        locus_core::EXECUTOR_CAPABILITY_ENV.into(),
        s.grant_executor_capability(&session)?,
    );
    let secrets_in_output = resolve && ci_secrets_allowed();

    // Always emit JSON for mint (machine-first); `--json` is accepted for consistency.
    println!(
        "{}",
        json!({
            "session_id": session.session_id,
            "binding": session.binding_alias,
            "binding_id": session.binding_id,
            "tenant": session.tenant,
            "expires_at": session.expires_at.to_rfc3339(),
            "seal": session.seal,
            "path": path.display().to_string(),
            "worker_home": session.worker_home,
            "secrets_resolved": secrets_in_output,
            "env": env_map,
        })
    );
    Ok(())
}

/// Mint a CI session and print shell `export` lines (eval-friendly).
fn cmd_ci_env(binding_alias: String, ttl: String, force: bool, resolve: bool) -> Result<()> {
    require_local_control_boundary("locus ci env")?;
    let s = store()?;
    let ttl_dur = parse_mint_ttl(&ttl)?;
    let (session, _path) = s
        .create_ci_session(&binding_alias, &cwd(), force, Some(ttl_dur))
        .map_err(|e| with_alias_suggestions(&s, e))
        .with_context(|| format!("mint CI session for `{binding_alias}`"))?;
    let binding = s.load_binding(&session.binding_alias)?;

    if resolve && !ci_secrets_allowed() {
        eprintln!(
            "{} --resolve ignored: set LOCUS_CI_ALLOW_SECRETS=1 to include secrets",
            "warn".yellow()
        );
    }
    let mut env_map = build_ci_env_map(&session, &binding, resolve);
    env_map.insert(
        locus_core::EXECUTOR_CAPABILITY_ENV.into(),
        s.grant_executor_capability(&session)?,
    );
    for (k, v) in &env_map {
        // Shell-safe single-quoted export; escape embedded single quotes.
        let escaped = v.replace('\'', "'\\''");
        println!("export {k}='{escaped}'");
    }
    Ok(())
}

/// Mint temp CI session + exec command with isolated env, then leave session file.
fn cmd_ci_run(
    binding_alias: String,
    ttl: String,
    force: bool,
    resolve_secrets: bool,
    strict_creds: bool,
    cmd: Vec<String>,
) -> Result<()> {
    if cmd.is_empty() {
        bail!("{CI_RUN_USAGE}");
    }
    let mut args = cmd;
    if args.first().map(|s| s.as_str()) == Some("--") {
        args.remove(0);
    }
    if args.is_empty() {
        bail!("{CI_RUN_USAGE}");
    }
    reject_option_as_command("ci run", &args)?;
    // Same bounds as `locus enter --ttl`: a zero or negative TTL would mint an
    // already-expired session, and an over-long one would be capped silently.
    let ttl_dur = parse_mint_ttl(&ttl)?;

    let s = store()?;
    if let Some(resolved) = delegated_child_session(&s)? {
        let session = &resolved.session;
        if binding_alias != session.binding_alias && binding_alias != session.binding_id {
            return Err(delegated_binding_refused(
                "ci run",
                &binding_alias,
                &session.binding_alias,
            ));
        }
        if force {
            return Err(delegated_flag_refused("ci run", "--force"));
        }
        if resolve_secrets {
            return Err(delegated_resolve_refused("ci run"));
        }
        let binding = s.load_binding(&session.binding_alias)?;
        return run_exact_session_child(
            &s,
            &resolved,
            &binding,
            &args,
            ChildLaunchSurface::CiRun,
            "ci.run.delegated",
        );
    }
    let binding = s
        .load_binding(&binding_alias)
        .map_err(|e| with_alias_suggestions(&s, e))?;
    preflight_child_launch(&binding, resolve_secrets, ChildLaunchSurface::CiRun)?;

    // Snapshot parent pin (active.json / LOCUS_SESSION_ID) before mint.
    let parent_before = s.active_session()?;

    let (session, ci_path) = s
        .create_ci_session(&binding_alias, &cwd(), force, Some(ttl_dur))
        .with_context(|| format!("mint CI session for `{binding_alias}`"))?;

    // Parent pin must remain intact (create_ci_session never writes active.json
    // and does not set LOCUS_SESSION_ID in this process).
    let parent_after = s.active_session()?;
    match (&parent_before, &parent_after) {
        (None, None) => {}
        (Some(a), Some(b)) if a.session_id == b.session_id => {}
        _ => {
            let _ = s.cleanup_ci_session(&ci_path, &session);
            bail!("internal: ci session mutated global pin unexpectedly");
        }
    }

    // Child gets full isolated env (may resolve secrets for the command to work).
    let iso = isolated_child_env(&s, &session, &binding, resolve_secrets);
    let cred_lines = cred_diag::describe_unresolved(&binding, &iso.secrets_failed);
    if strict_creds && !iso.secrets_failed.is_empty() {
        let _ = s.cleanup_ci_session(&ci_path, &session);
        return Err(strict_creds_refused(&binding.alias, &cred_lines));
    }
    let executor_capability = s.grant_executor_capability(&session)?;

    let program = &args[0];
    eprintln!(
        "{} ci run as {} ({}) — ttl_until={} · scrubbed {} · resolved {} secret(s)",
        "->".dimmed(),
        session.binding_alias.cyan(),
        session.tenant.dimmed(),
        session.expires_at.to_rfc3339().dimmed(),
        iso.scrubbed.len(),
        iso.secrets_resolved
    );
    warn_unresolved_credentials(&cred_lines);

    let spawned = run_isolated_child(program, &args[1..], &iso, Some(&executor_capability));
    let (exit, spawn_error) = child_audit_fields(&spawned);
    s.audit_via_broker(
        "ci.run",
        &session.binding_alias,
        Some(serde_json::json!({
            "cmd": args,
            "exit": exit,
            "spawn_error": spawn_error,
            "session_id": session.session_id,
            "secrets_resolved": iso.secrets_resolved,
            "secrets_failed": iso.secrets_failed,
        })),
    )?;

    let _ = s.cleanup_ci_session(&ci_path, &session);

    finish_child_run(spawned)
}

/// One-shot temporary pin for a child command. Does not overwrite active.json
/// unless `--share-pin` is set.
fn cmd_run(
    binding_alias: String,
    share_pin: bool,
    cmd: Vec<String>,
    resolve_secrets: bool,
    strict_creds: bool,
    force: bool,
) -> Result<()> {
    if cmd.is_empty() {
        bail!("{RUN_USAGE}");
    }
    let mut args = cmd;
    if args.first().map(|s| s.as_str()) == Some("--") {
        args.remove(0);
    }
    if args.is_empty() {
        bail!("{RUN_USAGE}");
    }
    reject_option_as_command("run", &args)?;

    let s = store()?;
    if let Some(resolved) = delegated_child_session(&s)? {
        let session = &resolved.session;
        if binding_alias != session.binding_alias && binding_alias != session.binding_id {
            return Err(delegated_binding_refused(
                "run",
                &binding_alias,
                &session.binding_alias,
            ));
        }
        if force {
            return Err(delegated_flag_refused("run", "--force"));
        }
        if share_pin {
            return Err(delegated_flag_refused("run", "--share-pin"));
        }
        if resolve_secrets {
            return Err(delegated_resolve_refused("run"));
        }
        let binding = s.load_binding(&session.binding_alias)?;
        return run_exact_session_child(
            &s,
            &resolved,
            &binding,
            &args,
            ChildLaunchSurface::Run,
            "session.run.delegated",
        );
    }
    let binding = s
        .load_binding(&binding_alias)
        .map_err(|e| with_alias_suggestions(&s, e))?;
    preflight_child_launch(&binding, resolve_secrets, ChildLaunchSurface::Run)?;
    // Capture parent pin (if any) so we can prove it is unchanged after run
    // when share_pin is false.
    let parent_before = s.active_session()?;

    let suffix = format!("{}", std::process::id());
    let (session, run_path) = s
        .create_run_session(
            &binding_alias,
            &cwd(),
            Some("run".into()),
            force,
            share_pin,
            &suffix,
        )
        .with_context(|| format!("create run session for `{binding_alias}`"))?;

    if !share_pin {
        // Parent pin must remain intact
        let parent_after = s.active_session()?;
        match (&parent_before, &parent_after) {
            (None, None) => {}
            (Some(a), Some(b)) if a.session_id == b.session_id => {}
            _ => {
                // Should not happen — fail closed and cleanup
                let _ = s.cleanup_run_session(&run_path, &session);
                bail!("internal: run session mutated global pin unexpectedly");
            }
        }
    }

    let iso = isolated_child_env(&s, &session, &binding, resolve_secrets);
    let cred_lines = cred_diag::describe_unresolved(&binding, &iso.secrets_failed);
    if strict_creds && !iso.secrets_failed.is_empty() {
        let _ = s.cleanup_run_session(&run_path, &session);
        return Err(strict_creds_refused(&binding.alias, &cred_lines));
    }
    let executor_capability = s.grant_executor_capability(&session)?;

    // Ensure composite workers when upstream is present (best-effort for CLI run).
    // Child process gets LOCUS_* env; upstream MCP is primarily for locus-mcp.
    {
        use locus_core::CompositeWorkerManager;
        if binding.providers.iter().any(|p| p.has_upstream()) {
            let mut mgr = CompositeWorkerManager::new();
            if let Err(e) = mgr.ensure_binding(&session, &binding) {
                eprintln!(
                    "{} worker ensure (upstream) soft-failed: {e}",
                    "warn".yellow()
                );
            }
            // Drop tears down children after ensure probe; child cmd uses env only.
            drop(mgr);
        }
    }

    let program = &args[0];
    eprintln!(
        "{} run as {} ({}) — temporary={} · scrubbed {} · resolved {} secret(s)",
        "->".dimmed(),
        session.binding_alias.cyan(),
        session.tenant.dimmed(),
        if share_pin {
            "false(--share-pin)"
        } else {
            "true"
        },
        iso.scrubbed.len(),
        iso.secrets_resolved
    );
    warn_unresolved_credentials(&cred_lines);

    let spawned = run_isolated_child(program, &args[1..], &iso, Some(&executor_capability));
    let (exit, spawn_error) = child_audit_fields(&spawned);
    s.audit_via_broker(
        "session.run",
        &session.binding_alias,
        Some(serde_json::json!({
            "cmd": args,
            "exit": exit,
            "spawn_error": spawn_error,
            "share_pin": share_pin,
            "session_id": session.session_id,
            "secrets_resolved": iso.secrets_resolved,
            "secrets_failed": iso.secrets_failed,
        })),
    )?;

    // Cleanup temporary run session (and worker home) unless share_pin (active owns it).
    if !share_pin {
        let _ = s.cleanup_run_session(&run_path, &session);
    }

    finish_child_run(spawned)
}

/// Execute a credential-free child without minting or switching sessions.
/// This is the only raw-child path available to an agent-selected session.
fn run_exact_session_child(
    s: &Store,
    resolved: &ResolvedSession,
    binding: &Binding,
    args: &[String],
    surface: ChildLaunchSurface,
    audit_op: &str,
) -> Result<()> {
    let session = &resolved.session;
    preflight_child_launch(binding, false, surface)?;

    // `resolved` was seal-verified and broker-validated moments ago by the
    // caller's `require_active_resolved`; re-resolving the pin and paying the
    // broker round trip again here checked the same session twice.
    let drift = s.check_drift_and_freeze_fresh(resolved, binding)?;
    if !drift.ok {
        bail!(
            "delegated session is not healthy: {} — inspect with `locus status` or \
             `locus doctor`; a stale or drifted pin is re-pinned with `locus enter <alias>` \
             or re-minted with `locus ci mint -b <alias>`, and a missing executor authority \
             is fixed by launching under `locus exec` or `locus mcp --supervised`",
            drift.issues.join(", ")
        );
    }

    let iso = isolated_child_env(s, session, binding, false);
    if iso.secrets_resolved != 0 {
        bail!("internal: delegated no-resolve child resolved credentials");
    }
    let executor_capability = env::var(locus_core::EXECUTOR_CAPABILITY_ENV).map_err(|_| {
        anyhow!(
            "delegated child requires a supervised executor capability: {} is not set — \
             it is only exported by a supervised launch; run the command under `locus exec` \
             or launch the client with `locus mcp --supervised`",
            locus_core::EXECUTOR_CAPABILITY_ENV
        )
    })?;

    let program = &args[0];
    let spawned = run_isolated_child(program, &args[1..], &iso, Some(&executor_capability));
    let (exit, spawn_error) = child_audit_fields(&spawned);
    s.audit_via_broker(
        audit_op,
        &session.binding_alias,
        Some(json!({
            "cmd": args,
            "exit": exit,
            "spawn_error": spawn_error,
            "session_id": session.session_id,
            "secrets_resolved": 0,
            "exact_session": true,
        })),
    )?;
    finish_child_run(spawned)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChildLaunchSurface {
    Exec,
    Run,
    CiRun,
}

impl ChildLaunchSurface {
    const fn command_name(self) -> &'static str {
        match self {
            Self::Exec => "locus exec",
            Self::Run => "locus run",
            Self::CiRun => "locus ci run",
        }
    }
}

/// Central fail-closed guard for every user-command child launch.
///
/// Recipe defaults are expanded before classification so `--no-resolve`
/// cannot be bypassed by omitting `resolve_secrets` from a recipe declaration.
/// Callers must invoke this before environment construction, worker startup,
/// session creation/mutation, or requested child startup.
fn preflight_child_launch(
    binding: &Binding,
    resolve_secrets: bool,
    surface: ChildLaunchSurface,
) -> Result<()> {
    if resolve_secrets {
        locus_core::credential::ensure_binding_credential_resolution_supported(binding)
            .with_context(|| {
                format!(
                    "{} credential preflight failed before child or session effects",
                    surface.command_name()
                )
            })?;
        return Ok(());
    }
    let resolving_upstreams = credential_resolving_upstreams(binding).with_context(|| {
        format!(
            "inspect upstreams for {} --no-resolve",
            surface.command_name()
        )
    })?;
    if resolving_upstreams.is_empty() {
        return Ok(());
    }
    let safe_alias = locus_core::recovery::alias_or_placeholder(&binding.alias);
    bail!(
        "--no-resolve refused {} for binding `{safe_alias}`: credential-resolving upstream(s) declared for {}; no child or upstream worker was started and no session or credential effect occurred — either drop --no-resolve so the upstream can resolve its secrets, or remove resolve_secrets from that provider's upstream table (`locus binding show {safe_alias}` to inspect)",
        surface.command_name(),
        resolving_upstreams.join(", "),
    )
}

/// Providers whose upstream worker would independently resolve credentials.
fn credential_resolving_upstreams(binding: &Binding) -> Result<Vec<String>> {
    let mut providers = Vec::new();
    for provider in &binding.providers {
        let Some(upstream) = provider.upstream.as_ref().filter(|u| u.is_declared()) else {
            continue;
        };
        if upstream.expand()?.resolve_secrets {
            providers.push(provider.provider.clone());
        }
    }
    Ok(providers)
}

/// Supervised stdio launch: the env and executor capability a locus-mcp
/// child needs to serve the active pin's provider tools.
struct SupervisedMcpLaunch {
    session: Session,
    vars: Vec<(String, String)>,
    executor_capability: String,
}

/// Grant authority for a supervised locus-mcp child. Mirrors the checks of
/// `locus exec --no-resolve` (control boundary via the executor grant, drift
/// freeze, isolated env, no credential values in the child env) without the
/// `--no-resolve` upstream refusal: locus-mcp is the gate that owns upstream
/// workers, and their credentials resolve inside it per tools/call.
fn prepare_supervised_mcp(s: &Store) -> Result<SupervisedMcpLaunch> {
    // One resolve + seal verification + broker validation feeds the delegated
    // refusal, the pin requirement and the drift gate — the same session was
    // previously resolved and authority-checked three times per launch.
    let selected = locus_core::explicit_session_selected();
    let resolved = match s.require_active_resolved() {
        Ok(resolved) => resolved,
        Err(e) if !selected && s.active_session()?.is_none() => {
            return Err(wedged_session_recovery(anyhow::Error::new(e)))
                .context("need an active pin for a supervised MCP launch");
        }
        Err(e) => {
            return Err(wedged_session_recovery(anyhow::Error::new(e)))
                .context("verify selected session authority");
        }
    };
    let session = resolved.session.clone();
    if selected || session.is_delegated() {
        bail!(
            "supervised MCP launch refused: the selected session is delegated (`LOCUS_SESSION_ID` or child session), which cannot grant provider authority — \
             in an operator shell run `unset LOCUS_SESSION_ID && locus enter <alias>` and restart the MCP client"
        );
    }
    let binding = s.load_binding(&session.binding_alias)?;
    let drift = s
        .check_drift_and_freeze_fresh(&resolved, &binding)
        .map_err(|e| wedged_session_recovery(anyhow::Error::new(e)))?;
    if drift.frozen {
        bail!(
            "{}",
            session_frozen_message(&session.binding_alias, &drift.issues)
        );
    }
    let iso = isolated_child_env(s, &session, &binding, false);
    if iso.secrets_resolved != 0 {
        bail!("internal: supervised MCP env resolved credentials");
    }
    let executor_capability = s.grant_executor_capability(&session)?;
    let mut vars: Vec<(String, String)> = iso.vars.into_iter().collect();
    // Client label and auto-pin hint written by `locus setup` ride through;
    // neither carries authority.
    for key in ["LOCUS_CLIENT", "LOCUS_AUTO_PIN"] {
        if let Ok(v) = env::var(key) {
            vars.push((key.into(), v));
        }
    }
    Ok(SupervisedMcpLaunch {
        session,
        vars,
        executor_capability,
    })
}

fn cmd_mcp(supervised: bool, mcp_bin: Option<String>, routes: Vec<String>) -> Result<()> {
    // Match the SPAWN-LEAK marker before env_clear can erase it. Older workers
    // already carry LOCUS_WORKER_PROVIDER, so they receive the same protection.
    if env::var_os("LOCUS_MCP_UPSTREAM_CHILD").is_some()
        || env::var_os("LOCUS_WORKER_PROVIDER").is_some()
    {
        bail!("refusing recursive multiplexor launch from an upstream worker: a provider child cannot start `locus mcp`; remove `locus-mcp`/`locus mcp` from that binding's adapter command and start the multiplexor once from your MCP client config");
    }
    let bin = resolve_launchable_mcp_bin(
        mcp_bin,
        "locus-mcp not found next to `locus` or on PATH: the MCP server cannot start — \
         install both binaries with `cargo install --locked --path crates/locus-cli` \
         (or `npm install -g @ashlrai/locus-mcp`), or pass `--mcp-bin /path/to/locus-mcp`",
    )?;

    let mut child = Command::new(&bin);
    for provider in routes {
        child.arg("--route").arg(provider);
    }
    child
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    let mut audit_ctx = None;
    // Already inside a supervised child (`locus exec -- locus mcp --supervised`):
    // the parent's executor grant passes through, exactly as without the flag.
    let parent_supervised = supervised
        && env::var_os(locus_core::EXECUTOR_CAPABILITY_ENV).is_some()
        && store()
            .and_then(|s| delegated_child_session(&s))
            .is_ok_and(|d| d.is_some());
    if parent_supervised {
        eprintln!("locus mcp: already supervised by the parent locus process; using its grant");
    } else if supervised {
        let launch = store().and_then(|s| prepare_supervised_mcp(&s).map(|l| (s, l)));
        match launch {
            Ok((s, launch)) => {
                apply_isolated_child_env(
                    &mut child,
                    launch.vars.iter().map(|(k, v)| (k, v)),
                    Some(&launch.executor_capability),
                );
                // stderr only: stdout is the MCP protocol channel.
                eprintln!(
                    "locus mcp: supervised as {} ({}) — provider tools enabled for this pin; restart the MCP server after a re-pin",
                    launch.session.binding_alias, launch.session.tenant
                );
                // Audit the grant before the child runs, so a killed parent
                // still leaves a record of it.
                s.audit(
                    "session.mcp.supervised",
                    &launch.session.binding_alias,
                    Some(json!({
                        "phase": "grant",
                        "session_id": launch.session.session_id,
                        "secrets_resolved": 0,
                    })),
                )?;
                audit_ctx = Some((s, launch.session));
            }
            Err(e) => {
                // Fall back to the unsupervised server: control tools only,
                // including locus_request_pin. Never more authority than a
                // direct locus-mcp launch.
                eprintln!(
                    "locus mcp: supervised launch unavailable, serving control tools only: {e:#}"
                );
                child.env_remove(locus_core::EXECUTOR_CAPABILITY_ENV);
            }
        }
    }

    let spawned = run_child(&mut child, &bin);
    let (exit, spawn_error) = child_audit_fields(&spawned);
    if let Some((s, session)) = audit_ctx {
        s.audit(
            "session.mcp.supervised",
            &session.binding_alias,
            Some(json!({
                "phase": "exit",
                "exit": exit,
                "spawn_error": spawn_error,
                "session_id": session.session_id,
                "secrets_resolved": 0,
            })),
        )?;
    }
    finish_child_run(spawned)
}

fn cmd_mcp_sub(sub: McpCmd, json_flag: bool, dry_run: bool) -> Result<()> {
    match sub {
        McpCmd::Mint {
            binding,
            ttl,
            label,
            force,
            json,
        } if dry_run => plans::plan_mcp_mint(&binding, &ttl, label, force, json || json_flag),
        McpCmd::Mint {
            binding,
            ttl,
            label,
            force,
            json: _,
        } => cmd_mcp_mint(binding, ttl, label, force),
        McpCmd::List { json } => cmd_mcp_list(json || json_flag),
        McpCmd::Revoke {
            grant_id,
            binding,
            all,
        } if dry_run => {
            let s = dry_run::existing_store()?;
            let targets = mcp_revoke_targets(&s, grant_id, binding, all)?;
            let known: Vec<String> = s
                .list_mcp_grants()?
                .into_iter()
                .map(|g| g.grant_id)
                .collect();
            let mut plan = dry_run::Plan::new("locus mcp revoke");
            for id in &targets {
                if known.contains(id) {
                    plan.change(
                        "revoke",
                        id.clone(),
                        Some("grant + its tenant session records".into()),
                    );
                } else {
                    plan.note(format!("unknown grant `{id}` (already revoked?)"));
                }
            }
            plan.needs_control()
                .with("grants", &targets)
                .emit(json_flag)
        }
        McpCmd::Revoke {
            grant_id,
            binding,
            all,
        } => cmd_mcp_revoke(grant_id, binding, all),
    }
}

/// Grant ids `locus mcp revoke` acts on: one id, every grant of a binding, or all.
fn mcp_revoke_targets(
    s: &Store,
    grant_id: Option<String>,
    binding: Option<String>,
    all: bool,
) -> Result<Vec<String>> {
    Ok(if all {
        s.list_mcp_grants()?
            .iter()
            .map(|g| g.grant_id.clone())
            .collect()
    } else if let Some(alias) = binding {
        s.list_mcp_grants()?
            .iter()
            .filter(|g| g.binding_alias == alias)
            .map(|g| g.grant_id.clone())
            .collect()
    } else if let Some(id) = grant_id {
        vec![id]
    } else {
        bail!(
            "nothing revoked: no grant target was specified — inspect active grants with `locus mcp list`, \
             then run `locus mcp revoke <grant_id>`, `locus mcp revoke --binding <alias>`, or `locus mcp revoke --all`"
        );
    })
}

/// Mint a multi-tenant MCP grant. The bearer token is printed exactly once
/// (JSON, machine-first — mirrors `locus ci mint`); at rest only its HMAC.
fn cmd_mcp_mint(
    binding_alias: String,
    ttl: String,
    label: Option<String>,
    force: bool,
) -> Result<()> {
    require_local_control_boundary("locus mcp mint")?;
    let s = store()?;
    let ttl_dur = parse_mint_ttl(&ttl)?;
    let (session, grant, token) = s
        .create_mcp_grant(&binding_alias, &cwd(), Some(ttl_dur), label, force)
        .map_err(|e| with_alias_suggestions(&s, e))
        .with_context(|| format!("mint MCP grant for `{binding_alias}`"))?;
    // Always JSON (machine-first). Token appears here exactly once.
    println!(
        "{}",
        json!({
            "grant_id": grant.grant_id,
            "token": token,
            "session_id": session.session_id,
            "binding": session.binding_alias,
            "tenant": session.tenant,
            "expires_at": grant.expires_at.to_rfc3339(),
            "label": grant.label,
            "serve": "locus-mcp --http --multi-tenant  (client header: X-Locus-Tenant-Token)",
        })
    );
    eprintln!(
        "{} token shown once — only its HMAC is stored under mcp-grants/",
        "note".yellow()
    );
    Ok(())
}

/// Count live (non-expired) tenant HTTP sessions per grant from the
/// multi-tenant session dir — the same partition the server writes
/// (`locus_core::http_sessions::http_session_dir_mt()`, which honors
/// `LOCUS_MCP_SESSION_DIR` with its `-mt` suffix).
fn mt_live_sessions_by_grant(
    dir: Option<&std::path::Path>,
) -> Option<std::collections::HashMap<String, usize>> {
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let dir = dir?;
    let entries = locus_core::fs_scan::list_files_text(dir, "json").ok()?;
    let now_unix = locus_core::time::now_unix();
    for (_path, raw) in entries {
        let raw = raw.ok()?;
        let v = serde_json::from_str::<serde_json::Value>(&raw).ok()?;
        // Expired records are dead sessions awaiting sweep — never "live".
        let last_seen = v.get("last_seen_unix").and_then(|x| x.as_u64())?;
        if locus_core::http_sessions::http_session_record_expired(
            last_seen,
            now_unix,
            locus_core::http_sessions::DEFAULT_HTTP_SESSION_TTL,
        ) {
            continue;
        }
        let gid = v
            .get("tenant")
            .and_then(|t| t.get("grant_id"))
            .and_then(|g| g.as_str())?;
        *counts.entry(gid.to_string()).or_insert(0) += 1;
    }
    Some(counts)
}

/// Operator-only grant roster (grant_id / alias / tenant / expiry / sessions).
/// Values-free: never tokens or credentials.
fn cmd_mcp_list(json: bool) -> Result<()> {
    require_local_control_boundary("locus mcp list")?;
    let s = store()?;
    let grants = s.list_mcp_grants()?;
    let live =
        mt_live_sessions_by_grant(locus_core::http_sessions::http_session_dir_mt().as_deref())
            .context("cannot determine live HTTP session counts")?;
    if json {
        let rows: Vec<serde_json::Value> = grants
            .iter()
            .map(|g| {
                json!({
                    "grant_id": g.grant_id,
                    "binding": g.binding_alias,
                    "tenant": g.tenant,
                    "label": g.label,
                    "expires_at": g.expires_at.to_rfc3339(),
                    "expired": g.is_expired(),
                    "revoked": g.revoked,
                    "session_id": g.session_id,
                    "live_http_sessions": live.get(&g.grant_id).copied().unwrap_or(0),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if grants.is_empty() {
        println!(
            "{} no MCP grants (mint: `locus mcp mint --binding <alias>`)",
            "->".dimmed()
        );
        return Ok(());
    }
    println!("{} multi-tenant MCP grants:\n", "locus mcp".cyan().bold());
    for g in &grants {
        let state = if g.revoked {
            "revoked".red().to_string()
        } else if g.is_expired() {
            "expired".yellow().to_string()
        } else {
            "active".green().to_string()
        };
        println!(
            "  {}  {}  ·  {}  ·  expires {}  ·  {} live session(s){}",
            g.grant_id.green().bold(),
            g.binding_alias,
            state,
            g.expires_at.to_rfc3339().dimmed(),
            live.get(&g.grant_id).copied().unwrap_or(0),
            g.label
                .as_deref()
                .map(|l| format!("  ·  {}", l.dimmed()))
                .unwrap_or_default(),
        );
    }
    Ok(())
}

/// Revoke grants and sweep their tenant HTTP session records.
fn cmd_mcp_revoke(grant_id: Option<String>, binding: Option<String>, all: bool) -> Result<()> {
    require_local_control_boundary("locus mcp revoke")?;
    let s = store()?;
    let targets = mcp_revoke_targets(&s, grant_id, binding, all)?;
    if targets.is_empty() {
        println!("{} no matching grants", "->".dimmed());
        return Ok(());
    }
    for id in &targets {
        match s.revoke_mcp_grant(id)? {
            Some(g) => {
                // Best-effort sweep of this grant's tenant session records
                // (same MT partition the server writes; expired records of
                // the grant are removed too).
                if let Some(dir) = locus_core::http_sessions::http_session_dir_mt() {
                    for (path, raw) in
                        locus_core::fs_scan::list_files_text(&dir, "json").unwrap_or_default()
                    {
                        let Ok(raw) = raw else { continue };
                        let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
                            continue;
                        };
                        if v.get("tenant")
                            .and_then(|t| t.get("grant_id"))
                            .and_then(|gid| gid.as_str())
                            == Some(id.as_str())
                        {
                            let _ = std::fs::remove_file(&path);
                        }
                    }
                }
                println!(
                    "{} revoked grant {} (binding `{}`)",
                    "ok".green(),
                    g.grant_id,
                    g.binding_alias
                );
            }
            None => println!(
                "{} unknown grant `{id}` (already revoked?); `locus mcp list` shows the live grant ids",
                "warn".yellow()
            ),
        }
    }
    Ok(())
}

#[cfg(test)]
mod mt_session_reconcile_tests {
    use super::mt_live_sessions_by_grant;

    fn write_record(dir: &std::path::Path, name: &str, last_seen_unix: u64, grant_id: &str) {
        let rec = serde_json::json!({
            "v": 1,
            "id": "a".repeat(32),
            "created_at_unix": last_seen_unix,
            "last_seen_unix": last_seen_unix,
            "tenant": {
                "grant_id": grant_id,
                "session_id": "sess",
                "binding_alias": "acme",
                "tenant": "acme-corp",
            },
        });
        std::fs::write(dir.join(name), rec.to_string()).unwrap();
    }

    #[test]
    fn live_counts_exclude_expired_records_and_missing_dir_is_zero() {
        let dir = tempfile::tempdir().unwrap();
        let now = locus_core::time::now_unix();
        let ttl = locus_core::http_sessions::DEFAULT_HTTP_SESSION_TTL.as_secs();
        write_record(dir.path(), "live-1.json", now, "g1");
        write_record(dir.path(), "stale.json", now - ttl - 1, "g1");
        write_record(dir.path(), "live-2.json", now, "g2");
        // Non-record noise is ignored.
        std::fs::write(dir.path().join("notes.txt"), "x").unwrap();

        let counts = mt_live_sessions_by_grant(Some(dir.path())).unwrap();
        assert_eq!(counts.get("g1"), Some(&1), "expired record must not count");
        assert_eq!(counts.get("g2"), Some(&1));

        assert!(mt_live_sessions_by_grant(None).is_none());
        assert!(mt_live_sessions_by_grant(Some(&dir.path().join("absent")))
            .unwrap()
            .is_empty());
        std::fs::write(dir.path().join("broken.json"), "{").unwrap();
        assert!(mt_live_sessions_by_grant(Some(dir.path())).is_none());
        assert!(mt_live_sessions_by_grant(Some(&dir.path().join("notes.txt"))).is_none());
    }
}

fn community_search(
    query: Option<&str>,
) -> Result<Vec<locus_core::marketplace::CommunityIndexEntry>> {
    community_search_in(store()?.home(), query)
}

/// `community_search` against a given home, without opening the store
/// (dry-run plans must not create, chmod or mint anything).
fn community_search_in(
    home: &Path,
    query: Option<&str>,
) -> Result<Vec<locus_core::marketplace::CommunityIndexEntry>> {
    let sources = locus_core::marketplace::load_index_sources(home)?;
    if sources.is_empty() {
        bail!("{NO_INDEXES}");
    }
    let (hits, warnings) = locus_core::marketplace::search_indexes(&sources, query.unwrap_or(""));
    if !warnings.is_empty() {
        bail!("community index fetch failed, so nothing was selected (partial results are never used); check network access and the configured URLs with `locus adapter registry index list`");
    }
    Ok(hits)
}

fn cmd_adapter_index(sub: AdapterIndexCmd, json: bool) -> Result<()> {
    let s = store()?;
    let mut sources = locus_core::marketplace::load_index_sources(s.home())?;
    match sub {
        AdapterIndexCmd::List => {}
        AdapterIndexCmd::Add { url, name } => {
            require_local_control_boundary("locus adapter registry index add")?;
            // Refuse userinfo/fragments up front, without echoing the URL.
            locus_core::marketplace::validate_index_url(&url)?;
            let index = locus_core::marketplace::fetch_index(&url)?;
            let name = name.unwrap_or(index.name);
            validate_name_component("index name", &name)?;
            if sources
                .iter()
                .any(|source| source.name == name || source.url == url)
            {
                bail!(plans::INDEX_DUPLICATE_MSG);
            }
            sources.push(locus_core::marketplace::IndexSource { name, url });
            locus_core::marketplace::save_index_sources(s.home(), &sources)?;
        }
        AdapterIndexCmd::Remove { name } => {
            require_local_control_boundary("locus adapter registry index remove")?;
            sources.retain(|source| source.name != name);
            locus_core::marketplace::save_index_sources(s.home(), &sources)?;
        }
    }
    // The stored URL may carry a query (e.g. a signed URL); display only the
    // redacted form. Plain URLs print byte-for-byte as before.
    let shown: Vec<_> = sources
        .iter()
        .map(|source| locus_core::marketplace::IndexSource {
            name: source.name.clone(),
            url: locus_core::marketplace::redact_url_for_display(&source.url),
        })
        .collect();
    if json {
        println!("{}", json!({"sources":shown}));
    } else {
        for source in shown {
            println!("{}  {}", source.name, source.url);
        }
    }
    Ok(())
}

fn cmd_onboard(detect_only: bool, yes: bool, reset: bool, json: bool, dry_run: bool) -> Result<()> {
    if dry_run {
        return plans::plan_onboard(detect_only, reset, json);
    }
    let s = store()?;
    if reset {
        require_local_control_boundary("locus onboard reset")?;
        locus_core::OnboardPlan::reset(s.home())?;
    }
    let home = user_home_or(s.home());
    let candidates = locus_core::detect_ambient_candidates(&home, &cwd());
    for candidate in &candidates {
        if json {
            println!(
                "{}",
                json!({"wizard":"onboard", "step":"detect", "event":"candidate", "provider":candidate.provider, "source":candidate.source, "account_hint":candidate.account_hint})
            );
        } else {
            println!(
                "{}  {}  {}",
                candidate.provider, candidate.account_hint, candidate.detail
            );
        }
    }
    if detect_only {
        if candidates.is_empty() && !json {
            println!("no ambient identity detected (checked gh, AWS profiles, provider env vars, ~/.ashlr/config.json, .mcp.json); add bindings with `locus onboard` or `locus binding add`");
        }
        return Ok(());
    }
    require_local_control_boundary("locus onboard")?;
    let mut plan = locus_core::OnboardPlan::load(s.home())?;
    if plan.version != 1 {
        bail!(
            "unsupported onboard plan schema (version {}; this locus reads version 1); discard the saved plan and start over with `locus onboard --reset`",
            plan.version
        );
    }
    if !yes {
        if !dry_run::interactive(json) {
            bail!("onboarding is interactive and needs a terminal (stdin is not a TTY, or --json/non-interactive is set). Run `locus onboard` in your terminal, or apply a plan you already reviewed with `locus onboard --yes`");
        }
        println!("Candidates are hints. Supply and review each binding; nothing is pinned and no credential values are requested.");
        if plan.bindings.is_empty() {
            loop {
                let args = BindingAddArgs {
                    guided: true,
                    ..Default::default()
                };
                let answers = resolve_add_answers_interactive(&s, &args)?;
                if !answers.credential_ref.starts_with("env:") {
                    bail!("`{}` is not a supported credential reference: phm: references cannot be resolved yet; supply the secret as an environment variable outside agent context and answer `env:VAR_NAME` (e.g. `env:GITHUB_TOKEN`) when asked", answers.credential_ref);
                }
                let draft = locus_core::PlannedBinding {
                    alias: answers.alias,
                    tenant: answers.tenant,
                    provider: answers.provider,
                    account: answers.account,
                    credential_ref: answers.credential_ref,
                    read_only: answers.read_only,
                    project_ref: answers.project_ref,
                    team_id: answers.team_id,
                    account_id: answers.account_id,
                    org: answers.org,
                    repos: answers.repos,
                    description: answers.description,
                };
                println!("{}", draft.clone().into_binding()?.to_toml()?);
                if !prompt_confirm("add this reviewed binding to the saved plan?", false)? {
                    bail!("onboarding declined; nothing was written. Start again with `locus onboard`, or add a binding directly with `locus binding add`");
                }
                if plan
                    .bindings
                    .iter()
                    .any(|existing| existing.alias == draft.alias)
                {
                    bail!(
                        "binding alias `{}` is already in the saved plan; choose a different alias, or discard the plan with `locus onboard --reset`",
                        draft.alias
                    );
                }
                plan.bindings.push(draft);
                plan.save(s.home())?;
                if !prompt_confirm("add another tenant binding?", false)? {
                    break;
                }
            }
        } else {
            for draft in &plan.bindings {
                println!("{}", draft.clone().into_binding()?.to_toml()?);
            }
        }
        if !prompt_confirm("write all reviewed bindings?", false)? {
            bail!("plan saved; no bindings written. Apply it later with `locus onboard --yes`, or discard it with `locus onboard --reset`");
        }
    }
    if plan.bindings.is_empty() {
        bail!("the saved onboard plan has no explicitly reviewed bindings, so there is nothing to apply; build one with `locus onboard` (interactive), or add a binding directly with `locus binding add`");
    }
    for draft in &plan.bindings {
        draft.validate()?;
        if !draft.credential_ref.starts_with("env:") {
            bail!(
                "saved plan binding `{}` uses credential reference `{}`, which is not supported (phm: references cannot be resolved yet); discard the plan with `locus onboard --reset` and re-enter it with an `env:VAR_NAME` reference",
                draft.alias,
                draft.credential_ref
            );
        }
    }
    for draft in &plan.bindings {
        let binding = draft.clone().into_binding()?;
        if s.bindings_dir()
            .join(format!("{}.toml", binding.alias))
            .exists()
        {
            if s.load_binding(&binding.alias)? != binding {
                bail!("{}", plans::binding_differs_msg(&binding.alias));
            }
        } else {
            s.save_binding(&binding)?;
        }
        if json {
            println!(
                "{}",
                json!({"wizard":"onboard","step":"scopes","event":"binding_written","alias":binding.alias})
            );
        } else {
            println!("wrote binding {}", binding.alias);
        }
    }
    for step in [
        locus_core::steps::DETECT,
        locus_core::steps::TENANTS,
        locus_core::steps::CREDENTIALS,
        locus_core::steps::SCOPES,
    ] {
        plan.mark_done(step);
    }
    plan.save(s.home())?;
    if !yes
        && !json
        && prompt_confirm(
            "provision this directory with an exclusive default binding?",
            false,
        )?
    {
        let default = prompt_value(
            "default binding",
            "alias",
            Some(&plan.bindings[0].alias),
            &|value| {
                if plan.bindings.iter().any(|draft| draft.alias == value) {
                    Ok(())
                } else {
                    Err("choose a reviewed binding alias".into())
                }
            },
        )?;
        cmd_workspace(default, None, true, false, false, false)?;
        plan.workspaces.push(cwd().display().to_string());
        plan.mark_done(locus_core::steps::WORKSPACES);
        plan.save(s.home())?;
    }
    // Read-only readiness: never pin, resolve credentials, run env, or claim a live test.
    let report = gather_doctor_report(&s)?;
    if json {
        println!(
            "{}",
            json!({"wizard":"onboard","step":"verify","event":"metadata_report","doctor":report,"live_credentials_verified":false})
        );
    } else {
        print_doctor_human(&report);
        println!("Next: explicitly enter a binding and verify its provider scope. Live credentials were not tested by onboarding.");
    }
    Ok(())
}

fn cmd_adapter(sub: AdapterCmd, json: bool, dry_run: bool) -> Result<()> {
    if dry_run && adapter_dry_run_support(&sub) == DryRunSupport::Plans {
        return plans::plan_adapter(sub, json);
    }
    match sub {
        AdapterCmd::Search { query } => {
            let hits = community_search(query.as_deref())?;
            if json {
                // Publisher manifest URLs may be signed; never echo the query.
                let hits: Vec<_> = hits
                    .into_iter()
                    .map(|mut hit| {
                        hit.manifest_url =
                            locus_core::marketplace::redact_url_for_display(&hit.manifest_url);
                        hit
                    })
                    .collect();
                println!("{}", json!({"hits": hits}));
            } else {
                for hit in hits {
                    println!("{}  {}  {}", hit.id, hit.publisher, hit.version);
                }
            }
            Ok(())
        }
        AdapterCmd::Install { id, yes } => {
            require_local_control_boundary("locus adapter install")?;
            let s = store()?;
            let hit = community_search(Some(&id))?
                .into_iter()
                .find(|hit| hit.id == id)
                .ok_or_else(|| anyhow!("community adapter `{id}` was not found in the configured indexes; list what is available with `locus adapter search`, or add an index with `locus adapter registry index add <HTTPS URL>`"))?;
            let keys = load_merged_trust_keys(s.home());
            if keys.is_empty() {
                bail!("{NO_TRUST_KEYS}");
            }
            let manifest = locus_core::marketplace::fetch_manifest(&hit)?;
            locus_core::marketplace::verify_community_manifest_with_keys(&manifest, &keys)?;
            eprintln!("Community adapter upstream executes publisher-supplied code. Its signature authenticates against a configured key, not publisher identity or code safety; review the command, args and sandbox policy.");
            if !yes {
                if !dry_run::interactive(json) {
                    bail!("install runs publisher-supplied code and needs your review; re-run `locus adapter install <id> --yes` after reading the command, args and sandbox policy");
                }
                eprintln!("{}", serde_json::to_string_pretty(&manifest)?);
                if !prompt_confirm(
                    "install this executable envelope and approve its tool surface?",
                    false,
                )? {
                    bail!("{INSTALL_DECLINED}");
                }
            }
            let report =
                locus_core::marketplace::install_adapter(s.home(), &manifest, &keys, true)?;
            if json {
                println!(
                    "{}",
                    json!({"ok":true, "id":report.id, "version":report.version, "updated":report.updated, "added_tools":report.added_tools, "removed_tools":report.removed_tools})
                );
            } else {
                println!("installed {} {}", report.id, report.version);
            }
            Ok(())
        }
        AdapterCmd::Uninstall { id, yes } => {
            require_local_control_boundary("locus adapter uninstall")?;
            if json && !yes {
                // `--json` never prompts (#188): refuse instead of writing a
                // prompt into the JSON stream.
                return Err(UsageError(
                    "--json never prompts; pass --yes to confirm removing the adapter".into(),
                )
                .into());
            }
            if !yes && !prompt_confirm("remove this installed community adapter?", false)? {
                bail!("{REMOVAL_DECLINED}");
            }
            let removed = locus_core::marketplace::uninstall_adapter(store()?.home(), &id)?;
            if json {
                println!("{}", json!({"removed":removed}));
            } else {
                println!("removed: {removed}");
            }
            Ok(())
        }
        AdapterCmd::List => {
            let mut providers = list_adapters().context("load built-in adapter registry")?;
            providers.extend(
                locus_core::marketplace::installed_manifests(store()?.home())
                    .into_iter()
                    .map(|(_, manifest)| manifest.entry),
            );
            if json {
                println!("{}", serde_json::to_string_pretty(&providers)?);
                return Ok(());
            }
            if providers.is_empty() {
                println!("{} no built-in adapters", "->".dimmed());
                return Ok(());
            }
            println!(
                "{} built-in adapter registry (catalog only — not a plugin loader):\n",
                "locus adapter".cyan().bold()
            );
            for p in &providers {
                let name = if p.name.is_empty() {
                    p.id.clone()
                } else {
                    p.name.clone()
                };
                let syn = if p.synthetic { "synthetic" } else { "upstream" };
                println!(
                    "  {}  {}  ·  {}  ·  {}",
                    p.id.green().bold(),
                    name.dimmed(),
                    p.status.yellow(),
                    syn.dimmed()
                );
                if !p.tools.is_empty() {
                    println!("      tools: {}", p.tools.join(", ").cyan());
                }
                if !p.frozen_selectors.is_empty() {
                    println!("      freeze: {}", p.frozen_selectors.join(", ").yellow());
                }
                if !p.capabilities.is_empty() {
                    println!("      caps: {}", p.capabilities.join(", ").dimmed());
                }
                let sig = match (p.signature.as_deref(), p.signed_by.as_deref()) {
                    (Some(_), Some(by)) => format!("signed ({by})"),
                    (Some(_), None) => "signed (no key id)".into(),
                    _ => "unsigned".into(),
                };
                println!("      registry: {}", sig.dimmed());
                if !p.description.trim().is_empty() {
                    let first = p
                        .description
                        .lines()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("")
                        .trim();
                    if !first.is_empty() {
                        println!("      {}", first.dimmed());
                    }
                }
                println!();
            }
            println!(
                "{}",
                "Verify:  locus adapter verify [--require-signed] [--json]".dimmed()
            );
            println!(
                "{}",
                "Trust:   locus adapter trust list | trust add --id <id> --ed25519-pub <b64>"
                    .dimmed()
            );
            println!(
                "{}",
                "Marketplace: adapter registry index add <HTTPS URL> · adapter search · adapter install <id>".dimmed()
            );
            Ok(())
        }
        AdapterCmd::Verify {
            path,
            require_signed,
        } => {
            let (source_label, manifest) = if let Some(p) = path {
                let body =
                    read_user_file("adapter manifest", &p, "locus adapter verify --path <file>")?;
                let manifest = parse_manifest(&body).with_context(|| {
                    format!(
                        "{} is not an adapter manifest (TOML with [[adapter]] entries); fix the line below, or run `locus adapter verify` without --path to check the built-in catalog",
                        p.display()
                    )
                })?;
                (p.display().to_string(), manifest)
            } else {
                (
                    "builtin:adapters/manifest.toml".into(),
                    builtin_manifest().context("load built-in adapter manifest")?,
                )
            };
            // Fresh merge of file + env each invocation (not process OnceLock).
            let store = Store::open_default().context("open LOCUS_HOME")?;
            let keys = load_merged_trust_keys(store.home());
            let report = verify_manifest_with_keys(&manifest, require_signed, &keys);
            if json {
                let mut v = serde_json::to_value(&report)?;
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("source".into(), json!(source_label));
                    obj.insert(
                        "trust_keys".into(),
                        json!(keys
                            .iter()
                            .map(|k| json!({
                                "id": k.id,
                                "scheme": k.scheme(),
                            }))
                            .collect::<Vec<_>>()),
                    );
                    obj.insert(
                        "trust_file".into(),
                        json!(adapter_trust_keys_path(store.home()).display().to_string()),
                    );
                }
                json_out::print(json_out::ADAPTER_VERIFY, &v)?;
            } else {
                let verdict = if report.ok {
                    "ok".green().bold()
                } else {
                    "FAIL".red().bold()
                };
                println!(
                    "{} adapter registry verify  {}",
                    "locus adapter".cyan().bold(),
                    verdict
                );
                println!("  source          {}", source_label.dimmed());
                println!(
                    "  trust_keys      {}  ·  {}",
                    keys.len(),
                    adapter_trust_keys_path(store.home())
                        .display()
                        .to_string()
                        .dimmed()
                );
                println!(
                    "  providers       {}  ·  trusted {}  ·  unsigned {}  ·  failed {}",
                    report.provider_count, report.trusted, report.unsigned, report.failed
                );
                println!(
                    "  require_signed  {}",
                    if require_signed {
                        "true (fail closed)".yellow().to_string()
                    } else {
                        "false".dimmed().to_string()
                    }
                );
                println!();
                for e in &report.entries {
                    let st = e.status.as_str();
                    let colored = match st {
                        "valid" => st.green().to_string(),
                        "unsigned" => st.dimmed().to_string(),
                        "unknown_key" => st.yellow().to_string(),
                        _ => st.red().to_string(),
                    };
                    let by = e
                        .signed_by
                        .as_deref()
                        .map(|s| format!("  key={s}"))
                        .unwrap_or_default();
                    println!("  {:<16} {}{}", e.id.green(), colored, by.dimmed());
                    if let Some(d) = &e.detail {
                        if e.status.as_str() != "unsigned" {
                            println!("      {}", d.dimmed());
                        }
                    }
                }
                if !report.errors.is_empty() {
                    println!();
                    for err in &report.errors {
                        println!("  {} {}", "×".red(), err);
                    }
                }
                if !report.ok && require_signed {
                    println!();
                    println!(
                        "{}",
                        "hint: pin a registry root with `locus adapter trust add --id root --ed25519-pub <b64>`,"
                            .dimmed()
                    );
                    println!(
                        "{}",
                        "      or set LOCUS_ADAPTER_TRUST_KEYS; built-in catalog ships unsigned in v0"
                            .dimmed()
                    );
                }
            }
            if !report.ok {
                bail!("adapter registry verify failed; fix the problems marked `×` above, then rerun `locus adapter verify`");
            }
            Ok(())
        }
        AdapterCmd::Trust(trust_sub) => cmd_adapter_trust(trust_sub, json),
        AdapterCmd::Registry(registry_sub) => cmd_adapter_registry(registry_sub, json),
        AdapterCmd::VerifyManifest {
            file,
            allow_unsigned,
        } => cmd_adapter_verify_manifest(&file, allow_unsigned, json),
    }
}

fn cmd_adapter_registry(sub: AdapterRegistryCmd, json: bool) -> Result<()> {
    match sub {
        AdapterRegistryCmd::Index(sub) => cmd_adapter_index(sub, json),
        AdapterRegistryCmd::Export {
            out,
            sign,
            key,
            key_id,
        } => {
            let mut manifest =
                build_release_manifest().context("build adapter release manifest")?;

            if sign {
                // Key material comes from a file (--key) or the env var — it is
                // parsed in memory and NEVER printed, logged, or generated here.
                const RERUN: &str = "locus adapter registry export --sign --key <ed25519-key-file>";
                let (raw, key_source) = if let Some(key_path) = &key {
                    (
                        read_user_file("signing key file", key_path, RERUN)?,
                        key_path.display().to_string(),
                    )
                } else {
                    match env::var(LOCUS_REGISTRY_SIGNING_KEY_ENV) {
                        Ok(v) if !v.trim().is_empty() => {
                            (v, LOCUS_REGISTRY_SIGNING_KEY_ENV.to_string())
                        }
                        _ => bail!(
                            "--sign requires a signing key: pass --key <file> or set \
                             {LOCUS_REGISTRY_SIGNING_KEY_ENV} (refusing to export without one) — \
                             e.g. `locus adapter registry export --sign --key <ed25519-key-file>`"
                        ),
                    }
                };
                // Names where the key came from, never the key material.
                let signing_key = parse_ed25519_signing_key(&raw).with_context(|| {
                    format!(
                        "{key_source} does not hold a usable signing key; it must contain only the 32-byte ed25519 seed as base64 or 64 hex characters (a new one: `openssl rand -base64 32 > <ed25519-key-file>`), then re-run `{RERUN}`"
                    )
                })?;
                sign_release_manifest(&mut manifest, &key_id, &signing_key);
            }

            let body = release_manifest_json(&manifest).context("serialize release manifest")?;
            let signed_label = if sign { "signed" } else { "unsigned" };

            if let Some(out_path) = out {
                write_file_with_parents(
                    &out_path,
                    &body,
                    "locus adapter registry export --out <file>",
                )?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "ok": true,
                            "path": out_path.display().to_string(),
                            "signed": sign,
                            "signed_by": manifest.signed_by,
                            "locus_version": manifest.locus_version,
                            "adapter_count": manifest.adapters.len(),
                        }))?
                    );
                    return Ok(());
                }
                println!(
                    "{} exported {} registry manifest ({} adapters, locus {})",
                    "✓".green().bold(),
                    signed_label,
                    manifest.adapters.len(),
                    manifest.locus_version
                );
                println!("  path  {}", out_path.display().to_string().dimmed());
                if let Some(by) = &manifest.signed_by {
                    println!("  signed_by  {}", by.green());
                }
                println!(
                    "{}",
                    "Verify:  locus adapter verify-manifest <file> · Docs: docs/registry-trust.md"
                        .dimmed()
                );
            } else {
                // Manifest JSON goes to stdout as-is (pipe-friendly).
                print!("{body}");
            }
            Ok(())
        }
    }
}

fn cmd_adapter_verify_manifest(file: &Path, allow_unsigned: bool, json: bool) -> Result<()> {
    let body = read_user_file(
        "release manifest",
        file,
        "locus adapter verify-manifest <file>",
    )?;
    let manifest = parse_release_manifest(&body).with_context(|| {
        format!(
            "{} is not a Locus release manifest; pass a file written by `locus adapter registry export --out <file>`",
            file.display()
        )
    })?;

    // Fresh merge of file + env trust keys each invocation.
    let store = Store::open_default().context("open LOCUS_HOME")?;
    let keys = load_merged_trust_keys(store.home());
    let report = verify_release_manifest_with_keys(&manifest, &keys, allow_unsigned)
        .context("verify release manifest")?;

    if json {
        let mut v = serde_json::to_value(&report)?;
        if let Some(obj) = v.as_object_mut() {
            obj.insert("source".into(), json!(file.display().to_string()));
            obj.insert(
                "trust_file".into(),
                json!(adapter_trust_keys_path(store.home()).display().to_string()),
            );
        }
        json_out::print(json_out::ADAPTER_VERIFY_MANIFEST, &v)?;
    } else {
        let verdict = if report.ok {
            "ok".green().bold()
        } else {
            "FAIL".red().bold()
        };
        println!(
            "{} release manifest verify  {}",
            "locus adapter".cyan().bold(),
            verdict
        );
        println!("  source     {}", file.display().to_string().dimmed());
        let sig = report.signature.as_str();
        let sig_colored = match report.signature {
            EntryVerifyStatus::Valid => sig.green().to_string(),
            EntryVerifyStatus::Unsigned => sig.yellow().to_string(),
            _ => sig.red().to_string(),
        };
        let by = report
            .signed_by
            .as_deref()
            .map(|s| format!("  key={s}"))
            .unwrap_or_default();
        println!("  signature  {}{}", sig_colored, by.dimmed());
        if let Some(d) = &report.signature_detail {
            println!("      {}", d.dimmed());
        }
        println!(
            "  versions   manifest {}  ·  binary {}",
            report.manifest_version, report.binary_version
        );
        println!("  adapters   {}", report.adapter_count);
        if allow_unsigned {
            println!(
                "  {}",
                "--allow-unsigned: drift check only (bad signatures still fail)".yellow()
            );
        }
        if report.drift.is_empty() {
            println!("  drift      {}", "none — adapter set matches".green());
        } else {
            println!(
                "  drift      {}",
                format!("{} finding(s)", report.drift.len()).red()
            );
            for d in &report.drift {
                println!("      {} {}", "×".red(), d);
            }
        }
        if !report.ok && report.signature == EntryVerifyStatus::Unsigned && !allow_unsigned {
            println!();
            println!(
                "{}",
                "hint: release assets ship unsigned; ask your operator for the signed manifest,"
                    .dimmed()
            );
            println!(
                "{}",
                "      pin their key (locus adapter trust add), or pass --allow-unsigned for a drift-only check"
                    .dimmed()
            );
        }
    }
    if !report.ok {
        bail!("release manifest verify failed; fix the problems marked `×` above, then rerun the same `locus adapter verify-manifest` command (see `locus adapter verify-manifest --help`)");
    }
    Ok(())
}

fn cmd_adapter_trust(sub: AdapterTrustCmd, json: bool) -> Result<()> {
    let store = Store::open_default().context("open LOCUS_HOME")?;
    let home = store.home();
    let path = adapter_trust_keys_path(home);
    match sub {
        AdapterTrustCmd::List => {
            let listings = list_trust_keys_with_origin(home).context("list adapter trust keys")?;
            if json {
                json_out::print(
                    json_out::ADAPTER_TRUST_LIST,
                    &json!({
                        "trust_file": path.display().to_string(),
                        "keys": listings,
                    }),
                )?;
                return Ok(());
            }
            println!(
                "{} adapter registry trust store\n",
                "locus adapter trust".cyan().bold()
            );
            println!("  file  {}", path.display().to_string().dimmed());
            if listings.is_empty() {
                println!();
                println!("{} no trust keys pinned", "->".dimmed());
                println!(
                    "{}",
                    "Add:  locus adapter trust add --id root --ed25519-pub <base64-pubkey>"
                        .dimmed()
                );
                println!(
                    "{}",
                    "Env:  LOCUS_ADAPTER_TRUST_KEYS=id:ed25519:<b64>[,id:hmac-sha256:<64-hex>]"
                        .dimmed()
                );
                return Ok(());
            }
            println!();
            for k in &listings {
                let origin = match k.origin {
                    TrustKeyOrigin::File => "file",
                    TrustKeyOrigin::Env => "env",
                };
                println!(
                    "  {}  {}  ·  {}  ·  {}",
                    k.id.green().bold(),
                    k.scheme.yellow(),
                    origin.dimmed(),
                    k.material.dimmed()
                );
            }
            println!();
            println!(
                "{}",
                "Verify uses merged keys (file + LOCUS_ADAPTER_TRUST_KEYS; env wins on same id)."
                    .dimmed()
            );
            Ok(())
        }
        AdapterTrustCmd::Add { id, ed25519_pub } => {
            // The trust store decides which adapter signatures `--require-signed`
            // accepts, so an agent must not be able to widen it.
            require_local_control_boundary("locus adapter trust add")?;
            let result = add_ed25519_trust_key(home, &id, &ed25519_pub)
                .with_context(|| format!("add trust key `{id}`"))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "id": result.key.id,
                        "scheme": result.key.scheme(),
                        "replaced": result.replaced,
                        "path": result.path.display().to_string(),
                    }))?
                );
                return Ok(());
            }
            let action = if result.replaced { "updated" } else { "added" };
            println!(
                "{} trust key {} `{}` ({})",
                "✓".green().bold(),
                action,
                result.key.id.green().bold(),
                result.key.scheme().yellow()
            );
            println!("  path  {}", result.path.display().to_string().dimmed());
            println!(
                "{}",
                "List:  locus adapter trust list · Verify: locus adapter verify --require-signed"
                    .dimmed()
            );
            Ok(())
        }
    }
}

fn cmd_upstream(sub: UpstreamCmd, json: bool) -> Result<()> {
    match sub {
        UpstreamCmd::List => {
            let recipes = all_recipes().context("load built-in upstream recipes")?;
            if json {
                println!("{}", serde_json::to_string_pretty(&recipes)?);
                return Ok(());
            }
            if recipes.is_empty() {
                println!("{} no built-in recipes", "->".dimmed());
                return Ok(());
            }
            println!(
                "{} built-in upstream recipes (use in binding TOML):\n",
                "locus upstream".cyan().bold()
            );
            for r in &recipes {
                let providers = if r.providers.is_empty() {
                    "—".into()
                } else {
                    r.providers.join(", ")
                };
                println!(
                    "  {}  {}",
                    r.id.green().bold(),
                    if r.title.is_empty() {
                        "".into()
                    } else {
                        r.title.clone()
                    }
                    .dimmed()
                );
                println!(
                    "      providers: {}  ·  {} {}",
                    providers.yellow(),
                    r.command.cyan(),
                    r.args.join(" ").dimmed()
                );
                println!("      {}", recipe_toml_snippet(r).dimmed());
                println!(
                    "      readiness: {}  ·  sandbox: {}",
                    r.readiness.as_str().yellow(),
                    r.sandbox_compatibility.as_str().yellow()
                );
                if !r.risks.is_empty() {
                    println!("      risks: {}", r.risks.join(", ").yellow());
                }
                if !r.notes.trim().is_empty() {
                    let first = r.notes.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
                    if !first.is_empty() {
                        println!("      note: {}", first.trim().dimmed());
                    }
                }
                println!();
            }
            println!(
                "{}",
                "Suggest for a provider:  locus upstream suggest github".dimmed()
            );
            Ok(())
        }
        UpstreamCmd::Suggest { provider } => {
            if provider.trim().is_empty() {
                anyhow::bail!(
                    "provider must be non-empty (e.g. `locus upstream suggest github`; \
                     `locus upstream list` shows every recipe)"
                );
            }
            let recipes = suggest_for_provider(&provider)
                .with_context(|| format!("suggest recipes for `{provider}`"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&recipes)?);
                return Ok(());
            }
            if recipes.is_empty() {
                println!(
                    "{} no recipes tagged for provider `{}`\n  try `locus upstream list`",
                    "->".dimmed(),
                    provider.yellow()
                );
                return Ok(());
            }
            println!(
                "{} recipes for provider {}:\n",
                "suggest".cyan().bold(),
                provider.yellow().bold()
            );
            for r in &recipes {
                println!("  {}  {}", r.id.green().bold(), r.title.dimmed());
                println!("      {} {}", r.command.cyan(), r.args.join(" ").dimmed());
                println!("      copy: {}", recipe_toml_snippet(r));
                println!(
                    "      readiness: {}  ·  sandbox: {}",
                    r.readiness.as_str().yellow(),
                    r.sandbox_compatibility.as_str().yellow()
                );
                if !r.risks.is_empty() {
                    println!("      risks: {}", r.risks.join(", ").yellow());
                }
                if !r.env_hints.is_empty() {
                    println!("      env hints: {}", r.env_hints.join(", ").dimmed());
                }
                if !r.notes.trim().is_empty() {
                    for line in r.notes.lines().take(6) {
                        let t = line.trim();
                        if !t.is_empty() {
                            println!("      {}", t.dimmed());
                        }
                    }
                }
                println!();
            }
            Ok(())
        }
    }
}

fn cmd_binding(sub: BindingCmd, json: bool, dry_run: bool) -> Result<()> {
    if let BindingCmd::Add(mut args) = sub {
        args.dry_run = dry_run;
        return cmd_binding_add(args, false, json);
    }
    let s = if dry_run {
        dry_run::existing_store()?
    } else {
        store()?
    };
    match sub {
        BindingCmd::List => {
            let list = s.list_bindings()?;
            // Active-pin marker (display only; a read failure just drops it).
            let active = s.active_session().ok().flatten();
            let pinned_aliases: Vec<String> = active
                .as_ref()
                .map(|sess| sess.all_aliases())
                .unwrap_or_default();
            // Remaining-TTL suffix; skipped when expired/unreadable.
            let pinned_left: Option<String> = active.as_ref().and_then(|sess| {
                let rem = sess.expires_at - chrono::Utc::now();
                (rem > chrono::Duration::zero()).then(|| human_dur(rem))
            });
            if json {
                let mut rows: Vec<serde_json::Value> = Vec::with_capacity(list.len());
                for b in &list {
                    let mut v = serde_json::to_value(b)?;
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert(
                            "pinned".into(),
                            json!(pinned_aliases.iter().any(|a| a == &b.alias)),
                        );
                    }
                    rows.push(v);
                }
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if list.is_empty() {
                println!(
                    "{} no bindings — try `locus init --with-samples`",
                    "->".dimmed()
                );
            } else {
                for b in list {
                    let marker = if pinned_aliases.iter().any(|a| a == &b.alias) {
                        match &pinned_left {
                            Some(left) => {
                                format!("  {}", format!("* pinned ({left} left)").green().bold())
                            }
                            None => format!("  {}", "* pinned".green().bold()),
                        }
                    } else {
                        String::new()
                    };
                    println!(
                        "  {}  {}  [{}]{marker}",
                        b.alias.cyan().bold(),
                        b.tenant.yellow(),
                        b.providers.join(", ").dimmed()
                    );
                    if let Some(d) = b.description {
                        println!("      {}", d.dimmed());
                    }
                }
            }
        }
        BindingCmd::Show { alias } => {
            let mut b = s
                .load_binding(&alias)
                .map_err(|e| with_alias_suggestions(&s, e))?;
            for provider in &mut b.providers {
                let source = locus_core::credential_metadata(&provider.credential_ref).source;
                provider.credential_ref = format!("<redacted:{source}>");
            }
            if json {
                json_out::print(json_out::BINDING_SHOW, &b)?;
            } else {
                println!("{}", b.to_toml()?);
            }
        }
        BindingCmd::MigrateCredentialRefs { alias, write } if dry_run => {
            // The preview (`write = false`) is the migration's own read-only mode.
            let result = migrate_credential_refs(&s, &alias, false)?;
            let mut plan =
                dry_run::Plan::new(format!("locus binding migrate-credential-refs {alias}"));
            if result.migrated > 0 {
                plan.write_file(
                    &s.bindings_dir().join(format!("{}.toml", result.alias)),
                    Some(format!(
                        "rewrite {} legacy credential reference(s)",
                        result.migrated
                    )),
                )
                .needs_control();
            }
            if !write {
                plan.note("the real run needs --write to persist");
            }
            plan.with("migration", &result).emit(json)?;
        }
        BindingCmd::MigrateCredentialRefs { alias, write } => {
            let result = migrate_credential_refs(&s, &alias, write)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else if result.written {
                println!(
                    "{} migrated {} credential reference(s) in {}",
                    "ok".green().bold(),
                    result.migrated,
                    result.alias
                );
                if result.audit_pending || result.recovery_pending {
                    println!(
                        "{} migration committed; run the same command again to reconcile durable audit state",
                        "warning".yellow().bold()
                    );
                }
            } else {
                println!(
                    "{} dry run: {} credential reference(s) can be migrated in {}; pass --write to persist",
                    "ok".green().bold(),
                    result.migrated,
                    result.alias
                );
            }
        }
        BindingCmd::Add(_) => unreachable!("handled above"),
        BindingCmd::Rm { alias, yes } if dry_run => {
            validate_name_component("alias", &alias)?;
            let path = s.bindings_dir().join(format!("{alias}.toml"));
            if !path.exists() {
                return Err(with_alias_suggestions(
                    &s,
                    LocusError::BindingNotFound(alias),
                ));
            }
            let mut plan = dry_run::Plan::new(format!("locus binding rm {alias}"));
            plan.delete_file(&path, Some(format!("binding {alias}")));
            if s.active_session()
                .ok()
                .flatten()
                .is_some_and(|a| a.all_aliases().contains(&alias))
            {
                plan.note("this binding is pinned; the pin freezes on drift after removal");
            }
            if !yes {
                plan.note("the real run needs --yes");
            }
            plan.needs_control().with("alias", &alias).emit(json)?;
        }
        BindingCmd::Rm { alias, yes } => {
            if !yes {
                bail!("refusing to remove binding `{alias}` without confirmation; re-run `locus binding rm {alias} --yes` (`locus binding show {alias}` to review it first)");
            }
            s.remove_binding(&alias)
                .map_err(|e| with_alias_suggestions(&s, e))?;
            if json {
                println!("{}", serde_json::json!({ "removed": alias }));
            } else {
                println!("{} removed {alias}", "ok".green().bold());
            }
        }
    }
    Ok(())
}

fn cmd_client(sub: ClientCmd, json: bool, dry_run: bool) -> Result<()> {
    match sub {
        ClientCmd::Add(mut args) => {
            args.dry_run = dry_run;
            cmd_binding_add(args, true, json)
        }
    }
}

/// `locus offboard <alias>`: the default (and `--dry-run`) is a read-only
/// `locus.plan.v1` plan of every local record the client owns; `--apply`
/// performs the removals under the control capability.
fn cmd_offboard(alias: &str, apply: bool, json: bool, dry_run: bool) -> Result<()> {
    if apply && dry_run {
        return Err(UsageError("--apply cannot be combined with --dry-run".into()).into());
    }
    // `open_existing` for both paths: offboard never bootstraps a home, and
    // its read-only inventory must not create the migration lock on a run
    // the capability gate then refuses.
    let s = dry_run::existing_store()?;
    if apply {
        let outcome = locus_core::offboard_apply(&s, alias).map_err(|e| {
            if matches!(e, LocusError::BindingNotFound(_)) {
                with_alias_suggestions(&s, e)
            } else {
                e.into()
            }
        })?;
        if json {
            return json_out::print(
                json_out::OFFBOARD,
                &serde_json::json!({ "ok": true, "outcome": outcome }),
            );
        }
        return print_offboard_outcome(&outcome);
    }
    let inv = locus_core::offboard_inventory(&s, alias)?;
    if inv.is_empty() {
        return Err(with_alias_suggestions(
            &s,
            LocusError::BindingNotFound(alias.into()),
        ));
    }
    {
        let mut plan = dry_run::Plan::new(format!("locus offboard {alias} --apply"));
        if inv.active_pin {
            plan.change(
                "unpin",
                alias,
                Some("leave the active pin for this client".into()),
            );
        }
        if let Some(binding) = &inv.binding {
            let detail = match &binding.tenant {
                Some(tenant) => format!(
                    "binding {alias} — tenant {tenant}, {} provider(s)",
                    binding.providers.len()
                ),
                None => format!("binding {alias}"),
            };
            plan.delete_file(&binding.path, Some(detail));
        }
        for grant in &inv.mcp_grants {
            plan.delete_file(&grant.path, Some(format!("MCP grant {}", grant.grant_id)));
        }
        for approval in &inv.approvals {
            plan.delete_file(
                &approval.path,
                Some(format!(
                    "approval {} — {} {}",
                    approval.id, approval.tool, approval.status
                )),
            );
        }
        for session in &inv.sessions {
            plan.delete_file(
                &session.path,
                Some(format!("sealed session {}", session.session_id)),
            );
        }
        if let Some(meta) = &inv.engagement_meta {
            plan.delete_file(meta, Some(format!("engagement meta for {alias}")));
        }
        if !inv.pin_history.is_empty() {
            plan.change(
                "update",
                locus_core::pin_history::path(s.home())
                    .display()
                    .to_string(),
                Some(format!(
                    "drop {} pin-history entr{} for {alias}",
                    inv.pin_history.len(),
                    if inv.pin_history.len() == 1 {
                        "y"
                    } else {
                        "ies"
                    }
                )),
            );
        }
        for template in &inv.kept_workspace_templates {
            plan.note(format!(
                "workspace template '{template}' still references {alias}; edit or remove it manually"
            ));
        }
        for archive in &inv.kept_archives {
            plan.note(format!(
                "audit archive {} is kept (evidence)",
                archive.display()
            ));
        }
        plan.note("audit events for this client are kept; the offboard itself is audited");
        plan.note("nothing is removed without --apply");
        plan.needs_control()
            .with("alias", alias)
            .with("inventory", &inv)
            .emit(json)
    }
}

/// Human summary of an applied offboard — counts, statuses and kept items
/// only, never a credential reference or grant secret.
fn print_offboard_outcome(outcome: &locus_core::OffboardOutcome) -> Result<()> {
    println!(
        "{} offboarded {}",
        "ok".green().bold(),
        outcome.alias.cyan().bold()
    );
    if outcome.left_active_pin {
        println!("   pin       left the active session");
    }
    if outcome.removed_binding {
        println!("   binding   removed");
    }
    if outcome.revoked_mcp_grants > 0 {
        println!("   grants    {} revoked", outcome.revoked_mcp_grants);
    }
    if outcome.removed_approvals > 0 {
        println!("   approvals {} removed", outcome.removed_approvals);
    }
    if outcome.removed_sessions > 0 {
        println!("   sessions  {} removed", outcome.removed_sessions);
    }
    if outcome.dropped_pin_history_entries > 0 {
        println!(
            "   history   {} pin-history entr{} dropped",
            outcome.dropped_pin_history_entries,
            if outcome.dropped_pin_history_entries == 1 {
                "y"
            } else {
                "ies"
            }
        );
    }
    if outcome.removed_engagement_meta {
        println!("   engagement meta removed");
    }
    for template in &outcome.kept_workspace_templates {
        println!(
            "   {} workspace template '{template}' still references {}; edit or remove it manually",
            "note:".yellow(),
            outcome.alias
        );
    }
    for archive in &outcome.kept_archives {
        println!(
            "   {} audit archive {} is kept (evidence)",
            "note:".yellow(),
            archive.display()
        );
    }
    println!(
        "   {}",
        "audit events kept; revoke provider access + rotate Phantom secrets manually".dimmed()
    );
    Ok(())
}

/// Resolved answers for a binding-add flow (flags + prompts). Everything
/// downstream of the prompt loop is pure and unit-testable.
#[derive(Debug, Clone, Default)]
struct AddAnswers {
    alias: String,
    tenant: String,
    provider: String,
    account: String,
    credential_ref: String,
    project_ref: Option<String>,
    team_id: Option<String>,
    account_id: Option<String>,
    org: Option<String>,
    repos: Vec<String>,
    read_only: bool,
    description: Option<String>,
    default_ttl: Option<String>,
}

fn missing_add_flags(args: &BindingAddArgs) -> Vec<&'static str> {
    let mut m = Vec::new();
    if args.alias.is_none() {
        m.push("<alias>");
    }
    if args.tenant.is_none() {
        m.push("--tenant");
    }
    if args.provider.is_none() {
        m.push("--provider");
    }
    if args.account.is_none() {
        m.push("--account");
    }
    if args.credential_ref.is_none() {
        m.push("--credential-ref");
    }
    m
}

fn split_repos(raw: Option<&str>) -> Vec<String> {
    raw.map(|r| {
        r.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect()
    })
    .unwrap_or_default()
}

/// A credential_ref is a pointer, never the secret. Rejects raw values with
/// the core error and adds a did-you-mean for conservative bare Phantom names.
fn validate_credential_ref_input(raw: &str) -> Result<()> {
    if let Err(e) = CredentialRef::validate(raw) {
        if let Some(suggest) = migrate_legacy_phantom_ref(raw) {
            bail!("{e} — did you mean '{suggest}'? (or `env:{raw}` to read from an environment variable)");
        }
        bail!("{e}");
    }
    Ok(())
}

/// Resolve answers from flags alone (non-interactive / piped stdin / --json).
/// Fails closed listing every absent required flag.
fn resolve_add_answers(args: &BindingAddArgs) -> Result<AddAnswers> {
    let missing = missing_add_flags(args);
    if !missing.is_empty() {
        bail!(
            "cannot add binding: missing {} because prompting is disabled (non-interactive) — \
             run interactively in a terminal, or pass all required flags: \
             `locus binding add <alias> --tenant <tenant> --provider github --account <account> --credential-ref env:VAR --non-interactive`",
            missing.join(" ")
        );
    }
    let alias = args.alias.clone().expect("presence checked");
    validate_name_component("alias", &alias)?;
    let credential_ref = args.credential_ref.clone().expect("presence checked");
    validate_credential_ref_input(&credential_ref)?;
    if let Some(ref v) = args.default_ttl {
        parse_default_ttl(v)?;
    }
    Ok(AddAnswers {
        alias,
        tenant: args.tenant.clone().expect("presence checked"),
        provider: args.provider.clone().expect("presence checked"),
        account: args.account.clone().expect("presence checked"),
        credential_ref,
        project_ref: args.project_ref.clone(),
        team_id: args.team_id.clone(),
        account_id: args.account_id.clone(),
        org: args.org.clone(),
        repos: split_repos(args.repos.as_deref()),
        read_only: args.read_only,
        description: args.description.clone(),
        default_ttl: args.default_ttl.clone(),
    })
}

/// Guided resolution: reuse every flag that was passed, prompt for the rest.
/// Only reachable when stdin is a TTY.
fn resolve_add_answers_interactive(s: &Store, args: &BindingAddArgs) -> Result<AddAnswers> {
    let known: Vec<String> = s
        .list_bindings()
        .map(|l| l.into_iter().map(|b| b.alias).collect())
        .unwrap_or_default();

    let alias = match &args.alias {
        Some(a) => a.clone(),
        None => {
            let v = prompt_value("alias", "<alias>", None, &|v| {
                if let Err(e) = validate_name_component("alias", v) {
                    return Err(format!("{e}"));
                }
                if v.starts_with("locus") {
                    return Err(format!(
                        "alias '{v}' is reserved: aliases starting with 'locus' collide with \
                         the control-tool namespace — choose a different alias"
                    ));
                }
                Ok(())
            })?;
            // An exact alias can be a no-op; compare the completed binding
            // before deciding whether replacement needs confirmation.
            if let Some(best) =
                locus_core::nearest_alias(&v, &known).filter(|_| !known.iter().any(|k| k == &v))
            {
                // Soft nudge only — never a hard block (short aliases collide easily).
                if !prompt_confirm(
                    &format!("similar alias '{best}' already exists — continue with '{v}'?"),
                    false,
                )? {
                    bail!(
                        "{}",
                        binding_add_declined(ALIAS_ABORTED, &v, "similar-alias check")
                    );
                }
            }
            v
        }
    };

    let tenant = match &args.tenant {
        Some(t) => t.clone(),
        None => prompt_value("tenant", "--tenant", Some(&alias), &|_| Ok(()))?,
    };

    let provider = match &args.provider {
        Some(p) => p.clone(),
        None => {
            println!(
                "  providers with built-in adapters: {}",
                known_providers().join(", ").cyan()
            );
            let v = prompt_value("provider", "--provider", None, &|_| Ok(()))?;
            if let Some(w) = unknown_provider_warning(&v) {
                println!("{} {w}", "warning:".yellow().bold());
            }
            v
        }
    };

    let account = match &args.account {
        Some(a) => a.clone(),
        None => prompt_value("account", "--account", None, &|_| Ok(()))?,
    };

    // Provider scope fields (CLI-side convenience table; scope freeze at the
    // gate stays the enforcement).
    let mut project_ref = args.project_ref.clone();
    let mut team_id = args.team_id.clone();
    let mut account_id = args.account_id.clone();
    let mut org = args.org.clone();
    let mut repos = split_repos(args.repos.as_deref());
    for &(field, required) in scope_prompts(&provider) {
        if field == "repos" {
            if repos.is_empty() {
                let v = prompt_optional("repos (comma-separated allowlist, empty = all in org)")?;
                repos = split_repos(v.as_deref());
            }
            continue;
        }
        let slot: &mut Option<String> = match field {
            "project_ref" => &mut project_ref,
            "team_id" => &mut team_id,
            "account_id" => &mut account_id,
            "org" => &mut org,
            _ => continue,
        };
        if slot.is_none() {
            let flag = format!("--{}", field.replace('_', "-"));
            *slot = if required {
                Some(prompt_value(field, &flag, None, &|_| Ok(()))?)
            } else {
                prompt_optional(&format!("{field} (optional)"))?
            };
        }
    }
    let read_only = args.read_only || prompt_confirm("freeze scope read-only?", false)?;

    let credential_ref = match &args.credential_ref {
        Some(c) => {
            validate_credential_ref_input(c)?;
            c.clone()
        }
        None => {
            println!("  credential_ref is a pointer, never the secret itself:");
            println!(
                "    {}  reserved Phantom reference (resolution unsupported; use env:VAR)",
                "phm:NAME".cyan()
            );
            println!(
                "    {}   read an explicitly supplied variable at exec time",
                "env:VAR".cyan()
            );
            prompt_value("credential_ref", "--credential-ref", None, &|v| {
                match CredentialRef::validate(v) {
                    Ok(_) => Ok(()),
                    Err(e) => match migrate_legacy_phantom_ref(v) {
                        Some(suggest) => Err(format!("{e} — did you mean '{suggest}'?")),
                        None => Err(format!("{e}")),
                    },
                }
            })?
        }
    };

    let default_ttl = match &args.default_ttl {
        Some(v) => {
            parse_default_ttl(v)?;
            Some(v.clone())
        }
        None => loop {
            match prompt_optional("default pin ttl (e.g. 2h; empty = policy max_ttl)")? {
                None => break None,
                Some(t) => match parse_pin_ttl(&t) {
                    Ok(_) => break Some(t),
                    Err(e) => eprintln!("  {e}"),
                },
            }
        },
    };

    Ok(AddAnswers {
        alias,
        tenant,
        provider,
        account,
        credential_ref,
        project_ref,
        team_id,
        account_id,
        org,
        repos,
        read_only,
        description: args.description.clone(),
        default_ttl,
    })
}

/// Pure mapping from resolved answers to a Binding (unit-testable).
fn binding_from_answers(a: &AddAnswers) -> Binding {
    let mut scope = Scope {
        project_ref: a.project_ref.clone(),
        team_id: a.team_id.clone(),
        account_id: a.account_id.clone(),
        read_only: if a.read_only { Some(true) } else { None },
        ..Scope::default()
    };
    if let Some(o) = &a.org {
        scope.orgs = vec![o.clone()];
    }
    scope.repos = a.repos.clone();
    Binding::from_body(BindingBody {
        id: format!("bnd_{}", a.alias),
        alias: a.alias.clone(),
        tenant: a.tenant.clone(),
        principal: None,
        description: a.description.clone(),
        policy: Policy {
            default_ttl: a.default_ttl.clone(),
            ..Policy::default()
        },
        providers: vec![ProviderBinding {
            provider: a.provider.clone(),
            account: a.account.clone(),
            credential_ref: a.credential_ref.clone(),
            scope,
            upstream: None,
        }],
    })
}

/// Per-provider guided scope prompts: (field, required).
fn scope_prompts(provider: &str) -> &'static [(&'static str, bool)] {
    match provider.to_ascii_lowercase().as_str() {
        "supabase" => &[("project_ref", true)],
        "vercel" => &[("team_id", true), ("project_ref", false)],
        "github" => &[("org", true), ("repos", false)],
        "aws" | "stripe" | "cloudflare" => &[("account_id", true)],
        _ => &[],
    }
}

fn binding_target_exists(path: &std::path::Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Windows reports a path through a regular file as not found
            // (ERROR_PATH_NOT_FOUND) where Unix reports NotADirectory. Treat an
            // existing non-directory ancestor as an inspection failure on every OS.
            let blocked_by_file = path
                .ancestors()
                .skip(1)
                .find_map(|ancestor| match ancestor.symlink_metadata() {
                    Ok(metadata) => Some(!metadata.is_dir()),
                    Err(_) => None,
                })
                .unwrap_or(false);
            if blocked_by_file {
                Err(error).with_context(|| format!("cannot inspect {}", path.display()))
            } else {
                Ok(false)
            }
        }
        Err(error) => Err(error).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

/// Shared handler for `locus binding add` (guided_default=false) and
/// `locus client add` (guided_default=true). The write path is exactly
/// `Store::save_binding` — validation, bindings lock, reserved-alias check,
/// audit `binding.save`.
const SCOPE_NEEDS_ADAPTER: &str = "`--scope` requires `--from-adapter`: custom frozen selectors come from an installed community adapter's signed contract — \
     add `--from-adapter <id>` (install one with `locus adapter install <id>`), or drop `--scope`";

fn cmd_binding_add(mut args: BindingAddArgs, guided_default: bool, json: bool) -> Result<()> {
    // A dry run against an uninitialized home validates flags only: opening
    // the store would create the home and its seal key.
    let home = locus_core::locus_home()?;
    if args.dry_run && !seal_key_path(&home).exists() {
        if args.from_adapter.is_some() {
            bail!(
                "{} is not initialized: `--from-adapter` needs an installed community adapter and none can exist yet — \
                 run `locus init`, then `locus adapter install <id>`",
                home.display()
            );
        }
        if !args.scope.is_empty() {
            bail!("{SCOPE_NEEDS_ADAPTER}");
        }
        let answers = resolve_add_answers(&args)?;
        let toml = binding_from_answers(&answers).to_toml()?;
        return plans::emit_binding_add_plan(
            plans::binding_add_plan(
                &bindings_dir(&home).join(format!("{}.toml", answers.alias)),
                &answers.alias,
                &toml,
                false,
                false,
            )
            .note(format!(
                "{} is not initialized; `locus init` first",
                home.display()
            )),
            json,
            &toml,
        );
    }
    let s = if args.dry_run {
        dry_run::existing_store()?
    } else {
        store()?
    };
    let community = if let Some(id) = &args.from_adapter {
        let manifest = locus_core::marketplace::load_installed_manifest(s.home(), id)?;
        if args
            .provider
            .as_deref()
            .is_some_and(|provider| provider != manifest.entry.id)
        {
            bail!(
                "--provider `{}` differs from the installed community adapter `{}`; drop `--provider` (it is implied by `--from-adapter`), or pass `--from-adapter {}`'s own id",
                args.provider.as_deref().unwrap_or_default(),
                manifest.entry.id,
                manifest.entry.id
            );
        }
        args.provider = Some(manifest.entry.id.clone());
        Some(manifest)
    } else {
        None
    };
    if community.is_none() && !args.scope.is_empty() {
        bail!("{SCOPE_NEEDS_ADAPTER}");
    }
    let guided = guided_default || args.guided;
    let can_prompt = !args.non_interactive && dry_run::interactive(json);
    let answers = if can_prompt && (guided || !missing_add_flags(&args).is_empty()) {
        resolve_add_answers_interactive(&s, &args)?
    } else {
        resolve_add_answers(&args)?
    };
    // A prompted provider is checked at the prompt; a `--provider` flag (agents,
    // scripts) wrote a typo like `githb` silently. Still written (custom
    // providers are served by upstream MCP recipes), but said on stderr so
    // stdout keeps its --json contract.
    if community.is_none() && args.provider.is_some() {
        if let Some(w) = unknown_provider_warning(&answers.provider) {
            eprintln!("{} {w}", "warning:".yellow().bold());
        }
    }
    let mut b = binding_from_answers(&answers);
    if let Some(manifest) = community {
        if !answers.credential_ref.starts_with("env:") {
            bail!(
                "`--from-adapter` needs an `env:VAR_NAME` credential reference (phm: references cannot be resolved yet); pass `--credential-ref env:VAR_NAME` with the variable exported outside agent context"
            );
        }
        let provider = b
            .providers
            .first_mut()
            .ok_or_else(|| anyhow!("binding has no provider to attach the adapter to; re-run with `--provider <name>` or inspect it with `locus binding show <alias>`"))?;
        for selector in &args.scope {
            let (key, value) = selector.split_once('=').ok_or_else(|| {
                anyhow!("--scope needs the form KEY=VALUE (e.g. `--scope workspace=acme`)")
            })?;
            if !manifest
                .entry
                .frozen_selectors
                .iter()
                .any(|signed| signed == key)
                || [
                    "project_ref",
                    "team_id",
                    "account_id",
                    "read_only",
                    "orgs",
                    "repos",
                    "projects",
                    "env",
                    "tools",
                ]
                .contains(&key)
            {
                bail!(
                    "--scope requires a custom frozen selector signed by this adapter (signed: {}); built-in selectors use their dedicated flags (see `locus binding add --help`)",
                    if manifest.entry.frozen_selectors.is_empty() {
                        "none".to_string()
                    } else {
                        manifest.entry.frozen_selectors.join(", ")
                    }
                );
            }
            if value.is_empty()
                || provider
                    .scope
                    .extra
                    .insert(key.to_owned(), serde_json::from_value(json!(value))?)
                    .is_some()
            {
                bail!("--scope `{key}` has an empty value or was given twice; pass each custom selector once as `--scope {key}=<non-empty value>`");
            }
        }
        *provider = provider.clone().with_community_adapter(manifest)?;
        provider.community_frozen_values()?;
    }
    let toml = b.to_toml()?;

    // An existing binding is never replaced silently: its scope and
    // credential ref would change under every workspace that names it.
    // symlink_metadata: a dangling symlink is an existing entry too.
    let target = s.bindings_dir().join(format!("{}.toml", answers.alias));
    let exists = binding_target_exists(&target)?;
    let identical = exists && !args.force && s.binding_matches(&b)?;

    if args.dry_run {
        let mut plan = plans::binding_add_plan(&target, &answers.alias, &toml, exists, identical);
        if identical {
            plan.note("binding already matches: the real run exits 0 without writing");
        } else if exists && !args.force {
            plan.note("binding exists: the real run refuses without --force");
        }
        return plans::emit_binding_add_plan(&plan, json, &toml);
    }
    if exists && !(args.force || identical || (can_prompt && guided)) {
        bail!(
            "binding '{alias}' already exists; nothing written. \
             Review it with `locus binding show {alias}`, rerun with --force to replace it, \
             or choose another alias",
            alias = answers.alias
        );
    }

    if can_prompt && guided && !identical {
        println!();
        println!("{toml}");
        let question = if exists && !args.force {
            format!("binding '{}' already exists; replace it?", answers.alias)
        } else {
            format!("write binding '{}'?", answers.alias)
        };
        if !prompt_confirm(&question, !exists || args.force)? {
            bail!(
                "{}",
                binding_add_declined(WRITE_ABORTED, &answers.alias, "confirm prompt")
            );
        }
    }

    // Re-checked under the bindings lock: another writer may have created
    // the alias since `exists` was read (or while the prompt waited).
    let (path, changed) = s.create_binding_with_outcome(&b, exists && !identical || args.force)?;
    if json {
        println!(
            "{}",
            serde_json::json!({ "ok": true, "path": path.display().to_string(), "changed": changed })
        );
        return Ok(());
    }
    if !changed {
        println!(
            "{} binding '{}' already matches; nothing written",
            "ok".green().bold(),
            answers.alias
        );
        return Ok(());
    }
    println!("{} wrote {}", "ok".green().bold(), path.display());
    println!();
    println!("   next steps:");
    println!(
        "   {}",
        format!("locus enter {} --ttl 2h", answers.alias).cyan()
    );
    println!("   {}", "locus agent setup --apply".dimmed());
    println!(
        "   {}  {}",
        "locus doctor".dimmed(),
        "(unsupported phm: integration is flagged)".dimmed()
    );
    if answers.credential_ref.starts_with("phm:") {
        println!("   phm: resolution is unsupported; use an explicitly supplied env:VAR reference until a supported scoped bridge exists.");
    }
    Ok(())
}

/// Prompt for a required value on a TTY; fail closed when not interactive.
fn prompt_value(
    label: &str,
    flag_hint: &str,
    default: Option<&str>,
    validate: &dyn Fn(&str) -> std::result::Result<(), String>,
) -> Result<String> {
    use std::io::Write;
    if !dry_run::interactive(JSON_ERRORS.load(std::sync::atomic::Ordering::Relaxed)) {
        bail!(
            "missing {label} — pass {flag_hint} (not an interactive terminal; \
             run `locus binding add` in a terminal or see `locus binding add --help`)"
        );
    }
    loop {
        match default {
            Some(d) => print!("  {label} [{d}]: "),
            None => print!("  {label}: "),
        }
        io::stdout().flush()?;
        let mut line = String::new();
        if io::stdin().read_line(&mut line)? == 0 {
            bail!(
                "missing {label} — input closed before a value was given; \
                 pass {flag_hint} (see `locus binding add --help`)"
            );
        }
        let trimmed = line.trim();
        let v = if trimmed.is_empty() {
            match default {
                Some(d) => d,
                None => {
                    eprintln!("  {label} is required");
                    continue;
                }
            }
        } else {
            trimmed
        };
        match validate(v) {
            Ok(()) => return Ok(v.to_string()),
            Err(msg) => eprintln!("  {msg}"),
        }
    }
}

/// Optional prompt: empty input → None. Non-interactive → None (flags rule).
fn prompt_optional(label: &str) -> Result<Option<String>> {
    use std::io::Write;
    if !dry_run::interactive(JSON_ERRORS.load(std::sync::atomic::Ordering::Relaxed)) {
        return Ok(None);
    }
    print!("  {label}: ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let t = line.trim();
    Ok(if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    })
}

/// Y/n confirm. Non-interactive returns the default (never blocks scripts).
fn prompt_confirm(question: &str, default_yes: bool) -> Result<bool> {
    use std::io::Write;
    if !dry_run::interactive(JSON_ERRORS.load(std::sync::atomic::Ordering::Relaxed)) {
        return Ok(default_yes);
    }
    let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
    print!("  {question} {hint} ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let t = line.trim().to_ascii_lowercase();
    Ok(match t.as_str() {
        "" => default_yes,
        "y" | "yes" => true,
        _ => false,
    })
}

/// A `binding add` prompt declined: keep the shared abort message and name
/// the alias and the command that writes it, so an accidental `n` is a
/// re-run away, not a dead end.
fn binding_add_declined(aborted: &str, alias: &str, stage: &str) -> String {
    format!(
        "{aborted} (declined at the {stage} for binding '{alias}'; \
         retry with `locus binding add {alias} …`)"
    )
}

/// `None` when `provider` has a built-in adapter; otherwise the warning that
/// names the built-ins and the upstream-recipe route.
fn unknown_provider_warning(provider: &str) -> Option<String> {
    if known_providers()
        .iter()
        .any(|p| p.eq_ignore_ascii_case(provider))
    {
        return None;
    }
    Some(format!(
        "no built-in adapter for '{provider}' (built-in: {}) — tools require an upstream MCP recipe (locus upstream list)",
        known_providers().join(", ")
    ))
}

/// Bounds-checked `--ttl` parse. `locus_core::parse_ttl` is lenient (accepts
/// "", zero, negatives) — this wrapper is the fail-closed gate for operator
/// input: min 1m, max 24h.
fn parse_pin_ttl(raw: &str) -> Result<chrono::Duration> {
    parse_bounded_ttl(raw, chrono::Duration::minutes(1), "1m")
}

/// `--default-ttl` on `binding add`: the pin bounds, with the error naming the
/// flag the user actually typed (not `--ttl`).
fn parse_default_ttl(raw: &str) -> Result<chrono::Duration> {
    parse_pin_ttl(raw).map_err(|e| anyhow!("{}", e.to_string().replace("--ttl", "--default-ttl")))
}

/// `--ttl` for minted CI sessions, MCP grants and approval grants
/// (`ci mint|env|run`, `mcp mint`, `approve grant`). Same 24h ceiling as a pin; the floor is 1s, so short-lived
/// expiry probes keep working, but zero or negative (an already-expired
/// session or grant that was still printed) fails closed.
fn parse_mint_ttl(raw: &str) -> Result<chrono::Duration> {
    parse_bounded_ttl(raw, chrono::Duration::seconds(1), "1s")
}

fn parse_bounded_ttl(
    raw: &str,
    min: chrono::Duration,
    min_label: &str,
) -> Result<chrono::Duration> {
    let trimmed = raw.trim();
    let invalid = || {
        anyhow!(
            "invalid --ttl '{raw}': duration could not be parsed — \
             use 30m / 2h / 1d (min {min_label}, max 24h), e.g. `--ttl 2h`"
        )
    };
    if trimmed.is_empty() {
        return Err(invalid());
    }
    let d = parse_ttl(trimmed).map_err(|_| invalid())?;
    if d < min {
        bail!(
            "--ttl {raw} is too short: session TTLs must be at least {min_label} (max 24h) — \
             re-run with e.g. `--ttl {min_label}` or `--ttl 30m`"
        );
    }
    if d > chrono::Duration::hours(24) {
        bail!(
            "--ttl {raw} is too long: session TTLs are capped at 24h — \
             re-run with `--ttl 24h`, or set `policy.max_ttl` in the binding TOML \
             (and `policy.max_session_lifetime` to extend via `locus renew`)"
        );
    }
    Ok(d)
}

/// "(at 14:05 — in 2h)" — when a pin expires, as local wall-clock time plus
/// the time left, for `enter` / `switch` / `pin` output.
fn expiry_hint(expires_at: chrono::DateTime<chrono::Utc>) -> String {
    format!(
        "(at {} — in {})",
        local_time::hhmm(expires_at),
        human_dur(expires_at - chrono::Utc::now())
    )
}

/// "2h", "1h30m", "45m", "90s" — humanized duration for operator output.
fn human_dur(d: chrono::Duration) -> String {
    let secs = d.num_seconds().max(0);
    if secs < 120 {
        return format!("{secs}s");
    }
    let mins = secs / 60;
    let (h, m) = (mins / 60, mins % 60);
    if h > 0 && m > 0 {
        format!("{h}h{m}m")
    } else if h > 0 {
        format!("{h}h")
    } else {
        format!("{m}m")
    }
}

fn cmd_workspace(
    default: String,
    allow: Option<String>,
    require_pin: bool,
    force: bool,
    json: bool,
    dry_run: bool,
) -> Result<()> {
    if dry_run {
        let planned = plan_workspace_file(&cwd(), default, allow, require_pin, force)?;
        let toml = planned.config.to_toml()?;
        let missing: Vec<String> = dry_run::existing_store()
            .and_then(|s| Ok(s.list_bindings()?))
            .map(|known| {
                let known: Vec<&str> = known.iter().map(|b| b.alias.as_str()).collect();
                missing_workspace_aliases(&planned.config.allowed_bindings, &known)
                    .into_iter()
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let mut plan = dry_run::Plan::new("locus workspace");
        plan.write_file(
            &planned.path,
            Some(format!(
                "default_binding={}",
                planned.config.default_binding.as_deref().unwrap_or("-")
            )),
        )
        .needs_control()
        .with("default_binding", &planned.config.default_binding)
        .with("allowed_bindings", &planned.config.allowed_bindings)
        .with("require_pin", planned.config.require_pin)
        .with("unknown_bindings", &missing)
        .with("toml", toml);
        for alias in &missing {
            plan.note(format!("binding '{alias}' does not exist yet"));
        }
        return plan.emit(json);
    }
    require_local_control_boundary("locus workspace")?;
    let written = write_workspace_file(&cwd(), default, allow, require_pin, force)?;
    // Advisory only: README/e2e flows name aliases before they exist locally,
    // so a missing binding is a warning (stderr, exit 0), not a rejection.
    // An unreadable store yields no warning and an empty `unknown_bindings`.
    let missing: Vec<String> = store()
        .and_then(|s| Ok(s.list_bindings()?))
        .map(|known| {
            let known: Vec<&str> = known.iter().map(|b| b.alias.as_str()).collect();
            missing_workspace_aliases(&written.config.allowed_bindings, &known)
                .into_iter()
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "ok": true,
                "path": written.path.display().to_string(),
                "default_binding": written.config.default_binding,
                "allowed_bindings": written.config.allowed_bindings,
                "require_pin": written.config.require_pin,
                "unknown_bindings": missing,
            }))?
        );
        return Ok(());
    }
    println!("{} wrote {}", "ok".green().bold(), written.path.display());
    for alias in &missing {
        eprintln!(
            "{} binding '{alias}' does not exist yet; `locus enter {alias}` will fail until you add it: locus binding add {alias} --tenant <tenant> --provider github --account <account> --credential-ref env:VAR",
            "warning:".yellow().bold(),
        );
    }
    Ok(())
}

struct WorkspaceWrite {
    path: PathBuf,
    config: WorkspaceConfig,
}

fn write_workspace_file(
    dir: &Path,
    default: String,
    allow: Option<String>,
    require_pin: bool,
    force: bool,
) -> Result<WorkspaceWrite> {
    let WorkspaceWrite { path, config } =
        plan_workspace_file(dir, default, allow, require_pin, force)?;
    let path = locus_core::stage_file_replace(&path, config.to_toml()?.as_bytes())?.commit()?;
    Ok(WorkspaceWrite { path, config })
}

/// The `.locus.toml` [`write_workspace_file`] would write, refusals included.
fn plan_workspace_file(
    dir: &Path,
    default: String,
    allow: Option<String>,
    require_pin: bool,
    force: bool,
) -> Result<WorkspaceWrite> {
    let path = dir.join(".locus.toml");
    // Without following a final symlink: a dangling `.locus.toml` link reads
    // as absent through `exists()`, and writing through it created the link's
    // target outside the project.
    if locus_core::path_entry_exists(&path) && !force {
        let safe_default = locus_core::recovery::alias_or_placeholder(&default);
        bail!(
            "refusing to overwrite existing workspace policy at {}: nothing was written — \
             edit {} directly or re-run `locus workspace --default {safe_default} --force`",
            path.display(),
            path.display()
        );
    }
    let mut allowed = vec![default.clone()];
    if let Some(a) = allow {
        for part in a.split(',') {
            let p = part.trim();
            if !p.is_empty() && !allowed.iter().any(|x| x == p) {
                allowed.push(p.into());
            }
        }
    }
    let config = WorkspaceConfig {
        version: 1,
        default_binding: Some(default),
        allowed_bindings: allowed,
        require_pin,
        child_rss_cap_bytes: None,
    };
    Ok(WorkspaceWrite { path, config })
}

/// Workspace aliases (default first, then allowlist) with no local binding.
fn missing_workspace_aliases<'a>(aliases: &'a [String], known: &[&str]) -> Vec<&'a str> {
    aliases
        .iter()
        .map(String::as_str)
        .filter(|a| !known.contains(a))
        .collect()
}

/// Adds the shared `ashlr.doctor` v1 wrapper (ashlr-stack
/// docs/ashlr-handshake.md, "Doctor JSON") to `locus doctor --json`.
/// Additive: every existing report field stays.
/// Mapping: verdict SAFE ok, WARN warn, UNSAFE fail; a refused Phantom
/// preflight is fail; findings map info/warn/unsafe to info/warn/fail.
fn add_doctor_envelope(value: &mut serde_json::Value, preflight_refused: bool) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    let native = obj
        .get("verdict")
        .and_then(|v| v.as_str())
        .unwrap_or("UNKNOWN")
        .to_string();
    let mut checks: Vec<serde_json::Value> = obj
        .get("findings")
        .and_then(|f| f.as_array())
        .map(|a| {
            a.iter()
                .map(|f| {
                    let status = match f["severity"]
                        .as_str()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .as_str()
                    {
                        "info" => "info",
                        "warn" => "warn",
                        _ => "fail",
                    };
                    let id: String = f["code"]
                        .as_str()
                        .unwrap_or("finding")
                        .to_ascii_lowercase()
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                        .collect();
                    serde_json::json!({
                        "id": id.trim_matches('-'),
                        "status": status,
                        "summary": f["message"].as_str().unwrap_or(""),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    if preflight_refused {
        checks.push(serde_json::json!({
            "id": "phantom-preflight",
            "status": "fail",
            "summary": "phantom preflight refused",
        }));
    }
    let status = match native.to_ascii_uppercase().as_str() {
        "SAFE" if preflight_refused => "fail",
        "SAFE" => "ok",
        "WARN" => "warn",
        _ => "fail",
    };
    // A fail check under a WARN verdict is not expected, but never report it as less than fail.
    let status = if checks.iter().any(|c| c["status"] == "fail") {
        "fail"
    } else {
        status
    };
    obj.insert("kind".into(), "ashlr.doctor".into());
    obj.insert("schema_version".into(), 1.into());
    obj.insert("tool".into(), "locus".into());
    obj.insert("status".into(), status.into());
    obj.insert("native_status".into(), native.into());
    obj.insert("checks".into(), checks.into());
}

/// `locus autopin suggest [--apply]`. `--apply --dry-run` plans the
/// `.locus.toml` write; the suggestion itself is read-only.
fn cmd_autopin_suggest(apply: bool, json: bool, dry_run: bool) -> Result<()> {
    if apply && dry_run {
        let s = dry_run::existing_store()?;
        let here = cwd();
        let (report, target) = s.autopin_suggestion_plan(&here)?;
        let alias = report.suggestion.as_deref().expect("validated suggestion");
        let mut plan = dry_run::Plan::new("locus autopin suggest --apply");
        plan.write_file(&target, Some(format!("default_binding = \"{alias}\"")))
            .needs_control()
            .with("suggestion", alias)
            .with("report", &report);
        return plan.emit(json);
    }
    let here = cwd();
    let (report, written) = if apply {
        let (r, f) = store()?.autopin_apply_suggestion(&here)?;
        (r, Some(f))
    } else {
        let home = locus_core::locus_home()?;
        (locus_core::autopin_suggest::suggest(&home, &here)?, None)
    };
    if json {
        let value = serde_json::json!({
            "report": report,
            "applied": written.is_some(),
            "written": written.as_ref().map(|p| p.display().to_string()),
        });
        return json_out::print(json_out::AUTOPIN_SUGGEST, &value);
    }
    match report.reason {
        "history_disabled" => println!(
            "pin history is disabled ([history] enabled = false or LOCUS_PIN_HISTORY=0); nothing to suggest"
        ),
        "no_remote" => println!("no git remote in this directory; nothing to suggest"),
        "no_history" => println!("no pin history for this repo yet; nothing to suggest"),
        _ => {}
    }
    for c in &report.candidates {
        println!(
            "  {:<20} pins {:>3}  mismatches {:>3}  score {:>3}  last seen {}",
            c.alias,
            c.pins,
            c.mismatches,
            c.score,
            c.last_seen.as_deref().unwrap_or("-")
        );
    }
    match (&report.suggestion, report.reason) {
        (Some(a), _) => match &written {
            Some(f) => println!("applied: default_binding = \"{a}\" in {}", f.display()),
            None => println!(
                "suggested binding: {a}\n  apply: locus autopin suggest --apply   # needs LOCUS_CONTROL_CAPABILITY"
            ),
        },
        (None, "thin_evidence") => println!(
            "not enough evidence yet (need a score of at least {}); no suggestion",
            report.min_score
        ),
        (None, "tied") => println!("top aliases are tied; no suggestion"),
        _ => {}
    }
    Ok(())
}

/// `locus doctor --fix [--apply]`: preview, then (only with `--apply`) make
/// the repairs planned by `locus_core::doctor_fix`. In a Phantom project
/// (cwd has `.phantom.toml`) the value-free `phantom list --json` probe in
/// `phm_names` supplies the name list; otherwise, or on any probe failure,
/// every `phm:` reference is reported as unavailable (fail closed). Output
/// carries binding aliases, provider labels and file paths only, never
/// reference strings or Phantom names.
///
/// Exit codes: 0 when there is nothing to fix, the preview listed fixes, or
/// every fix applied; 1 when an applied fix was refused or skipped.
///
/// `--dry-run` prints the same fixes as a `locus.plan.v1` plan.
fn cmd_doctor_fix(json: bool, apply: bool, dry_run: bool) -> Result<()> {
    if apply && dry_run {
        return Err(UsageError("--apply cannot be combined with --dry-run".into()).into());
    }
    // The preview is documented as writing nothing. Opening the store would
    // initialize a fresh LOCUS_HOME (directories and daemon.key), so a dry run
    // without a home reports an empty plan instead (handshake contract v1,
    // gated capability `doctor-fix`).
    // A dry run never opens (and so never creates) the store either.
    let home = locus_core::store::locus_home()?;
    let initialized = seal_key_path(&home).is_file();
    if !apply && (!home.exists() || (dry_run && !initialized)) {
        let plan = locus_core::doctor_fix::FixPlan::default();
        // No bindings exist yet, so no Phantom name list is needed.
        let names = phm_names::NamesStatus::Unavailable {
            reason: "no_locus_home",
        };
        if json {
            let value = serde_json::json!({
                "mode": "dry_run",
                "phantom_names": names,
                "plan": plan,
                "outcome": Option::<locus_core::doctor_fix::FixOutcome>::None,
            });
            if dry_run {
                return plans::doctor_fix_plan(&plan, &value).emit(json);
            }
            json_out::print(json_out::DOCTOR_FIX, &value)?;
        } else if dry_run {
            plans::doctor_fix_plan(&plan, &serde_json::Value::Null)
                .note("locus home not initialized; run `locus init` first")
                .emit(false)?;
        } else {
            print_doctor_fix_human(&plan, None, false);
            println!("locus home not initialized; run `locus init` first");
        }
        return Ok(());
    }
    let s = if dry_run {
        dry_run::existing_store()?
    } else {
        store()?
    };
    let here = cwd();
    // Value-free `phantom list --json`, only here (never on a resolution path)
    // and only when this directory is a Phantom project. Fails closed to None.
    let mut names = phm_names::probe(&here);
    if names.names.as_ref().is_some_and(|n| n.is_empty()) {
        // Guard: an empty list with phm refs present reads as unavailable,
        // never dangling (a locked vault on older Phantom prints `[]`).
        let unverified = locus_core::doctor_fix::plan_fixes(&s, &here, None)?;
        if unverified
            .report_only
            .iter()
            .any(|r| r.code == "phm_unavailable")
        {
            names = phm_names::empty_list();
        }
    }
    let plan = locus_core::doctor_fix::plan_fixes(&s, &here, names.names.as_ref())?;
    let outcome = if apply && !plan.fixes.is_empty() {
        Some(locus_core::doctor_fix::apply_fixes(&s, &plan)?)
    } else {
        None
    };
    let failed = outcome.as_ref().is_some_and(|o| !o.all_applied());

    if json {
        let value = serde_json::json!({
            "mode": if apply { "apply" } else { "dry_run" },
            "phantom_names": names.status,
            "plan": plan,
            "outcome": outcome,
        });
        if dry_run {
            return plans::doctor_fix_plan(&plan, &value).emit(json);
        }
        json_out::print(json_out::DOCTOR_FIX, &value)?;
    } else if dry_run {
        plans::doctor_fix_plan(&plan, &serde_json::Value::Null).emit(false)?;
    } else {
        print_doctor_fix_human(&plan, outcome.as_ref(), apply);
        match &names.status {
            phm_names::NamesStatus::Listed { count } => {
                println!(
                    "phantom names: listed ({count}); phm references were checked against them"
                )
            }
            phm_names::NamesStatus::Unavailable { reason } => {
                println!("phantom names: unavailable ({reason}); phm references are unverified")
            }
        }
    }
    if failed {
        exit::ExitCode::Failure.exit();
    }
    Ok(())
}

fn print_doctor_fix_human(
    plan: &locus_core::doctor_fix::FixPlan,
    outcome: Option<&locus_core::doctor_fix::FixOutcome>,
    apply: bool,
) {
    if plan.fixes.is_empty() {
        println!("doctor --fix: nothing to repair");
    } else if let Some(out) = outcome {
        println!("doctor --fix --apply:");
        for r in &out.results {
            let mark = if r.applied { "fixed  " } else { "skipped" };
            println!("  {mark} {}", r.fix.describe());
            if let Some(b) = &r.backup {
                println!("          backup: {}", b.display());
            }
            if let Some(m) = &r.message {
                println!("          {m}");
            }
        }
    } else {
        println!("doctor --fix (dry run, nothing written):");
        for f in &plan.fixes {
            println!("  would fix  {}", f.describe());
        }
        if !apply {
            println!("Run `locus doctor --fix --apply` to make these changes (each file is backed up first).");
        }
    }
    if !plan.report_only.is_empty() {
        println!("Needs a manual look (never changed automatically):");
        for r in &plan.report_only {
            let who = r
                .alias
                .as_deref()
                .map(|a| format!("binding '{a}': "))
                .or_else(|| r.file.as_ref().map(|f| format!("{}: ", f.display())))
                .unwrap_or_default();
            println!("  [{}] {who}{}", r.code, r.message);
        }
    }
}

/// AI-native agent plane: setup / doctor / report.
fn cmd_agent(sub: AgentCmd, json: bool, dry_run: bool) -> Result<()> {
    match sub {
        AgentCmd::Setup {
            client,
            claude_scope,
            apply,
            workspace,
            mcp_bin,
        } => cmd_agent_setup(
            &client,
            &claude_scope,
            apply,
            dry_run,
            workspace,
            mcp_bin,
            json,
        ),
        AgentCmd::Doctor => cmd_agent_readiness(json, json_out::AGENT_DOCTOR),
        AgentCmd::Report { json: report_json } => {
            cmd_agent_readiness(json || report_json, json_out::AGENT_REPORT)
        }
    }
}

/// Northstar goal progress from `GOALS.md` (or embedded fallback).
fn cmd_goal(sub: GoalCmd, json: bool) -> Result<()> {
    match sub {
        GoalCmd::Status => cmd_goal_status(json),
    }
}

fn cmd_verify(sub: VerifyCmd, json: bool) -> Result<()> {
    match sub {
        VerifyCmd::Claim { text } => cmd_verify_claim(&text, json),
        VerifyCmd::Session => cmd_verify_session(json),
    }
}

fn cmd_verify_claim(text: &str, json: bool) -> Result<()> {
    let s = store()?;
    let _ = s.check_drift_and_freeze();
    let who = s.whoami().ok();
    let result = verify_claim(text, who.as_ref());
    let binding = who
        .as_ref()
        .map(|w| w.binding_alias.as_str())
        .unwrap_or("-");
    let _ = s.audit(
        "verify.claim",
        binding,
        Some(json!({
            "confidence": result.confidence.as_str(),
            "needs_tool": result.needs_tool,
            "signals": result.signals,
            "claim_len": result.claim.len(),
            "claim_preview": result.claim.chars().take(120).collect::<String>(),
        })),
    );

    if json {
        return json_out::print(json_out::VERIFY_CLAIM, &result);
    }

    // Structured human view — same fields as the JSON contract.
    println!(
        "{} verify claim  confidence={}  needs_tool={}",
        "locus".magenta().bold(),
        match result.confidence.as_str() {
            "high" => result.confidence.as_str().green().to_string(),
            "medium" => result.confidence.as_str().cyan().to_string(),
            "low" => result.confidence.as_str().yellow().to_string(),
            _ => result.confidence.as_str().dimmed().to_string(),
        },
        if result.needs_tool {
            "true".yellow().to_string()
        } else {
            "false".dimmed().to_string()
        }
    );
    println!("  claim       {}", result.claim);
    if !result.signals.is_empty() {
        println!("  signals     {}", result.signals.join(", ").dimmed());
    }
    if let Some(ref g) = result.grounding {
        println!(
            "  grounding   {}  pin={}  tenant={}  seal={}{}",
            g.kind.cyan(),
            g.binding_alias.cyan().bold(),
            g.tenant.yellow(),
            if g.seal_ok {
                "ok".green().to_string()
            } else {
                "BAD".red().to_string()
            },
            if g.frozen {
                format!("  {}", "FROZEN".red().bold())
            } else {
                String::new()
            }
        );
    }
    println!("  suggestion  {}", result.suggestion);
    // Always emit machine JSON line for pipelines that ignore human formatting.
    json_out::print_line(json_out::VERIFY_CLAIM, &result)?;
    Ok(())
}

fn cmd_verify_session(json: bool) -> Result<()> {
    let s = store()?;
    let cwd = cwd();
    let external = locus_core::gather_doctor_external(cwd.clone());
    let mut pack = verify_session(&s, &cwd, external)?;
    // Same finding pack as `locus doctor` / `locus watch`: hub consumers treat
    // `verify session --json` and `watch --once --json` as interchangeable
    // heartbeat probes (integrations/phantom/locus.ts), so both must agree
    // on session_ok for identical operator-shell state.
    let cap_status = locus_core::control_capability_status(s.home());
    attach_control_capability_findings(s.home(), &cap_status, &mut pack);
    let binding = pack
        .whoami
        .as_ref()
        .map(|w| w.binding_alias.as_str())
        .unwrap_or("-");
    // Through the broker when one is live, like `session.exec`: the same
    // record, with its fsync off this probe's exit path.
    let _ = s.audit_via_broker(
        "verify.session",
        binding,
        Some(json!({
            "session_ok": pack.session_ok,
            "safe_next": pack.safe_next.action,
            "doctor_verdict": pack.doctor.verdict,
            "doctor_ok": pack.doctor.ok,
            "has_whoami": pack.whoami.is_some(),
        })),
    );

    if json {
        json_out::print(json_out::VERIFY_SESSION, &pack)?;
        return verify_session_exit(pack.session_ok);
    }

    println!(
        "{} verify session  session_ok={}  safe_next={}  doctor={}",
        "locus".magenta().bold(),
        if pack.session_ok {
            "true".green().to_string()
        } else {
            "false".yellow().to_string()
        },
        pack.safe_next.action.cyan(),
        pack.doctor.verdict.as_str().dimmed()
    );
    if let Some(ref w) = pack.whoami {
        println!(
            "  whoami      pin={}  tenant={}  seal={}",
            w.binding_alias.cyan().bold(),
            w.tenant.yellow(),
            if w.seal_ok {
                "ok".green().to_string()
            } else {
                "BAD".red().to_string()
            }
        );
    } else {
        println!("  whoami      {}", "(unpinned)".dimmed());
    }
    println!(
        "  doctor      verdict={}  ok={}  findings={}",
        pack.doctor.verdict.as_str(),
        pack.doctor.ok,
        pack.doctor.findings.len()
    );
    println!(
        "  safe_next   {} — {}",
        pack.safe_next.action, pack.safe_next.message
    );
    if let Some(ref cmd) = pack.safe_next.command {
        println!("  command     {}", cmd.cyan());
    }
    // Machine JSON line for pipelines.
    json_out::print_line(json_out::VERIFY_SESSION, &pack)?;
    verify_session_exit(pack.session_ok)
}

fn verify_session_exit(session_ok: bool) -> Result<()> {
    if session_ok {
        Ok(())
    } else {
        bail!("session verification is not ready (session_ok=false); run `locus whoami` to see why, then `locus enter <alias>` to re-pin")
    }
}

fn cmd_goal_status(json: bool) -> Result<()> {
    let found = find_goals_md();
    let (source, path, milestones) = match &found {
        Some(p) => {
            let body =
                std::fs::read_to_string(p).with_context(|| format!("read {}", p.display()))?;
            (
                "goals_md",
                Some(p.display().to_string()),
                parse_goals_milestones(&body),
            )
        }
        None => ("embedded", None, embedded_goal_milestones()),
    };

    let total_done: usize = milestones.iter().map(|m| m.done).sum();
    let total_items: usize = milestones.iter().map(|m| m.total).sum();
    let total_remaining = total_items.saturating_sub(total_done);

    if json {
        json_out::print(
            json_out::GOAL_STATUS,
            &json!({
                "version": VERSION,
                "vision": "wrong-account impossible · AI-native · hub-native",
                "source": source,
                "path": path,
                "metrics": {
                    "wrong_account_incidents": "0 / dogfood quarter",
                    "time_to_safe_context": "<15s",
                    "agent_report_ready": "status=ready before mutate",
                },
                "milestones": milestones.iter().map(|m| json!({
                    "id": m.id,
                    "title": m.title,
                    "state": m.state,
                    "done": m.done,
                    "total": m.total,
                    "remaining": m.total.saturating_sub(m.done),
                })).collect::<Vec<_>>(),
                "totals": {
                    "done": total_done,
                    "total": total_items,
                    "remaining": total_remaining,
                },
            }),
        )?;
        return Ok(());
    }

    println!(
        "{}  {}",
        "locus goal".bold(),
        "wrong-account impossible · AI-native · hub-native".dimmed()
    );
    match &path {
        Some(p) => println!("  source   GOALS.md  {}", p.dimmed()),
        None => println!(
            "  source   embedded milestones  {}",
            "(no GOALS.md in cwd/parents)".dimmed()
        ),
    }
    println!();
    println!(
        "  {}  0 wrong-account  ·  <15s enter  ·  agent report ready",
        "metrics".bold()
    );
    println!();

    if milestones.is_empty() {
        println!(
            "  no milestones found — add `### M1 — Title · **in progress**` sections with `- [ ]` / `- [x]` items to {}",
            path.as_deref().unwrap_or("GOALS.md")
        );
        return Ok(());
    }
    for m in &milestones {
        let mark = match m.state.as_str() {
            "done" => "✓".green().bold(),
            "in_progress" | "mostly_done" => "…".yellow().bold(),
            _ => "·".dimmed(),
        };
        let counts = if m.total > 0 {
            format!("{}/{}", m.done, m.total)
        } else {
            "—".into()
        };
        println!(
            "  {} {}  {:<14}  {}  {}",
            mark,
            m.id.bold(),
            m.state,
            counts.dimmed(),
            m.title
        );
    }

    println!();
    println!(
        "  progress  {} done · {} remaining · {} total",
        total_done.to_string().green(),
        total_remaining.to_string().yellow(),
        total_items
    );
    println!();
    println!(
        "  {}  edit checkboxes in GOALS.md  ·  hub: locus agent report --json",
        "next".dimmed()
    );
    Ok(())
}

#[derive(Clone, Debug)]
struct GoalMilestone {
    id: String,
    title: String,
    state: String,
    done: usize,
    total: usize,
}

/// Walk cwd → parents for `GOALS.md` (cap 12 levels).
fn find_goals_md() -> Option<PathBuf> {
    let mut dir = cwd();
    for _ in 0..12 {
        let candidate = dir.join("GOALS.md");
        if candidate.is_file() {
            return Some(candidate);
        }
        if !dir.pop() {
            break;
        }
    }
    None
}

/// Parse `### M1 — Title · **state**` sections and `- [x]` / `- [ ]` items.
fn parse_goals_milestones(body: &str) -> Vec<GoalMilestone> {
    let mut out: Vec<GoalMilestone> = Vec::new();
    let mut current: Option<GoalMilestone> = None;

    for line in body.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("### ") {
            if let Some(m) = current.take() {
                out.push(m);
            }
            // e.g. "M1 — Identity plane (core) · **done** (v0.1.0)"
            let id = rest
                .split_whitespace()
                .next()
                .unwrap_or("M?")
                .trim_end_matches(['.', ':'])
                .to_string();
            let title = rest.split('·').next().unwrap_or(rest).trim().to_string();
            let lower = rest.to_ascii_lowercase();
            let state = if lower.contains("**done**") && !lower.contains("mostly") {
                "done".into()
            } else if lower.contains("mostly done") || lower.contains("mostly_done") {
                "mostly_done".into()
            } else if lower.contains("in progress") || lower.contains("in_progress") {
                "in_progress".into()
            } else if lower.contains("future") {
                "future".into()
            } else {
                "unknown".into()
            };
            current = Some(GoalMilestone {
                id,
                title,
                state,
                done: 0,
                total: 0,
            });
            continue;
        }

        if let Some(m) = current.as_mut() {
            let lower = trimmed.to_ascii_lowercase();
            // Markdown task list: - [x] / - [ ] / * [X]
            if lower.starts_with("- [x]") || lower.starts_with("* [x]") {
                m.done += 1;
                m.total += 1;
            } else if lower.starts_with("- [ ]") || lower.starts_with("* [ ]") {
                m.total += 1;
            }
        }
    }
    if let Some(m) = current.take() {
        out.push(m);
    }
    out
}

fn embedded_goal_milestones() -> Vec<GoalMilestone> {
    vec![
        GoalMilestone {
            id: "M1".into(),
            title: "M1 — Identity plane (core)".into(),
            state: "done".into(),
            done: 9,
            total: 9,
        },
        GoalMilestone {
            id: "M2".into(),
            title: "M2 — Firm UX".into(),
            state: "done".into(),
            done: 7,
            total: 7,
        },
        GoalMilestone {
            id: "M3".into(),
            title: "M3 — AI surface".into(),
            state: "mostly_done".into(),
            done: 7,
            total: 9,
        },
        GoalMilestone {
            id: "M4".into(),
            title: "M4 — Hub composition".into(),
            state: "in_progress".into(),
            done: 5,
            total: 9,
        },
        GoalMilestone {
            id: "M5".into(),
            title: "M5 — Verification plane".into(),
            state: "partial".into(),
            done: 6,
            total: 10,
        },
    ]
}

fn gather_doctor_report(s: &Store) -> Result<locus_core::DoctorReport> {
    let mut report = build_doctor_report(s, locus_core::gather_doctor_external(cwd()))?;
    // Operator-shell control capability readiness. CLI-only by design:
    // locus-mcp runs executor-restricted and legitimately lacks the control
    // capability, so these findings never attach to MCP doctor surfaces.
    let status = locus_core::control_capability_status(s.home());
    for f in locus_core::control_capability_findings(&status, s.home()) {
        report.push_finding(f.severity, &f.code, f.message);
    }
    Ok(report)
}

/// Attach operator-shell control-capability findings to a `verify_session`
/// pack and re-derive `session_ok` from the escalated doctor verdict.
///
/// Keeps `locus watch` and `locus verify session` on the same finding pack
/// as `locus doctor` ([`gather_doctor_report`]), so the two hub heartbeat
/// probes never disagree on `session_ok` for identical operator-shell state.
/// CLI-only by design: locus-mcp runs
/// executor-restricted and legitimately lacks the control capability, so
/// these findings never attach to MCP verify_session surfaces. Env-free core
/// (status passed in) so tests are deterministic under ambient
/// `LOCUS_CONTROL_CAPABILITY`.
fn attach_control_capability_findings(
    home: &Path,
    status: &locus_core::ControlCapabilityStatus,
    pack: &mut locus_core::SessionVerificationPack,
) {
    for f in locus_core::control_capability_findings(status, home) {
        pack.doctor.push_finding(f.severity, &f.code, f.message);
    }
    pack.session_ok = pack.doctor.ok && pack.safe_next.ready;
}

fn build_hub_agent_report(s: &Store) -> Result<locus_core::AgentReport> {
    let doctor = gather_doctor_report(s)?;
    let user_home = locus_core::store::user_home_dir();
    let mut opts = probe_agent_options(&cwd(), user_home.as_deref());
    opts.home_ready = s.seal_key_path().exists() && s.home().exists();
    Ok(agent_report_from_doctor(doctor, opts))
}

fn print_agent_report_human(report: &locus_core::AgentReport) {
    let status_s = match report.status {
        AgentStatus::Ready => "ready".green().bold().to_string(),
        AgentStatus::Protected => "protected".yellow().bold().to_string(),
        AgentStatus::Unsafe => "unsafe".red().bold().to_string(),
    };
    println!(
        "{} agent readiness  {}  v{}",
        "locus".magenta().bold(),
        status_s,
        report.version
    );
    println!(
        "  ready     {}",
        if report.ready {
            "true".green().to_string()
        } else {
            "false".yellow().to_string()
        }
    );
    let d = &report.doctor;
    let dv = match d.verdict {
        DoctorVerdict::Safe => "SAFE".green().bold().to_string(),
        DoctorVerdict::Warn => "WARN".yellow().bold().to_string(),
        DoctorVerdict::Unsafe => "UNSAFE".red().bold().to_string(),
    };
    println!(
        "  doctor    {}  seal={}  bindings={}  pending={}",
        dv,
        if d.seal_ok {
            "ok".green().to_string()
        } else {
            "FAIL".red().to_string()
        },
        d.bindings,
        d.pending_approvals
    );
    if let Some(ref pin) = report.pin {
        println!(
            "  pin       {}  tenant={}  seal={}{}",
            pin.alias.cyan().bold(),
            pin.tenant.yellow(),
            if pin.seal_ok {
                "ok".green().to_string()
            } else {
                "FAIL".red().to_string()
            },
            if pin.expired {
                format!("  {}", "EXPIRED".red().bold())
            } else {
                String::new()
            }
        );
    } else {
        println!("  pin       {}", "none".dimmed());
    }
    let yn = |v: bool| {
        if v {
            "yes".green().to_string()
        } else {
            "no".dimmed().to_string()
        }
    };
    println!(
        "  mcp       claude={}  cursor={}  codex={}  grok={}  gemini={}",
        yn(report.mcp_registered.claude),
        yn(report.mcp_registered.cursor),
        yn(report.mcp_registered.codex),
        yn(report.mcp_registered.grok),
        yn(report.mcp_registered.gemini)
    );
    if report.findings.is_empty() {
        println!(
            "  {}",
            "all clear — identity plane ready for agent work"
                .green()
                .bold()
        );
    } else {
        println!("  findings");
        for f in &report.findings {
            println!("    · {f}");
        }
    }
    if !report.next_steps.is_empty() {
        println!("  next");
        for s in &report.next_steps {
            println!("    {} {}", "→".dimmed(), s.cyan());
        }
    }
    println!(
        "  commands  {}  ·  {}",
        report.commands.enter.dimmed(),
        report.commands.whoami.dimmed()
    );
    println!(
        "  {}",
        "machine contract: locus agent report --json".dimmed()
    );
}

/// `locus agent doctor` / `locus agent report`: the same readiness report
/// under each command's schema id. Exit: ready=0, protected=1, unsafe=2.
fn cmd_agent_readiness(json: bool, schema: &str) -> Result<()> {
    let s = store()?;
    let _ = s.check_drift_and_freeze()?;
    let report = build_hub_agent_report(&s)?;
    if json {
        json_out::print(schema, &report)?;
    } else {
        print_agent_report_human(&report);
    }
    exit::ExitCode::from_agent(report.status).exit_unless_success();
    Ok(())
}

fn cmd_agent_setup(
    client: &str,
    claude_scope: &str,
    apply: bool,
    dry_run: bool,
    write_workspace: bool,
    mcp_bin: Option<String>,
    json: bool,
) -> Result<()> {
    if !apply && !dry_run {
        bail!(
            "refused to modify AI client configs: neither --apply nor --dry-run was passed (mutating setup requires explicit intent) — \
             preview changes with `locus agent setup --dry-run` or write them with `locus agent setup --apply`"
        );
    }
    if apply && dry_run {
        // Exit 1, as before the global `--dry-run`: callers match on it.
        bail!(
            "pass only one of --apply or --dry-run: one writes AI client configs and the other only previews them — \
             preview with `locus agent setup --dry-run`, then write with `locus agent setup --apply`"
        );
    }
    if apply {
        require_local_control_boundary("locus agent setup --apply")?;
    }
    // clap restricts `--claude-scope` to project|user.
    let claude_user_scope = claude_scope == "user";
    let clients: Vec<&str> = match client {
        // `all` covers clients with a known on-disk config path — including
        // Grok Build (`~/.grok/config.toml`, Codex-style TOML). `generic`
        // stays print-only and must be asked for explicitly.
        "all" => vec!["claude", "cursor", "codex", "grok", "gemini"],
        "claude" | "cursor" | "codex" | "grok" | "gemini" | "generic" => vec![client],
        other => {
            bail!(
                "unknown client '{other}': Locus has no agent setup target for that client — \
                 run `locus agent setup --client all --dry-run` or `locus agent setup --client claude --apply` \
                 (use claude|cursor|codex|grok|gemini|generic|all)"
            )
        }
    };
    // User-scope Claude registration goes through the claude CLI — Locus
    // never hand-edits `~/.claude.json` (mixed runtime state owned by Claude
    // Code, no stability guarantee). Resolve the CLI up front; refuse to
    // apply without it.
    let claude_cli: Option<PathBuf> = if claude_user_scope && clients.contains(&"claude") {
        let found = locus_core::find_on_path("claude");
        if apply && found.is_none() {
            bail!(
                "--claude-scope user requires the `claude` CLI on PATH \
                 (user-scope servers live in ~/.claude.json, which Locus never \
                 edits directly).\n  \
                 Install Claude Code, or register manually:\n    \
                 claude mcp add-json locus '<server-json>' --scope user\n  \
                 Or use --claude-scope project (writes project .mcp.json)."
            );
        }
        found
    } else {
        None
    };

    // Ensure ~/.locus (or LOCUS_HOME) exists — init layout + seal key if
    // needed. A dry run only plans it: opening the store would create it.
    let mut plan = dry_run::Plan::new("locus agent setup");
    // The real run goes through require_local_control_boundary.
    plan.needs_control();
    let home = if apply {
        store()?.home().to_path_buf()
    } else {
        let home = locus_core::locus_home()?;
        if !seal_key_path(&home).exists() {
            plan.change(
                "create",
                home.display().to_string(),
                Some("locus home + seal key".into()),
            );
        }
        home
    };
    if let Some(b) = mcp_bin.as_deref() {
        validate_explicit_mcp_bin(b)?;
    }
    let (bin, bin_fallback) = resolve_mcp_bin_with_fallback(mcp_bin);
    if bin_fallback {
        eprintln!(
            "{} mcp bin resolved to bare 'locus-mcp' (no sibling next to the locus binary) — \
             GUI clients launched with a minimal PATH may fail to start it; \
             pass --mcp-bin /path/to/locus-mcp to pin an absolute path",
            "warn:".yellow().bold()
        );
    }
    let mut actions: Vec<String> = Vec::new();
    let project = cwd();
    actions.push(format!("ensure locus home → {}", home.display()));

    // Grok Build / generic stdio clients: canonical entry emitted for paste
    // (JSON + TOML shapes) — never a guessed config-path write.
    let mut paste_entry: Option<(serde_json::Value, String)> = None;

    for c in &clients {
        let env_map = mcp_agent_env(c);
        // Invariant: agent setup never enables desktop notify spam.
        debug_assert!(
            !env_map.contains_key("LOCUS_NOTIFY"),
            "LOCUS_NOTIFY must not be set by agent setup"
        );
        // `type: "stdio"` is documented as required by Cursor and accepted by
        // Claude Code / mcpServers-style clients — harmless where optional.
        let server_entry = json!({
            "type": "stdio",
            "command": &bin,
            "args": [],
            "env": env_map,
        });
        match *c {
            "claude" if claude_user_scope => {
                actions.push(format!(
                    "mcp claude (user scope) → claude mcp add-json locus … --scope user \
                     (CLI-managed ~/.claude.json; claude CLI: {})",
                    claude_cli
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "NOT FOUND on PATH".into())
                ));
                plan.change(
                    "register",
                    "claude mcp (user scope)",
                    Some("claude mcp add-json locus … --scope user".into()),
                );
                if claude_cli.is_none() {
                    plan.note("--claude-scope user: the real run refuses without `claude` on PATH");
                }
                if apply {
                    let cli = claude_cli
                        .as_ref()
                        .expect("claude CLI resolved before apply");
                    claude_user_scope_register(cli, &server_entry)?;
                }
            }
            // Every client with an on-disk config: one location table
            // (`client_mcp_config`), shared with `locus setup` and the probe.
            "claude" | "cursor" | "gemini" | "codex" | "grok" => {
                match client_mcp_config(c, &project, locus_core::store::user_home_dir().as_deref())
                {
                    // Project file, plus the user file only when it already
                    // exists. merge_mcp_json preserves other keys.
                    Some(ClientMcpConfig::Json {
                        project: path,
                        user,
                    }) => {
                        actions.push(format!(
                            "mcp {c} → {} (LOCUS_AUTO_PIN=cwd, LOCUS_CLIENT={c})",
                            path.display()
                        ));
                        plan.write_file(&path, Some("merge mcpServers.locus".into()));
                        if let Some(global) = user.as_ref().filter(|g| g.exists()) {
                            plan.write_file(global, Some("merge mcpServers.locus".into()));
                        }
                        if apply {
                            if let Some(parent) = path.parent() {
                                std::fs::create_dir_all(parent)?;
                            }
                            merge_mcp_json(&path, "locus", &server_entry)?;
                            if let Some(global) = user.filter(|g| g.exists()) {
                                merge_mcp_json(&global, "locus", &server_entry)?;
                                actions.push(format!("mcp {c} global → {}", global.display()));
                            }
                        }
                    }
                    // Codex, and Grok Build's documented ~/.grok/config.toml:
                    // Codex-style [mcp_servers.<name>] tables, one fail-closed
                    // toml_edit merge (parse error ⇒ abort untouched).
                    Some(ClientMcpConfig::Toml { user }) => {
                        let path = user.with_context(|| format!("home dir for {c} config"))?;
                        actions.push(format!(
                            "mcp {c} → {} (LOCUS_AUTO_PIN=cwd, LOCUS_CLIENT={c})",
                            path.display()
                        ));
                        plan.write_file(&path, Some("upsert [mcp_servers.locus]".into()));
                        if apply {
                            merge_codex_mcp(&path, &bin, c)?;
                        }
                    }
                    None => {}
                }
            }
            "generic" => {
                actions.push(
                    "mcp generic → print-only (no known on-disk config path — paste the \
                     emitted server entry into the client's MCP settings; register the \
                     probe with LOCUS_GROK_MCP_CONFIG=<path-to-its-config>)"
                        .to_string(),
                );
                plan.change(
                    "print",
                    "stdout",
                    Some("generic MCP server entry to paste".into()),
                );
                paste_entry = Some((
                    json!({ "mcpServers": { "locus": server_entry.clone() } }),
                    stdio_server_entry_toml(&bin, c),
                ));
            }
            _ => {}
        }
    }

    let agent_path = agent_md_path(&project);
    actions.push(format!("agent guidance → {}", agent_path.display()));
    plan.write_file(&agent_path, Some("agent guidance".into()));
    if apply {
        write_file_with_parents(&agent_path, agent_md_content(), "locus agent setup --apply")?;
    }

    if write_workspace {
        let ws = project.join(".locus.toml");
        if ws.exists() {
            actions.push(format!(
                "workspace stub skipped (exists) → {}",
                ws.display()
            ));
        } else {
            actions.push(format!("workspace stub → {}", ws.display()));
            plan.write_file(&ws, Some("workspace stub".into()));
            if apply {
                std::fs::write(&ws, workspace_stub_toml())?;
            }
        }
    }

    // Post-write verification: re-read what we just wrote via the same probe
    // doctor uses. A merge no-op or unwritable config must not report ok.
    let mut verified: Option<McpRegistered> = None;
    let mut verify_failures: Vec<String> = Vec::new();
    if apply {
        let user_home = locus_core::store::user_home_dir();
        let probe = probe_mcp_registered(&project, user_home.as_deref());
        // User-scope claude is CLI-managed (~/.claude.json) — the file probe
        // cannot see it, so it is verified via the claude CLI below instead.
        let probe_clients: Vec<&str> = clients
            .iter()
            .copied()
            .filter(|c| !(claude_user_scope && *c == "claude"))
            .collect();
        for c in mcp_verify_failures(&probe_clients, &probe) {
            let path = match client_mcp_config(c, &project, user_home.as_deref()) {
                Some(ClientMcpConfig::Json { project, .. }) => project.display().to_string(),
                Some(ClientMcpConfig::Toml { user }) => user
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| format!("~/.{c}/config.toml")),
                None => continue,
            };
            verify_failures.push(format!("{c}: {path}"));
        }
        if claude_user_scope && clients.contains(&"claude") {
            let cli = claude_cli.as_ref().expect("claude CLI resolved for apply");
            if !claude_user_scope_verify(cli).unwrap_or(false) {
                verify_failures
                    .push("claude: user scope (`claude mcp get locus` did not confirm)".into());
            }
        }
        verified = Some(probe);
    }

    let report = json!({
        "ok": verify_failures.is_empty(),
        "apply": apply,
        "dry_run": dry_run,
        "clients": clients,
        "home": home.display().to_string(),
        "mcp_bin": bin,
        "mcp_bin_fallback": bin_fallback,
        "actions": actions,
        "verified": verified,
        "verify_failures": verify_failures,
        "paste_server_entry": paste_entry.as_ref().map(|(j, _)| j.clone()),
        "paste_server_toml": paste_entry.as_ref().map(|(_, t)| t.clone()),
        "env": {
            "LOCUS_AUTO_PIN": "cwd",
            "LOCUS_CLIENT": "<client>",
            "LOCUS_NOTIFY": null,
        },
    });
    if dry_run {
        if let Some(obj) = report.as_object() {
            for (k, v) in obj {
                plan.with(k, v);
            }
        }
        if json {
            return plan.emit(true);
        }
    }
    if json {
        println!("{report}");
        if !verify_failures.is_empty() {
            exit::ExitCode::Failure.exit();
        }
    } else if !verify_failures.is_empty() {
        eprintln!(
            "{} agent setup wrote config, but post-write verification failed:",
            "error:".red().bold()
        );
        for f in &verify_failures {
            eprintln!("   · locus entry not found after write — {f}");
        }
        eprintln!("   inspect the file(s) above, then re-run `locus agent setup --apply`");
        exit::ExitCode::Failure.exit();
    } else {
        let mode = if dry_run { "dry-run" } else { "applied" };
        println!("{} agent setup ({mode})", "ok".green().bold());
        for a in &actions {
            println!("   · {a}");
        }
        if let Some((entry_json, entry_toml)) = &paste_entry {
            println!();
            println!(
                "{}",
                "Paste ONE of the following into the client's MCP settings:".bold()
            );
            println!("# JSON shape (mcpServers-style clients):");
            println!("{}", serde_json::to_string_pretty(entry_json)?);
            println!();
            println!("# TOML shape (Codex-style clients):");
            println!("{entry_toml}");
            println!("# Then restart the client. Optional: export LOCUS_GROK_MCP_CONFIG=<path>");
            println!("# so `locus agent doctor` can verify the registration (JSON or TOML).");
        }
        if dry_run {
            println!("   {}", "re-run with --apply to write".dimmed());
        } else {
            println!();
            println!("{}", "Next steps".bold());
            println!(
                "  1. {}  (or set default_binding in .locus.toml)",
                "locus enter / locus pin <alias>".cyan()
            );
            println!("  2. {}", "locus whoami".cyan());
            println!("  3. {}", "locus agent doctor".cyan());
            println!("  4. Restart your AI client so MCP picks up locus-mcp");
            println!(
                "  5. Provider tools: register {} instead of locus-mcp (see docs/mcp.md, Supervised launch)",
                format!("{} mcp --supervised", locus_self_bin()).cyan()
            );
            println!();
            println!(
                "  {} MCP env: LOCUS_AUTO_PIN=cwd + LOCUS_CLIENT — never LOCUS_NOTIFY by default",
                "note:".dimmed()
            );
            println!(
                "  {} MCP auto-pin is advisory only — the server never pins itself; a human runs `locus enter` (kill switch: LOCUS_MCP_AUTO_PIN=0, see .locus/AGENT.md)",
                "note:".dimmed()
            );
        }
    }
    Ok(())
}

/// Merge/write `[mcp_servers.locus]` into Codex config.toml with agent env.
///
/// Format-preserving upsert via `toml_edit`: an existing locus entry is healed
/// in place (stale `command`, missing env) instead of being skipped, every
/// other table/server is preserved verbatim, and a duplicate `locus` key is
/// structurally impossible. Fail closed: an unparseable file is left
/// unchanged and the merge errors with a remediation hint.
fn merge_codex_mcp(path: &std::path::Path, bin: &str, client: &str) -> Result<()> {
    use toml_edit::{value, DocumentMut, Item, Table};

    let codex_fix = format!(
        "Fix the file or move it aside, then re-run `locus setup --client {client}` \
         (or `locus setup --client {client} --print` to inspect the snippet without writing)."
    );
    let mut doc: DocumentMut = if path.exists() {
        let raw = std::fs::read_to_string(path)?;
        raw.parse().map_err(|e| {
            anyhow::anyhow!(
                "refusing to modify {}: not valid TOML ({e}).\n  \
                 {codex_fix}\n  \
                 Locus never overwrites a config it cannot parse — other MCP servers \
                 registered there would be lost.",
                path.display()
            )
        })?
    } else {
        DocumentMut::new()
    };

    let servers = doc
        .entry("mcp_servers")
        .or_insert(Item::Table(Table::new()));
    let servers = servers.as_table_like_mut().ok_or_else(|| {
        anyhow::anyhow!(
            "refusing to modify {}: `mcp_servers` is not a table.\n  {codex_fix}",
            path.display()
        )
    })?;
    let locus = servers.entry("locus").or_insert(Item::Table(Table::new()));
    // Normalize an inline-table entry (`locus = { command = "…" }`) to a
    // standard table so the nested `env` table can be attached.
    if let Some(inline) = locus.as_inline_table() {
        *locus = Item::Table(inline.clone().into_table());
    }
    let locus = locus.as_table_like_mut().ok_or_else(|| {
        anyhow::anyhow!(
            "refusing to modify {}: `mcp_servers.locus` is not a table.\n  {codex_fix}",
            path.display()
        )
    })?;
    locus.insert("command", value(bin));
    let env = locus.entry("env").or_insert(Item::Table(Table::new()));
    let env = env.as_table_like_mut().ok_or_else(|| {
        anyhow::anyhow!(
            "refusing to modify {}: `mcp_servers.locus.env` is not a table.\n  {codex_fix}",
            path.display()
        )
    })?;
    env.insert("LOCUS_AUTO_PIN", value("cwd"));
    env.insert("LOCUS_CLIENT", value(client));

    write_file_with_parents(
        path,
        doc.to_string(),
        &format!("locus setup --client {client}"),
    )?;
    Ok(())
}

/// Register the locus server at Claude Code **user scope** by shelling out to
/// the claude CLI (`claude mcp add-json locus '<json>' --scope user`).
///
/// `~/.claude.json` is a mixed-state file owned by Claude Code (per-project
/// state, approval lists, runtime state) with no documented stability
/// guarantee, and a running session may write it concurrently — Locus never
/// hand-edits it.
///
/// Add-first: the add is attempted **without** removing anything, so a
/// failing add (not signed in, CLI broken, …) leaves a previous working
/// registration untouched. Only when the CLI refuses with "already exists"
/// (it never upserts) is the stale entry removed and the add retried — and
/// if that retry then fails, the error reports honestly that the previous
/// registration was removed and `locus` is currently unregistered at user
/// scope (the CLI gives us no restorable snapshot of the old entry).
fn claude_user_scope_register(
    claude_bin: &std::path::Path,
    server_entry: &serde_json::Value,
) -> Result<()> {
    let payload = serde_json::to_string(server_entry)?;
    let run_add = || -> Result<std::process::Output> {
        Command::new(claude_bin)
            .args(["mcp", "add-json", "locus", &payload, "--scope", "user"])
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("failed to run {} mcp add-json", claude_bin.display()))
    };
    let cli_error_text = |out: &std::process::Output| -> String {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if stderr.is_empty() {
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        } else {
            stderr
        }
    };

    let first = run_add()?;
    if first.status.success() {
        return Ok(());
    }
    let first_error = cli_error_text(&first);
    if !first_error.to_ascii_lowercase().contains("already exists") {
        // Nothing was removed — the previous registration (if any) is intact.
        bail!(
            "`claude mcp add-json locus … --scope user` failed ({}):\n{}\n  \
             Nothing was changed (any existing registration is intact). Fix \
             the claude CLI error above and re-run, or use \
             --claude-scope project.",
            first.status,
            first_error
        );
    }

    // Stale entry: the CLI refuses to overwrite an existing name, so heal by
    // removing it and re-adding. Only now is the previous registration
    // touched. Remove failure falls through to the re-add, which reports the
    // real error.
    let _ = Command::new(claude_bin)
        .args(["mcp", "remove", "locus", "--scope", "user"])
        .stdin(Stdio::null())
        .output();

    let second = run_add()?;
    if !second.status.success() {
        bail!(
            "`claude mcp add-json locus … --scope user` failed ({}) after the \
             existing `locus` entry was removed to replace it:\n{}\n  \
             The previous user-scope registration was removed and could not \
             be restored — `locus` is currently NOT registered at user scope. \
             Fix the claude CLI error above and re-run, register manually \
             (`claude mcp add-json locus '<server-json>' --scope user`), or \
             use --claude-scope project.",
            second.status,
            cli_error_text(&second)
        );
    }
    Ok(())
}

/// Post-write verification for user-scope Claude registration: the config
/// lives in CLI-managed `~/.claude.json`, so ask the CLI (`claude mcp get
/// locus`) instead of probing files. Exit 0 ⇒ registered.
fn claude_user_scope_verify(claude_bin: &std::path::Path) -> Result<bool> {
    let out = Command::new(claude_bin)
        .args(["mcp", "get", "locus"])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("failed to run {} mcp get locus", claude_bin.display()))?;
    Ok(out.status.success())
}

/// Compact NDJSON tick for hub continuous whoami / `locus watch`.
///
/// Derived from [`verify_session`]; never includes secrets — aliases and
/// verdicts only. Distinct `kind` from the full session pack (`"session"`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct WatchHeartbeat {
    /// Stable stream tag (`watch`).
    kind: String,
    /// True when doctor ok and safe_next.ready (same as session pack).
    session_ok: bool,
    /// Active binding alias when whoami is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    whoami: Option<String>,
    /// Doctor verdict: SAFE | WARN | UNSAFE.
    doctor_verdict: String,
    /// Machine-readable safe_next action (ready | enter | re_pin | …).
    safe_next: String,
    /// Whether a pin is currently present (whoami or doctor pin).
    pinned: bool,
    /// Runtime frozen (binding drift under live session).
    frozen: bool,
}

impl WatchHeartbeat {
    fn from_pack(pack: &locus_core::SessionVerificationPack) -> Self {
        let whoami_alias = pack.whoami.as_ref().map(|w| w.binding_alias.clone());
        let pinned =
            whoami_alias.is_some() || pack.doctor.pin.is_some() || pack.doctor.runtime.pinned;
        Self {
            kind: "watch".into(),
            session_ok: pack.session_ok,
            whoami: whoami_alias,
            doctor_verdict: pack.doctor.verdict.as_str().to_string(),
            safe_next: pack.safe_next.action.clone(),
            pinned,
            frozen: pack.doctor.runtime.frozen,
        }
    }
}

/// Pin label for the human watch line: the verified alias, `invalid` for a
/// pin that is present but cannot be verified (stale broker, bad seal), or
/// `unpinned` — same tokens as `locus status --oneline`.
fn watch_pin_label(hb: &WatchHeartbeat) -> &str {
    match hb.whoami.as_deref() {
        Some(alias) => alias,
        None if hb.pinned || hb.frozen => "invalid",
        None => "unpinned",
    }
}

/// Why a tick is `not_ok` when `safe_next` alone does not say: the pin is
/// ready but doctor is not SAFE. Names the doctor verdict and finding codes.
fn watch_not_ok_reason(pack: &locus_core::SessionVerificationPack) -> Option<String> {
    if pack.session_ok || !pack.safe_next.ready || pack.doctor.ok {
        return None;
    }
    let codes: Vec<&str> = pack
        .doctor
        .findings
        .iter()
        .filter(|f| f.severity != locus_core::IssueSeverity::Info)
        .map(|f| f.code.as_str())
        .collect();
    Some(format!(
        "doctor={} [{}] — run `locus doctor` for the fixes",
        pack.doctor.verdict.as_str(),
        codes.join(", ")
    ))
}

/// Whether a watch tick should end the process with a non-zero exit.
///
/// - `require_ok`: fail closed on any `session_ok=false` (hub / CI).
/// - otherwise (typical `--once`): fail only when a pin was expected/present.
fn watch_should_fail(session_ok: bool, pin_expected: bool, require_ok: bool) -> bool {
    if session_ok {
        return false;
    }
    require_ok || pin_expected
}

/// Poll `verify_session` until interrupted (or once with `--once`).
///
/// Each tick freezes on binding drift (via doctor/verify_session) and emits a
/// hub-suitable heartbeat. With `--json`, one NDJSON object per line.
fn cmd_watch(interval: &str, once: bool, require_ok: bool, json: bool) -> Result<()> {
    let s = store()?;
    let sleep_dur = parse_watch_interval(interval)?;
    let cwd = cwd();

    loop {
        let external = locus_core::gather_doctor_external(cwd.clone());
        let mut pack = verify_session(&s, &cwd, external)?;
        // Same finding pack as `locus doctor`: operator-shell control
        // capability readiness must reach hub heartbeat consumers too.
        let cap_status = locus_core::control_capability_status(s.home());
        attach_control_capability_findings(s.home(), &cap_status, &mut pack);
        let hb = WatchHeartbeat::from_pack(&pack);
        let pin_expected = hb.pinned || hb.frozen;

        let binding = hb.whoami.as_deref().unwrap_or("-");
        let _ = s.audit_via_broker(
            "watch.tick",
            binding,
            Some(json!({
                "session_ok": hb.session_ok,
                "safe_next": hb.safe_next,
                "doctor_verdict": hb.doctor_verdict,
                "pinned": hb.pinned,
                "frozen": hb.frozen,
                "once": once,
                "require_ok": require_ok,
            })),
        );

        if json {
            // NDJSON: one compact object per tick for hub stream consumers.
            json_out::print_line(json_out::WATCH, &hb)?;
        } else {
            let ok_s = if hb.session_ok {
                "ok".green().bold().to_string()
            } else {
                "not_ok".yellow().bold().to_string()
            };
            let alias = watch_pin_label(&hb);
            let frozen_s = if hb.frozen {
                format!("  {}", "FROZEN".red().bold())
            } else {
                String::new()
            };
            println!(
                "{} watch  {}  {}  session_ok={}  doctor={}  safe_next={}{}",
                "locus".magenta().bold(),
                ok_s,
                alias.cyan(),
                hb.session_ok,
                hb.doctor_verdict.dimmed(),
                hb.safe_next.cyan(),
                frozen_s,
            );
            if !hb.session_ok {
                println!(
                    "  next  {} — {}",
                    pack.safe_next.action, pack.safe_next.message
                );
                if let Some(ref cmd) = pack.safe_next.command {
                    println!("  run   {}", cmd.cyan());
                }
                if let Some(why) = watch_not_ok_reason(&pack) {
                    println!("  why   {why}");
                }
            }
        }

        // Exit after one tick (`--once`) or fail-closed on first bad tick (`--require-ok`).
        if once || (require_ok && !hb.session_ok) {
            if watch_should_fail(hb.session_ok, pin_expected, require_ok) {
                let fix = pack
                    .safe_next
                    .command
                    .as_deref()
                    .map(|cmd| format!("run `{cmd}` (or inspect with `locus doctor`)"))
                    .unwrap_or_else(|| {
                        "inspect with `locus doctor`, then re-pin with `locus enter <alias>`".into()
                    });
                bail!(
                    "watch session_ok=false (doctor={} safe_next={} pinned={}): {} — {fix}",
                    hb.doctor_verdict,
                    hb.safe_next,
                    hb.pinned,
                    pack.safe_next.message
                );
            }
            return Ok(());
        }
        std::thread::sleep(sleep_dur);
    }
}

fn parse_watch_interval(s: &str) -> Result<std::time::Duration> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(std::time::Duration::from_secs(5));
    }
    let secs = parse_duration_secs(s)
        .filter(|secs| *secs > 0)
        .ok_or_else(|| {
            anyhow!(
                "invalid --interval '{s}': the poll interval must be a duration of at least 1s — \
                 use 5s / 30s / 1m, e.g. `locus watch --interval 30s`"
            )
        })?;
    Ok(std::time::Duration::from_secs(secs))
}

/// Whole seconds from `10` (bare seconds), `5s`, `2m` or `1h`. Shared by
/// `watch --interval` and `approve wait --timeout`; callers apply their own floor.
fn parse_duration_secs(s: &str) -> Option<u64> {
    // Bare seconds (including multi-digit) before unit split so "10" → 10s not 1s.
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
        return s.parse::<u64>().ok();
    }
    if !s.is_ascii() {
        return None;
    }
    let (num, unit) = s.split_at(s.len().saturating_sub(1));
    let n: u64 = num.parse().ok()?;
    match unit {
        // Overflow is invalid input, like an out-of-range bare number, not a
        // silently saturated u64::MAX.
        "s" | "S" => Some(n),
        "m" | "M" => n.checked_mul(60),
        "h" | "H" => n.checked_mul(3600),
        _ => None,
    }
}

/// clap parser for `approve wait --timeout`: same units as `watch --interval`;
/// 0 keeps its meaning of a single status check.
fn parse_wait_timeout(s: &str) -> std::result::Result<u64, String> {
    parse_duration_secs(s.trim())
        .ok_or_else(|| format!("use bare seconds or e.g. 90s, 2m, 1h (got '{s}')"))
}

fn print_doctor_human(report: &locus_core::DoctorReport) {
    let verdict_colored = match report.verdict {
        DoctorVerdict::Safe => "SAFE".green().bold().to_string(),
        DoctorVerdict::Warn => "WARN".yellow().bold().to_string(),
        DoctorVerdict::Unsafe => "UNSAFE".red().bold().to_string(),
    };

    println!("{} locus {}", "doctor".magenta().bold(), report.version);
    println!("  verdict   {verdict_colored}");
    println!("  home      {}", report.home);
    println!("  bindings  {}", report.bindings);
    println!(
        "  seal      {}",
        if report.seal_ok {
            "ok".green().to_string()
        } else {
            "FAIL".red().to_string()
        }
    );

    // Active pin
    if let Some(ref pin) = report.pin {
        println!(
            "  pin       {}  tenant={}  expires={}",
            pin.alias.cyan().bold(),
            pin.tenant.yellow(),
            pin.expires_at.dimmed()
        );
        println!(
            "  pin seal  {}",
            if pin.seal_ok {
                "ok".green().to_string()
            } else {
                "FAIL".red().to_string()
            }
        );
        if pin.expired {
            println!("  pin age   {}", "EXPIRED".red().bold());
        }
    } else {
        println!("  pin       {}", "none".dimmed());
    }

    // Runtime drift
    let rt = &report.runtime;
    if rt.pinned {
        let drift_s = if rt.ok {
            "ok".green().to_string()
        } else {
            format!("issues={}", rt.issues.join(","))
                .yellow()
                .to_string()
        };
        println!(
            "  runtime   {}  seal={} id_match={} tenant_match={} expired={}",
            drift_s, rt.seal_ok, rt.binding_id_match, rt.tenant_match, rt.expired
        );
    } else {
        println!("  runtime   {}", "not_pinned".dimmed());
    }

    // Approvals + dual-control
    let appr = &report.approvals;
    let appr_status = if !appr.exists {
        "missing".red().to_string()
    } else if !appr.writable {
        "not writable".red().to_string()
    } else if appr.corrupt > 0 {
        format!("{} corrupt", appr.corrupt).yellow().to_string()
    } else {
        "ok".green().to_string()
    };
    println!(
        "  approvals {}  pending={} dual_control_waiting={} approved={} untrusted={} expired_authenticated={} denied={}",
        appr_status,
        report.pending_approvals,
        report.dual_control_waiting,
        appr.approved_valid,
        appr.untrusted_approved,
        appr.expired_grants,
        appr.denied
    );

    // Phantom
    println!(
        "  phantom   {}",
        if report.phantom_on_path {
            "on PATH".green().to_string()
        } else {
            "missing".yellow().to_string()
        }
    );
    if !report.unresolved_phm.is_empty() {
        println!(
            "  credentials  {} unavailable: {}",
            report.unresolved_phm.len(),
            format_credential_issues(&report.unresolved_phm).dimmed()
        );
        let mut causes: Vec<String> = Vec::new();
        for issue in &report.unresolved_phm {
            let line = format!(
                "{}: {}",
                issue.code,
                cred_diag::cause(issue, report.phantom_on_path)
            );
            if !causes.contains(&line) {
                causes.push(line);
            }
        }
        for line in causes {
            println!("               cause {}", line.yellow());
        }
    } else if report.phantom_on_path {
        println!("  credentials  {}", "ok".green());
    }

    // Autopin / config.toml
    let ap = &report.autopin;
    let ap_s = if !ap.present {
        "no config.toml".dimmed().to_string()
    } else if !ap.ok {
        "invalid".yellow().to_string()
    } else if ap.remote_autopin_enabled {
        format!(
            "remote=on rules={} auto_pin={}",
            ap.remote_rules,
            ap.auto_pin.as_deref().unwrap_or("-")
        )
        .green()
        .to_string()
    } else {
        format!(
            "remote=off auto_pin={}",
            ap.auto_pin.as_deref().unwrap_or("-")
        )
        .dimmed()
        .to_string()
    };
    println!("  autopin   {ap_s}");
    if let Some(ref note) = ap.note {
        println!("            {}", note.dimmed());
    }

    // Workspace
    let ws = &report.workspace;
    if ws.found {
        println!(
            "  workspace {}  default={} require_pin={} allow=[{}]",
            "found".green(),
            ws.default_binding.as_deref().unwrap_or("-"),
            ws.require_pin,
            ws.allowed_bindings.join(", ")
        );
        if let Some(ref p) = ws.path {
            println!("            {}", p.dimmed());
        }
    } else {
        println!("  workspace {}", "none".dimmed());
    }

    // Recent audit + near-miss (24h)
    let au = &report.audit;
    println!(
        "  audit     total={}  recent_scope_freeze={}  recent_deny={}",
        au.total, au.scope_freeze, au.deny
    );
    println!(
        "  near_miss last_24h={}  (scope_freeze={} require_approval={})",
        report.near_miss_count, report.near_miss.scope_freeze, report.near_miss.require_approval
    );
    for ev in au.last.iter().take(5) {
        println!(
            "            {}  {}  {}",
            ev.ts.dimmed(),
            ev.op.cyan(),
            ev.binding.yellow()
        );
    }

    // Findings + verdict
    if report.findings.is_empty() {
        println!(
            "  {}",
            "all clear — SAFE to act under current pin".green().bold()
        );
    } else {
        for f in &report.findings {
            let mark = match f.severity {
                locus_core::IssueSeverity::Unsafe => "!".red().bold().to_string(),
                locus_core::IssueSeverity::Warn => "!".yellow().to_string(),
                locus_core::IssueSeverity::Info => "i".dimmed().to_string(),
            };
            println!("  {mark} [{}] {}", f.code, f.message);
        }
    }
}

fn format_credential_issues(issues: &[CredentialResolutionIssue]) -> String {
    issues
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn cmd_hook(shell: &str) -> Result<()> {
    println!("{}", hook_script(shell)?);
    Ok(())
}

/// Eval-able prompt/auto-enter snippet for `locus hook <shell>`.
fn hook_script(shell: &str) -> Result<String> {
    let script = match shell {
        "zsh" | "bash" => {
            // status --oneline tokens: unpinned | require_pin | frozen | invalid | alias:tenant
            // colors: red=unpinned/require_pin warn, yellow=frozen, cyan=healthy pin
            let (prompt_body, prompt_hint) = if shell == "zsh" {
                (
                    r#"  if [[ "$s" == "require_pin" ]]; then
    echo "%F{red}%B[locus:enter!]%b%f"
  elif [[ "$s" == "unpinned" ]]; then
    echo "%F{red}[locus:enter]%f"
  elif [[ "$s" == "frozen" ]]; then
    echo "%F{yellow}%B[locus:FROZEN]%b%f"
  elif [[ "$s" == "invalid" ]]; then
    echo "%F{red}[locus:invalid]%f"
  else
    echo "%F{cyan}[locus:$s]%f"
  fi"#,
                    r#"# Optional: add to PROMPT via: PROMPT='$(_locus_prompt) '"$PROMPT"#,
                )
            } else {
                // bash: ANSI colors inside \001/\002, the readline markers that
                // `\[`/`\]` stand for in PS1 (literal `\[` is not decoded in
                // command-substitution output, so emit the bytes themselves).
                (
                    r#"  local c t
  if [[ "$s" == "require_pin" ]]; then
    c='1;31' t='[locus:enter!]'
  elif [[ "$s" == "unpinned" ]]; then
    c='0;31' t='[locus:enter]'
  elif [[ "$s" == "frozen" ]]; then
    c='1;33' t='[locus:FROZEN]'
  elif [[ "$s" == "invalid" ]]; then
    c='0;31' t='[locus:invalid]'
  else
    c='0;36' t="[locus:$s]"
  fi
  printf '\001\033[%sm\002%s\001\033[0m\002' "$c" "$t""#,
                    r#"# Optional: add to PS1 via: PS1='$(_locus_prompt) '"$PS1""#,
                )
            };
            format!(
                r#"# Locus prompt + optional auto-enter — eval "$(locus hook {shell})"
# Prompt:
#   [locus:enter]           unpinned
#   [locus:enter!]          unpinned in require_pin workspace (warn)
#   [locus:FROZEN]          pin frozen after binding drift — re-pin
#   [locus:alias:tenant]    healthy pin
# LOCUS_AUTO_ENTER=1 → on directory change, try `locus enter` (workspace default / autopin).
# Never forces allowlist; never overrides with secrets.
# Control capability: export the persisted operator capability (0600 file
# minted by `locus quickstart`) when this shell does not already carry one.
if [[ -z "${{LOCUS_CONTROL_CAPABILITY:-}}" ]]; then
  _locus_cap="${{LOCUS_HOME:-${{HOME:-}}/.locus}}/control_capability"
  if [[ -r "$_locus_cap" ]]; then
    export LOCUS_CONTROL_CAPABILITY="$(cat "$_locus_cap")"
  fi
  unset _locus_cap
fi
_locus_prompt() {{
  local s
  # status exits non-zero for frozen/invalid but still prints the token.
  s="$(locus status --oneline 2>/dev/null)" || true
  [[ -n "$s" ]] || s="unpinned"
{prompt_body}
}}
_locus_auto_enter() {{
  [[ "${{LOCUS_AUTO_ENTER:-0}}" == "1" ]] || return 0
  locus enter >/dev/null 2>&1 || true
}}
if [[ -n "${{ZSH_VERSION:-}}" ]]; then
  autoload -Uz add-zsh-hook 2>/dev/null
  add-zsh-hook chpwd _locus_auto_enter 2>/dev/null || true
elif [[ -n "${{BASH_VERSION:-}}" ]]; then
  # bash has no chpwd hook and PROMPT_COMMAND runs before every prompt, so
  # call auto-enter only when $PWD differs from the last prompt's (the first
  # prompt counts as a change), not once per prompt.
  _locus_auto_enter_on_cd() {{
    [[ "${{_LOCUS_LAST_PWD-}}" == "$PWD" ]] && return 0
    _LOCUS_LAST_PWD="$PWD"
    _locus_auto_enter
  }}
  if [[ -z "${{_LOCUS_PROMPT_CMD:-}}" ]]; then
    _LOCUS_PROMPT_CMD=1
    PROMPT_COMMAND="_locus_auto_enter_on_cd${{PROMPT_COMMAND:+;$PROMPT_COMMAND}}"
  fi
fi
{prompt_hint}
"#
            )
        }
        "fish" => r#"# Locus prompt helper for fish
# [locus:enter] | [locus:enter!] (require_pin) | [locus:FROZEN] | [locus:alias:tenant]
# LOCUS_AUTO_ENTER=1 → try enter when changing directories
# Control capability: export the persisted operator capability if unset.
# Same lookup as Locus itself: a non-empty LOCUS_HOME is the store root,
# else ~/.locus.
set -l _locus_cap
if set -q LOCUS_HOME; and test -n "$LOCUS_HOME"
  set _locus_cap "$LOCUS_HOME/control_capability"
else if set -q HOME
  set _locus_cap "$HOME/.locus/control_capability"
end
if not set -q LOCUS_CONTROL_CAPABILITY; and test -n "$_locus_cap"; and test -r "$_locus_cap"
  set -gx LOCUS_CONTROL_CAPABILITY (cat "$_locus_cap")
end
set -e _locus_cap
function locus_prompt
  # status exits non-zero for frozen/invalid but still prints the token.
  set -l s (locus status --oneline 2>/dev/null)
  test -n "$s"; or set s unpinned
  if test "$s" = "require_pin"
    set_color --bold red
    echo -n "[locus:enter!]"
    set_color normal
  else if test "$s" = "unpinned"
    set_color red
    echo -n "[locus:enter]"
    set_color normal
  else if test "$s" = "frozen"
    set_color --bold yellow
    echo -n "[locus:FROZEN]"
    set_color normal
  else if test "$s" = "invalid"
    set_color red
    echo -n "[locus:invalid]"
    set_color normal
  else
    set_color cyan
    echo -n "[locus:$s]"
    set_color normal
  end
  echo
end
function _locus_auto_enter --on-variable PWD
  if set -q LOCUS_AUTO_ENTER; and test "$LOCUS_AUTO_ENTER" = "1"
    locus enter >/dev/null 2>&1; or true
  end
end
"#
        .to_string(),
        other => bail!(
            "unsupported shell '{other}': Locus generates shell hooks only for zsh, bash, and fish — \
             run `eval \"$(locus hook zsh)\"`, `eval \"$(locus hook bash)\"`, or `locus hook fish | source`"
        ),
    };
    Ok(script)
}

fn resolve_mcp_bin(mcp_bin: Option<String>) -> String {
    resolve_mcp_bin_with_fallback(mcp_bin).0
}

/// Escape a string for interpolation into a TOML basic (double-quoted)
/// string: backslashes, quotes, and control characters — a binary path with
/// a quote or backslash must never produce invalid (or value-mangling) TOML.
fn toml_basic_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{000C}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c == '\u{007F}' => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// Canonical `[mcp_servers.locus]` TOML shape for paste into any stdio MCP
/// client (Grok Build, Codex-style configs). Env comes from `mcp_agent_env`
/// (LOCUS_AUTO_PIN=cwd + LOCUS_CLIENT — never LOCUS_NOTIFY). All interpolated
/// values are TOML basic-string escaped.
fn stdio_server_entry_toml(bin: &str, client: &str) -> String {
    let mut out = String::new();
    out.push_str("[mcp_servers.locus]\n");
    out.push_str(&format!("command = \"{}\"\n", toml_basic_escape(bin)));
    out.push_str("args = []\n\n[mcp_servers.locus.env]\n");
    for (k, v) in mcp_agent_env(client) {
        if let Some(value) = v.as_str() {
            out.push_str(&format!("{k} = \"{}\"\n", toml_basic_escape(value)));
        }
    }
    out
}

/// Resolve the locus-mcp launch command. The bool is true when resolution
/// fell back to the bare name `locus-mcp` (no explicit `--mcp-bin`, no
/// sibling binary next to the CLI) — GUI clients with a minimal PATH may
/// fail to launch that.
fn resolve_mcp_bin_with_fallback(mcp_bin: Option<String>) -> (String, bool) {
    if let Some(p) = mcp_bin {
        return (p, false);
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("locus-mcp");
            if candidate.exists() {
                return (candidate.display().to_string(), false);
            }
        }
    }
    ("locus-mcp".into(), true)
}

/// Resolve the locus-mcp launch command and fail closed when it cannot start:
/// an explicit `--mcp-bin` must exist (or be a bare name on PATH); an
/// auto-resolved bare `locus-mcp` must be on PATH, else `not_found` is the error.
pub(crate) fn resolve_launchable_mcp_bin(
    mcp_bin: Option<String>,
    not_found: &str,
) -> Result<String> {
    let explicit = mcp_bin.is_some();
    let (bin, bare) = resolve_mcp_bin_with_fallback(mcp_bin);
    if explicit {
        validate_explicit_mcp_bin(&bin)?;
    } else if bare && locus_core::find_on_path(&bin).is_none() {
        bail!("{not_found}");
    }
    Ok(bin)
}

/// Fail closed on an explicit `--mcp-bin` that cannot launch: the path must
/// exist, or a bare command name must be findable on PATH.
fn validate_explicit_mcp_bin(bin: &str) -> Result<()> {
    let p = std::path::Path::new(bin);
    if p.exists() {
        return Ok(());
    }
    let is_bare = !bin.contains(std::path::MAIN_SEPARATOR) && !bin.contains('/');
    if is_bare && locus_core::find_on_path(bin).is_some() {
        return Ok(());
    }
    bail!(
        "--mcp-bin {bin} does not exist{} — pass the path to a built locus-mcp \
         (e.g. ./target/release/locus-mcp) or omit --mcp-bin to auto-resolve",
        if is_bare {
            " and was not found on PATH"
        } else {
            ""
        }
    );
}

/// Requested clients whose registration the post-write probe could not
/// confirm — the regression net for merge no-ops and unwritable configs.
fn mcp_verify_failures<'a>(clients: &[&'a str], probe: &McpRegistered) -> Vec<&'a str> {
    clients
        .iter()
        .copied()
        .filter(|c| match *c {
            "claude" => !probe.claude,
            "cursor" => !probe.cursor,
            "codex" => !probe.codex,
            "grok" => !probe.grok,
            "gemini" => !probe.gemini,
            _ => false,
        })
        .collect()
}

/// This `locus` executable, for config entries that launch `locus mcp`.
fn locus_self_bin() -> String {
    env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "locus".into())
}

/// Setup registers plain `locus-mcp`, which serves control tools only (it is
/// never handed an executor capability). Say how to get provider tools, so a
/// fresh setup is not a silent dead end (docs/mcp.md, Supervised launch).
fn supervised_mcp_hint(locus_bin: &str) -> [String; 3] {
    [
        "Provider tools: the registered locus-mcp serves control tools only.".to_string(),
        format!(
            "  To serve the pinned binding's provider tools, register `{locus_bin} mcp --supervised` instead"
        ),
        "  (launch the client from the shell that ran `locus hook` + `locus pin`; see docs/mcp.md, Supervised launch)."
            .to_string(),
    ]
}

fn cmd_setup(
    client: &str,
    print_only: bool,
    mcp_bin: Option<String>,
    json: bool,
    dry_run: bool,
) -> Result<()> {
    if !matches!(
        client,
        "claude" | "cursor" | "codex" | "grok" | "gemini" | "generic"
    ) {
        bail!(
            "unknown client '{client}': Locus has no MCP config format for that client — \
             run `locus setup --client claude` or `locus setup --client generic` to print a pasteable entry \
             (claude|cursor|codex|grok|gemini|generic)"
        );
    }
    if !print_only && client != "generic" && !dry_run {
        require_local_control_boundary("locus setup")?;
    }
    let bin = resolve_mcp_bin(mcp_bin);
    // Same env path as `locus agent setup` — LOCUS_AUTO_PIN=cwd + LOCUS_CLIENT,
    // never LOCUS_NOTIFY. Keeps first-run `locus setup` from silently diverging
    // from the agent-setup playbooks (auto-pin missing = ambient identity).
    // `type: "stdio"` is documented as required by Cursor; harmless elsewhere.
    let server_entry = serde_json::json!({
        "type": "stdio",
        "command": bin,
        "args": [],
        "env": mcp_agent_env(client),
    });
    let json_entry = serde_json::json!({ "mcpServers": { "locus": server_entry } });
    let toml_entry = stdio_server_entry_toml(&bin, client);
    let toml_client = matches!(client, "codex" | "grok");

    // Print-only: nothing is written. `generic` has no known config path, so
    // it is always print-only and emits both shapes.
    if print_only || client == "generic" {
        if json {
            let mut out = serde_json::json!({ "ok": true, "client": client, "written": [] });
            if client == "generic" || !toml_client {
                out["entry"] = json_entry.clone();
            }
            if client == "generic" || toml_client {
                out["entry_toml"] = serde_json::json!(toml_entry);
            }
            json_out::print(json_out::SETUP, &out)?;
            return Ok(());
        }
        if client != "generic" {
            if toml_client {
                print!("{toml_entry}");
            } else {
                println!("{}", serde_json::to_string_pretty(&json_entry)?);
            }
            return Ok(());
        }
        // Any generic stdio MCP client: no known on-disk config path, so
        // never write — emit both shapes for paste (`--print` implied).
        println!("# Locus MCP server entry — paste into the client's MCP settings.");
        println!("# Generic client config path unknown; nothing was written.");
        println!("# JSON shape (mcpServers-style clients):");
        println!("{}", serde_json::to_string_pretty(&json_entry)?);
        println!();
        println!("# TOML shape (Codex-style clients):");
        println!("{toml_entry}");
        println!("# Optional: export LOCUS_GROK_MCP_CONFIG=<path-to-its-config> so");
        println!("# `locus agent doctor` / `locus agent report` can verify registration");
        println!("# (JSON mcpServers shape or TOML [mcp_servers] shape).");
        return Ok(());
    }

    let config = client_mcp_config(
        client,
        &cwd(),
        locus_core::store::user_home_dir().as_deref(),
    )
    .with_context(|| format!("no known MCP config path for client: {client}"))?;

    if dry_run {
        let mut plan = dry_run::Plan::new(format!("locus setup --client {client}"));
        let targets: Vec<PathBuf> = match config {
            ClientMcpConfig::Json { project, user } => {
                let mut t = vec![project];
                t.extend(user.filter(|g| g.exists()));
                t
            }
            ClientMcpConfig::Toml { user } => {
                vec![user.with_context(|| format!("home dir for {client} config"))?]
            }
        };
        for path in &targets {
            plan.write_file(path, Some("merge the locus MCP server entry".into()));
        }
        plan.needs_control().with("client", client).with(
            "entry",
            if toml_client {
                json!(toml_entry)
            } else {
                json_entry.clone()
            },
        );
        return plan.emit(json);
    }

    let mut written: Vec<std::path::PathBuf> = Vec::new();
    match config {
        // Project-level, plus the user file only when it already exists.
        ClientMcpConfig::Json { project, user } => {
            if let Some(parent) = project.parent() {
                std::fs::create_dir_all(parent)?;
            }
            merge_mcp_json(&project, "locus", &server_entry)?;
            written.push(project);
            if let Some(global) = user.filter(|g| g.exists()) {
                merge_mcp_json(&global, "locus", &server_entry)?;
                written.push(global);
            }
        }
        // codex: ~/.codex/config.toml. Grok Build: ~/.grok/config.toml with
        // Codex-style [mcp_servers.<name>] tables — same fail-closed
        // toml_edit merge.
        ClientMcpConfig::Toml { user } => {
            let path = user.with_context(|| format!("home dir for {client} config"))?;
            merge_codex_mcp(&path, &bin, client)?;
            written.push(path);
        }
    }

    let locus_bin = locus_self_bin();
    if json {
        json_out::print(
            json_out::SETUP,
            &serde_json::json!({
                "ok": true,
                "client": client,
                "written": written.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                "serves": "control_tools",
                "supervised_command": format!("{locus_bin} mcp --supervised"),
            }),
        )?;
        return Ok(());
    }

    for (i, path) in written.iter().enumerate() {
        let verb = if i == 0 {
            "wrote/merged"
        } else {
            "also merged"
        };
        println!("{} {verb} {}", "ok".green().bold(), path.display());
    }
    match client {
        "claude" => {
            println!(
                "   also pin before agent work: {}",
                "locus pin <alias>".cyan()
            );
            println!("   verify: locus whoami && claude");
        }
        "gemini" => println!(
            "   verify: locus agent doctor   # mcp_registered.gemini (or `gemini mcp list`)"
        ),
        "grok" => println!("   verify: locus agent doctor   # mcp_registered.grok"),
        _ => {}
    }
    println!();
    for line in supervised_mcp_hint(&locus_bin) {
        println!("{line}");
    }
    println!();
    println!("Credential configuration:");
    println!("  credential_ref = \"env:LOCUS_PROVIDER_TOKEN\"  # explicitly supplied outside agent context");
    println!("  phm: references are retained, but credential resolution is unsupported until a scoped bridge exists.");
    println!("  Never put raw secrets in binding files or agent prompts.");
    Ok(())
}

/// Thin audit reader: last N events from `$LOCUS_HOME/audit/events.jsonl`.
/// Never resolves credentials; ops/details only.
/// For an events filter that matched nothing, list the ops or bindings the
/// log does contain (deduplicated, sorted). `None` when the log is empty or
/// no filter was given, so an empty log keeps its plain message.
fn events_filter_hint(
    all: &[locus_core::AuditEvent],
    op: Option<&str>,
    binding: Option<&str>,
) -> Option<String> {
    if all.is_empty() {
        return None;
    }
    let distinct = |f: fn(&locus_core::AuditEvent) -> &str| -> String {
        let set: std::collections::BTreeSet<&str> = all.iter().map(f).collect();
        set.into_iter().collect::<Vec<_>>().join(", ")
    };
    let mut parts = Vec::new();
    if op.is_some() {
        parts.push(format!("ops in the log: {}", distinct(|e| e.op.as_str())));
    }
    if binding.is_some() {
        parts.push(format!(
            "bindings in the log: {}",
            distinct(|e| e.binding.as_str())
        ));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("; "))
    }
}

fn cmd_events(last: usize, op: Option<String>, binding: Option<String>, json: bool) -> Result<()> {
    let s = store()?;
    let events = s.tail_audit_events(last, op.as_deref(), binding.as_deref())?;

    if json {
        println!("{}", serde_json::to_string_pretty(&events)?);
        return Ok(());
    }

    if events.is_empty() {
        let mut filt = String::new();
        if let Some(ref o) = op {
            filt.push_str(&format!(" op={o}"));
        }
        if let Some(ref b) = binding {
            filt.push_str(&format!(" binding={b}"));
        }
        println!(
            "{} no audit events{}",
            "->".dimmed(),
            if filt.is_empty() {
                String::new()
            } else {
                format!(" matching{filt}")
            }
        );
        println!("   {}", s.audit_path().display().to_string().dimmed());
        // A filter that matches nothing is usually a typo (`--op pinn`,
        // `--binding acmee`): name what the log does hold so the next query
        // can be right without reading the raw file.
        // Only this empty-result path needs the whole log, and only its
        // op/binding names: skip building each event's detail tree.
        let all = s.read_audit_events_light(0)?;
        if let Some(hint) = events_filter_hint(&all, op.as_deref(), binding.as_deref()) {
            println!("   {hint}");
        }
        return Ok(());
    }

    println!(
        "{} {} event(s){}{}  {}",
        "events".magenta().bold(),
        events.len(),
        op.as_ref().map(|o| format!("  op={o}")).unwrap_or_default(),
        binding
            .as_ref()
            .map(|b| format!("  binding={b}"))
            .unwrap_or_default(),
        s.audit_path().display().to_string().dimmed()
    );
    for e in &events {
        let detail = e
            .detail
            .as_ref()
            .map(|d| {
                // Compact single-line detail for terminals
                serde_json::to_string(d).unwrap_or_else(|_| "{}".into())
            })
            .unwrap_or_default();
        println!(
            "  {}  {}  binding={}{}",
            e.ts.dimmed(),
            e.op.cyan(),
            e.binding.yellow(),
            if detail.is_empty() {
                String::new()
            } else {
                format!("  {detail}")
            }
        );
    }
    Ok(())
}

/// Export audit events as fleet-pulse JSON lines, SIEM NDJSON or OTLP logs JSON.
///
/// `--sink webhook` POSTs the same redacted body (no secrets). Unset URL fails
/// soft (skip, exit 0). Secret-looking bodies fail closed (error, no POST).
fn cmd_events_export(args: EventsExportArgs, json: bool, dry_run: bool) -> Result<()> {
    let EventsExportArgs {
        last,
        op,
        binding,
        since,
        format,
        otlp,
        out,
        service_name,
        sink,
        url,
    } = args;
    let s = if dry_run {
        dry_run::existing_store()?
    } else {
        store()?
    };
    // Without `--since` the export keeps only the last `last` matching events,
    // so stream the log and parse just those; `--since` filters on the whole
    // log first and still needs every event.
    let all = if since.is_none() {
        s.tail_audit_events(last.max(1), op.as_deref(), binding.as_deref())?
    } else {
        s.read_audit_events()?
    };
    let format = format.unwrap_or(if otlp {
        EventsExportFormat::Otlp
    } else {
        EventsExportFormat::JsonLines
    });
    let body = export_events(
        &all,
        &EventsExportOptions {
            last: Some(last),
            op,
            binding,
            format,
            since,
            service_name: Some(service_name),
        },
    )?;

    if dry_run {
        let lines = body.lines().filter(|l| !l.trim().is_empty()).count();
        let detail = format!(
            "{} bytes, {}",
            body.len(),
            match format {
                EventsExportFormat::Otlp => "OTLP JSON".to_string(),
                EventsExportFormat::Siem => format!("{lines} SIEM NDJSON line(s)"),
                EventsExportFormat::JsonLines => format!("{lines} JSON line(s)"),
            }
        );
        let mut plan = dry_run::Plan::new("locus events export");
        if sink == EventsExportSink::Webhook {
            match resolve_audit_webhook_url(url.as_deref()) {
                // Scheme + host only: the URL may carry a token.
                Some(u) => {
                    plan.change(
                        "send",
                        locus_core::webhook_url_safe_label(&u),
                        Some(format!("HTTP POST, {detail}")),
                    );
                }
                None => {
                    plan.note(format!(
                        "webhook sink skipped — set {AUDIT_WEBHOOK_URL_ENV} or --url (fail soft)"
                    ));
                }
            }
        }
        match &out {
            Some(path) => {
                plan.write_file(path, Some(detail));
            }
            None if sink == EventsExportSink::Local => {
                plan.change("print", "stdout", Some(detail));
            }
            None => {}
        }
        return plan.emit(json);
    }

    match sink {
        EventsExportSink::Webhook => {
            let resolved = resolve_audit_webhook_url(url.as_deref());
            match resolved {
                None => {
                    eprintln!(
                        "{} webhook sink skipped — set {} or --url (fail soft)",
                        "events export".magenta().bold(),
                        AUDIT_WEBHOOK_URL_ENV
                    );
                }
                Some(webhook_url) => {
                    let ct = export_content_type(format);
                    let result = post_audit_webhook(&webhook_url, &body, ct)?;
                    eprintln!(
                        "{} webhook POST {} → HTTP {} ({} bytes)",
                        "events export".magenta().bold(),
                        result.host.cyan(),
                        result.status,
                        result.bytes
                    );
                }
            }
            // Optional local copy alongside webhook.
            if let Some(path) = out {
                write_events_export_file(&path, &body)?;
            }
        }
        EventsExportSink::Local => {
            if let Some(path) = out {
                write_events_export_file(&path, &body)?;
            } else {
                print!("{body}");
            }
        }
    }
    Ok(())
}

/// Flags of `locus events export`.
struct EventsExportArgs {
    last: usize,
    op: Option<String>,
    binding: Option<String>,
    since: Option<String>,
    format: Option<EventsExportFormat>,
    otlp: bool,
    out: Option<PathBuf>,
    service_name: String,
    sink: EventsExportSink,
    url: Option<String>,
}

/// Why a path the operator named could not be read or written, in words.
/// The directory check comes first: opening a directory as a file is
/// `IsADirectory` on Unix but `PermissionDenied` on Windows.
fn path_failure(path: &Path, e: &io::Error) -> String {
    if path.is_dir() {
        return "that path is a directory, not a file".into();
    }
    // A file where a parent directory should be: the OS says only "File
    // exists" or "Not a directory" without naming which component.
    if let Some(file) = path.ancestors().skip(1).find(|a| a.is_file()) {
        return format!("{} is a file, not a directory", file.display());
    }
    match e.kind() {
        io::ErrorKind::NotFound => "no such file or directory".into(),
        io::ErrorKind::PermissionDenied => "permission denied".into(),
        _ => e.to_string(),
    }
}

/// Read a file the operator named on the command line. A failure names the
/// path, the reason and the command to re-run; it never echoes file content.
fn read_user_file(what: &str, path: &Path, rerun: &str) -> Result<String> {
    std::fs::read_to_string(path).map_err(|e| {
        anyhow!(
            "cannot read {what} {}: {} — check the path (relative paths resolve from the current directory), then re-run `{rerun}`",
            path.display(),
            path_failure(path, &e)
        )
    })
}

/// Write `body` to `path`, creating missing parent directories first. A
/// failure names the path, the reason and the command to re-run.
fn write_file_with_parents(path: &Path, body: impl AsRef<[u8]>, rerun: &str) -> Result<()> {
    let write = || -> io::Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, body)
    };
    write().map_err(|e| {
        anyhow!(
            "cannot write {}: {} — nothing was written; choose a file path in a directory you can write to, then re-run `{rerun}`",
            path.display(),
            path_failure(path, &e)
        )
    })
}

fn write_events_export_file(path: &std::path::Path, body: &str) -> Result<()> {
    write_file_with_parents(path, body, "locus events export --out <file>")?;
    eprintln!(
        "{} wrote {} ({} bytes)",
        "events export".magenta().bold(),
        path.display(),
        body.len()
    );
    Ok(())
}

fn cmd_forensics(sub: ForensicsCmd, json: bool, dry_run: bool) -> Result<()> {
    match sub {
        ForensicsCmd::Export { binding, last, out } => {
            let s = if dry_run {
                dry_run::existing_store()?
            } else {
                store()?
            };
            let pack = export_forensics_pack(
                &s,
                ForensicsExportOptions {
                    binding: binding.clone(),
                    audit_last: Some(last),
                    doctor_external: Some(DoctorExternal {
                        phantom_on_path: phantom_on_path(),
                        cwd: std::env::current_dir().ok(),
                    }),
                },
            )?;

            let pretty = serde_json::to_string_pretty(&pack)?;
            let target = out.or_else(|| {
                if json {
                    None
                } else {
                    Some(PathBuf::from("pack.json"))
                }
            });
            if dry_run {
                let detail = format!(
                    "forensics pack v{}: {} binding(s), {} audit event(s); no secrets",
                    pack.pack_version,
                    pack.bindings.len(),
                    pack.audit_event_count
                );
                let mut plan = dry_run::Plan::new("locus forensics export");
                match &target {
                    Some(path) => plan.write_file(path, Some(detail)),
                    None => plan.change("print", "stdout", Some(detail)),
                };
                return plan
                    .with("pack_version", pack.pack_version)
                    .with("audit_event_count", pack.audit_event_count)
                    .emit(json);
            }

            if let Some(path) = target {
                write_file_with_parents(&path, &pretty, "locus forensics export --out <file>")?;
                if json {
                    // Still emit path metadata as JSON for machine consumers.
                    println!(
                        "{}",
                        serde_json::json!({
                            "ok": true,
                            "path": path.display().to_string(),
                            "pack_version": pack.pack_version,
                            "near_miss_count": pack.near_miss.count,
                            "audit_event_count": pack.audit_event_count,
                            "verdict": pack.doctor.verdict,
                        })
                    );
                } else {
                    println!("{} wrote {}", "forensics".magenta().bold(), path.display());
                    println!(
                        "  bindings={}  audit_events={}  pending_approvals={}  near_miss_24h={}  doctor={}",
                        pack.bindings.len(),
                        pack.audit_event_count,
                        pack.pending_approvals.len(),
                        pack.near_miss.count,
                        pack.doctor.verdict.as_str()
                    );
                    if let Some(ref tip) = pack.chain_tip.last_event_digest {
                        println!(
                            "  chain_tip events={} digest={}…",
                            pack.chain_tip.event_count,
                            tip.chars().take(12).collect::<String>()
                        );
                    }
                }
            } else {
                // --json with no --out: full pack on stdout
                println!("{pretty}");
            }
            Ok(())
        }
    }
}

fn cmd_notify(sub: NotifyCmd, json: bool, dry_run: bool) -> Result<()> {
    use locus_core::{load_config, notifications_enabled};

    if dry_run && !matches!(sub, NotifyCmd::Status) {
        let s = dry_run::existing_store()?;
        let enable = matches!(sub, NotifyCmd::On);
        let current = load_config(s.home()).notify.enabled;
        let mut plan = dry_run::Plan::new(if enable {
            "locus notify on"
        } else {
            "locus notify off"
        });
        if current == enable {
            plan.note(format!("notify.enabled is already {enable}"));
        } else {
            plan.write_file(&s.config_path(), Some(format!("notify.enabled = {enable}")));
        }
        return plan.needs_control().with("enabled", enable).emit(json);
    }
    let s = store()?;
    let home = s.home();
    match sub {
        NotifyCmd::Status => {
            let cfg = load_config(home);
            let effective = notifications_enabled();
            if json {
                json_out::print_line(
                    json_out::NOTIFY_STATUS,
                    &json!({
                        "config_enabled": cfg.notify.enabled,
                        "effective": effective,
                        "default": "off",
                        "env_LOCUS_NOTIFY": std::env::var("LOCUS_NOTIFY").ok(),
                        "hint": "Banners are opt-in. Enable with `locus notify on` or LOCUS_NOTIFY=1.",
                    }),
                )?;
            } else {
                println!(
                    "{} desktop notifications: {} (config={})",
                    if effective {
                        "on".green().bold()
                    } else {
                        "off".yellow().bold()
                    },
                    if effective { "enabled" } else { "disabled" },
                    if cfg.notify.enabled { "true" } else { "false" }
                );
                if !effective {
                    println!(
                        "   {}",
                        "default is off so agents don't spam Notification Center".dimmed()
                    );
                    println!(
                        "   enable: {}  or  {}",
                        "locus notify on".cyan(),
                        "LOCUS_NOTIFY=1".cyan()
                    );
                }
            }
        }
        NotifyCmd::On => {
            s.require_local_control("locus notify on")?;
            let mut cfg = load_config(home);
            cfg.notify.enabled = true;
            let path = s.save_config(&cfg)?;
            if json {
                println!(
                    "{}",
                    json!({ "ok": true, "enabled": true, "path": path.display().to_string() })
                );
            } else {
                println!(
                    "{} notifications enabled (silent banners, rate-limited)",
                    "ok".green().bold()
                );
                println!("   wrote {}", path.display());
            }
        }
        NotifyCmd::Off => {
            s.require_local_control("locus notify off")?;
            let mut cfg = load_config(home);
            cfg.notify.enabled = false;
            let path = s.save_config(&cfg)?;
            if json {
                println!(
                    "{}",
                    json!({ "ok": true, "enabled": false, "path": path.display().to_string() })
                );
            } else {
                println!("{} notifications disabled", "ok".green().bold());
                println!("   wrote {}", path.display());
                if std::env::var("LOCUS_NOTIFY").is_ok() {
                    println!(
                        "   {}",
                        "note: unset LOCUS_NOTIFY in your shell if it is set".yellow()
                    );
                }
            }
        }
    }
    Ok(())
}

/// An approval record plus its (advisory-only) authority fields, shared by
/// `approve grant --json` and `approve status --json`.
fn approval_json(
    rec: &locus_core::ApprovalRecord,
    dual: bool,
    required: usize,
) -> Result<serde_json::Value> {
    let mut v = serde_json::to_value(rec)?;
    if let Some(obj) = v.as_object_mut() {
        obj.insert("dual_control".into(), json!(dual));
        obj.insert("required_grants".into(), json!(required));
        obj.insert("approval_authority".into(), json!("local_advisory"));
        obj.insert("authoritative_grants".into(), json!(0));
        obj.insert("required_authoritative_grants".into(), json!(required));
        obj.insert("authoritative_path_enabled".into(), json!(false));
        obj.insert("grants_progress".into(), json!(format!("0/{required}")));
        obj.insert("advisory_assertions".into(), json!(rec.grants.len()));
        obj.insert(
            "authority_blocker".into(),
            json!(locus_core::EXTERNAL_APPROVAL_AUTHORITY_BLOCKER),
        );
    }
    Ok(v)
}

fn cmd_approve(sub: ApproveCmd, json: bool, dry_run: bool) -> Result<()> {
    if dry_run {
        let target = match &sub {
            ApproveCmd::Grant {
                id, ttl, touchid, ..
            } => Some((id, true, ttl.as_ref(), *touchid)),
            ApproveCmd::Deny { id } => Some((id, false, None, false)),
            _ => None,
        };
        if let Some((id, grant, ttl, touchid)) = target {
            let s = dry_run::existing_store()?;
            if let Some(raw) = ttl {
                parse_mint_ttl(raw)?;
            }
            let rec = s.load_approval(id)?;
            let mut plan = dry_run::Plan::new(format!(
                "locus approve {} {id}",
                if grant { "grant" } else { "deny" }
            ));
            plan.change(
                if grant { "grant" } else { "deny" },
                format!("approval {id}"),
                Some(format!(
                    "tool={} binding={} status={}",
                    rec.tool,
                    rec.binding,
                    rec.status.as_str()
                )),
            )
            .needs_control()
            .with("id", id)
            .with("tool", &rec.tool)
            .with("binding", &rec.binding)
            .with("status", rec.status.as_str());
            if grant {
                plan.note("local grants are advisory labels; they never authorize a blocked call");
                if touchid {
                    plan.note("--touchid: the real run confirms before writing");
                }
            }
            return plan.emit(json);
        }
    }
    let s = store()?;
    match sub {
        ApproveCmd::List { limit } => {
            let mut pending = s.pending_approvals()?;
            if pending.len() > limit {
                pending.truncate(limit);
            }

            if json {
                println!("{}", serde_json::to_string_pretty(&pending)?);
                return Ok(());
            }

            if pending.is_empty() {
                println!(
                    "{} no pending approvals in {}",
                    "->".dimmed(),
                    s.approvals_dir().display()
                );
                println!(
                    "   {}",
                    "Blocked tool calls write appr_*.json when agents hit policy.require_approval / rules."
                        .dimmed()
                );
                println!(
                    "   {}",
                    "Advisory: locus approve grant <id> --as <label> [--touchid]   Deny: locus approve deny <id>"
                        .dimmed()
                );
                return Ok(());
            }

            println!(
                "{} {} pending approval(s)",
                "approve".magenta().bold(),
                pending.len()
            );
            for rec in &pending {
                let dual = s.tool_requires_dual_control(&rec.binding, &rec.tool);
                let required = locus_core::required_grant_count(dual);
                let grants_n = locus_core::format_grants_progress(rec.grants.len(), required);
                let progress = if dual {
                    format!("grants {grants_n} (dual_control)")
                } else {
                    format!("grants {grants_n}")
                };
                println!(
                    "  {}  {}  binding={}  tool={}",
                    rec.id.cyan().bold(),
                    rec.created_at.to_rfc3339().dimmed(),
                    rec.binding.yellow(),
                    rec.tool.yellow()
                );
                println!(
                    "      {}  requester={}  session={}",
                    progress,
                    if rec.requester.is_empty() {
                        "-"
                    } else {
                        rec.requester.as_str()
                    },
                    rec.session_id.dimmed()
                );
            }
            println!();
            println!(
                "{}",
                "Advisory: locus approve grant <id> --as <label> [--touchid]   status: locus approve status <id>   wait: locus approve wait <id>"
                    .dimmed()
            );
            Ok(())
        }
        ApproveCmd::Grant {
            id,
            as_principal,
            ttl,
            touchid,
        } => {
            let principal = as_principal
                .or_else(|| env::var("LOCUS_PRINCIPAL").ok().filter(|s| !s.is_empty()))
                .or_else(|| env::var("USER").ok().filter(|s| !s.is_empty()))
                .unwrap_or_else(|| "unknown".into());
            // Same bounds as minted sessions / MCP grants: zero, negative or
            // over-24h fails closed before the record is touched.
            ttl.as_deref().map(parse_mint_ttl).transpose()?;
            if touchid && json {
                return Err(UsageError(
                    "--json never prompts; --touchid requires an interactive invocation".into(),
                )
                .into());
            }
            if touchid {
                // Confirm *before* mutating the approval record (fail closed).
                let preview = s.load_approval(&id)?;
                confirm_grant_touchid(&principal, &id, &preview.tool, &preview.binding)?;
            }
            let rec = s.grant_approval(&id, &principal)?;
            let dual = s.tool_requires_dual_control(&rec.binding, &rec.tool);
            let required = locus_core::required_grant_count(dual);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&approval_json(&rec, dual, required)?)?
                );
            } else {
                print_grant_summary(&rec, &principal, dual, required);
            }
            Ok(())
        }
        ApproveCmd::Status { id } => {
            let rec = s.load_approval(&id)?;
            let dual = s.tool_requires_dual_control(&rec.binding, &rec.tool);
            let required = if dual { 2 } else { 1 };
            if json {
                json_out::print(
                    json_out::APPROVE_STATUS,
                    &approval_json(&rec, dual, required)?,
                )?;
            } else {
                println!(
                    "{} {}  status={}",
                    "approve".magenta().bold(),
                    rec.id.cyan(),
                    rec.status.as_str()
                );
                println!("   tool      {}", rec.tool);
                println!("   binding   {}", rec.binding);
                println!(
                    "   requester {}",
                    if rec.requester.is_empty() {
                        "-"
                    } else {
                        &rec.requester
                    }
                );
                println!(
                    "   dual      {}  authoritative 0/{}  advisory {}",
                    if dual { "yes" } else { "no" },
                    required,
                    rec.grants.len()
                );
                if rec.grants.is_empty() {
                    println!("   grants    (none)");
                } else {
                    for g in &rec.grants {
                        println!(
                            "   grant     {} @ {}",
                            g.principal.yellow(),
                            g.granted_at.to_rfc3339().dimmed()
                        );
                    }
                }
                if let Some(exp) = rec.expires_at {
                    println!("   expires   {}", exp.to_rfc3339());
                }
                println!("   digest    {}", rec.args_digest.dimmed());
                println!("   session   {}", rec.session_id.dimmed());
            }
            Ok(())
        }
        ApproveCmd::Wait {
            id,
            timeout,
            interval_ms,
        } => {
            use locus_core::ApprovalStatus;
            use std::thread;
            use std::time::{Duration as StdDuration, Instant};

            // `Instant + Duration` panics on overflow; an absurd --timeout is
            // a usage error, not a crash. How far ahead `Instant` can reach is
            // platform-dependent (Windows clocks accept spans Unix rejects), so
            // also refuse any span beyond what a signed 64-bit nanosecond
            // clock (~292 years) can express; the verdict is the same on every OS.
            let timeout_duration = StdDuration::from_secs(timeout);
            let deadline = Instant::now()
                .checked_add(timeout_duration)
                .filter(|_| timeout_duration.as_nanos() <= i64::MAX as u128)
                .ok_or_else(|| {
                    anyhow!(
                        "--timeout {timeout}s is too large for the system clock — \
                         use a shorter duration, e.g. `locus approve wait {id} --timeout 5m`"
                    )
                })?;
            let interval = StdDuration::from_millis(interval_ms.max(50));
            loop {
                let rec = s.load_approval(&id)?;
                let dual = s.tool_requires_dual_control(&rec.binding, &rec.tool);
                let required = if dual { 2 } else { 1 };
                match rec.status {
                    ApprovalStatus::Approved => {
                        if !rec.is_valid_grant() {
                            bail!(
                                "approval {id} is marked approved but is not a usable grant ({}): this release \
                                 records local advisory grants only and cannot verify an approval it did not record — \
                                 inspect it with `locus approve status {id}`, or re-run the tool call to open a new request",
                                locus_core::EXTERNAL_APPROVAL_AUTHORITY_BLOCKER,
                                id = rec.id
                            );
                        }
                        if json {
                            let mut v = serde_json::to_value(&rec)?;
                            if let Some(obj) = v.as_object_mut() {
                                obj.insert("wait_result".into(), json!("approved"));
                                obj.insert("dual_control".into(), json!(dual));
                                obj.insert("required_grants".into(), json!(required));
                            }
                            println!("{}", serde_json::to_string_pretty(&v)?);
                        } else {
                            println!(
                                "{} {} approved  tool={}  binding={}  grants {}/{}",
                                "ok".green().bold(),
                                rec.id.cyan(),
                                rec.tool,
                                rec.binding,
                                rec.grants.len(),
                                required
                            );
                            if let Some(exp) = rec.expires_at {
                                println!("   expires  {}", exp.to_rfc3339());
                            }
                        }
                        return Ok(());
                    }
                    ApprovalStatus::Denied => {
                        if json {
                            let mut v = serde_json::to_value(&rec)?;
                            if let Some(obj) = v.as_object_mut() {
                                obj.insert("wait_result".into(), json!("denied"));
                            }
                            println!("{}", serde_json::to_string_pretty(&v)?);
                        }
                        bail!(
                            "approval {} was denied (tool={} binding={}): a denied approval is final and cannot be granted — \
                             re-run the tool call to open a new request, then find it with `locus approve list`",
                            rec.id,
                            rec.tool,
                            rec.binding
                        );
                    }
                    ApprovalStatus::Pending => {
                        if Instant::now() >= deadline {
                            if json {
                                let mut v = serde_json::to_value(&rec)?;
                                if let Some(obj) = v.as_object_mut() {
                                    obj.insert("wait_result".into(), json!("timeout"));
                                    obj.insert("timeout_secs".into(), json!(timeout));
                                    obj.insert(
                                        "grants_progress".into(),
                                        json!(format!("{}/{}", rec.grants.len(), required)),
                                    );
                                }
                                println!("{}", serde_json::to_string_pretty(&v)?);
                            }
                            bail!(
                                "timeout after {timeout}s waiting for approval {id} (status=pending, grants {}/{required}): nobody granted or denied it in time — \
                                 review it with `locus approve status {id}`, grant it with `locus approve grant {id}`, \
                                 or wait longer with `locus approve wait {id} --timeout 10m`",
                                rec.grants.len(),
                                id = rec.id
                            );
                        }
                        thread::sleep(interval);
                    }
                }
            }
        }
        ApproveCmd::Deny { id } => {
            let rec = s.deny_approval(&id)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rec)?);
            } else {
                println!(
                    "{} denied {}  tool={}  binding={}",
                    "ok".green().bold(),
                    rec.id.cyan(),
                    rec.tool,
                    rec.binding
                );
            }
            Ok(())
        }
    }
}

/// Human-readable summary after `locus approve grant`.
fn print_grant_summary(
    rec: &locus_core::ApprovalRecord,
    principal: &str,
    dual: bool,
    required: usize,
) {
    let principals: Vec<String> = rec.grants.iter().map(|g| g.principal.clone()).collect();
    let progress = locus_core::format_dual_control_progress(
        rec.grants.len(),
        required,
        &principals,
        dual,
        false,
    );
    println!(
        "{} recorded local advisory {} as {}",
        "ok".yellow().bold(),
        rec.id.cyan(),
        principal.yellow()
    );
    println!("   tool          {}", rec.tool.yellow());
    println!("   binding       {}", rec.binding.yellow());
    println!("   advisory      {}", progress);
    println!("   authoritative 0/{required}");
    println!("   status        pending");
    println!(
        "   blocker       {}",
        locus_core::EXTERNAL_APPROVAL_AUTHORITY_BLOCKER
    );
    println!("   local labels and Touch ID confirmation never authorize provider execution");
}

/// Local UI confirmation before recording an advisory assertion.
///
/// Fail closed: cancel / non-confirm / missing osascript aborts the grant.
/// Test hooks: `LOCUS_TOUCHID_MOCK=ok` | `cancel` (any OS).
fn confirm_grant_touchid(principal: &str, id: &str, tool: &str, binding: &str) -> Result<()> {
    if let Ok(v) = env::var("LOCUS_TOUCHID_MOCK") {
        let v = v.trim().to_ascii_lowercase();
        match v.as_str() {
            "ok" | "1" | "true" | "yes" | "confirm" => return Ok(()),
            "cancel" | "deny" | "0" | "false" | "no" | "abort" => {
                bail!(
                    "Touch ID / confirm cancelled — grant of {id} as {principal} aborted (fail closed); \
                     re-run `locus approve grant {id} --touchid` to confirm or omit `--touchid`"
                );
            }
            other => bail!(
                "invalid LOCUS_TOUCHID_MOCK={other:?}: expected `ok` or `cancel` — \
                 unset it with `unset LOCUS_TOUCHID_MOCK` or set `LOCUS_TOUCHID_MOCK=ok`"
            ),
        }
    }

    #[cfg(target_os = "macos")]
    {
        use std::path::Path;
        let osascript = Path::new("/usr/bin/osascript");
        if !osascript.is_file() {
            bail!(
                "--touchid requires /usr/bin/osascript (not found) — grant aborted (fail closed); \
                 re-run `locus approve grant {id}` without `--touchid`"
            );
        }
        // Blocking dialog — not real biometrics; user must click Confirm.
        let prompt = format!(
            "Record local advisory as {principal}?\n\nApproval: {id}\nTool: {tool}\nBinding: {binding}\n\nThis does not authorize provider execution."
        );
        let script = format!(
            r#"display dialog "{}" with title "Locus approve grant" buttons {{"Cancel", "Confirm"}} default button "Confirm" cancel button "Cancel" with icon caution"#,
            locus_core::escape_applescript(&prompt, true)
        );
        let status = Command::new(osascript)
            .arg("-e")
            .arg(&script)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .with_context(|| "failed to run osascript for --touchid confirm")?;
        if !status.success() {
            bail!(
                "Touch ID / confirm cancelled — grant of {id} as {principal} aborted (fail closed); \
                 re-run `locus approve grant {id} --touchid` to confirm or omit `--touchid`"
            );
        }
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (principal, tool, binding);
        bail!(
            "--touchid is only supported on macOS (or set LOCUS_TOUCHID_MOCK=ok|cancel for tests) — \
             re-run `locus approve grant {id}` without `--touchid`"
        );
    }
}

/// Merge a single server entry into an mcpServers JSON file.
///
/// Fail closed: a malformed file (bad JSON, non-object root, non-object
/// `mcpServers`) is left byte-for-byte unchanged and the merge errors with a
/// remediation hint — replacing it would silently destroy every other
/// registered MCP server.
fn merge_mcp_json(path: &std::path::Path, name: &str, server: &serde_json::Value) -> Result<()> {
    const JSON_SETUP_RETRY: &str =
        "then re-run `locus setup --client <client>` (or add `--print` to inspect the snippet without writing).";
    let mut root: serde_json::Value = if path.exists() {
        let raw = std::fs::read_to_string(path)?;
        serde_json::from_str(&raw).map_err(|e| {
            anyhow::anyhow!(
                "refusing to modify {}: not valid JSON ({e}).\n  \
                 Fix the file (check it with `jq . {}`) or move it aside, {JSON_SETUP_RETRY}\n  \
                 Locus never overwrites a config it cannot parse — other MCP servers \
                 registered there would be lost.",
                path.display(),
                path.display()
            )
        })?
    } else {
        json!({ "mcpServers": {} })
    };
    if !root.is_object() {
        bail!(
            "refusing to modify {}: JSON root is not an object.\n  \
             Expected {{ \"mcpServers\": {{ ... }} }}. Fix the file or move it aside, {JSON_SETUP_RETRY}",
            path.display()
        );
    }
    let servers = root
        .as_object_mut()
        .unwrap()
        .entry("mcpServers")
        .or_insert_with(|| json!({}));
    if !servers.is_object() {
        bail!(
            "refusing to modify {}: \"mcpServers\" is not an object.\n  \
             Fix the file or move it aside, {JSON_SETUP_RETRY}",
            path.display()
        );
    }
    servers
        .as_object_mut()
        .unwrap()
        .insert(name.to_string(), server.clone());
    std::fs::write(path, serde_json::to_string_pretty(&root)?)?;
    Ok(())
}

#[cfg(test)]
mod setup_merge_tests {
    #[cfg(unix)]
    use super::{claude_user_scope_register, claude_user_scope_verify};
    use super::{
        mcp_verify_failures, merge_codex_mcp, merge_mcp_json, resolve_mcp_bin_with_fallback,
        validate_explicit_mcp_bin,
    };
    use locus_core::McpRegistered;
    use serde_json::json;

    fn server_entry() -> serde_json::Value {
        json!({"command": "/bin/locus-mcp", "args": [], "env": {"LOCUS_AUTO_PIN": "cwd"}})
    }

    // ── merge_mcp_json: fail closed on malformed input ──────────────────

    #[test]
    fn mcp_json_malformed_file_left_unchanged_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mcp.json");
        let malformed = "{ this is not json";
        std::fs::write(&path, malformed).unwrap();
        let r = merge_mcp_json(&path, "locus", &server_entry());
        assert!(r.is_err(), "malformed JSON must fail closed");
        let msg = r.unwrap_err().to_string();
        assert!(msg.contains("refusing to modify"), "remediation msg: {msg}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            malformed,
            "file must be byte-for-byte unchanged"
        );
    }

    #[test]
    fn mcp_json_non_object_root_left_unchanged_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mcp.json");
        std::fs::write(&path, "[1, 2, 3]").unwrap();
        let r = merge_mcp_json(&path, "locus", &server_entry());
        assert!(r.is_err(), "non-object root must fail closed");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[1, 2, 3]");
    }

    #[test]
    fn mcp_json_non_object_mcp_servers_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mcp.json");
        std::fs::write(&path, r#"{"mcpServers": "oops"}"#).unwrap();
        assert!(merge_mcp_json(&path, "locus", &server_entry()).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"mcpServers": "oops"}"#
        );
    }

    #[test]
    fn mcp_json_preserves_other_servers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mcp.json");
        std::fs::write(
            &path,
            r#"{"mcpServers": {"phantom": {"command": "phm-mcp"}}, "otherKey": true}"#,
        )
        .unwrap();
        merge_mcp_json(&path, "locus", &server_entry()).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["mcpServers"]["phantom"]["command"], "phm-mcp");
        assert_eq!(v["mcpServers"]["locus"]["command"], "/bin/locus-mcp");
        assert_eq!(v["otherKey"], true);
    }

    #[test]
    fn mcp_json_creates_fresh_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mcp.json");
        merge_mcp_json(&path, "locus", &server_entry()).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["mcpServers"]["locus"]["env"]["LOCUS_AUTO_PIN"], "cwd");
    }

    // ── merge_codex_mcp: format-preserving upsert ───────────────────────

    #[test]
    fn codex_malformed_file_left_unchanged_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let malformed = "[mcp_servers.locus\ncommand=";
        std::fs::write(&path, malformed).unwrap();
        let r = merge_codex_mcp(&path, "/bin/locus-mcp", "codex");
        assert!(r.is_err(), "malformed TOML must fail closed");
        assert!(r.unwrap_err().to_string().contains("refusing to modify"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), malformed);
    }

    #[test]
    fn codex_stale_entry_updated_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Pre-env-era entry with a stale binary path and no env table.
        std::fs::write(
            &path,
            "[mcp_servers.locus]\ncommand = \"/old/gone/locus-mcp\"\n",
        )
        .unwrap();
        merge_codex_mcp(&path, "/new/locus-mcp", "codex").unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let v: toml::Value = raw.parse().unwrap();
        let locus = &v["mcp_servers"]["locus"];
        assert_eq!(locus["command"].as_str(), Some("/new/locus-mcp"));
        assert_eq!(locus["env"]["LOCUS_AUTO_PIN"].as_str(), Some("cwd"));
        assert_eq!(locus["env"]["LOCUS_CLIENT"].as_str(), Some("codex"));
        assert!(!raw.contains("/old/gone/"), "stale command must be healed");
    }

    #[test]
    fn codex_other_servers_and_comments_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# my codex config\nmodel = \"o4\"\n\n[mcp_servers.phantom]\ncommand = \"phm-mcp\"\n",
        )
        .unwrap();
        merge_codex_mcp(&path, "/bin/locus-mcp", "codex").unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("# my codex config"), "comments preserved");
        let v: toml::Value = raw.parse().unwrap();
        assert_eq!(v["model"].as_str(), Some("o4"));
        assert_eq!(
            v["mcp_servers"]["phantom"]["command"].as_str(),
            Some("phm-mcp")
        );
        assert_eq!(
            v["mcp_servers"]["locus"]["command"].as_str(),
            Some("/bin/locus-mcp")
        );
    }

    #[test]
    fn codex_repeat_merge_no_duplicate_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        merge_codex_mcp(&path, "/bin/locus-mcp", "codex").unwrap();
        merge_codex_mcp(&path, "/bin/locus-mcp-v2", "codex").unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        // Must stay valid TOML (duplicate table headers would fail the parse).
        let v: toml::Value = raw.parse().unwrap();
        assert_eq!(
            v["mcp_servers"]["locus"]["command"].as_str(),
            Some("/bin/locus-mcp-v2")
        );
        assert_eq!(raw.matches("[mcp_servers.locus]").count(), 1);
    }

    #[test]
    fn codex_inline_table_entry_upserted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[mcp_servers]\nlocus = { command = \"/old/locus-mcp\" }\n",
        )
        .unwrap();
        merge_codex_mcp(&path, "/new/locus-mcp", "codex").unwrap();
        let v: toml::Value = std::fs::read_to_string(&path).unwrap().parse().unwrap();
        assert_eq!(
            v["mcp_servers"]["locus"]["command"].as_str(),
            Some("/new/locus-mcp")
        );
        assert_eq!(
            v["mcp_servers"]["locus"]["env"]["LOCUS_CLIENT"].as_str(),
            Some("codex")
        );
    }

    #[test]
    fn codex_creates_parent_dir_and_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".codex").join("config.toml");
        merge_codex_mcp(&path, "/bin/locus-mcp", "codex").unwrap();
        let v: toml::Value = std::fs::read_to_string(&path).unwrap().parse().unwrap();
        assert_eq!(
            v["mcp_servers"]["locus"]["env"]["LOCUS_AUTO_PIN"].as_str(),
            Some("cwd")
        );
    }

    // ── agent setup post-write verification helpers ─────────────────────

    #[test]
    fn verify_failures_name_unregistered_clients_only() {
        let probe = McpRegistered {
            claude: true,
            ..Default::default()
        };
        assert_eq!(
            mcp_verify_failures(&["claude", "cursor", "codex"], &probe),
            vec!["cursor", "codex"]
        );
        assert!(mcp_verify_failures(&["claude"], &probe).is_empty());
        // Grok Build now has a real write path (~/.grok/config.toml) and is
        // verified like the other on-disk clients.
        assert_eq!(
            mcp_verify_failures(&["claude", "grok"], &probe),
            vec!["grok"]
        );
        let probe_grok = McpRegistered {
            grok: true,
            ..probe.clone()
        };
        assert!(mcp_verify_failures(&["grok"], &probe_grok).is_empty());
    }

    // ── claude user scope: CLI-managed registration (mock PATH shim) ────

    /// Executable `claude` stand-in recording its argv; unix-only (shebang).
    ///
    /// Written via a short-lived `/bin/sh` child so this multi-threaded test
    /// binary never holds an open writable fd to `claude` while sibling tests
    /// concurrently `fork()`/`clone()`, eliminating Linux `ETXTBSY`.
    #[cfg(unix)]
    fn write_claude_shim(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
        let p = dir.join("claude");
        let status = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "umask 077 && rm -f -- \"$1\" && printf '%s' \"$2\" > \"$1\" && chmod 755 \"$1\"",
                "sh",
            ])
            .arg(&p)
            .arg(body)
            .stdin(std::process::Stdio::null())
            .status()
            .expect("spawn /bin/sh to write claude test shim");
        assert!(status.success(), "write claude shim failed: {status}");
        p
    }

    #[cfg(unix)]
    #[test]
    fn claude_user_scope_register_adds_first_without_touching_existing_entry() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("calls.log");
        let shim = write_claude_shim(
            dir.path(),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
                log.display()
            ),
        );
        let entry = json!({
            "type": "stdio",
            "command": "/bin/locus-mcp",
            "args": [],
            "env": {"LOCUS_AUTO_PIN": "cwd", "LOCUS_CLIENT": "claude"},
        });
        claude_user_scope_register(&shim, &entry).unwrap();

        let calls = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = calls.lines().collect();
        // Add-first: a clean add never removes anything.
        assert_eq!(lines.len(), 1, "no removal on a clean add: {calls}");
        let add = lines[0];
        let payload = add
            .strip_prefix("mcp add-json locus ")
            .and_then(|r| r.strip_suffix(" --scope user"))
            .unwrap_or_else(|| panic!("unexpected add-json argv: {add}"));
        // Payload is the exact server entry — stdio type, agent env, never
        // LOCUS_NOTIFY.
        let v: serde_json::Value = serde_json::from_str(payload).unwrap();
        assert_eq!(v, entry);
        assert!(v["env"].get("LOCUS_NOTIFY").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn claude_user_scope_register_heals_stale_entry_with_remove_then_readd() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("calls.log");
        let marker = dir.path().join("removed.marker");
        // "already exists" until the entry is removed; then adds succeed.
        let shim = write_claude_shim(
            dir.path(),
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{log}'\n\
                 if [ \"$2\" = \"remove\" ]; then touch '{marker}'; exit 0; fi\n\
                 if [ \"$2\" = \"add-json\" ] && [ ! -f '{marker}' ]; then\n\
                   echo 'MCP server locus already exists in user config' >&2; exit 1\n\
                 fi\n\
                 exit 0\n",
                log = log.display(),
                marker = marker.display()
            ),
        );
        let entry = json!({"type": "stdio", "command": "/bin/locus-mcp"});
        claude_user_scope_register(&shim, &entry).unwrap();

        let calls = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = calls.lines().collect();
        assert_eq!(lines.len(), 3, "{calls}");
        assert!(lines[0].starts_with("mcp add-json locus "), "{calls}");
        assert_eq!(lines[1], "mcp remove locus --scope user", "{calls}");
        assert!(lines[2].starts_with("mcp add-json locus "), "{calls}");
    }

    #[cfg(unix)]
    #[test]
    fn claude_user_scope_register_fails_closed_with_cli_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("calls.log");
        let shim = write_claude_shim(
            dir.path(),
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{}'\n\
                 if [ \"$2\" = \"add-json\" ]; then echo 'boom: not signed in' >&2; exit 3; fi\n\
                 exit 0\n",
                log.display()
            ),
        );
        let entry = json!({"type": "stdio", "command": "/bin/locus-mcp"});
        let err = claude_user_scope_register(&shim, &entry)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("claude mcp add-json"),
            "names the command: {err}"
        );
        assert!(
            err.contains("boom: not signed in"),
            "surfaces stderr: {err}"
        );
        // Honest: nothing was removed, and the error says so.
        assert!(err.contains("Nothing was changed"), "{err}");
        let calls = std::fs::read_to_string(&log).unwrap();
        assert!(
            !calls.contains("mcp remove"),
            "a failing add must never delete the previous registration: {calls}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn claude_user_scope_register_reports_honestly_when_readd_fails_after_removal() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("removed.marker");
        // First add: "already exists". Remove succeeds. Re-add: hard failure.
        let shim = write_claude_shim(
            dir.path(),
            &format!(
                "#!/bin/sh\n\
                 if [ \"$2\" = \"remove\" ]; then touch '{marker}'; exit 0; fi\n\
                 if [ \"$2\" = \"add-json\" ] && [ ! -f '{marker}' ]; then\n\
                   echo 'MCP server locus already exists in user config' >&2; exit 1\n\
                 fi\n\
                 if [ \"$2\" = \"add-json\" ]; then echo 'boom: broke mid-heal' >&2; exit 3; fi\n\
                 exit 0\n",
                marker = marker.display()
            ),
        );
        let entry = json!({"type": "stdio", "command": "/bin/locus-mcp"});
        let err = claude_user_scope_register(&shim, &entry)
            .unwrap_err()
            .to_string();
        assert!(err.contains("boom: broke mid-heal"), "{err}");
        // Honest about the resulting state: previous entry removed, not restored.
        assert!(err.contains("was removed"), "{err}");
        assert!(err.contains("NOT registered"), "{err}");
        assert!(
            !err.contains("Nothing was changed"),
            "must not claim nothing changed after the removal: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn claude_user_scope_verify_reflects_cli_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let ok = write_claude_shim(dir.path(), "#!/bin/sh\nexit 0\n");
        assert!(claude_user_scope_verify(&ok).unwrap());
        let dir2 = tempfile::tempdir().unwrap();
        let missing = write_claude_shim(dir2.path(), "#!/bin/sh\nexit 1\n");
        assert!(!claude_user_scope_verify(&missing).unwrap());
    }

    #[test]
    fn explicit_mcp_bin_must_exist() {
        let r = validate_explicit_mcp_bin("/definitely/not/a/real/locus-mcp");
        assert!(r.is_err(), "nonexistent explicit --mcp-bin must error");
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("locus-mcp");
        std::fs::write(&f, "").unwrap();
        assert!(validate_explicit_mcp_bin(&f.display().to_string()).is_ok());
    }

    #[test]
    fn resolve_mcp_bin_reports_explicit_as_non_fallback() {
        let (bin, fallback) = resolve_mcp_bin_with_fallback(Some("/x/locus-mcp".into()));
        assert_eq!(bin, "/x/locus-mcp");
        assert!(!fallback);
    }

    #[test]
    fn supervised_mcp_hint_names_the_supervised_launch() {
        let hint = super::supervised_mcp_hint("/opt/bin/locus").join("\n");
        assert!(hint.contains("`/opt/bin/locus mcp --supervised`"), "{hint}");
        assert!(hint.contains("control tools only"), "{hint}");
    }
}

#[cfg(test)]
mod test_fixtures {
    use locus_core::{Binding, BindingBody, Policy, ProviderBinding, Scope};

    /// One-provider GitHub binding (`phm:X`) keyed by alias, shared by unit tests.
    pub(super) fn sample_binding(alias: &str) -> Binding {
        Binding::from_body(BindingBody {
            id: format!("bnd_{alias}"),
            alias: alias.into(),
            tenant: "t".into(),
            principal: None,
            description: None,
            policy: Policy::default(),
            providers: vec![ProviderBinding {
                provider: "github".into(),
                account: "a".into(),
                credential_ref: "phm:X".into(),
                scope: Scope::default(),
                upstream: None,
            }],
        })
    }
}

#[cfg(test)]
mod capability_posture_tests {
    use super::test_fixtures::sample_binding;
    use super::{bootstrap_control_capability_plan, capability_posture};
    use locus_core::Store;

    #[test]
    fn no_persist_flag_mints_env_only_and_pin_still_works() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();

        let (value, note) = bootstrap_control_capability_plan(s.home(), false)
            .unwrap()
            .expect("fresh store must mint");
        // Never written to disk; the export line is the operator's copy.
        assert!(!locus_core::control_capability_file(s.home()).exists());
        assert_eq!(value.len(), 64);
        assert!(note.contains("NOT persisted"), "{note}");
        assert!(
            note.contains(&format!("export LOCUS_CONTROL_CAPABILITY=\"{value}\"")),
            "{note}"
        );

        // Control-plane operations keep working under the strict posture.
        s.save_binding(&sample_binding("personal")).unwrap();
        s.pin("personal", dir.path(), None, false).unwrap();
        assert!(s.active_session().unwrap().is_some());
        assert!(!locus_core::control_capability_file(s.home()).exists());
    }

    #[test]
    fn default_plan_persists_and_never_prints_the_value() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();

        let (value, note) = bootstrap_control_capability_plan(s.home(), true)
            .unwrap()
            .expect("fresh store must mint");
        assert!(locus_core::control_capability_file(s.home()).exists());
        assert!(
            !note.contains(&value),
            "persisted note must not carry the bearer: {note}"
        );
        assert!(note.contains("(0600)"), "{note}");

        // Second run adopts the persisted value (both postures).
        for persist in [true, false] {
            let (adopted, note) = bootstrap_control_capability_plan(s.home(), persist)
                .unwrap()
                .expect("persisted value adopted");
            assert_eq!(adopted, value);
            assert!(note.contains("adopted persisted"), "{note}");
            if !persist {
                assert!(note.contains("locus capability unpersist"), "{note}");
            }
        }
    }

    #[test]
    fn persist_unpersist_round_trip_via_core() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let value = locus_core::mint_ephemeral_control_capability();

        locus_core::persist_control_capability(home, &value).unwrap();
        assert_eq!(
            locus_core::read_persisted_control_capability(home).unwrap(),
            Some(value.clone())
        );
        assert!(locus_core::unpersist_control_capability(home).unwrap());
        assert_eq!(
            locus_core::read_persisted_control_capability(home).unwrap(),
            None
        );
        assert!(!locus_core::unpersist_control_capability(home).unwrap());
    }

    #[test]
    fn status_posture_labels() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();

        // Neither env nor file (status reads real process env for the control
        // var, which test runs leave unset).
        let status = locus_core::control_capability_status(home);
        let label = capability_posture(&status);
        assert!(label == "absent" || label == "env+persisted" || label == "env-only");
        if !status.env_present {
            assert_eq!(label, "absent");

            // Persisted only.
            let value = locus_core::mint_ephemeral_control_capability();
            locus_core::persist_control_capability(home, &value).unwrap();
            let status = locus_core::control_capability_status(home);
            assert_eq!(capability_posture(&status), "persisted");
            assert!(status.persisted_valid && status.persisted_permissions_ok);
        }
    }
}

#[cfg(test)]
mod switch_flow_tests {
    use super::switch_flow;
    use locus_core::{Binding, BindingBody, Policy, ProviderBinding, Scope, Store};
    use std::fs;
    use tempfile::tempdir;

    fn binding(alias: &str, tenant: &str) -> Binding {
        Binding::from_body(BindingBody {
            id: format!("bnd_{alias}"),
            alias: alias.into(),
            tenant: tenant.into(),
            principal: None,
            description: None,
            policy: Policy::default(),
            providers: vec![ProviderBinding {
                provider: "github".into(),
                account: "a".into(),
                credential_ref: "phm:X".into(),
                scope: Scope::default(),
                upstream: None,
            }],
        })
    }

    fn store_with(dir: &std::path::Path, aliases: &[(&str, &str)]) -> Store {
        let s = Store::open(dir).unwrap();
        for (a, t) in aliases {
            s.save_binding(&binding(a, t)).unwrap();
        }
        s
    }

    #[test]
    fn switch_leaves_current_pin_and_enters_target() {
        let dir = tempdir().unwrap();
        let s = store_with(dir.path(), &[("personal", "me"), ("acme", "acme-corp")]);
        s.pin("personal", dir.path(), None, false).unwrap();

        let out = switch_flow(&s, "acme", dir.path(), false, Some("cli".into()), None).unwrap();
        assert_eq!(
            out.left.as_ref().map(|l| l.binding_alias.as_str()),
            Some("personal")
        );
        assert_eq!(out.session.binding_alias, "acme");
        assert_eq!(out.session.tenant, "acme-corp");
        assert_eq!(out.providers_n, 1);
        assert_eq!(
            s.active_session().unwrap().unwrap().binding_alias,
            "acme",
            "active pin must be the switch target"
        );

        // Audits normally via the underlying ops: session.leave for the old
        // pin, then session.pin for the new one.
        let audit = fs::read_to_string(s.audit_path()).unwrap();
        let leave_at = audit.find("session.leave").expect("leave audited");
        let last_pin_at = audit.rfind("session.pin").expect("pin audited");
        assert!(
            leave_at < last_pin_at,
            "old pin's leave must be audited before the new pin"
        );
    }

    #[test]
    fn switch_when_unpinned_just_enters() {
        let dir = tempdir().unwrap();
        let s = store_with(dir.path(), &[("acme", "acme-corp")]);

        let out = switch_flow(&s, "acme", dir.path(), false, None, None).unwrap();
        assert!(out.left.is_none());
        assert_eq!(out.session.binding_alias, "acme");
        assert_eq!(s.active_session().unwrap().unwrap().binding_alias, "acme");
    }

    /// A target `enter` would refuse (unknown alias) must refuse BEFORE the
    /// current pin is dropped — same error surface as enter, incl. the
    /// did-you-mean suggestion.
    #[test]
    fn switch_unknown_target_keeps_current_pin() {
        let dir = tempdir().unwrap();
        let s = store_with(dir.path(), &[("personal", "me"), ("acme", "acme-corp")]);
        s.pin("personal", dir.path(), None, false).unwrap();

        let err = switch_flow(&s, "acmee", dir.path(), false, None, None).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("acmee"), "{msg}");
        assert!(msg.contains("did you mean `acme`?"), "{msg}");
        assert_eq!(
            s.active_session().unwrap().unwrap().binding_alias,
            "personal",
            "a refused switch must not drop the current pin"
        );
    }

    /// Workspace-allowlist refusal is the same fail-closed rule enter/pin
    /// enforce — and it must also fire before the current pin is dropped.
    /// `--force` overrides it exactly like enter.
    #[test]
    fn switch_disallowed_by_workspace_keeps_pin_and_force_overrides() {
        let dir = tempdir().unwrap();
        let s = store_with(dir.path(), &[("personal", "me"), ("acme", "acme-corp")]);
        let project = dir.path().join("proj");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join(".locus.toml"),
            "version = 1\nallowed_bindings = [\"personal\"]\n",
        )
        .unwrap();
        s.pin("personal", &project, None, false).unwrap();

        let err = switch_flow(&s, "acme", &project, false, None, None).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not allowed in this workspace"), "{msg}");
        assert!(msg.contains(".locus.toml allows: personal"), "{msg}");
        assert!(msg.contains("--force"), "{msg}");
        assert_eq!(
            s.active_session().unwrap().unwrap().binding_alias,
            "personal"
        );

        // --force takes the same escape hatch enter has.
        let out = switch_flow(&s, "acme", &project, true, None, None).unwrap();
        assert_eq!(out.session.binding_alias, "acme");
    }

    #[test]
    fn switch_cli_parses_alias_ttl_and_force() {
        use clap::Parser;
        let cli =
            super::Cli::try_parse_from(["locus", "switch", "acme", "--ttl", "45m", "--force"])
                .unwrap();
        match cli.command {
            super::Commands::Switch {
                alias, force, ttl, ..
            } => {
                assert_eq!(alias, "acme");
                assert!(force);
                assert_eq!(ttl.as_deref(), Some("45m"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn switch_honors_ttl_request() {
        let dir = tempdir().unwrap();
        let s = store_with(dir.path(), &[("personal", "me"), ("acme", "acme-corp")]);
        s.pin("personal", dir.path(), None, false).unwrap();

        let req = chrono::Duration::minutes(5);
        let out = switch_flow(&s, "acme", dir.path(), false, None, Some(req)).unwrap();
        let granted = out.session.expires_at - out.session.pinned_at;
        assert!(
            granted >= chrono::Duration::minutes(4) && granted <= chrono::Duration::minutes(6),
            "granted ttl should honor the request (got {granted})"
        );
        assert!(!out.ttl_capped);
    }
}

#[cfg(test)]
mod alias_ux_tests {
    use super::test_fixtures::sample_binding;
    use super::{
        missing_workspace_aliases, repin_hint, stdio_server_entry_toml, with_alias_suggestions,
        with_auto_alias_suggestions, write_workspace_file,
    };
    use locus_core::{LocusError, Store};

    #[test]
    fn binding_not_found_lists_aliases_and_suggests() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        s.save_binding(&sample_binding("personal")).unwrap();
        s.save_binding(&sample_binding("ashlrai")).unwrap();

        let err = with_alias_suggestions(&s, LocusError::BindingNotFound("personol".into()));
        let msg = format!("{err:#}");
        assert!(msg.contains("binding not found: personol"), "{msg}");
        assert!(msg.contains("personal") && msg.contains("ashlrai"), "{msg}");
        assert!(msg.contains("did you mean `personal`?"), "{msg}");

        // Other error kinds pass through untouched.
        let err = with_alias_suggestions(&s, LocusError::NotPinned);
        assert!(format!("{err:#}").contains("no active pin"));
    }

    #[test]
    fn binding_not_found_empty_store_points_at_init() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let err = with_alias_suggestions(&s, LocusError::BindingNotFound("acme".into()));
        let msg = format!("{err:#}");
        assert!(msg.contains("no bindings exist yet"), "{msg}");
        assert!(msg.contains("locus init --with-samples"), "{msg}");
    }

    #[test]
    fn bare_enter_names_workspace_default_that_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path().join("home")).unwrap();
        s.save_binding(&sample_binding("personal")).unwrap();
        let project = dir.path().join("proj");
        std::fs::create_dir_all(project.join("sub")).unwrap();
        std::fs::write(
            project.join(".locus.toml"),
            "version = 1\ndefault_binding = \"ghost\"\n",
        )
        .unwrap();

        let err = with_auto_alias_suggestions(
            &s,
            &project.join("sub"),
            LocusError::BindingNotFound("ghost".into()),
        );
        let msg = format!("{err:#}");
        assert!(msg.contains("default_binding = \"ghost\""), "{msg}");
        assert!(msg.contains(".locus.toml"), "{msg}");
        assert!(msg.contains("locus binding add ghost"), "{msg}");
        assert!(
            msg.contains("locus workspace --default <alias> --force"),
            "{msg}"
        );
        // The underlying alias listing is kept.
        assert!(msg.contains("known aliases: personal"), "{msg}");
        // One message, not the workspace text wrapped around the generic one.
        assert_eq!(msg.matches("locus binding add").count(), 1, "{msg}");
        assert!(!msg.contains("binding not found:"), "{msg}");

        // An alias that did not come from the workspace gets no workspace text.
        let err =
            with_auto_alias_suggestions(&s, &project, LocusError::BindingNotFound("other".into()));
        assert!(!format!("{err:#}").contains(".locus.toml"));
        // Other errors pass through.
        let err = with_auto_alias_suggestions(&s, &project, LocusError::NotPinned);
        assert!(format!("{err:#}").contains("no active pin"));
    }

    #[test]
    fn workspace_write_and_missing_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let w = write_workspace_file(
            dir.path(),
            "acme".into(),
            Some("acme, ghost,other".into()),
            true,
            false,
        )
        .unwrap();
        assert_eq!(w.config.allowed_bindings, vec!["acme", "ghost", "other"]);
        let on_disk = std::fs::read_to_string(&w.path).unwrap();
        assert!(on_disk.contains("default_binding = \"acme\""), "{on_disk}");
        // The unknown_bindings / warning set: allowlist order, known skipped.
        assert_eq!(
            missing_workspace_aliases(&w.config.allowed_bindings, &["acme", "other"]),
            vec!["ghost"]
        );

        // Existing file refuses without --force and is left untouched.
        let err = write_workspace_file(dir.path(), "x".into(), None, false, false)
            .err()
            .unwrap();
        assert!(format!("{err}").contains("--force"));
        assert_eq!(std::fs::read_to_string(&w.path).unwrap(), on_disk);

        let w = write_workspace_file(dir.path(), "ghost".into(), None, false, true).unwrap();
        assert_eq!(
            missing_workspace_aliases(&w.config.allowed_bindings, &["acme"]),
            vec!["ghost"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn workspace_write_never_follows_a_dangling_link() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::os::unix::fs::symlink("../planted.toml", repo.join(".locus.toml")).unwrap();
        let planted = dir.path().join("planted.toml");

        let err = write_workspace_file(&repo, "acme".into(), None, true, false)
            .err()
            .unwrap();
        assert!(format!("{err}").contains("--force"), "{err}");
        assert!(!planted.exists());

        let w = write_workspace_file(&repo, "acme".into(), None, true, true).unwrap();
        assert!(!planted.exists(), "wrote through the link");
        assert!(!std::fs::symlink_metadata(&w.path)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn repin_hint_names_the_binding_just_left() {
        assert_eq!(
            repin_hint(Some("acme")),
            "locus enter acme  or  locus enter <alias>"
        );
        let none = repin_hint(None);
        assert!(none.contains("locus binding list"), "{none}");
        assert!(!none.contains("personal"), "{none}");
    }

    #[test]
    fn stdio_toml_entry_carries_agent_env() {
        let toml = stdio_server_entry_toml("/usr/local/bin/locus-mcp", "grok");
        assert!(toml.contains("[mcp_servers.locus]"));
        assert!(toml.contains("command = \"/usr/local/bin/locus-mcp\""));
        assert!(toml.contains("[mcp_servers.locus.env]"));
        assert!(toml.contains("LOCUS_AUTO_PIN = \"cwd\""));
        assert!(toml.contains("LOCUS_CLIENT = \"grok\""));
        assert!(!toml.contains("LOCUS_NOTIFY"));
    }

    /// Regression: a binary path containing quotes/backslashes must produce
    /// valid TOML that round-trips the exact path (basic-string escaping).
    #[test]
    fn stdio_toml_entry_escapes_hostile_paths() {
        for bin in [
            "/we\"ird/pa\\th/locus-mcp",
            "C:\\Program Files\\locus\\locus-mcp.exe",
            "/tab\there/locus-mcp",
        ] {
            let toml = stdio_server_entry_toml(bin, "grok");
            let doc: toml_edit::DocumentMut = toml
                .parse()
                .unwrap_or_else(|e| panic!("emitted TOML must parse ({bin}): {e}\n{toml}"));
            let command = doc["mcp_servers"]["locus"]["command"]
                .as_str()
                .expect("command is a string");
            assert_eq!(command, bin, "escaped value must round-trip:\n{toml}");
        }
    }
}

#[cfg(test)]
mod ttl_and_client_add_tests {
    use super::{
        binding_from_answers, binding_target_exists, human_dur, missing_add_flags, parse_mint_ttl,
        parse_pin_ttl, resolve_add_answers, scope_prompts, split_repos, AddAnswers, BindingAddArgs,
    };
    use locus_core::Store;

    #[test]
    fn binding_target_check_distinguishes_missing_from_inspection_failure() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        assert!(!binding_target_exists(&file).unwrap());
        std::fs::write(&file, "fixture").unwrap();
        assert!(binding_target_exists(&file).unwrap());
        assert!(binding_target_exists(&file.join("child")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn binding_target_check_counts_dangling_symlinks_as_existing() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("missing"), &link).unwrap();
        assert!(binding_target_exists(&link).unwrap());
    }

    fn full_args() -> BindingAddArgs {
        BindingAddArgs {
            alias: Some("cmp".into()),
            tenant: Some("cash-margin-partners".into()),
            provider: Some("supabase".into()),
            account: Some("cmp-prod".into()),
            credential_ref: Some("phm:CMP_SUPABASE".into()),
            project_ref: Some("abcdefghij".into()),
            ..BindingAddArgs::default()
        }
    }

    #[test]
    fn parse_pin_ttl_bounds() {
        assert_eq!(parse_pin_ttl("90m").unwrap(), chrono::Duration::minutes(90));
        assert_eq!(parse_pin_ttl("2h").unwrap(), chrono::Duration::hours(2));
        assert_eq!(parse_pin_ttl("1d").unwrap(), chrono::Duration::hours(24));
        assert_eq!(parse_pin_ttl("1m").unwrap(), chrono::Duration::minutes(1));

        // Mint TTLs keep the 24h ceiling but allow second-scale expiry probes.
        assert_eq!(parse_mint_ttl("1s").unwrap(), chrono::Duration::seconds(1));
        for bad in ["0s", "-5m", "25h", "abc", ""] {
            assert!(parse_mint_ttl(bad).is_err(), "{bad}");
        }

        for (bad, frag) in [
            ("0m", "too short"),
            ("-5m", "too short"),
            ("30s", "too short"),
            ("25h", "too long"),
            ("abc", "invalid --ttl"),
            ("", "invalid --ttl"),
        ] {
            let err = parse_pin_ttl(bad).unwrap_err().to_string();
            assert!(err.contains(frag), "{bad}: {err}");
        }
    }

    #[test]
    fn human_dur_table() {
        use chrono::Duration as D;
        assert_eq!(human_dur(D::seconds(90)), "90s");
        assert_eq!(human_dur(D::minutes(45)), "45m");
        assert_eq!(human_dur(D::minutes(90)), "1h30m");
        assert_eq!(human_dur(D::hours(2)), "2h");
        assert_eq!(human_dur(D::seconds(-5)), "0s");
    }

    #[test]
    fn missing_flags_enumerated() {
        let args = BindingAddArgs::default();
        let err = resolve_add_answers(&args).unwrap_err().to_string();
        assert!(err.contains("<alias>"), "{err}");
        for f in ["--tenant", "--provider", "--account", "--credential-ref"] {
            assert!(err.contains(f), "{err}");
        }
        assert!(err.contains("non-interactive"), "{err}");
        assert!(missing_add_flags(&full_args()).is_empty());
    }

    #[test]
    fn raw_secrets_never_accepted_as_credential_ref() {
        for raw in ["sk-live-abc123", "some raw secret", "test:x"] {
            let mut args = full_args();
            args.credential_ref = Some(raw.into());
            let err = resolve_add_answers(&args).unwrap_err().to_string();
            assert!(err.contains("invalid credential_ref"), "{raw}: {err}");
        }
        // Release builds of locus-core reject `test:` with its own reason.
        let mut args = full_args();
        args.credential_ref = Some("test:x".into());
        let err = resolve_add_answers(&args).unwrap_err().to_string();
        assert!(
            err.contains("`test:` refs exist only for Locus's own unit tests"),
            "{err}"
        );
        assert!(err.contains("--credential-ref env:GH_TOKEN"), "{err}");
        // Conservative bare Phantom name → did-you-mean, still rejected.
        let mut args = full_args();
        args.credential_ref = Some("MYSECRET".into());
        let err = resolve_add_answers(&args).unwrap_err().to_string();
        assert!(err.contains("did you mean 'phm:MYSECRET'"), "{err}");
        // Pointers accepted.
        for good in ["phm:CMP_SUPABASE", "env:CMP_TOKEN"] {
            let mut args = full_args();
            args.credential_ref = Some(good.into());
            assert!(resolve_add_answers(&args).is_ok(), "{good}");
        }
    }

    #[test]
    fn binding_from_answers_maps_provider_scopes() {
        let base = AddAnswers {
            alias: "cmp".into(),
            tenant: "cmp".into(),
            account: "acct".into(),
            credential_ref: "phm:X".into(),
            ..AddAnswers::default()
        };

        let b = binding_from_answers(&AddAnswers {
            provider: "supabase".into(),
            project_ref: Some("ref123".into()),
            read_only: true,
            ..base.clone()
        });
        let p = &b.providers[0];
        assert_eq!(p.scope.project_ref.as_deref(), Some("ref123"));
        assert_eq!(p.scope.read_only, Some(true));

        let b = binding_from_answers(&AddAnswers {
            provider: "github".into(),
            org: Some("cmp-org".into()),
            repos: split_repos(Some("a, b,,c")),
            ..base.clone()
        });
        let p = &b.providers[0];
        assert_eq!(p.scope.orgs, vec!["cmp-org"]);
        assert_eq!(p.scope.repos, vec!["a", "b", "c"]);
        assert_eq!(p.scope.read_only, None, "read_only only when set");

        for prov in ["aws", "stripe", "cloudflare"] {
            let b = binding_from_answers(&AddAnswers {
                provider: prov.into(),
                account_id: Some("acct-1".into()),
                ..base.clone()
            });
            assert_eq!(b.providers[0].scope.account_id.as_deref(), Some("acct-1"));
        }

        let b = binding_from_answers(&AddAnswers {
            provider: "vercel".into(),
            team_id: Some("team_1".into()),
            ..base.clone()
        });
        assert_eq!(b.providers[0].scope.team_id.as_deref(), Some("team_1"));

        let b = binding_from_answers(&AddAnswers {
            provider: "resend".into(),
            default_ttl: Some("2h".into()),
            ..base
        });
        assert_eq!(b.policy.default_ttl.as_deref(), Some("2h"));
        assert_eq!(b.id, "bnd_cmp");
    }

    #[test]
    fn scope_prompt_table_covers_known_providers() {
        assert_eq!(scope_prompts("supabase"), &[("project_ref", true)]);
        assert_eq!(scope_prompts("github"), &[("org", true), ("repos", false)]);
        assert_eq!(
            scope_prompts("vercel"),
            &[("team_id", true), ("project_ref", false)]
        );
        assert_eq!(scope_prompts("aws"), &[("account_id", true)]);
        assert!(scope_prompts("resend").is_empty());
        assert!(scope_prompts("custom-x").is_empty());
    }

    #[test]
    fn non_interactive_add_writes_binding_toml() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let mut args = full_args();
        args.default_ttl = Some("2h".into());
        let answers = resolve_add_answers(&args).unwrap();
        let b = binding_from_answers(&answers);
        let path = s.save_binding(&b).unwrap();
        let toml = std::fs::read_to_string(&path).unwrap();
        assert!(toml.contains("alias = \"cmp\""), "{toml}");
        assert!(toml.contains("tenant = \"cash-margin-partners\""), "{toml}");
        assert!(
            toml.contains("credential_ref = \"phm:CMP_SUPABASE\""),
            "{toml}"
        );
        assert!(toml.contains("default_ttl = \"2h\""), "{toml}");
        assert!(toml.contains("project_ref = \"abcdefghij\""), "{toml}");

        // Reserved ^locus alias fails closed at save (store-side check).
        let mut answers2 = answers.clone();
        answers2.alias = "locus-cmp".into();
        let err = s
            .save_binding(&binding_from_answers(&answers2))
            .unwrap_err()
            .to_string();
        assert!(err.contains("reserved"), "{err}");

        // Bad default_ttl fails closed at resolve, before any write.
        let mut args3 = full_args();
        args3.default_ttl = Some("nonsense".into());
        assert!(resolve_add_answers(&args3).is_err());
    }

    #[test]
    fn cli_surface_parses_old_and_new_invocations() {
        use clap::Parser;
        // Old flags-first binding add form (required→optional is accept-superset).
        let cli = super::Cli::try_parse_from([
            "locus",
            "binding",
            "add",
            "cmp2",
            "--tenant",
            "t",
            "--provider",
            "github",
            "--account",
            "a",
            "--credential-ref",
            "phm:X",
            "--org",
            "o",
            "--read-only",
        ])
        .unwrap();
        match cli.command {
            super::Commands::Binding(super::BindingCmd::Add(args)) => {
                assert_eq!(args.alias.as_deref(), Some("cmp2"));
                assert_eq!(args.tenant.as_deref(), Some("t"));
                assert!(args.read_only);
                assert!(!args.guided && !args.non_interactive && !args.dry_run);
            }
            other => panic!("unexpected: {other:?}"),
        }
        // New guided front door.
        let cli = super::Cli::try_parse_from(["locus", "client", "add", "cmp3"]).unwrap();
        match cli.command {
            super::Commands::Client(super::ClientCmd::Add(args)) => {
                assert_eq!(args.alias.as_deref(), Some("cmp3"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        // enter/pin --ttl.
        let cli = super::Cli::try_parse_from(["locus", "enter", "cmp", "--ttl", "2h"]).unwrap();
        match cli.command {
            super::Commands::Enter { ttl, .. } => assert_eq!(ttl.as_deref(), Some("2h")),
            other => panic!("unexpected: {other:?}"),
        }
        let cli = super::Cli::try_parse_from(["locus", "pin", "cmp", "--ttl", "45m"]).unwrap();
        match cli.command {
            super::Commands::Pin { ttl, .. } => assert_eq!(ttl.as_deref(), Some("45m")),
            other => panic!("unexpected: {other:?}"),
        }
        // agent setup --claude-scope: defaults to project; user accepted;
        // anything else rejected at parse time.
        let cli = super::Cli::try_parse_from(["locus", "agent", "setup", "--dry-run"]).unwrap();
        match cli.command {
            super::Commands::Agent(super::AgentCmd::Setup { claude_scope, .. }) => {
                assert_eq!(claude_scope, "project")
            }
            other => panic!("unexpected: {other:?}"),
        }
        let cli = super::Cli::try_parse_from([
            "locus",
            "agent",
            "setup",
            "--dry-run",
            "--client",
            "claude",
            "--claude-scope",
            "user",
        ])
        .unwrap();
        match cli.command {
            super::Commands::Agent(super::AgentCmd::Setup { claude_scope, .. }) => {
                assert_eq!(claude_scope, "user")
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert!(super::Cli::try_parse_from([
            "locus",
            "agent",
            "setup",
            "--dry-run",
            "--claude-scope",
            "global",
        ])
        .is_err());
    }
}

#[cfg(test)]
mod touchid_tests {
    use super::{
        confirm_grant_touchid, credential_resolving_upstreams, preflight_child_launch,
        ChildLaunchSurface,
    };
    use locus_core::Binding;
    use std::sync::Mutex;

    /// Serialize env-var mutations across tests in this binary.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvVarGuard {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let prev = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, prev }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn touchid_mock_ok_allows_grant_confirm() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _var = EnvVarGuard::set("LOCUS_TOUCHID_MOCK", "ok");
        let r = confirm_grant_touchid("alice", "appr_aabbccddeeff001122334455", "t", "b");
        assert!(r.is_ok(), "mock ok should allow: {r:?}");
    }

    #[test]
    fn touchid_mock_cancel_fails_closed() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _var = EnvVarGuard::set("LOCUS_TOUCHID_MOCK", "cancel");
        let r = confirm_grant_touchid("alice", "appr_aabbccddeeff001122334455", "t", "b");
        assert!(r.is_err(), "mock cancel must fail closed");
        let msg = r.unwrap_err().to_string();
        assert!(
            msg.contains("cancelled") || msg.contains("fail closed"),
            "unexpected err: {msg}"
        );
        assert!(msg.contains("aborted"));
    }

    #[test]
    fn touchid_mock_deny_fails_closed() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _var = EnvVarGuard::set("LOCUS_TOUCHID_MOCK", "deny");
        let r = confirm_grant_touchid("bob", "appr_aabbccddeeff001122334455", "t", "b");
        assert!(r.is_err());
    }

    #[test]
    fn generated_samples_use_explicit_environment_refs_without_legacy_secret_commands() {
        let home = tempfile::tempdir().unwrap();
        let store = locus_core::Store::open(home.path()).unwrap();
        super::write_sample_bindings(&store).unwrap();
        for alias in ["personal", "acme"] {
            let content =
                std::fs::read_to_string(store.bindings_dir().join(format!("{alias}.toml")))
                    .unwrap();
            let binding = Binding::parse_toml(&content).unwrap();
            assert!(binding
                .providers
                .iter()
                .all(|provider| provider.credential_ref.starts_with("env:LOCUS_")));
            assert!(!content.contains("phantom store"));
            assert!(!content.contains("credential_ref = \"phm:"));
        }
    }

    #[test]
    fn unsupported_phantom_guard_covers_resolving_surfaces_and_preserves_metadata_only_use() {
        let binding = Binding::parse_toml(
            r#"
id = "bnd_phantom_contract"
alias = "phantom-contract"
tenant = "synthetic"
[[providers]]
provider = "github"
account = "synthetic"
credential_ref = "phm:REFERENCE_NAME_CANARY"
"#,
        )
        .unwrap();
        for surface in [
            ChildLaunchSurface::Exec,
            ChildLaunchSurface::Run,
            ChildLaunchSurface::CiRun,
        ] {
            let error = preflight_child_launch(&binding, true, surface).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains("Phantom credential integration unsupported"));
            assert!(message.contains("env:VAR"));
            assert!(!message.contains("REFERENCE_NAME_CANARY"));
            preflight_child_launch(&binding, false, surface).unwrap();
        }
    }

    #[test]
    fn no_resolve_guard_covers_every_child_surface_and_expanded_worker_kind() {
        let explicit = Binding::parse_toml(
            r#"
id = "bnd_explicit"
alias = "explicit"
tenant = "tenant"

[[providers]]
provider = "github"
account = "acme"
credential_ref = "env:GH_TOKEN"
upstream = { command = "provider-worker", resolve_secrets = true }
"#,
        )
        .unwrap();
        assert_eq!(
            credential_resolving_upstreams(&explicit).unwrap(),
            vec!["github"]
        );

        let recipe = Binding::parse_toml(
            r#"
id = "bnd_recipe"
alias = "recipe"
tenant = "tenant"

[[providers]]
provider = "github"
account = "acme"
credential_ref = "env:GH_TOKEN"
upstream = { recipe = "github-official", sandbox = false }
"#,
        )
        .unwrap();
        assert_eq!(
            credential_resolving_upstreams(&recipe).unwrap(),
            vec!["github"]
        );

        let credential_free = Binding::parse_toml(
            r#"
id = "bnd_free"
alias = "free"
tenant = "tenant"

[[providers]]
provider = "filesystem"
account = "local"
credential_ref = "env:UNUSED"
upstream = { command = "credential-free-worker", resolve_secrets = false }
"#,
        )
        .unwrap();
        assert!(credential_resolving_upstreams(&credential_free)
            .unwrap()
            .is_empty());

        for surface in [
            ChildLaunchSurface::Exec,
            ChildLaunchSurface::Run,
            ChildLaunchSurface::CiRun,
        ] {
            for binding in [&explicit, &recipe] {
                let error = preflight_child_launch(binding, false, surface).unwrap_err();
                let message = error.to_string();
                assert!(message.contains(surface.command_name()), "{message}");
                assert!(message.contains("no session or credential effect occurred"));
            }
            preflight_child_launch(&credential_free, false, surface).unwrap();
            preflight_child_launch(&explicit, true, surface).unwrap();
        }
    }
}

#[cfg(test)]
mod verify_session_tests {
    use super::{verify_session_exit, DoctorExternal};
    use locus_core::{verify_session, Binding, Store};
    use tempfile::tempdir;

    #[test]
    fn verify_session_uses_unresolved_credential_evidence() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path().join("locus-home")).unwrap();
        let binding = Binding::parse_toml(
            r#"
[binding]
id = "bnd_verify"
alias = "verify"
tenant = "tenant"

[[binding.providers]]
provider = "github"
account = "tenant"
credential_ref = "phm:VERIFY_SESSION_MISSING"
"#,
        )
        .unwrap();
        store.save_binding(&binding).unwrap();
        store
            .pin("verify", dir.path(), Some("test".into()), false)
            .unwrap();

        let external = DoctorExternal {
            phantom_on_path: false,
            cwd: Some(dir.path().to_path_buf()),
        };
        let pack = verify_session(&store, dir.path(), external).unwrap();
        assert_eq!(pack.doctor.unresolved_phm.len(), 1);
        assert!(!pack.session_ok);
        assert!(pack
            .doctor
            .findings
            .iter()
            .any(|finding| finding.code == "unresolved_phm"));
    }

    #[test]
    fn verify_session_exit_follows_session_ok() {
        assert!(verify_session_exit(true).is_ok());
        assert!(verify_session_exit(false).is_err());
    }
}

#[cfg(test)]
mod watch_heartbeat_tests {
    use super::{
        attach_control_capability_findings, parse_watch_interval, watch_not_ok_reason,
        watch_pin_label, watch_should_fail, DoctorExternal, WatchHeartbeat,
    };
    use locus_core::{verify_session, Binding, Store};
    use std::time::Duration;
    use tempfile::tempdir;

    #[test]
    fn parse_watch_interval_units() {
        assert_eq!(parse_watch_interval("5s").unwrap(), Duration::from_secs(5));
        assert_eq!(
            parse_watch_interval("30s").unwrap(),
            Duration::from_secs(30)
        );
        assert_eq!(parse_watch_interval("1m").unwrap(), Duration::from_secs(60));
        assert_eq!(
            parse_watch_interval("2h").unwrap(),
            Duration::from_secs(7200)
        );
        assert_eq!(parse_watch_interval("10").unwrap(), Duration::from_secs(10));
        assert_eq!(parse_watch_interval("").unwrap(), Duration::from_secs(5));
        assert!(parse_watch_interval("nope").is_err());
        assert!(parse_watch_interval("5x").is_err());
    }

    #[test]
    fn parse_watch_interval_rejects_zero() {
        for zero in ["0", "0s", "0m", "0h"] {
            let err = parse_watch_interval(zero).unwrap_err().to_string();
            assert!(err.contains("at least 1s"), "{zero}: {err}");
        }
        assert_eq!(parse_watch_interval("1").unwrap(), Duration::from_secs(1));
    }

    #[test]
    fn approve_wait_timeout_accepts_watch_units() {
        use clap::Parser;
        for (raw, secs) in [("1s", 1), ("2m", 120), ("1h", 3600), ("45", 45), ("0", 0)] {
            let cli = super::Cli::try_parse_from([
                "locus",
                "approve",
                "wait",
                "appr_x",
                "--timeout",
                raw,
            ])
            .unwrap_or_else(|e| panic!("{raw}: {e}"));
            match cli.command {
                super::Commands::Approve(super::ApproveCmd::Wait { timeout, .. }) => {
                    assert_eq!(timeout, secs, "{raw}")
                }
                _ => panic!("{raw}: not parsed as approve wait"),
            }
        }
        // Overflowing units used to saturate to u64::MAX and then panic in
        // `Instant + Duration` ("overflow when adding duration to instant").
        for bad in [
            "1.5m",
            "5x",
            "",
            "-1s",
            "99999999999999999h",
            "999999999999999999m",
        ] {
            assert!(
                super::Cli::try_parse_from([
                    "locus",
                    "approve",
                    "wait",
                    "appr_x",
                    "--timeout",
                    bad
                ])
                .is_err(),
                "{bad} must be rejected"
            );
        }
    }

    #[test]
    fn parse_watch_interval_errors_carry_hint() {
        for bad in ["30sec", "nope", "5x", "1.5m", "s"] {
            let err = format!("{:#}", parse_watch_interval(bad).unwrap_err());
            assert!(
                err.contains(&format!("invalid --interval '{bad}'")),
                "{err}"
            );
            assert!(err.contains("use 5s / 30s / 1m"), "{bad}: {err}");
            assert!(err.contains("`locus watch --interval 30s`"), "{bad}: {err}");
        }
    }

    #[test]
    fn watch_should_fail_policy() {
        // Healthy tick never fails.
        assert!(!watch_should_fail(true, false, false));
        assert!(!watch_should_fail(true, true, true));

        // Unpinned / not ok without require_ok: soft (exit 0 on --once).
        assert!(!watch_should_fail(false, false, false));

        // Pin present and not ok: fail on --once.
        assert!(watch_should_fail(false, true, false));

        // --require-ok fail-closed regardless of pin.
        assert!(watch_should_fail(false, false, true));
        assert!(watch_should_fail(false, true, true));
    }

    /// A present-but-unverifiable pin is not "unpinned": the human watch line
    /// used to print `unpinned` next to `pinned=true` on a stale pin.
    #[test]
    fn watch_pin_label_distinguishes_invalid_from_unpinned() {
        let hb = |whoami: Option<&str>, pinned: bool| WatchHeartbeat {
            kind: "watch".into(),
            session_ok: false,
            whoami: whoami.map(str::to_string),
            doctor_verdict: "UNSAFE".into(),
            safe_next: "doctor_fix".into(),
            pinned,
            frozen: false,
        };
        assert_eq!(watch_pin_label(&hb(Some("acme"), true)), "acme");
        assert_eq!(watch_pin_label(&hb(None, false)), "unpinned");
        assert_eq!(watch_pin_label(&hb(None, true)), "invalid");
    }

    /// `session_ok=false` with `safe_next=ready` (doctor WARN on a healthy
    /// pin) used to print only "next ready — Proceed", hiding why the tick
    /// failed. Name the doctor findings instead.
    #[test]
    fn watch_not_ok_reason_names_doctor_findings_when_next_is_ready() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path().join("locus-home")).unwrap();
        let external = DoctorExternal {
            phantom_on_path: true,
            cwd: Some(dir.path().to_path_buf()),
        };
        let mut pack = verify_session(&store, dir.path(), external).unwrap();
        // Unpinned: safe_next already explains the failure.
        assert!(!pack.safe_next.ready);
        assert_eq!(watch_not_ok_reason(&pack), None);

        pack.safe_next.ready = true;
        pack.doctor.push_finding(
            locus_core::IssueSeverity::Warn,
            "phantom_missing",
            "phantom not on PATH".into(),
        );
        pack.session_ok = pack.doctor.ok && pack.safe_next.ready;
        assert!(!pack.session_ok);
        let reason = watch_not_ok_reason(&pack).expect("reason when next is ready");
        assert!(reason.contains("doctor=WARN"), "{reason}");
        assert!(reason.contains("phantom_missing"), "{reason}");
        assert!(reason.contains("locus doctor"), "{reason}");
    }

    #[test]
    fn watch_heartbeat_from_unpinned_pack() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path().join("locus-home")).unwrap();
        store
            .save_binding(
                &Binding::parse_toml(
                    r#"
[binding]
id = "bnd_watch"
alias = "watchme"
tenant = "tenant"

[[binding.providers]]
provider = "github"
account = "tenant"
credential_ref = "env:GH_TOKEN"
"#,
                )
                .unwrap(),
            )
            .unwrap();

        let external = DoctorExternal {
            phantom_on_path: true,
            cwd: Some(dir.path().to_path_buf()),
        };
        let pack = verify_session(&store, dir.path(), external).unwrap();
        let hb = WatchHeartbeat::from_pack(&pack);

        assert_eq!(hb.kind, "watch");
        assert!(!hb.session_ok, "unpinned must not be session_ok");
        assert!(hb.whoami.is_none());
        assert!(!hb.pinned);
        assert!(!hb.frozen);
        assert!(!hb.doctor_verdict.is_empty());
        assert_eq!(hb.safe_next, "enter");

        // NDJSON shape: required hub fields present, no secret-looking values.
        let line = serde_json::to_string(&hb).unwrap();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["kind"], "watch");
        assert_eq!(v["session_ok"], false);
        assert!(v.get("doctor_verdict").is_some());
        assert_eq!(v["safe_next"], "enter");
        assert!(v.get("whoami").is_none() || v["whoami"].is_null());
        let blob = line.to_lowercase();
        for bad in ["sk-", "ghp_", "gho_", "github_pat_", "secret_value"] {
            assert!(
                !blob.contains(bad),
                "heartbeat must not leak secrets: {bad}"
            );
        }

        // Soft --once without pin does not fail; require_ok does.
        assert!(!watch_should_fail(
            hb.session_ok,
            hb.pinned || hb.frozen,
            false
        ));
        assert!(watch_should_fail(
            hb.session_ok,
            hb.pinned || hb.frozen,
            true
        ));
    }

    /// Wire contract (events-schema bet): the NDJSON heartbeat a hub router
    /// consumes conforms to schema/locus-events.v1.schema.json $defs.watchTick.
    #[test]
    fn watch_heartbeat_validates_against_event_schema() {
        let mut schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../schema/locus-events.v1.schema.json"))
                .unwrap();
        schema["$ref"] = serde_json::json!("#/$defs/watchTick");
        schema.as_object_mut().unwrap().remove("oneOf");
        let validator = jsonschema::options()
            .should_validate_formats(true)
            .build(&schema)
            .unwrap();

        let base = WatchHeartbeat {
            kind: "watch".into(),
            session_ok: true,
            whoami: Some("acme".into()),
            doctor_verdict: "SAFE".into(),
            safe_next: "ready".into(),
            pinned: true,
            frozen: false,
        };
        // With and without `whoami` (unpinned tick omits it).
        for hb in [
            base.clone(),
            WatchHeartbeat {
                whoami: None,
                session_ok: false,
                doctor_verdict: "UNSAFE".into(),
                safe_next: "enter".into(),
                pinned: false,
                ..base
            },
        ] {
            let line = serde_json::to_string(&hb).unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert!(validator.is_valid(&v), "{line}");
        }
    }

    #[test]
    fn watch_pack_attaches_control_capability_findings() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path().join("locus-home")).unwrap();
        let external = DoctorExternal {
            phantom_on_path: true,
            cwd: Some(dir.path().to_path_buf()),
        };
        let mut pack = verify_session(&store, dir.path(), external).unwrap();

        // Deterministic status (no ambient env reads): capability entirely
        // missing from the operator shell.
        let status = locus_core::ControlCapabilityStatus {
            env_present: false,
            env_valid: false,
            persisted: false,
            persisted_valid: false,
            persisted_permissions_ok: true,
            matches_persisted: None,
            test_fallback: false,
        };
        attach_control_capability_findings(store.home(), &status, &mut pack);

        // Same finding the doctor pack carries — watch must not hide it.
        assert!(
            pack.doctor
                .findings
                .iter()
                .any(|f| f.code == "control_capability_missing"),
            "missing capability must surface in the watch pack"
        );
        // Warn escalates the verdict, and session_ok is re-derived from it.
        assert!(!pack.doctor.ok);
        assert!(!pack.session_ok);
        let hb = WatchHeartbeat::from_pack(&pack);
        assert!(!hb.session_ok);

        // Satisfied capability attaches nothing and keeps the pack unchanged.
        let external = DoctorExternal {
            phantom_on_path: true,
            cwd: Some(dir.path().to_path_buf()),
        };
        let mut ok_pack = verify_session(&store, dir.path(), external).unwrap();
        let before = ok_pack.doctor.findings.len();
        let satisfied = locus_core::ControlCapabilityStatus {
            env_present: true,
            env_valid: true,
            persisted: false,
            persisted_valid: false,
            persisted_permissions_ok: true,
            matches_persisted: None,
            test_fallback: false,
        };
        let session_ok_before = ok_pack.session_ok;
        attach_control_capability_findings(store.home(), &satisfied, &mut ok_pack);
        assert_eq!(ok_pack.doctor.findings.len(), before);
        assert_eq!(ok_pack.session_ok, session_ok_before);
    }

    #[test]
    fn watch_heartbeat_from_pinned_pack() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path().join("locus-home")).unwrap();
        store
            .save_binding(
                &Binding::parse_toml(
                    r#"
[binding]
id = "bnd_watch_pin"
alias = "watchpin"
tenant = "tenant-a"

[[binding.providers]]
provider = "github"
account = "tenant-a"
credential_ref = "env:GH_TOKEN"
"#,
                )
                .unwrap(),
            )
            .unwrap();
        store
            .pin("watchpin", dir.path(), Some("test".into()), false)
            .unwrap();

        let external = DoctorExternal {
            phantom_on_path: true,
            cwd: Some(dir.path().to_path_buf()),
        };
        let pack = verify_session(&store, dir.path(), external).unwrap();
        let hb = WatchHeartbeat::from_pack(&pack);

        assert_eq!(hb.kind, "watch");
        assert_eq!(hb.whoami.as_deref(), Some("watchpin"));
        assert!(hb.pinned);
        // session_ok depends on doctor (phantom/mcp may WARN); pin must be reported either way.
        let line = serde_json::to_string(&hb).unwrap();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["kind"], "watch");
        assert_eq!(v["whoami"], "watchpin");
        assert!(v["session_ok"].is_boolean());
        assert!(v["doctor_verdict"].is_string());
        assert!(v["safe_next"].is_string());

        if !hb.session_ok {
            // Pinned but not ok → --once fails without needing --require-ok.
            assert!(watch_should_fail(
                hb.session_ok,
                hb.pinned || hb.frozen,
                false
            ));
        } else {
            assert!(!watch_should_fail(
                hb.session_ok,
                hb.pinned || hb.frozen,
                false
            ));
        }
    }
}

#[cfg(test)]
mod hook_and_help_tests {
    use super::{hook_script, Cli};
    use clap::CommandFactory;

    #[cfg(unix)]
    #[test]
    fn bash_hook_runs_with_unset_optional_variables_without_stderr() {
        let bash = hook_script("bash").unwrap();
        let home = tempfile::tempdir().unwrap();
        // Status deliberately returns nonzero for frozen/invalid pins. A missing
        // executable also must fall back to the unpinned prompt under `set -e`.
        for (status, code, expected) in [
            ("frozen", 1, "FROZEN"),
            ("invalid", 1, "invalid"),
            ("", 127, "enter"),
        ] {
            let output = std::process::Command::new("bash")
                .args(["--noprofile", "--norc", "-eu", "-c"])
                .arg(format!(
                    "locus() {{ printf '%s\\n' '{status}'; return {code}; }}\n{bash}\n_locus_auto_enter\n_locus_prompt\n"
                ))
                .env("HOME", home.path())
                .env_remove("LOCUS_HOME")
                .env_remove("LOCUS_CONTROL_CAPABILITY")
                .env_remove("LOCUS_AUTO_ENTER")
                .output()
                .expect("bash is available for hook regression test");
            assert!(output.status.success(), "{:?}", output.status);
            assert!(
                String::from_utf8_lossy(&output.stdout).contains(&format!("[locus:{expected}]"))
            );
            assert!(
                output.stderr.is_empty(),
                "optional unset variables must not produce warnings: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    /// bash has no chpwd hook: PROMPT_COMMAND runs before every prompt, and
    /// it used to spawn `locus enter` each time under LOCUS_AUTO_ENTER=1.
    /// Auto-enter now runs on the first prompt and after a directory change
    /// only, the zsh (`chpwd`) and fish (`--on-variable PWD`) behaviour.
    #[cfg(unix)]
    #[test]
    fn bash_hook_auto_enters_only_when_the_directory_changes() {
        let bash = hook_script("bash").unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join("repo")).unwrap();
        let calls = home.path().join("calls");
        let prompt = r#"eval "$PROMPT_COMMAND""#;
        let script = format!(
            "locus() {{ [[ \"$1\" == enter ]] && echo \"enter $PWD\" >> \"$CALLS\"; return 0; }}\n\
             {bash}\n\
             ( {prompt} )\n\
             export LOCUS_AUTO_ENTER=1\n\
             {prompt}\n{prompt}\n{prompt}\n\
             cd repo\n{prompt}\n{prompt}\n\
             cd ..\n{prompt}\n"
        );
        let output = std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-eu", "-c", &script])
            .current_dir(home.path())
            .env("HOME", home.path())
            .env("CALLS", &calls)
            .env_remove("LOCUS_HOME")
            .env_remove("LOCUS_CONTROL_CAPABILITY")
            .env_remove("LOCUS_AUTO_ENTER")
            .env_remove("PROMPT_COMMAND")
            .env_remove("_LOCUS_PROMPT_CMD")
            .env_remove("_LOCUS_LAST_PWD")
            .output()
            .expect("bash is available for hook regression test");
        assert!(
            output.status.success(),
            "{:?}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let calls = std::fs::read_to_string(&calls).unwrap_or_default();
        let dirs: Vec<&str> = calls
            .lines()
            .map(|l| l.rsplit('/').next().unwrap_or(l))
            .collect();
        let base = home.path().file_name().unwrap().to_str().unwrap();
        // Opted out (the subshell prompt): nothing. Opted in: once per
        // directory visit, not once per prompt (six prompts, three visits).
        assert_eq!(dirs, [base, "repo", base], "{calls}");
    }

    #[test]
    fn fish_hook_checks_optional_variables_before_reading_them() {
        let fish = hook_script("fish").unwrap();
        assert!(fish.contains("set -q LOCUS_HOME"), "{fish}");
        assert!(fish.contains("set -q LOCUS_CONTROL_CAPABILITY"), "{fish}");
        assert!(fish.contains("set -q LOCUS_AUTO_ENTER"), "{fish}");
    }

    /// LOCUS_HOME is the store root itself (`locus_home()`), so the fish hook
    /// must read `$LOCUS_HOME/control_capability`, and `~/.locus/...` only
    /// when LOCUS_HOME is unset or empty — the bash/zsh lookup. It used to
    /// append `/.locus` to LOCUS_HOME and never found the capability.
    #[test]
    fn fish_hook_reads_capability_where_locus_home_stores_it() {
        let fish = hook_script("fish").unwrap();
        assert!(
            fish.contains(r#"set _locus_cap "$LOCUS_HOME/control_capability""#),
            "{fish}"
        );
        assert!(fish.contains(r#"test -n "$LOCUS_HOME""#), "{fish}");
        assert!(
            fish.contains(r#"set _locus_cap "$HOME/.locus/control_capability""#),
            "{fish}"
        );
        assert!(!fish.contains("LOCUS_HOME/.locus"), "{fish}");
        let bash = hook_script("bash").unwrap();
        assert!(
            bash.contains(r#""${LOCUS_HOME:-${HOME:-}/.locus}/control_capability""#),
            "{bash}"
        );
    }

    #[test]
    fn hook_bash_uses_bash_prompt_escapes() {
        let bash = hook_script("bash").unwrap();
        assert!(!bash.contains("%F{"), "bash hook must not emit zsh escapes");
        assert!(!bash.contains("PROMPT="), "bash hook must not hint PROMPT=");
        assert!(bash.contains("PS1="), "bash hook should hint PS1=");
        // Readline non-printing markers (\[ \] equivalents) around ANSI colors.
        assert!(bash.contains(r"printf '\001\033[%sm\002%s\001\033[0m\002'"));
        assert!(bash.contains("c='0;36'"));
        assert!(bash.contains(r#"eval "$(locus hook bash)""#));
    }

    #[test]
    fn hook_zsh_keeps_zsh_prompt_escapes() {
        let zsh = hook_script("zsh").unwrap();
        assert!(zsh.contains(r#"echo "%F{cyan}[locus:$s]%f""#));
        assert!(zsh.contains(r#"echo "%F{red}%B[locus:enter!]%b%f""#));
        assert!(
            zsh.contains(r#"# Optional: add to PROMPT via: PROMPT='$(_locus_prompt) '"$PROMPT"#)
        );
        assert!(
            zsh.starts_with(r#"# Locus prompt + optional auto-enter — eval "$(locus hook zsh)""#)
        );
        assert!(!zsh.contains(r"\001"));
    }

    #[test]
    fn top_level_help_groups_list_every_subcommand() {
        let cmd = Cli::command();
        let groups = cmd.get_long_about().expect("long_about").to_string();
        let words: Vec<&str> = groups
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
            .collect();
        let missing: Vec<String> = cmd
            .get_subcommands()
            .filter(|c| !c.is_hide_set() && c.get_name() != "help")
            .map(|c| c.get_name().to_string())
            .filter(|name| !words.contains(&name.as_str()))
            .collect();
        assert!(missing.is_empty(), "missing from help groups: {missing:?}");
    }
}

#[cfg(test)]
mod events_filter_hint_tests {
    use super::events_filter_hint;

    #[test]
    fn names_what_the_log_holds() {
        let ev = |op: &str, binding: &str| locus_core::AuditEvent {
            ts: "1".into(),
            op: op.into(),
            binding: binding.into(),
            detail: None,
        };
        let all = vec![
            ev("session.pin", "personal"),
            ev("session.exec", "acme"),
            ev("session.pin", "acme"),
        ];
        assert_eq!(
            events_filter_hint(&all, Some("pinn"), None).as_deref(),
            Some("ops in the log: session.exec, session.pin")
        );
        assert_eq!(
            events_filter_hint(&all, Some("x"), Some("acmee")).as_deref(),
            Some("ops in the log: session.exec, session.pin; bindings in the log: acme, personal")
        );
        assert_eq!(events_filter_hint(&all, None, None), None);
        assert_eq!(events_filter_hint(&[], Some("pin"), None), None);
    }
}

#[cfg(test)]
mod json_parse_error_tests {
    use clap::Parser;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn flags_before_the_separator_count_and_after_it_belong_to_the_child() {
        assert!(super::argv_has_flag(args(&["whoami", "--json"]), "--json"));
        assert!(super::argv_has_flag(
            args(&["--json", "events", "--limit", "2"]),
            "--json"
        ));
        assert!(!super::argv_has_flag(
            args(&["exec", "--", "tool", "--json"]),
            "--json"
        ));
        assert!(!super::argv_has_flag(args(&["whoami", "--jsn"]), "--json"));
        assert!(super::argv_has_flag(
            args(&["--debug", "whoami"]),
            "--debug"
        ));
        assert!(!super::argv_has_flag(
            args(&["exec", "--", "tool", "--debug"]),
            "--debug"
        ));
    }

    #[test]
    fn raw_io_toml_json_errors_gain_an_actionable_hint() {
        use locus_core::LocusError;
        let missing: anyhow::Error = LocusError::from(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "No such file or directory (os error 2)",
        ))
        .into();
        let text = super::format_human_error(&missing, false);
        assert!(text.starts_with("io: No such file"), "{text}");
        assert!(text.contains("`locus doctor`"), "{text}");
        let denied: anyhow::Error = LocusError::from(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Permission denied (os error 13)",
        ))
        .into();
        let denied = super::format_human_error(&denied, false);
        assert!(denied.contains("$LOCUS_HOME"), "{denied}");
        assert!(
            denied.contains("`chmod -R u+rwX \"${LOCUS_HOME:-$HOME/.locus}\"`"),
            "{denied}"
        );
        let toml: anyhow::Error =
            LocusError::from(toml::from_str::<toml::Value>("[").unwrap_err()).into();
        let toml = super::format_human_error(&toml, false);
        assert!(toml.starts_with("TOML parse error at line 1"), "{toml}");
        assert_eq!(toml.lines().count(), 2, "error line + hint only: {toml}");
        assert!(toml.contains("`locus doctor` names the"), "{toml}");
        let json: anyhow::Error =
            LocusError::from(serde_json::from_str::<u8>("x").unwrap_err()).into();
        assert!(super::format_human_error(&json, false).contains("`locus doctor`"));
        // JSON mode carries the same hint; --debug keeps the raw chain only.
        let v = super::json_error_payload(&missing, crate::exit::ExitCode::Failure, false);
        assert!(v["error"].as_str().unwrap().contains("`locus quickstart`"));
        assert!(!super::format_human_error(&missing, true).contains("hint:"));
        // Errors that already say what to do are left untouched.
        let pinned: anyhow::Error = LocusError::NotPinned.into();
        assert!(!super::format_human_error(&pinned, false).contains("hint:"));
    }

    #[test]
    fn child_rss_stop_names_the_cap_knob() {
        let text = locus_core::LocusError::ChildRssStopped.to_string();
        assert!(text.contains("child_rss_cap_bytes"), "{text}");
        assert!(text.contains(".locus.toml"), "{text}");
    }

    #[test]
    fn usage_errors_become_one_json_line_with_the_tip() {
        let e = super::Cli::try_parse_from(["locus", "--json", "whoami", "--jsn"]).unwrap_err();
        let v = super::json_parse_error_payload(&e, None).expect("usage error");
        assert_eq!(v["ok"], false);
        let msg = v["error"].as_str().unwrap();
        assert!(msg.contains("unexpected argument '--jsn' found"), "{msg}");
        assert!(msg.contains("--json"), "tip kept: {msg}");
        assert!(!msg.contains("Usage:") && !msg.contains('\n'), "{msg}");
        assert_eq!(e.exit_code(), 2);

        let e = super::Cli::try_parse_from(["locus", "--json", "approvals"]).unwrap_err();
        let v = super::json_parse_error_payload(&e, None).unwrap();
        assert!(v["error"].as_str().unwrap().contains("approve"), "{v}");
    }

    #[test]
    fn usage_hints_name_the_command_to_type() {
        for (argv, needle) in [
            (&["run"][..], "locus run --binding <alias> -- <cmd>"),
            (&["exec"], "locus exec -- <cmd>"),
            (&["ci", "run"], "locus ci run --binding <alias>"),
            (&["hook"], "locus hook zsh"),
            (&["binding", "show"], "locus binding show <alias>"),
            (&["binding", "rm", "x"], "locus binding rm <alias> --yes"),
            (&["workspace", "init"], "locus workspace --default <alias>"),
            (&["setup", "claude"], "locus setup --client claude"),
            (&["agent", "setup"], "locus agent setup --dry-run"),
            (&["approve", "nope"], "locus approve list"),
            (&["approve", "deny"], "locus approve deny <id>"),
            (&["renew", "--ttl", "2h"], "locus enter <alias> --ttl 2h"),
            (&["leave", "--nope"], "locus leave"),
            (&["serve", "--nope"], "locus serve --port 8750"),
            (
                &["adapter", "trust", "add", "zz"],
                "--id <id> --ed25519-pub",
            ),
            (
                &["adapter", "registry", "index", "add"],
                "index add <https-url>",
            ),
            (&["mcp", "mint"], "locus mcp mint --binding <alias>"),
            (&["graph", "import"], "locus graph import <file>"),
            (&["graph", "export"], "locus graph export --out <file>"),
            (&["offboard"], "locus offboard <alias>"),
            (&["graph", "show"], "locus graph list | export --out <file>"),
            (&["agent", "list"], "locus agent doctor"),
            (&["capability", "nope"], "locus capability status"),
            (&["mcp", "nope"], "locus mcp list"),
            (&["verify", "claim"], "locus verify claim --text"),
            (&["verify", "nope"], "locus verify session"),
            (&["ci", "nope"], "locus ci run --binding <alias>"),
            (&["ci", "mint"], "locus ci mint --binding <alias>"),
            (
                &["engagement", "init"],
                "locus engagement init <alias> --tenant",
            ),
            (&["engagement", "nope"], "locus engagement close <alias>"),
            (&["forensics", "nope"], "locus forensics export"),
            (&["notify", "nope"], "locus notify status"),
            (&["autopin", "nope"], "locus autopin suggest"),
            (&["goal", "nope"], "locus goal status"),
            (&["binding", "ls"], "locus binding list"),
            (&["upstream", "show"], "locus upstream list"),
            (&["adapter", "show"], "locus adapter list"),
            (&["bogus"], "locus --help"),
            (&["--json", "binding", "frobnicate"], "locus binding --help"),
            (&["--debug", "doctor", "--nope"], "locus doctor --help"),
        ] {
            let hint = super::usage_hint(argv);
            assert!(hint.contains(needle), "{argv:?}: {hint}");
            // Every command in the hint is its own `...` span: the note
            // after the example sits outside the quoted command.
            assert_eq!(hint.matches('`').count() % 2, 0, "{argv:?}: {hint}");
            assert!(!hint.contains("   ("), "{argv:?}: {hint}");
            for (i, span) in hint.split('`').enumerate() {
                assert!(i % 2 == 0 || !span.contains(" ("), "{argv:?}: {hint}");
            }
        }
    }

    #[test]
    fn json_usage_error_carries_the_hint() {
        let e = super::Cli::try_parse_from(["locus", "--json", "hook"]).unwrap_err();
        let hint = super::usage_hint(&["--json", "hook"]);
        let v = super::json_parse_error_payload(&e, Some(&hint)).unwrap();
        let msg = v["error"].as_str().unwrap();
        assert!(msg.contains("; hint: try `eval"), "{msg}");
    }

    #[test]
    fn events_accepts_limit_for_last() {
        for argv in [
            vec!["locus", "events", "--limit", "3"],
            vec!["locus", "events", "export", "--limit", "3"],
        ] {
            assert!(super::Cli::try_parse_from(&argv).is_ok(), "{argv:?}");
        }
    }

    #[test]
    fn help_and_version_are_not_errors() {
        for argv in [
            ["locus", "--json", "--help"],
            ["locus", "--json", "--version"],
        ] {
            let e = super::Cli::try_parse_from(argv).unwrap_err();
            assert!(
                super::json_parse_error_payload(&e, None).is_none(),
                "{argv:?}"
            );
        }
    }
}

#[cfg(test)]
mod pin_time_left_tests {
    use super::{pin_time_left, PIN_EXPIRY_WARN_SECS};

    #[test]
    fn formats_remaining_pin_lifetime() {
        assert_eq!(pin_time_left(8 * 3600), "in 8h 00m");
        assert_eq!(pin_time_left(2 * 3600 + 5 * 60 + 59), "in 2h 05m");
        assert_eq!(pin_time_left(4 * 60 + 10), "in 4m");
        assert_eq!(pin_time_left(30), "in under a minute");
        assert_eq!(pin_time_left(0), "now (expired)");
        assert_eq!(pin_time_left(-5), "now (expired)");
    }

    #[test]
    fn warn_threshold_is_fifteen_minutes() {
        assert_eq!(PIN_EXPIRY_WARN_SECS, 900);
    }
}

#[cfg(test)]
mod agent_contract_tests {
    use super::{
        binding_add_declined, dry_run_support, error_exit_code, Cli, DryRunSupport, UsageError,
        ALIAS_ABORTED, WRITE_ABORTED,
    };
    use clap::Parser;
    use std::collections::{BTreeMap, BTreeSet};

    fn class(argv: &[&str]) -> DryRunSupport {
        let mut full = vec!["locus"];
        full.extend_from_slice(argv);
        dry_run_support(&Cli::try_parse_from(full).expect("parses").command)
    }

    #[test]
    fn documented_plan_forms_match_the_cli_classifier() {
        // Arguments after each documented form satisfy clap without executing
        // the command or requiring credentials, a store, or network access.
        let examples: BTreeMap<&str, &[&str]> = BTreeMap::from([
            ("init", &[][..]),
            ("quickstart", &[]),
            ("onboard", &[]),
            ("setup", &[]),
            ("workspace", &["--default", "example"]),
            ("enter", &[]),
            ("switch", &["example"]),
            ("pin", &[]),
            ("leave", &[]),
            ("renew", &[]),
            ("engagement init", &["example", "--tenant", "example"]),
            ("engagement close", &["example"]),
            ("graph export", &[]),
            ("graph import", &["example.locusgraph"]),
            ("binding add", &[]),
            ("binding rm", &["example"]),
            ("binding migrate-credential-refs", &["example"]),
            ("client add", &[]),
            ("offboard", &["example"]),
            ("autopin suggest --apply", &[]),
            ("capability persist", &[]),
            ("capability unpersist", &[]),
            ("ci mint", &["-b", "example"]),
            ("ci env", &["-b", "example"]),
            ("mcp mint", &["-b", "example"]),
            ("mcp revoke", &["--all"]),
            ("agent setup", &[]),
            ("doctor --fix", &[]),
            ("adapter install", &["example"]),
            ("adapter uninstall", &["example"]),
            (
                "adapter trust add",
                &["--id", "example", "--ed25519-pub", "example"],
            ),
            ("adapter registry export", &[]),
            (
                "adapter registry index add",
                &["https://example.invalid/index"],
            ),
            ("adapter registry index remove", &["example"]),
            ("approve grant", &["example"]),
            ("approve deny", &["example"]),
            ("notify on", &[]),
            ("notify off", &[]),
            ("events export", &[]),
            ("forensics export", &[]),
        ]);
        let table = include_str!("../../../docs/README.md")
            .split("| Area | Command forms |")
            .nth(1)
            .expect("docs dry-run command table")
            .split("\n\n")
            .next()
            .unwrap();
        let documented: BTreeSet<&str> = table
            .lines()
            .filter(|line| line.starts_with('|'))
            .flat_map(|line| line.split('`').skip(1).step_by(2))
            .collect();
        assert_eq!(documented, examples.keys().copied().collect());
        for (form, suffix) in examples {
            let mut args: Vec<_> = form.split_whitespace().collect();
            args.extend_from_slice(suffix);
            assert_eq!(class(&args), DryRunSupport::Plans, "{form}");
        }
    }

    #[test]
    fn unplannable_detection_covers_the_help_subcommand() {
        use super::argv_targets_unplannable;
        let argv = |tail: &[&str]| -> Vec<std::ffi::OsString> {
            let mut v = vec![std::ffi::OsString::from("locus")];
            v.extend(tail.iter().map(std::ffi::OsString::from));
            v
        };
        // `locus help <cmd>` renders <cmd>'s help and must hide the flag for
        // the same commands `locus <cmd> --help` hides it for.
        for tail in [
            &["help", "exec"][..],
            &["help", "run"][..],
            &["help", "serve"][..],
            &["help", "dashboard"][..],
            &["help", "mcp"][..],
            &["help", "ci", "run"][..],
            &["exec"][..],
            &["ci", "run"][..],
        ] {
            assert!(argv_targets_unplannable(&argv(tail)), "{tail:?}");
        }
        for tail in [
            &["help"][..],
            &["help", "pin"][..],
            &["help", "ci"][..],
            &["help", "mcp", "mint"][..],
            &["help", "mcp", "list"][..],
            &["help", "topic", "agent-contract"][..],
            &["pin"][..],
            &["mcp", "mint"][..],
            &["ci", "env", "-b", "x"][..],
        ] {
            assert!(!argv_targets_unplannable(&argv(tail)), "{tail:?}");
        }
    }

    #[test]
    fn dry_run_classes_follow_the_flags_that_decide_mutation() {
        use DryRunSupport::{Plans, ReadOnly, Unsupported};
        assert_eq!(class(&["autopin", "suggest"]), ReadOnly);
        assert_eq!(class(&["autopin", "suggest", "--apply"]), Plans);
        assert_eq!(class(&["doctor"]), ReadOnly);
        assert_eq!(class(&["doctor", "--fix"]), Plans);
        assert_eq!(class(&["mcp"]), Unsupported);
        assert_eq!(class(&["mcp", "list"]), ReadOnly);
        assert_eq!(class(&["mcp", "revoke", "--all"]), Plans);
        assert_eq!(class(&["events"]), ReadOnly);
        assert_eq!(class(&["events", "export"]), Plans);
        assert_eq!(class(&["adapter", "trust", "list"]), ReadOnly);
        assert_eq!(class(&["exec", "--", "true"]), Unsupported);
        assert_eq!(class(&["ci", "run", "-b", "x", "--", "true"]), Unsupported);
        assert_eq!(class(&["ci", "mint", "-b", "x"]), Plans);
    }

    #[test]
    fn global_dry_run_reaches_binding_add_and_agent_setup() {
        let cli = Cli::try_parse_from(["locus", "binding", "add", "a", "--dry-run"]).unwrap();
        assert!(cli.dry_run);
        let cli = Cli::try_parse_from(["locus", "agent", "setup", "--dry-run"]).unwrap();
        assert!(cli.dry_run);
    }

    #[test]
    fn usage_errors_map_to_exit_two() {
        let e = anyhow::Error::new(UsageError("x".into()));
        assert_eq!(error_exit_code(&e).code(), 2);
        assert_eq!(error_exit_code(&anyhow::anyhow!("plain")).code(), 1);
    }

    #[test]
    fn json_and_env_force_non_interactive() {
        struct Restore(Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                match &self.0 {
                    Some(v) => std::env::set_var(crate::dry_run::NON_INTERACTIVE_ENV, v),
                    None => std::env::remove_var(crate::dry_run::NON_INTERACTIVE_ENV),
                }
            }
        }
        assert!(!crate::dry_run::interactive(true));
        let _restore = Restore(std::env::var_os(crate::dry_run::NON_INTERACTIVE_ENV));
        std::env::set_var(crate::dry_run::NON_INTERACTIVE_ENV, "1");
        assert!(!crate::dry_run::interactive(false));
    }

    #[test]
    fn declined_binding_add_names_the_alias_and_retry() {
        let msg = binding_add_declined(WRITE_ABORTED, "acme", "confirm prompt");
        assert!(msg.starts_with("aborted — nothing written"), "{msg}");
        assert!(msg.contains("binding 'acme'"), "{msg}");
        assert!(msg.contains("confirm prompt"), "{msg}");
        assert!(msg.contains("`locus binding add acme"), "{msg}");

        let msg = binding_add_declined(ALIAS_ABORTED, "acme", "similar-alias prompt");
        assert!(msg.starts_with("aborted — nothing written"), "{msg}");
        assert!(msg.contains("similar-alias prompt"), "{msg}");
    }
}

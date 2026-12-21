//! AI-agent readiness — `locus agent report|doctor|setup`.
//!
//! Hub JSON contract:
//! ```json
//! {
//!   "version": "0.5.0",
//!   "ready": true,
//!   "status": "unsafe|protected|ready",
//!   "pin": { ... },
//!   "mcp_registered": { "claude": true, "cursor": false, "codex": false, "grok": false },
//!   "doctor": { ... },
//!   "commands": { "enter": "locus enter …", "whoami": "locus whoami" }
//! }
//! ```
//!
//! Never includes secret values — only aliases, digests, scopes, and issue codes.

use crate::doctor::{DoctorExternal, DoctorPin, DoctorReport, DoctorVerdict, IssueSeverity};
use crate::store::Store;
use crate::workspace::find_workspace;
use crate::VERSION;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Ladder for coding-agent identity safety (hub + CLI).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentStatus {
    /// Seal broken, invalid pin, or doctor UNSAFE — do not act.
    Unsafe,
    /// Control plane present but incomplete (no pin, MCP unwired, no bindings).
    Protected,
    /// Seal ok, pin valid, bindings exist, MCP registered — safe to act under pin.
    Ready,
}

impl AgentStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unsafe => "unsafe",
            Self::Protected => "protected",
            Self::Ready => "ready",
        }
    }

    /// Process exit code: ready=0, protected=1, unsafe=2.
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Ready => 0,
            Self::Protected => 1,
            Self::Unsafe => 2,
        }
    }
}

/// Which config scope registered `locus` for Claude Code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeMcpScope {
    /// Project `.mcp.json` only.
    Project,
    /// User-scope `~/.claude.json` (top-level `mcpServers`) only.
    User,
    /// Local scope inside `~/.claude.json` — the per-project
    /// `projects.<cwd>.mcpServers` map that `claude mcp add` (default
    /// local scope) writes. Additive: older readers that don't know this
    /// variant only consume the `claude` bool.
    Local,
    /// Registered in more than one scope.
    Both,
}

/// Which AI clients have `locus-mcp` registered.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpRegistered {
    pub claude: bool,
    /// Where the Claude registration was found (`project` / `user` /
    /// `local` / `both` — `both` meaning more than one scope matched).
    /// Additive: absent when `claude` is false and in reports from older
    /// binaries — the `claude` bool remains the compatibility surface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_scope: Option<ClaudeMcpScope>,
    pub cursor: bool,
    pub codex: bool,
    /// Grok Build. Probed at its documented config path
    /// `~/.grok/config.toml` (`[mcp_servers.locus]`, Codex-style TOML);
    /// `LOCUS_GROK_MCP_CONFIG=<path>` overrides the location (JSON `mcpServers`
    /// or TOML `[mcp_servers]` shapes both accepted) — see
    /// `probe_mcp_registered`.
    #[serde(default)]
    pub grok: bool,
    /// Gemini CLI. Probed at project `.gemini/settings.json` or user
    /// `~/.gemini/settings.json` (`mcpServers.locus`, JSON). Additive:
    /// absent in reports from older binaries.
    #[serde(default)]
    pub gemini: bool,
}

impl McpRegistered {
    pub fn any(&self) -> bool {
        self.claude || self.cursor || self.codex || self.grok || self.gemini
    }
}

/// Suggested next commands for humans / hubs (never secret-bearing).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCommands {
    pub enter: String,
    pub whoami: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doctor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setup: Option<String>,
}

/// Recommended MCP server names for Ashlr agent safety (identity + secrets).
pub const REQUIRED_SERVERS: &[&str] = &["locus", "phantom"];

/// Hub-facing agent readiness report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentReport {
    pub version: String,
    pub ready: bool,
    pub status: AgentStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin: Option<DoctorPin>,
    pub mcp_registered: McpRegistered,
    pub doctor: DoctorReport,
    pub commands: AgentCommands,
    /// Short agent-plane findings (identity setup gaps).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<String>,
    /// Human next-step bullets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next_steps: Vec<String>,
    /// Human-only recovery when a pin exists but can no longer be verified
    /// (its broker died with the pinning shell, stale generation, bad seal,
    /// expiry). Dead broker: hook and enter first, with manual forced recovery
    /// only if enter refuses an invalid or unreadable pin. Bad seal or expiry:
    /// `eval "$(locus hook bash)"; locus leave --force; locus enter <alias>`.
    /// Agents cannot run it; they surface it to the human.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<String>,
    /// Exit code for `locus agent doctor` / `report`.
    pub exit_code: i32,
    /// Same tokens as `locus status --oneline` (hub convenience).
    pub status_oneline: String,
    /// Effective LOCUS_HOME when the report was built.
    pub home: String,
    /// Value of `LOCUS_SESSION_ID` env if set (session id, never a secret).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env_session_id: Option<String>,
    /// Register **one** multiplexor named `locus` (+ companion `phantom`).
    /// Never raw supabase/vercel MCP servers with ambient credentials.
    pub required_servers: Vec<String>,
    /// MCP multiplexor command for hub registration.
    pub mcp_command: String,
}

/// Inputs beyond the doctor report (filesystem probes).
#[derive(Debug, Clone, Default)]
pub struct AgentReportOptions {
    pub mcp: McpRegistered,
    pub project_dir: Option<PathBuf>,
    pub home_ready: bool,
    pub agent_md_present: bool,
    pub workspace_present: bool,
    /// Discovery found a workspace entry that could not be trusted.
    pub workspace_error: bool,
}

/// Runtime health for `status_oneline`, matching `locus status --oneline`.
///
/// A pin whose runtime check failed *only* because this process has no
/// control capability to authenticate the authority-anchor check
/// (`executor_authority_unavailable`) is not an invalid pin: doctor already
/// folds that environment gap into `pin.seal_ok` (true only when the
/// capability is absent rather than present-but-wrong). Any other runtime
/// issue, or any structural mismatch, still reads as invalid. Readiness stays
/// fail closed separately: `compute_status` never reports ready while the
/// anchor is unverified (`authority_anchor_verified == Some(false)`).
fn runtime_ok_or_capability_gap(doctor: &DoctorReport) -> bool {
    let rt = &doctor.runtime;
    if rt.ok {
        return true;
    }
    let pin_verified = doctor.pin.as_ref().is_some_and(|p| p.seal_ok);
    pin_verified
        && !rt.issues.is_empty()
        && rt
            .issues
            .iter()
            .all(|issue| issue == "executor_authority_unavailable")
        && rt.pinned
        && rt.seal_ok
        && !rt.authority_anchor_ok
        && rt.backing_ok
        && rt.binding_present
        && rt.binding_id_match
        && rt.tenant_match
        && rt.providers_match
        && !rt.expired
        && !rt.frozen
}

/// Build the hub agent report from a doctor report + MCP probe.
pub fn agent_report_from_doctor(doctor: DoctorReport, opts: AgentReportOptions) -> AgentReport {
    let workspace_error = opts.workspace_error;
    let mcp = opts.mcp;
    let pin = doctor.pin.clone();

    let mut findings: Vec<String> = Vec::new();

    // A pin that no longer verifies needs a human recovery selected by cause;
    // frozen pins have their own re-pin flow.
    let recovery = pin
        .as_ref()
        .filter(|p| {
            !doctor.runtime.frozen
                && (!p.seal_ok || p.expired || !runtime_ok_or_capability_gap(&doctor))
        })
        .map(|p| {
            // HMAC seal intact, not expired, anchor gone: only the broker died, and
            // `locus enter` replaces such a pin directly. Bad seal or expiry
            // is still refused by enter, so force first.
            let dead_broker = doctor.runtime.seal_ok
                && !p.expired
                && doctor.runtime.issues.iter().any(|i| {
                    i == "authority_anchor_unavailable" || i == "authority_anchor_mismatch"
                });
            if dead_broker {
                crate::recovery::dead_broker_recovery(Some(&p.alias))
            } else {
                crate::recovery::stale_pin_recovery(Some(&p.alias))
            }
        });

    if !opts.home_ready || !doctor.seal_ok {
        findings.push("locus home / seal key not ready — run `locus init`".into());
    }
    if doctor.bindings == 0 {
        findings
            .push("no bindings — run `locus init --with-samples` or `locus binding add`".into());
    }
    if pin.is_none() {
        findings
            .push("not pinned — run `locus enter` or `locus pin <alias>` before agent work".into());
    } else if let Some(p) = pin.as_ref().filter(|p| p.seal_ok && p.expired) {
        findings.push(format!(
            "pin expired — human recovery: `{}`",
            crate::recovery::stale_pin_recovery(Some(p.alias.as_str()))
        ));
    } else if let Some(recovery) = &recovery {
        findings.push(format!(
            "pin cannot be verified (authority broker gone, stale session or bad seal) — \
             human recovery: `{recovery}`"
        ));
    }
    if !mcp.any() {
        findings.push(
            "locus-mcp not registered for Claude/Cursor/Codex — run `locus agent setup --apply`"
                .into(),
        );
    }
    if workspace_error {
        findings.push(
            "workspace policy is invalid or unreadable — do not act; run `locus doctor`".into(),
        );
    } else if !opts.workspace_present {
        findings.push(
            "no .locus.toml in project tree — optional: `locus agent setup --apply --workspace`"
                .into(),
        );
    }
    if !opts.agent_md_present {
        findings.push(
            "no .locus/AGENT.md — run `locus agent setup --apply` to write agent guidance".into(),
        );
    }
    if doctor.verdict == DoctorVerdict::Unsafe {
        findings.push(format!(
            "doctor UNSAFE: {}",
            doctor
                .findings
                .iter()
                .filter(|f| f.severity == IssueSeverity::Unsafe)
                .map(|f| f.code.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    let status = if workspace_error {
        AgentStatus::Unsafe
    } else {
        compute_status(&doctor, &mcp, &pin)
    };
    let ready = status == AgentStatus::Ready;
    let commands = build_commands(opts.project_dir.as_deref(), pin.as_ref());

    let mut next_steps: Vec<String> = Vec::new();
    if let Some(recovery) = &recovery {
        next_steps.push(recovery.clone());
    }
    if !doctor.seal_ok || doctor.bindings == 0 {
        next_steps.push("locus init --with-samples".into());
    }
    if !mcp.any() {
        next_steps.push("locus agent setup --client all --apply".into());
    }
    if pin.is_none() {
        next_steps.push(commands.enter.clone());
    }
    next_steps.push(commands.whoami.clone());
    if doctor.verdict != DoctorVerdict::Safe {
        next_steps.push("locus doctor".into());
    }
    next_steps.dedup();

    let status_oneline = match &pin {
        None => "unpinned".to_string(),
        Some(_) if doctor.runtime.frozen => "frozen".to_string(),
        Some(p) if !p.seal_ok || p.expired || !runtime_ok_or_capability_gap(&doctor) => {
            "invalid".to_string()
        }
        Some(p) => format!("{}:{}", p.alias, p.tenant),
    };
    let env_session_id = std::env::var("LOCUS_SESSION_ID")
        .ok()
        .filter(|s| !s.is_empty());
    let home = doctor.home.clone();

    AgentReport {
        version: VERSION.to_string(),
        ready,
        status,
        pin,
        mcp_registered: mcp,
        doctor,
        commands,
        findings,
        next_steps,
        recovery,
        exit_code: status.exit_code(),
        status_oneline,
        home,
        env_session_id,
        required_servers: REQUIRED_SERVERS.iter().map(|s| (*s).to_string()).collect(),
        mcp_command: "locus-mcp".into(),
    }
}

fn compute_status(
    doctor: &DoctorReport,
    mcp: &McpRegistered,
    pin: &Option<DoctorPin>,
) -> AgentStatus {
    if !doctor.seal_ok || doctor.verdict == DoctorVerdict::Unsafe {
        return AgentStatus::Unsafe;
    }
    if let Some(p) = pin {
        if !p.seal_ok {
            return AgentStatus::Unsafe;
        }
    }

    // Never ready on an authority anchor whose check was skipped for lack of
    // a capability: the pin is intact (not unsafe) but unverified here.
    let pin_ok = pin
        .as_ref()
        .is_some_and(|p| p.seal_ok && !p.expired && p.authority_anchor_verified != Some(false));
    if pin_ok && doctor.bindings > 0 && mcp.any() {
        AgentStatus::Ready
    } else {
        AgentStatus::Protected
    }
}

fn build_commands(project_dir: Option<&Path>, pin: Option<&DoctorPin>) -> AgentCommands {
    let workspace = project_dir.map(find_workspace);
    let workspace_invalid = matches!(workspace, Some(Err(_)));
    let workspace_default = workspace
        .as_ref()
        .and_then(|result| result.as_ref().ok())
        .and_then(|workspace| workspace.as_ref())
        .and_then(|(_, cfg)| cfg.default_binding.clone());
    let enter = if workspace_invalid {
        "locus doctor".into()
    } else if let Some(default) = &workspace_default {
        format!("locus enter {default}")
    } else {
        "locus enter".into()
    };

    let pin_cmd = pin
        .map(|p| format!("locus pin {}", p.alias))
        .or_else(|| workspace_default.map(|alias| format!("locus pin {alias}")))
        .or_else(|| (!workspace_invalid).then(|| "locus pin <alias>".into()));

    AgentCommands {
        enter,
        whoami: "locus whoami".into(),
        pin: pin_cmd,
        doctor: Some("locus agent doctor".into()),
        setup: Some("locus agent setup --client all --apply".into()),
    }
}

// ── MCP registration probe ─────────────────────────────────────────────────

/// Where one AI client keeps the MCP config Locus registers itself in.
///
/// The single table behind `locus setup`, `locus agent setup` and
/// [`probe_mcp_registered`], so the writer and the probe cannot drift apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientMcpConfig {
    /// JSON `mcpServers.locus`: a project file, plus a user file for clients
    /// that read one (`None` for Claude, or when the home dir is unknown).
    Json {
        project: PathBuf,
        user: Option<PathBuf>,
    },
    /// Codex-style TOML `[mcp_servers.locus]` in a user file (`None` when the
    /// home dir is unknown).
    Toml { user: Option<PathBuf> },
}

/// Config location(s) for `client`; `None` for a client with no known on-disk
/// config (`generic`, or an unknown name).
///
/// Claude's user scope (`~/.claude.json`) is CLI-managed and never written by
/// setup, so it is not listed here; the probe reads it separately. Only the
/// opt-in `locus pin --rewrite-configs` edits an existing entry in that file.
pub fn client_mcp_config(
    client: &str,
    project_dir: &Path,
    user_home: Option<&Path>,
) -> Option<ClientMcpConfig> {
    let json = |dir: &str, file: &str| ClientMcpConfig::Json {
        project: project_dir.join(dir).join(file),
        user: user_home.map(|h| h.join(dir).join(file)),
    };
    let toml = |dir: &str| ClientMcpConfig::Toml {
        user: user_home.map(|h| h.join(dir).join("config.toml")),
    };
    match client {
        "claude" => Some(ClientMcpConfig::Json {
            project: project_dir.join(".mcp.json"),
            user: None,
        }),
        "cursor" => Some(json(".cursor", "mcp.json")),
        "gemini" => Some(json(".gemini", "settings.json")),
        "codex" => Some(toml(".codex")),
        "grok" => Some(toml(".grok")),
        _ => None,
    }
}

/// Detect whether locus-mcp is registered for common AI clients.
///
/// - Claude: project `.mcp.json` → `mcpServers.locus`, **or** user-scope
///   `~/.claude.json` → top-level `mcpServers.locus` (the file `claude mcp
///   add --scope user` manages), **or** local-scope `~/.claude.json` →
///   `projects.<cwd>.mcpServers.locus` (what `claude mcp add` writes by
///   default) for the current project dir. The probe only reads
///   `~/.claude.json`; setup never writes it. `claude_scope` reports which
///   scope matched (`both` when more than one).
/// - Cursor: project `.cursor/mcp.json` or `~/.cursor/mcp.json`
/// - Codex: `~/.codex/config.toml` → `[mcp_servers.locus]`
/// - Gemini CLI: project `.gemini/settings.json` or `~/.gemini/settings.json`
///   → `mcpServers.locus`
/// - Grok Build: `~/.grok/config.toml` → `[mcp_servers.locus]` (documented
///   Codex-style TOML path); `LOCUS_GROK_MCP_CONFIG=<path>` overrides the
///   location and accepts either the JSON `mcpServers` shape (Grok's
///   compat-loaded mcp.json files) or the native TOML shape.
pub fn probe_mcp_registered(project_dir: &Path, user_home: Option<&Path>) -> McpRegistered {
    let grok_config = std::env::var_os("LOCUS_GROK_MCP_CONFIG").map(PathBuf::from);
    probe_mcp_registered_with_grok(project_dir, user_home, grok_config.as_deref())
}

/// `probe_mcp_registered` with an explicit Grok Build config path (test seam;
/// production callers read `LOCUS_GROK_MCP_CONFIG`).
pub fn probe_mcp_registered_with_grok(
    project_dir: &Path,
    user_home: Option<&Path>,
    grok_config: Option<&Path>,
) -> McpRegistered {
    // Claude: project scope (.mcp.json), user scope (~/.claude.json,
    // top-level mcpServers — same JSON shape), and local scope (the default
    // `claude mcp add` target: ~/.claude.json `projects.<cwd>.mcpServers`
    // for the CURRENT project dir). Read-only probe: ~/.claude.json is
    // owned by Claude Code and setup never writes it.
    let registered = |client: &str| {
        client_mcp_config(client, project_dir, user_home).is_some_and(|config| match config {
            ClientMcpConfig::Json { project, user } => {
                mcp_json_has_locus(&project) || user.is_some_and(|p| mcp_json_has_locus(&p))
            }
            ClientMcpConfig::Toml { user } => user.is_some_and(|p| codex_config_has_locus(&p)),
        })
    };
    let claude_project = registered("claude");
    let claude_user = user_home
        .map(|h| mcp_json_has_locus(&h.join(".claude.json")))
        .unwrap_or(false);
    let claude_local = user_home
        .map(|h| claude_local_project_has_locus(&h.join(".claude.json"), project_dir))
        .unwrap_or(false);
    let claude = claude_project || claude_user || claude_local;
    let claude_scope = match (claude_project, claude_user, claude_local) {
        (false, false, false) => None,
        (true, false, false) => Some(ClaudeMcpScope::Project),
        (false, true, false) => Some(ClaudeMcpScope::User),
        (false, false, true) => Some(ClaudeMcpScope::Local),
        // More than one scope matched.
        _ => Some(ClaudeMcpScope::Both),
    };

    let cursor = registered("cursor");
    let codex = registered("codex");

    // Grok Build: default probe at its documented `~/.grok/config.toml`
    // (Codex-style TOML). An explicit override path may be either shape —
    // Grok also compat-loads mcp.json-style files. Unreadable/unparseable
    // stays false (fail closed), never a guessed positive.
    let grok = match grok_config {
        Some(p) => mcp_json_has_locus(p) || codex_config_has_locus(p),
        None => registered("grok"),
    };

    let gemini = registered("gemini");

    McpRegistered {
        claude,
        claude_scope,
        cursor,
        codex,
        grok,
        gemini,
    }
}

/// `claude mcp add` (default **local** scope) registers servers inside
/// `~/.claude.json` under `projects.<absolute cwd>.mcpServers`. Probe the
/// current project's entry only — both the literal `project_dir` key and its
/// canonicalized form (symlinked checkouts / macOS tempdirs differ).
/// Read-only; unreadable or unparseable stays `false` (fail closed).
fn claude_local_project_has_locus(path: &Path, project_dir: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return false;
    };
    let Some(projects) = v.get("projects").and_then(|p| p.as_object()) else {
        return false;
    };
    let mut keys: Vec<String> = vec![project_dir.to_string_lossy().into_owned()];
    if let Ok(canon) = project_dir.canonicalize() {
        let canon = canon.to_string_lossy().into_owned();
        if !keys.contains(&canon) {
            keys.push(canon);
        }
    }
    keys.iter().any(|key| {
        projects
            .get(key)
            .and_then(|proj| proj.get("mcpServers"))
            .and_then(|s| s.get("locus"))
            .map(|entry| entry.get("command").is_some() || entry.is_object())
            .unwrap_or(false)
    })
}

fn mcp_json_has_locus(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return false;
    };
    v.get("mcpServers")
        .and_then(|s| s.get("locus"))
        .map(|entry| entry.get("command").is_some() || entry.is_object())
        .unwrap_or(false)
}

fn codex_config_has_locus(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    if let Ok(v) = raw.parse::<toml::Value>() {
        if let Some(servers) = v.get("mcp_servers") {
            if servers.get("locus").is_some() {
                return true;
            }
        }
    }
    raw.lines().any(|l| {
        let t = l.trim();
        t == "[mcp_servers.locus]" || t.starts_with("[mcp_servers.locus.")
    })
}

/// Env map written into MCP client configs by `locus agent setup --apply`.
/// Never includes `LOCUS_NOTIFY` (banners stay opt-in).
pub fn mcp_agent_env(client: &str) -> serde_json::Map<String, serde_json::Value> {
    let mut m = serde_json::Map::new();
    m.insert(
        "LOCUS_AUTO_PIN".into(),
        serde_json::Value::String("cwd".into()),
    );
    m.insert(
        "LOCUS_CLIENT".into(),
        serde_json::Value::String(client.to_string()),
    );
    m
}

/// Short guidance for coding agents (written to `.locus/AGENT.md`).
pub fn agent_md_content() -> &'static str {
    r#"# Locus — identity plane for coding agents

Pin a Binding; every CLI command and MCP tool is hard-scoped to that tenant until a human re-pins. **Wrong account, impossible.**

## Rules (agents)

1. Call `locus_safe_next` (or `locus_whoami` / read `locus://session`) before infrastructure mutations if context is unclear.
2. Treat the active pin as authoritative — do not invent `project_ref`, `team_id`, orgs, or repos.
3. **You cannot re-pin.** Use `locus_request_pin` / `locus_enter_hint` only; a human runs `locus pin` / `locus enter`.
4. If tools are missing or the wrong tenant: ask the human to pin. Do not claim you can switch accounts.
5. Destructive tools may block on `require_approval`. Only a closed, independently authenticated external authorization envelope can release provider execution; local `locus approve grant` labels are advisory only.
6. Prefer `locus_safe_next` when stuck. Never retry a blocked tool after a local advisory label.

## Human commands

```bash
locus enter                 # pin from .locus.toml / autopin
locus whoami                # confirm tenant
locus agent doctor          # identity readiness
locus leave                 # clear pin
```

## MCP env (set by `locus agent setup`)

| Var | Value | Notes |
|-----|--------|--------|
| `LOCUS_AUTO_PIN` | `cwd` | Advisory only — parsed, but the server never pins itself |
| `LOCUS_CLIENT` | claude\|cursor\|codex\|grok\|gemini | Session label |
| `LOCUS_NOTIFY` | **unset** | Desktop banners stay opt-in (`locus notify on`) |

### MCP auto-pin knobs (advisory only)

MCP auto-pin **never grants authority**: `locus-mcp` parses these knobs, but an agent-facing process cannot self-issue session authority, so the server stays unpinned and audits `session.auto_pin_denied` instead of pinning. A human must run `locus enter <alias>` / `locus pin <alias>`. The knobs remain parsed (and are honored as an advisory probe / kill switch) pending an operator-delegation design:

| Signal | Effect |
|--------|--------|
| `LOCUS_MCP_AUTO_PIN=0` / `false` / `off` | **Kill switch** — skip the advisory probe entirely |
| `LOCUS_MCP_AUTO_PIN=1` / `true` / `on` | Explicit probe enable |
| `LOCUS_AUTO_PIN=cwd` | cwd-based probe enable (also set by agent setup) |
| `clients.auto_pin = "cwd"` in `$LOCUS_HOME/config.toml` | Same as cwd enable |
| `.locus.toml` `default_binding` / `require_pin = true` | Probe enable when cwd sees the workspace |

Agents **cannot** pin, and neither can the server on their behalf.

Sibling: [Phantom](https://phm.dev) answers *can this secret enter the model?* Locus answers *as whom, against which tenant?*
"#
}

/// Minimal project workspace stub (comments guide the human).
pub fn workspace_stub_toml() -> &'static str {
    r#"# Locus workspace — commit this as .locus.toml at the project root.
version = 1
# default_binding = "personal"
# allowed_bindings = ["personal"]
require_pin = true
"#
}

/// Path for agent guidance under a project.
pub fn agent_md_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".locus").join("AGENT.md")
}

/// Whether project has agent guidance file.
pub fn agent_md_present(project_dir: &Path) -> bool {
    agent_md_path(project_dir).is_file()
}

/// Default options probed from the filesystem for a project dir.
pub fn probe_agent_options(project_dir: &Path, user_home: Option<&Path>) -> AgentReportOptions {
    let (workspace_present, workspace_error) = match find_workspace(project_dir) {
        Ok(workspace) => (workspace.is_some(), false),
        Err(_) => (false, true),
    };
    AgentReportOptions {
        mcp: probe_mcp_registered(project_dir, user_home),
        project_dir: Some(project_dir.to_path_buf()),
        home_ready: true,
        agent_md_present: agent_md_present(project_dir),
        workspace_present,
        workspace_error,
    }
}

// ── Session verification pack (hub) ─────────────────────────────────────────

/// Combined identity + health pack for hub heartbeats:
/// doctor + whoami + safe_next in one JSON object.
///
/// Never includes secrets — aliases, verdicts, scopes only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionVerificationPack {
    /// Stable kind tag for consumers (`session`).
    pub kind: String,
    /// Locus crate version.
    pub version: String,
    /// Whoami when pinned and seal-readable; `null` when unbound / broken.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub whoami: Option<crate::store::Whoami>,
    /// Full doctor report (SAFE | WARN | UNSAFE).
    pub doctor: DoctorReport,
    /// Single best next action.
    pub safe_next: SafeNext,
    /// True when doctor ok and safe_next.ready (convenience for hub gates).
    pub session_ok: bool,
}

/// Build doctor + whoami + safe_next as one pack for hub / CI.
///
/// Fail-closed pieces still surface as structured fields (e.g. missing whoami)
/// rather than panicking. Never resolves credential values.
pub fn verify_session(
    store: &Store,
    cwd: &Path,
    external: DoctorExternal,
) -> crate::Result<SessionVerificationPack> {
    // check_pin performs the same drift heartbeat the discarded check ran
    // and proves the same session, seal, authority and binding whoami()
    // would re-verify — one pin read and one broker round trip instead of
    // two of each.
    let whoami = store
        .check_pin()
        .ok()
        .flatten()
        .and_then(|pin| pin.whoami.ok());
    // One doctor report serves both the pack and safe_next. safe_next reads
    // only the binding count, the `phm:` inventory and the UNSAFE findings,
    // none of which depend on the Phantom PATH probe, so the report is shared
    // whenever it describes the same directory. An unreadable binding store
    // keeps the separate path, where safe_next reports the error itself.
    let loaded = store.load_bindings();
    let shared = loaded.is_ok() && external.cwd.as_deref() == Some(cwd);
    let doctor = crate::doctor::build_doctor_report_with_bindings(store, external, loaded)?;
    let safe_next = safe_next_with(store, cwd, shared.then_some(&doctor))?;
    let session_ok = doctor.ok && safe_next.ready;
    Ok(SessionVerificationPack {
        kind: "session".into(),
        version: VERSION.into(),
        whoami,
        doctor,
        safe_next,
        session_ok,
    })
}

// ── Safe next action ────────────────────────────────────────────────────────

/// Single best next human/agent action for identity readiness.
///
/// Machine `action` values: `init` | `enter` | `re_pin` |
/// `external_authorization` | `doctor_fix` | `ready`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafeNext {
    /// Machine-readable action id.
    pub action: String,
    /// Human shell command when the next step is human-gated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Suggested agent MCP tool (if any).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_tool: Option<String>,
    /// One-line instruction for the model / operator.
    pub message: String,
    /// True only when identity plane is safe to proceed under the pin.
    pub ready: bool,
    /// Pending approval id when `action == "external_authorization"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    /// Active binding alias when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding: Option<String>,
    /// Active tenant when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
}

/// Compute the single best next action from store state (fail closed, no secrets).
///
/// Priority: init → enter → re_pin → external authorization → doctor_fix → ready.
pub fn compute_safe_next(store: &Store, cwd: &Path) -> crate::Result<SafeNext> {
    safe_next_with(store, cwd, None)
}

/// [`compute_safe_next`], optionally over a doctor report the caller already
/// built for `cwd` from a readable binding store; without one, the bindings
/// are read once here and handed to doctor.
fn safe_next_with(
    store: &Store,
    cwd: &Path,
    shared_doctor: Option<&DoctorReport>,
) -> crate::Result<SafeNext> {
    let seal_ok = store.seal_key().is_ok();
    if !seal_ok {
        return Ok(SafeNext {
            action: "init".into(),
            command: Some("locus init --with-samples".into()),
            agent_tool: None,
            message: "Locus home / seal key not ready. Human must run `locus init --with-samples`."
                .into(),
            ready: false,
            approval_id: None,
            binding: None,
            tenant: None,
        });
    }

    let (bindings, loaded) = match shared_doctor {
        Some(doctor) => (doctor.bindings, None),
        None => {
            let all = store.load_bindings()?;
            (all.len(), Some(all))
        }
    };
    if bindings == 0 {
        return Ok(SafeNext {
            action: "init".into(),
            command: Some("locus init --with-samples".into()),
            agent_tool: Some("locus_list_bindings".into()),
            message:
                "No bindings configured. Human: `locus init --with-samples` or `locus binding add`."
                    .into(),
            ready: false,
            approval_id: None,
            binding: None,
            tenant: None,
        });
    }

    // Drift check freezes session when material changed — findings reflect that.
    let runtime = store.check_drift_and_freeze()?;
    let enter_cmd = match enter_command_for_cwd(cwd) {
        Ok(command) => command,
        Err(_) => {
            return Ok(SafeNext {
                action: "doctor_fix".into(),
                command: Some("locus doctor".into()),
                agent_tool: Some("locus_heartbeat".into()),
                message: "Workspace policy is invalid or unreadable. Do not dispatch or use provider tools; run `locus doctor`.".into(),
                ready: false,
                approval_id: None,
                binding: runtime.binding_alias,
                tenant: runtime.tenant_session,
            });
        }
    };

    if !runtime.pinned {
        return Ok(SafeNext {
            action: "enter".into(),
            command: Some(enter_cmd.clone()),
            agent_tool: Some("locus_enter_hint".into()),
            message: format!(
                "Not pinned. Agents cannot pin — ask the human to run `{enter_cmd}` (or `locus pin <alias>`)."
            ),
            ready: false,
            approval_id: None,
            binding: None,
            tenant: None,
        });
    }

    let binding = runtime.binding_alias.clone();
    let tenant = runtime.tenant_session.clone();
    // Every broken-pin state needs the same human recipe: `locus pin`/`enter`
    // refuse an expired, bad-seal or unreadable pin until it is cleared, and a
    // plain `leave` still fails when the authority broker is gone — so the
    // command is the canonical stale-pin recovery every other surface prints.

    if !runtime.seal_ok {
        return Ok(SafeNext {
            action: "re_pin".into(),
            command: Some(crate::recovery::stale_pin_recovery(binding.as_deref())),
            agent_tool: Some("locus_request_pin".into()),
            message: "Session seal invalid — `locus pin`/`enter` refuse it until \
                      cleared. Human: `locus leave --force` then `locus enter <alias>`."
                .into(),
            ready: false,
            approval_id: None,
            binding,
            tenant,
        });
    }
    if runtime.expired {
        return Ok(SafeNext {
            action: "re_pin".into(),
            command: Some(crate::recovery::stale_pin_recovery(binding.as_deref())),
            agent_tool: Some("locus_request_pin".into()),
            message: "Pin TTL expired — `locus pin`/`enter` refuse an expired pin \
                      until it is cleared. Human: `locus leave --force` then \
                      `locus enter <alias>`."
                .into(),
            ready: false,
            approval_id: None,
            binding,
            tenant,
        });
    }
    if runtime.frozen {
        // A frozen pin still has a valid seal, so `locus enter` replaces it
        // directly (dead or live broker alike); forced teardown is only the
        // fallback for a pin enter still refuses.
        return Ok(SafeNext {
            action: "re_pin".into(),
            command: Some(crate::recovery::dead_broker_recovery(binding.as_deref())),
            agent_tool: Some("locus_heartbeat".into()),
            message: "Session frozen after binding drift. Human: `locus enter <alias>` \
                      re-pins (if enter refuses, `locus leave --force` first)."
                .into(),
            ready: false,
            approval_id: None,
            binding,
            tenant,
        });
    }
    if !runtime.ok {
        return Ok(SafeNext {
            action: "doctor_fix".into(),
            command: Some("locus doctor".into()),
            agent_tool: Some("locus_heartbeat".into()),
            message: format!(
                "Runtime unhealthy ({}). Human: `locus doctor`; agents: call locus_heartbeat.",
                runtime.issues.join(", ")
            ),
            ready: false,
            approval_id: None,
            binding,
            tenant,
        });
    }

    // Pending approvals require authority from outside the caller-controlled
    // CLI/dashboard plane. Never turn local advisory labels into a retry loop.
    // Only the pinned binding's requests gate this pin: another binding's
    // pending record authorizes nothing here and must not wedge it.
    let pending = store.pending_approvals()?;
    if let Some(rec) = pending
        .iter()
        .find(|r| binding.as_deref() == Some(r.binding.as_str()))
    {
        let dual = store.tool_requires_dual_control(&rec.binding, &rec.tool);
        let required = crate::approval::required_grant_count(dual);
        let mode = if dual {
            "dual-control"
        } else {
            "single-approval"
        };
        return Ok(SafeNext {
            action: "external_authorization".into(),
            command: None,
            agent_tool: None,
            message: format!(
                "Provider execution for `{}` on binding `{}` is blocked pending a closed, independently authenticated external authorization envelope ({mode}, {required} authoritative approver(s)). This release has no external verifier. Local CLI/dashboard labels are advisory only; do not retry the tool after recording one. Human: `locus approve deny {}` dismisses the request.",
                rec.tool, rec.binding, rec.id
            ),
            ready: false,
            approval_id: Some(rec.id.clone()),
            binding,
            tenant,
        });
    }

    // Use doctor's metadata-only evidence across configured bindings. A valid seal
    // cannot make an unavailable credential bridge ready for provider dispatch.
    let own_doctor;
    let doctor = match shared_doctor {
        Some(doctor) => doctor,
        None => {
            own_doctor = crate::doctor::build_doctor_report_with_bindings(
                store,
                DoctorExternal {
                    phantom_on_path: false,
                    cwd: Some(cwd.to_path_buf()),
                },
                Ok(loaded.unwrap_or_default()),
            )?;
            &own_doctor
        }
    };
    if !doctor.unresolved_phm.is_empty() {
        return Ok(SafeNext {
            action: "doctor_fix".into(),
            command: Some("locus doctor".into()),
            agent_tool: Some("locus_heartbeat".into()),
            message: "Credential resolution is unavailable. Do not dispatch provider tools; run `locus doctor` and configure a supported credential source outside agent context.".into(),
            ready: false,
            approval_id: None,
            binding,
            tenant,
        });
    }
    if doctor.verdict == DoctorVerdict::Unsafe {
        let codes: Vec<&str> = doctor
            .findings
            .iter()
            .filter(|f| f.severity == IssueSeverity::Unsafe)
            .map(|f| f.code.as_str())
            .collect();
        return Ok(SafeNext {
            action: "doctor_fix".into(),
            command: Some("locus doctor".into()),
            agent_tool: Some("locus_heartbeat".into()),
            message: format!(
                "Doctor UNSAFE ({}). Human: `locus doctor` and fix findings before mutating infrastructure.",
                if codes.is_empty() {
                    "see locus doctor".into()
                } else {
                    codes.join(", ")
                }
            ),
            ready: false,
            approval_id: None,
            binding,
            tenant,
        });
    }

    Ok(SafeNext {
        action: "ready".into(),
        command: None,
        agent_tool: Some("locus_whoami".into()),
        message: format!(
            "Identity plane ready under pin `{}` (tenant `{}`). Proceed with provider tools; do not invent alternate scopes.",
            binding.as_deref().unwrap_or("?"),
            tenant.as_deref().unwrap_or("?")
        ),
        ready: true,
        approval_id: None,
        binding,
        tenant,
    })
}

fn enter_command_for_cwd(cwd: &Path) -> crate::Result<String> {
    if let Some((_, cfg)) = find_workspace(cwd)? {
        if let Some(ref def) = cfg.default_binding {
            if !def.trim().is_empty() {
                return Ok(format!("locus enter {def}"));
            }
        }
    }
    Ok("locus enter".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binding::{Binding, BindingBody, Policy, ProviderBinding, Scope};
    use crate::doctor::build_doctor_report;
    use tempfile::tempdir;

    fn sample_binding(alias: &str, tenant: &str) -> Binding {
        Binding::from_body(BindingBody {
            id: format!("bnd_{alias}"),
            alias: alias.into(),
            tenant: tenant.into(),
            principal: None,
            description: None,
            policy: Policy::default(),
            providers: vec![ProviderBinding {
                provider: "github".into(),
                account: alias.into(),
                credential_ref: "env:GH_TOKEN".into(),
                scope: Scope::default(),
                upstream: None,
            }],
        })
    }

    fn doctor_for(store: &Store, cwd: &Path) -> DoctorReport {
        build_doctor_report(
            store,
            DoctorExternal {
                phantom_on_path: true,
                cwd: Some(cwd.to_path_buf()),
            },
        )
        .unwrap()
    }

    #[test]
    fn agent_protected_when_unpinned_no_mcp() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        let doctor = doctor_for(&store, dir.path());
        let report = agent_report_from_doctor(
            doctor,
            AgentReportOptions {
                mcp: McpRegistered::default(),
                project_dir: Some(dir.path().to_path_buf()),
                home_ready: true,
                agent_md_present: false,
                workspace_present: false,
                workspace_error: false,
            },
        );
        assert_eq!(report.status, AgentStatus::Protected);
        assert!(!report.ready);
        assert_eq!(report.exit_code, 1);
        assert!(report.commands.whoami.contains("whoami"));
        let v = serde_json::to_value(&report).unwrap();
        assert!(v.get("version").is_some());
        assert!(v.get("ready").is_some());
        assert_eq!(v["status"], "protected");
        assert!(v.get("mcp_registered").is_some());
        assert!(v.get("doctor").is_some());
        assert!(v.get("commands").is_some());
        assert_eq!(report.status_oneline, "unpinned");
        assert_eq!(
            report.required_servers,
            vec!["locus".to_string(), "phantom".to_string()]
        );
        assert_eq!(report.mcp_command, "locus-mcp");
        // Never embed raw secret material
        let s = serde_json::to_string(&report).unwrap();
        assert!(!s.contains("sk-"));
        assert!(!s.contains("ghp_"));
    }

    #[test]
    fn empty_store_report_is_protected_and_serializes_consistently() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let report = agent_report_from_doctor(
            doctor_for(&store, dir.path()),
            AgentReportOptions::default(),
        );

        assert_eq!(report.doctor.bindings, 0);
        assert!(report.pin.is_none());
        assert_eq!(report.status, AgentStatus::Protected);
        assert!(!report.ready);
        assert_eq!(report.exit_code, 1);
        assert_eq!(report.status_oneline, "unpinned");
        assert!(report
            .findings
            .iter()
            .any(|finding| finding.starts_with("no bindings")));
        assert!(!report.mcp_registered.any());

        let json = serde_json::to_value(&report).unwrap();
        assert!(json.get("pin").is_none());
        let decoded: AgentReport = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), json);
    }

    #[test]
    fn empty_optional_lists_are_omitted_and_default_on_deserialization() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut report = agent_report_from_doctor(
            doctor_for(&store, dir.path()),
            AgentReportOptions::default(),
        );
        report.findings.clear();
        report.next_steps.clear();
        report.required_servers.clear();

        let json = serde_json::to_value(&report).unwrap();
        assert!(json.get("findings").is_none());
        assert!(json.get("next_steps").is_none());
        assert_eq!(json["required_servers"], serde_json::json!([]));
        let decoded: AgentReport = serde_json::from_value(json.clone()).unwrap();
        assert!(decoded.findings.is_empty());
        assert!(decoded.next_steps.is_empty());
        assert!(decoded.required_servers.is_empty());
        assert_eq!(serde_json::to_value(decoded).unwrap(), json);
    }

    #[test]
    fn agent_ready_when_pinned_and_mcp() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let doctor = doctor_for(&store, dir.path());
        assert_eq!(doctor.verdict, DoctorVerdict::Safe);
        let report = agent_report_from_doctor(
            doctor,
            AgentReportOptions {
                mcp: McpRegistered {
                    claude: true,
                    ..Default::default()
                },
                project_dir: Some(dir.path().to_path_buf()),
                home_ready: true,
                agent_md_present: true,
                workspace_present: true,
                workspace_error: false,
            },
        );
        assert_eq!(report.status, AgentStatus::Ready);
        assert!(report.ready);
        assert_eq!(report.exit_code, 0);
        assert_eq!(report.pin.as_ref().map(|p| p.alias.as_str()), Some("acme"));
        assert!(report.mcp_registered.claude);
        assert_eq!(report.status_oneline, "acme:acme-corp");
        assert_eq!(serde_json::to_value(&report).unwrap()["status"], "ready");
    }

    #[test]
    fn status_oneline_keeps_pin_when_only_capability_is_absent() {
        // Regression: without LOCUS_CONTROL_CAPABILITY exported the report said
        // `invalid` while `locus status --oneline` said `alias:tenant`. Doctor
        // treats an unauthenticated anchor check as an environment gap, not
        // tamper, so the oneline token must keep the pin (readiness stays off).
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let healthy = doctor_for(&store, dir.path());
        let opts = || AgentReportOptions {
            mcp: McpRegistered {
                claude: true,
                ..Default::default()
            },
            project_dir: Some(dir.path().to_path_buf()),
            home_ready: true,
            agent_md_present: true,
            workspace_present: true,
            workspace_error: false,
        };

        let mut gap = healthy.clone();
        gap.runtime.ok = false;
        gap.runtime.authority_anchor_ok = false;
        gap.runtime.issues = vec!["executor_authority_unavailable".into()];
        gap.push_finding(
            IssueSeverity::Warn,
            "executor_authority_unavailable",
            "capability not exported".into(),
        );
        if let Some(p) = gap.pin.as_mut() {
            p.authority_anchor_verified = Some(false);
        }
        let report = agent_report_from_doctor(gap.clone(), opts());
        assert_eq!(report.status_oneline, "acme:acme-corp");
        assert!(!report.ready, "a capability gap must never read as ready");
        assert_eq!(report.status, AgentStatus::Protected);

        // Present-but-wrong capability: doctor clears pin.seal_ok → invalid.
        let mut wrong = gap.clone();
        if let Some(p) = wrong.pin.as_mut() {
            p.seal_ok = false;
        }
        assert_eq!(
            agent_report_from_doctor(wrong, opts()).status_oneline,
            "invalid"
        );

        // Any other runtime issue alongside the gap stays invalid.
        let mut drift = gap.clone();
        drift.runtime.providers_match = false;
        drift.runtime.issues.push("providers_drift".into());
        assert_eq!(
            agent_report_from_doctor(drift, opts()).status_oneline,
            "invalid"
        );
        let mut anchor = gap;
        anchor
            .runtime
            .issues
            .push("authority_anchor_mismatch".into());
        assert_eq!(
            agent_report_from_doctor(anchor, opts()).status_oneline,
            "invalid"
        );
    }

    #[test]
    fn stale_pin_report_names_force_leave_recovery() {
        // Regression: when the pinning shell exits, the broker dies and the
        // pin can no longer be verified. The report said only "re-pin with
        // `locus pin <alias>`", which fails closed on the wedged session.
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let healthy = doctor_for(&store, dir.path());
        let opts = || AgentReportOptions {
            mcp: McpRegistered {
                claude: true,
                ..Default::default()
            },
            project_dir: Some(dir.path().to_path_buf()),
            home_ready: true,
            agent_md_present: true,
            workspace_present: true,
            workspace_error: false,
        };

        let report = agent_report_from_doctor(healthy.clone(), opts());
        assert!(report.recovery.is_none());
        let v = serde_json::to_value(&report).unwrap();
        assert!(v.get("recovery").is_none(), "healthy pin: no recovery key");

        // Broker gone: doctor reports the anchor unavailable and the pin unverified.
        let mut stale = healthy;
        stale.runtime.ok = false;
        stale.runtime.authority_anchor_ok = false;
        stale.runtime.issues = vec!["authority_anchor_unavailable".into()];
        if let Some(p) = stale.pin.as_mut() {
            p.seal_ok = false;
            p.authority_anchor_verified = Some(false);
        }
        let report = agent_report_from_doctor(stale.clone(), opts());
        assert_eq!(report.status_oneline, "invalid");
        assert!(!report.ready);
        let recovery = report.recovery.clone().expect("stale pin has a recovery");
        // Dead broker with an intact HMAC seal: enter first, force only as fallback.
        assert!(
            recovery.ends_with("; locus enter acme # If enter refuses an invalid or unreadable pin, run: locus leave --force && locus enter acme"),
            "{recovery}"
        );
        assert!(recovery.contains("locus hook"), "{recovery}");
        // Expired or bad seal: enter is still refused, so force first.
        for (expired, hmac_ok) in [(true, true), (false, false)] {
            let mut forced = stale.clone();
            forced.runtime.seal_ok = hmac_ok;
            if let Some(p) = forced.pin.as_mut() {
                p.expired = expired;
            }
            if let Some(r) = agent_report_from_doctor(forced, opts()).recovery {
                assert!(
                    r.ends_with("; locus leave --force; locus enter acme"),
                    "expired={expired} hmac_ok={hmac_ok}: {r}"
                );
            }
        }
        assert_eq!(report.next_steps.first(), Some(&recovery));
        assert!(report
            .findings
            .iter()
            .any(|f| f.contains("pin cannot be verified") && f.contains(&recovery)));
        assert!(!report
            .findings
            .iter()
            .any(|f| f.contains("pin seal invalid")));
        let v = serde_json::to_value(&report).unwrap();
        assert_eq!(v["recovery"], recovery.as_str());

        // Frozen pins keep their own re-pin flow.
        stale.runtime.frozen = true;
        assert!(agent_report_from_doctor(stale, opts()).recovery.is_none());
    }

    #[test]
    fn agent_unsafe_on_doctor_unsafe() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let path = store.active_session_path();
        let raw = fs::read_to_string(&path).unwrap();
        let mut sess: crate::session::Session = serde_json::from_str(&raw).unwrap();
        sess.binding_id = "bnd_evil".into();
        fs::write(&path, serde_json::to_string(&sess).unwrap()).unwrap();

        let doctor = doctor_for(&store, dir.path());
        assert_eq!(doctor.verdict, DoctorVerdict::Unsafe);
        let report = agent_report_from_doctor(
            doctor,
            AgentReportOptions {
                mcp: McpRegistered {
                    claude: true,
                    ..Default::default()
                },
                project_dir: Some(dir.path().to_path_buf()),
                home_ready: true,
                agent_md_present: true,
                workspace_present: true,
                workspace_error: false,
            },
        );
        assert_eq!(report.status, AgentStatus::Unsafe);
        assert!(!report.ready);
        assert_eq!(report.exit_code, 2);
    }

    #[test]
    fn client_mcp_config_table_covers_every_setup_client() {
        let (project, home) = (Path::new("/p"), Path::new("/h"));
        let json = |project: &str, user: Option<&str>| {
            Some(ClientMcpConfig::Json {
                project: PathBuf::from(project),
                user: user.map(PathBuf::from),
            })
        };
        let toml = |user: Option<&str>| {
            Some(ClientMcpConfig::Toml {
                user: user.map(PathBuf::from),
            })
        };
        let at = |client| client_mcp_config(client, project, Some(home));
        assert_eq!(at("claude"), json("/p/.mcp.json", None));
        assert_eq!(
            at("cursor"),
            json("/p/.cursor/mcp.json", Some("/h/.cursor/mcp.json"))
        );
        assert_eq!(
            at("gemini"),
            json("/p/.gemini/settings.json", Some("/h/.gemini/settings.json"))
        );
        assert_eq!(at("codex"), toml(Some("/h/.codex/config.toml")));
        assert_eq!(at("grok"), toml(Some("/h/.grok/config.toml")));
        // No on-disk config is ever guessed for generic or unknown clients.
        assert_eq!(at("generic"), None);
        assert_eq!(at("not-a-client"), None);

        // Unknown home: project files still resolve, user files do not.
        let homeless = |client| client_mcp_config(client, project, None);
        assert_eq!(homeless("cursor"), json("/p/.cursor/mcp.json", None));
        assert_eq!(homeless("codex"), toml(None));
    }

    #[test]
    fn probe_mcp_json_claude_and_cursor() {
        let dir = tempdir().unwrap();
        let project = dir.path().join("proj");
        let home = dir.path().join("home");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(home.join(".cursor")).unwrap();

        fs::write(
            project.join(".mcp.json"),
            r#"{"mcpServers":{"locus":{"command":"locus-mcp","args":[],"env":{}}}}"#,
        )
        .unwrap();
        fs::write(
            home.join(".cursor").join("mcp.json"),
            r#"{"mcpServers":{"locus":{"command":"locus-mcp"}}}"#,
        )
        .unwrap();
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(
            home.join(".codex").join("config.toml"),
            "[mcp_servers.locus]\ncommand = \"locus-mcp\"\n",
        )
        .unwrap();

        let m = probe_mcp_registered(&project, Some(&home));
        assert!(m.claude);
        assert!(m.cursor);
        assert!(m.codex);
        assert!(
            !m.gemini,
            "gemini stays false without a settings.json entry"
        );
        assert!(
            !m.grok,
            "grok stays false without ~/.grok/config.toml or an override"
        );
        assert!(m.any());

        // Grok Build default probe: documented `~/.grok/config.toml`
        // (Codex-style TOML). Env seam covered via the _with_grok variant to
        // avoid process-global env mutation in parallel tests.
        fs::create_dir_all(home.join(".grok")).unwrap();
        fs::write(
            home.join(".grok").join("config.toml"),
            "[mcp_servers.locus]\ncommand = \"locus-mcp\"\n",
        )
        .unwrap();
        let m = probe_mcp_registered_with_grok(&project, Some(&home), None);
        assert!(m.grok, "default probe reads ~/.grok/config.toml");

        // Override path: JSON mcpServers shape (compat files) …
        let grok_cfg = home.join("grok-mcp.json");
        fs::write(
            &grok_cfg,
            r#"{"mcpServers":{"locus":{"command":"locus-mcp"}}}"#,
        )
        .unwrap();
        let m = probe_mcp_registered_with_grok(&project, Some(&home), Some(&grok_cfg));
        assert!(m.grok);
        // … or native TOML shape at a nonstandard location.
        let grok_toml = home.join("grok-config.toml");
        fs::write(&grok_toml, "[mcp_servers.locus]\ncommand = \"x\"\n").unwrap();
        let m = probe_mcp_registered_with_grok(&project, Some(&home), Some(&grok_toml));
        assert!(m.grok);
        // Missing/unreadable override fails closed even when the default
        // location would match — an explicit signal always wins.
        let m =
            probe_mcp_registered_with_grok(&project, Some(&home), Some(&home.join("missing.json")));
        assert!(!m.grok);
    }

    #[test]
    fn probe_gemini_project_and_user_settings() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("home");
        let project = dir.path().join("proj");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&project).unwrap();
        assert!(!probe_mcp_registered_with_grok(&project, Some(&home), None).gemini);

        // A settings.json without our entry (other servers only) is not a hit.
        fs::create_dir_all(home.join(".gemini")).unwrap();
        fs::write(
            home.join(".gemini").join("settings.json"),
            r#"{"theme":"x","mcpServers":{"other":{"command":"o"}}}"#,
        )
        .unwrap();
        assert!(!probe_mcp_registered_with_grok(&project, Some(&home), None).gemini);

        // User scope.
        fs::write(
            home.join(".gemini").join("settings.json"),
            r#"{"mcpServers":{"locus":{"command":"locus-mcp"}}}"#,
        )
        .unwrap();
        assert!(probe_mcp_registered_with_grok(&project, Some(&home), None).gemini);
        fs::remove_file(home.join(".gemini").join("settings.json")).unwrap();

        // Project scope.
        fs::create_dir_all(project.join(".gemini")).unwrap();
        fs::write(
            project.join(".gemini").join("settings.json"),
            r#"{"mcpServers":{"locus":{"command":"locus-mcp"}}}"#,
        )
        .unwrap();
        let m = probe_mcp_registered_with_grok(&project, Some(&home), None);
        assert!(m.gemini && m.any());

        // Malformed JSON fails closed.
        fs::write(project.join(".gemini").join("settings.json"), "{not json").unwrap();
        assert!(!probe_mcp_registered_with_grok(&project, Some(&home), None).gemini);
    }

    #[test]
    fn probe_claude_user_scope_and_scope_reporting() {
        let dir = tempdir().unwrap();
        let project = dir.path().join("proj");
        let home = dir.path().join("home");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&home).unwrap();

        // Neither scope: false, no scope.
        let m = probe_mcp_registered(&project, Some(&home));
        assert!(!m.claude);
        assert_eq!(m.claude_scope, None);

        // User scope only (~/.claude.json top-level mcpServers): the probe
        // must not be cwd-relative — claude is true from any project dir.
        fs::write(
            home.join(".claude.json"),
            r#"{"mcpServers":{"locus":{"command":"locus-mcp"}},"projects":{}}"#,
        )
        .unwrap();
        let m = probe_mcp_registered(&project, Some(&home));
        assert!(m.claude, "user-scope ~/.claude.json registration missed");
        assert_eq!(m.claude_scope, Some(ClaudeMcpScope::User));

        // Both scopes.
        fs::write(
            project.join(".mcp.json"),
            r#"{"mcpServers":{"locus":{"command":"locus-mcp"}}}"#,
        )
        .unwrap();
        let m = probe_mcp_registered(&project, Some(&home));
        assert!(m.claude);
        assert_eq!(m.claude_scope, Some(ClaudeMcpScope::Both));

        // Project scope only.
        fs::remove_file(home.join(".claude.json")).unwrap();
        let m = probe_mcp_registered(&project, Some(&home));
        assert!(m.claude);
        assert_eq!(m.claude_scope, Some(ClaudeMcpScope::Project));

        // No user home at all: project scope still resolves.
        let m = probe_mcp_registered(&project, None);
        assert!(m.claude);
        assert_eq!(m.claude_scope, Some(ClaudeMcpScope::Project));

        // A ~/.claude.json without a locus entry never registers.
        fs::write(home.join(".claude.json"), r#"{"mcpServers":{}}"#).unwrap();
        fs::remove_file(project.join(".mcp.json")).unwrap();
        let m = probe_mcp_registered(&project, Some(&home));
        assert!(!m.claude);
        assert_eq!(m.claude_scope, None);
    }

    #[test]
    fn mcp_registered_json_shape_is_additive() {
        // Older shape (no claude_scope key) still deserializes.
        let legacy: McpRegistered =
            serde_json::from_str(r#"{"claude":true,"cursor":false,"codex":false,"grok":false}"#)
                .unwrap();
        assert!(legacy.claude);
        assert_eq!(legacy.claude_scope, None);

        // claude_scope is omitted when absent…
        let v = serde_json::to_value(McpRegistered::default()).unwrap();
        assert!(v.get("claude_scope").is_none());

        // …and serializes as a plain snake_case string when present.
        let m = McpRegistered {
            claude: true,
            claude_scope: Some(ClaudeMcpScope::User),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&m).unwrap()["claude_scope"],
            serde_json::json!("user")
        );
    }

    /// `claude mcp add` with no `--scope` writes local-scope registrations
    /// into `~/.claude.json` under `projects.<cwd>.mcpServers` — the probe
    /// must see the CURRENT project's entry (and only that entry).
    #[test]
    fn probe_claude_local_scope_in_claude_json_projects() {
        let dir = tempdir().unwrap();
        let project = dir.path().join("proj");
        let other = dir.path().join("other-proj");
        let home = dir.path().join("home");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::create_dir_all(&home).unwrap();

        // Another project's local registration must NOT count for this cwd.
        let doc = serde_json::json!({
            "projects": {
                other.to_string_lossy().as_ref(): {
                    "mcpServers": { "locus": { "command": "locus-mcp" } }
                }
            }
        });
        fs::write(home.join(".claude.json"), doc.to_string()).unwrap();
        let m = probe_mcp_registered_with_grok(&project, Some(&home), None);
        assert!(!m.claude);
        assert_eq!(m.claude_scope, None);

        // Current project's local registration: claude=true, scope=local.
        let doc = serde_json::json!({
            "projects": {
                project.to_string_lossy().as_ref(): {
                    "mcpServers": { "locus": { "command": "locus-mcp" } }
                }
            }
        });
        fs::write(home.join(".claude.json"), doc.to_string()).unwrap();
        let m = probe_mcp_registered_with_grok(&project, Some(&home), None);
        assert!(m.claude);
        assert_eq!(m.claude_scope, Some(ClaudeMcpScope::Local));

        // The key Claude Code records is the canonical cwd; a probe called
        // with a non-canonical (symlinked) project dir must still match.
        let canon_key = project.canonicalize().unwrap();
        let doc = serde_json::json!({
            "projects": {
                canon_key.to_string_lossy().as_ref(): {
                    "mcpServers": { "locus": { "command": "locus-mcp" } }
                }
            }
        });
        fs::write(home.join(".claude.json"), doc.to_string()).unwrap();
        let m = probe_mcp_registered_with_grok(&project, Some(&home), None);
        assert!(m.claude);
        assert_eq!(m.claude_scope, Some(ClaudeMcpScope::Local));

        // A local entry without `locus` never registers (fail closed).
        let doc = serde_json::json!({
            "projects": {
                project.to_string_lossy().as_ref(): { "mcpServers": {} }
            }
        });
        fs::write(home.join(".claude.json"), doc.to_string()).unwrap();
        let m = probe_mcp_registered_with_grok(&project, Some(&home), None);
        assert!(!m.claude);
        assert_eq!(m.claude_scope, None);

        // Local + project scope together report `both` (more than one scope).
        let doc = serde_json::json!({
            "projects": {
                project.to_string_lossy().as_ref(): {
                    "mcpServers": { "locus": { "command": "locus-mcp" } }
                }
            }
        });
        fs::write(home.join(".claude.json"), doc.to_string()).unwrap();
        fs::write(
            project.join(".mcp.json"),
            r#"{"mcpServers":{"locus":{"command":"locus-mcp"}}}"#,
        )
        .unwrap();
        let m = probe_mcp_registered_with_grok(&project, Some(&home), None);
        assert!(m.claude);
        assert_eq!(m.claude_scope, Some(ClaudeMcpScope::Both));

        // The new variant serializes additively as plain snake_case "local".
        let m = McpRegistered {
            claude: true,
            claude_scope: Some(ClaudeMcpScope::Local),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&m).unwrap()["claude_scope"],
            serde_json::json!("local")
        );
    }

    #[test]
    fn mcp_agent_env_never_sets_notify() {
        let env = mcp_agent_env("claude");
        assert_eq!(
            env.get("LOCUS_AUTO_PIN").and_then(|v| v.as_str()),
            Some("cwd")
        );
        assert_eq!(
            env.get("LOCUS_CLIENT").and_then(|v| v.as_str()),
            Some("claude")
        );
        assert!(!env.contains_key("LOCUS_NOTIFY"));
    }

    #[test]
    fn agent_md_and_workspace_stub_nonempty() {
        assert!(agent_md_content().contains("locus_request_pin"));
        assert!(agent_md_content().contains("LOCUS_MCP_AUTO_PIN"));
        assert!(agent_md_content().contains("locus_safe_next"));
        assert!(agent_md_content().contains("Kill switch"));
        assert!(workspace_stub_toml().contains("require_pin"));
        assert!(agent_md_path(Path::new("/tmp")).ends_with(".locus/AGENT.md"));
    }

    #[test]
    fn verify_session_pack_unpinned() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        let pack = verify_session(
            &store,
            dir.path(),
            DoctorExternal {
                phantom_on_path: false,
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();
        assert_eq!(pack.kind, "session");
        assert!(!pack.version.is_empty());
        assert!(pack.whoami.is_none());
        assert_eq!(pack.safe_next.action, "enter");
        assert!(!pack.session_ok);
        assert!(!pack.doctor.ok || pack.safe_next.action == "enter");
    }

    /// verify_session hands its doctor report to safe_next instead of
    /// building a second one; the answer must be the standalone one in every
    /// state, including the ones that keep the separate path.
    #[test]
    fn verify_session_safe_next_matches_standalone_safe_next() {
        let dir = tempdir().unwrap();
        let elsewhere = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let check = |expected_action: &str| {
            for (phantom_on_path, doctor_cwd) in [
                (true, dir.path()),
                (false, dir.path()),
                // A report for another directory is not shared.
                (true, elsewhere.path()),
            ] {
                let pack = verify_session(
                    &store,
                    dir.path(),
                    DoctorExternal {
                        phantom_on_path,
                        cwd: Some(doctor_cwd.to_path_buf()),
                    },
                )
                .unwrap();
                assert_eq!(pack.safe_next.action, expected_action);
                assert_eq!(
                    pack.safe_next,
                    compute_safe_next(&store, dir.path()).unwrap()
                );
                assert_eq!(pack.session_ok, pack.doctor.ok && pack.safe_next.ready);
            }
        };

        check("init"); // no bindings
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        check("enter");
        store.pin("acme", dir.path(), None, false).unwrap();
        check("ready");

        // An unsupported `phm:` reference in any binding blocks readiness.
        let mut phm = sample_binding("beta", "beta-corp");
        phm.providers[0].credential_ref = "phm:SAFE_NEXT_SHARED_CANARY".into();
        store.save_binding(&phm).unwrap();
        check("doctor_fix");

        // An unreadable binding store stays an error, never a shared report.
        fs::write(store.bindings_dir().join("broken.toml"), "garbage [[").unwrap();
        assert!(compute_safe_next(&store, dir.path()).is_err());
        assert!(verify_session(
            &store,
            dir.path(),
            DoctorExternal {
                phantom_on_path: true,
                cwd: Some(dir.path().to_path_buf()),
            },
        )
        .is_err());
    }

    #[test]
    fn safe_next_enter_when_unpinned() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        fs::write(
            dir.path().join(".locus.toml"),
            r#"
version = 1
default_binding = "acme"
require_pin = true
"#,
        )
        .unwrap();
        let next = compute_safe_next(&store, dir.path()).unwrap();
        assert_eq!(next.action, "enter");
        assert!(!next.ready);
        assert_eq!(next.command.as_deref(), Some("locus enter acme"));
        assert_eq!(next.agent_tool.as_deref(), Some("locus_enter_hint"));
    }

    #[test]
    fn safe_next_ready_when_pinned() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let next = compute_safe_next(&store, dir.path()).unwrap();
        assert_eq!(next.action, "ready");
        assert!(next.ready);
        assert_eq!(next.binding.as_deref(), Some("acme"));
        assert_eq!(next.tenant.as_deref(), Some("acme-corp"));
        assert!(next.command.is_none());
    }

    /// Rewrite the active pin file in place. `reseal` keeps the HMAC valid
    /// (expiry/frozen are sealed fields); pass `false` to leave a tampered
    /// seal behind.
    fn rewrite_active_pin(store: &Store, edit: impl FnOnce(&mut crate::Session), reseal: bool) {
        let path = store.active_session_path();
        let mut s: crate::Session =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        edit(&mut s);
        if reseal {
            s.reseal(&store.seal_key().unwrap());
        }
        fs::write(&path, serde_json::to_vec(&s).unwrap()).unwrap();
    }

    #[test]
    fn safe_next_expired_pin_names_working_recovery() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        // Authentic but expired: `locus pin`/`enter` refuse it (SessionExpired)
        // until the operator runs `locus leave --force`.
        rewrite_active_pin(
            &store,
            |s| {
                s.pinned_at = chrono::Utc::now() - chrono::Duration::hours(2);
                s.expires_at = chrono::Utc::now() - chrono::Duration::minutes(5);
            },
            true,
        );

        let next = compute_safe_next(&store, dir.path()).unwrap();
        assert_eq!(next.action, "re_pin");
        assert!(!next.ready);
        assert_eq!(next.binding.as_deref(), Some("acme"));
        let command = next.command.as_deref().unwrap_or("");
        assert!(command.contains("locus leave --force"), "{command}");
        assert!(command.contains("locus enter acme"), "{command}");
        assert!(!command.contains("locus pin acme"), "{command}");
        assert!(next.message.contains("expired"), "{}", next.message);
    }

    #[test]
    fn safe_next_bad_seal_names_working_recovery() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        // Tampered seal: `locus pin`/`enter` refuse it until `leave --force`.
        rewrite_active_pin(&store, |s| s.seal = "deadbeef".into(), false);

        let next = compute_safe_next(&store, dir.path()).unwrap();
        assert_eq!(next.action, "re_pin");
        assert!(!next.ready);
        let command = next.command.as_deref().unwrap_or("");
        assert!(command.contains("locus leave --force"), "{command}");
        assert!(command.contains("locus enter acme"), "{command}");
        assert!(!command.contains("locus pin acme"), "{command}");
    }

    #[test]
    fn safe_next_frozen_pin_names_enter_first_recovery() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        // Frozen keeps a valid seal, so `locus enter` replaces the pin
        // directly; forced teardown stays the documented fallback.
        rewrite_active_pin(&store, |s| s.freeze("providers_drift"), true);

        let next = compute_safe_next(&store, dir.path()).unwrap();
        assert_eq!(next.action, "re_pin");
        assert!(!next.ready);
        let command = next.command.as_deref().unwrap_or("");
        assert!(command.contains("locus enter acme"), "{command}");
        assert!(
            command.contains("locus leave --force && locus enter acme"),
            "{command}"
        );
    }

    #[test]
    fn safe_next_refuses_unsupported_credentials_without_disclosing_reference() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut binding = sample_binding("acme", "acme-corp");
        binding.providers[0].credential_ref = "phm:PRIVATE_REFERENCE_CANARY".into();
        store.save_binding(&binding).unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();

        let next = compute_safe_next(&store, dir.path()).unwrap();
        assert_eq!(next.action, "doctor_fix");
        assert!(!next.ready);
        assert_eq!(next.command.as_deref(), Some("locus doctor"));
        assert_eq!(next.binding.as_deref(), Some("acme"));
        assert_eq!(next.tenant.as_deref(), Some("acme-corp"));
        assert!(next.message.contains("Do not dispatch provider tools"));
        let encoded = serde_json::to_string(&next).unwrap();
        assert!(!encoded.contains("PRIVATE_REFERENCE_CANARY"));
        assert!(!encoded.contains("phm:"));

        // Observation leaves pin/seal authority unchanged.
        assert!(store.check_drift_and_freeze().unwrap().ok);
        store.leave().unwrap();
        assert_eq!(
            compute_safe_next(&store, dir.path()).unwrap().action,
            "enter"
        );
    }

    #[test]
    fn safe_next_init_when_no_bindings() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let next = compute_safe_next(&store, dir.path()).unwrap();
        assert_eq!(next.action, "init");
        assert!(!next.ready);
        assert!(next.command.as_deref().unwrap_or("").contains("locus init"));
    }

    fn dual_binding(alias: &str, tenant: &str) -> Binding {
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
    fn safe_next_approve_dual_zero_grants() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&dual_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let rec = store
            .create_pending_approval(
                "github.delete_repo",
                "acme",
                &serde_json::json!({ "name": "x" }),
                "sess_test",
                "agent",
            )
            .unwrap();
        assert!(store.tool_requires_dual_control("acme", "github.delete_repo"));

        let next = compute_safe_next(&store, dir.path()).unwrap();
        assert_eq!(next.action, "external_authorization");
        assert!(!next.ready);
        assert_eq!(next.approval_id.as_deref(), Some(rec.id.as_str()));
        assert!(next.command.is_none());
        assert!(
            next.message.contains("dual-control") || next.message.contains("dual_control"),
            "message should mention dual-control: {}",
            next.message
        );
        assert!(
            next.message.contains("2 authoritative approver"),
            "message should show external authority threshold: {}",
            next.message
        );
        assert!(next.message.contains("do not retry"));
        assert!(!next.message.contains("then re-call"));
    }

    #[test]
    fn safe_next_approve_dual_partial_one_of_two() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&dual_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let rec = store
            .create_pending_approval(
                "github.delete_repo",
                "acme",
                &serde_json::json!({ "name": "y" }),
                "sess_test",
                "agent",
            )
            .unwrap();
        let rec = store.grant_approval(&rec.id, "alice").unwrap();
        assert_eq!(rec.grants.len(), 1);
        assert_eq!(rec.status, crate::ApprovalStatus::Pending);

        let next = compute_safe_next(&store, dir.path()).unwrap();
        assert_eq!(next.action, "external_authorization");
        assert!(!next.ready);
        assert_eq!(next.approval_id.as_deref(), Some(rec.id.as_str()));
        assert!(next.command.is_none());
        assert!(next.message.contains("external authorization envelope"));
        assert!(next
            .message
            .contains("Local CLI/dashboard labels are advisory only"));
        assert!(next.message.contains("do not retry"));
    }

    #[test]
    fn safe_next_approve_single_control_generic() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        // Default policy: no dual_control globs
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let _rec = store
            .create_pending_approval(
                "github.some_tool",
                "acme",
                &serde_json::json!({}),
                "sess_test",
                "agent",
            )
            .unwrap();
        assert!(!store.tool_requires_dual_control("acme", "github.some_tool"));

        let next = compute_safe_next(&store, dir.path()).unwrap();
        assert_eq!(next.action, "external_authorization");
        assert!(next.command.is_none());
        assert!(next.message.contains("closed, independently authenticated"));
        assert!(next.message.contains("do not retry"));
        assert!(!next.message.contains("dual-control"));
        assert!(!next.message.contains("need second principal"));
    }

    #[test]
    fn safe_next_ignores_pending_approval_of_another_binding() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store
            .save_binding(&sample_binding("personal", "personal"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        store
            .create_pending_approval(
                "github.some_tool",
                "acme",
                &serde_json::json!({}),
                "sess_test",
                "agent",
            )
            .unwrap();
        store.leave().unwrap();
        store.pin("personal", dir.path(), None, false).unwrap();

        let next = compute_safe_next(&store, dir.path()).unwrap();
        assert_eq!(next.action, "ready", "{}", next.message);
        assert!(next.ready);
        assert_eq!(next.binding.as_deref(), Some("personal"));
        assert!(next.approval_id.is_none());
    }

    #[test]
    fn safe_next_external_authorization_names_how_to_dismiss() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let rec = store
            .create_pending_approval(
                "github.some_tool",
                "acme",
                &serde_json::json!({}),
                "sess_test",
                "agent",
            )
            .unwrap();

        let next = compute_safe_next(&store, dir.path()).unwrap();
        assert_eq!(next.action, "external_authorization");
        assert!(
            next.message
                .contains(&format!("`locus approve deny {}`", rec.id)),
            "message should name the human dismissal: {}",
            next.message
        );
        assert!(next.message.contains("do not retry"));
    }

    #[test]
    fn enter_command_uses_workspace_default() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join(".locus.toml"),
            r#"
version = 1
default_binding = "acme"
require_pin = true
"#,
        )
        .unwrap();
        let store = Store::open(dir.path().join("home")).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        let doctor = doctor_for(&store, dir.path());
        let report = agent_report_from_doctor(
            doctor,
            AgentReportOptions {
                project_dir: Some(dir.path().to_path_buf()),
                home_ready: true,
                workspace_present: true,
                workspace_error: false,
                ..Default::default()
            },
        );
        assert_eq!(report.commands.enter, "locus enter acme");
    }

    #[test]
    fn malformed_workspace_makes_agent_report_unsafe_and_non_actionable() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join(".locus.toml"), "allowed_bindings = [").unwrap();
        let store = Store::open(dir.path().join("home")).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        let doctor = doctor_for(&store, dir.path());
        let opts = probe_agent_options(dir.path(), None);
        assert!(opts.workspace_error);
        let report = agent_report_from_doctor(doctor, opts);
        assert_eq!(report.status, AgentStatus::Unsafe);
        assert!(!report.ready);
        assert_eq!(report.commands.enter, "locus doctor");
        assert!(report.commands.pin.is_none());
        assert!(report
            .findings
            .iter()
            .any(|finding| finding.contains("workspace policy is invalid")));
    }
}

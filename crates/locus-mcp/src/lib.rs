//! locus-mcp — MCP multiplexor hard-scoped to the active Locus pin.
//!
//! Agents see only control tools when unpinned, and control + provider tools
//! when pinned. Agents cannot pin themselves (`locus_request_pin` only).
//!
//! AI-native surface:
//! - **Tools** — control + pinned providers; descriptions tagged `[locus:<alias|unpinned>]`
//! - **Resources** — `locus://session`, `locus://doctor`, `locus://bindings`
//! - **Prompts** — `locus_context` system fragment
//! - **Auto-pin** — optional silent pin from workspace `default_binding` (never force)
//!
//! Transports:
//! - **stdio** (default) — Content-Length or NDJSON for Claude Code / Cursor
//! - **HTTP** — `locus-mcp --http 127.0.0.1:8742` or `LOCUS_MCP_HTTP=1`
//!   Streamable-HTTP-lite: JSON-RPC POST `/mcp`, GET `/mcp` capabilities,
//!   GET `/mcp/sse` session ticks, GET `/health`; requires `LOCUS_MCP_HTTP_TOKEN`.
//!   `Mcp-Session-Id` memory cache + file-backed resume under
//!   `$LOCUS_HOME/http-sessions/` (or `LOCUS_MCP_SESSION_DIR`; TTL + max N;
//!   no secrets on disk). SSE: single-event by default; multi-message
//!   (progress/chunks + final) for large `tools/call` when Accept prefers
//!   `text/event-stream`.

mod anchor;
mod grant;
mod http_session;
mod lifecycle;
mod peers;
mod route;

use anchor::{AnchorDecision, SessionAnchor};
use anyhow::{bail, Context, Result};
use grant::{resolve_tenant_grant, GrantAuthError, SwarmBroker, TenantCtx};
use http_session::{
    resolve_http_session_dir, resolve_http_session_dir_mt, HttpSessionError, HttpSessionMap,
    HttpSessionPinSummary, HttpSessionTenant,
};
use locus_core::{
    build_doctor_report, call_tool_gated, compute_safe_next, control_tools, enforce_policy,
    find_workspace, gather_doctor_external, load_config, locus_home, split_namespaced_tool,
    tools_for_binding, validate_control_args, verify_claim, verify_session, AdapterTool,
    ApprovalGate, Binding, Session, Store, WorkerManager, VERSION,
};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime};

/// Process-wide worker manager (synthetic + per-provider upstream MCP).
fn worker_manager() -> &'static Mutex<CompositeWorkerManagerGuard> {
    static MGR: OnceLock<Mutex<CompositeWorkerManagerGuard>> = OnceLock::new();
    MGR.get_or_init(|| Mutex::new(CompositeWorkerManagerGuard::new()))
}

/// Thin alias so we can keep the type local without re-export noise.
type CompositeWorkerManagerGuard = locus_core::CompositeWorkerManager;

/// Advisory auto-pin probe attempted once per process (start / first tools/list).
/// The probe never pins — see [`maybe_mcp_auto_pin`].
static AUTO_PIN_ATTEMPTED: AtomicBool = AtomicBool::new(false);

/// Process-wide multi-tenant flag (`--multi-tenant` / `LOCUS_MCP_MULTI_TENANT=1`,
/// HTTP only). Set once at startup before any request thread exists.
static MULTI_TENANT: AtomicBool = AtomicBool::new(false);

/// Loaded once by the operator before serving. Client requests cannot replace
/// the graph or select another node's identity.
static SWARM_BROKER: OnceLock<SwarmBroker> = OnceLock::new();
/// Immutable launch configuration; never supplied through model tool arguments.
static ROUTES: OnceLock<route::Routes> = OnceLock::new();

fn routes() -> &'static route::Routes {
    ROUTES.get_or_init(route::Routes::default)
}

fn multi_tenant() -> bool {
    MULTI_TENANT.load(Ordering::SeqCst)
}

/// Per-request identity scope: transport anchor + optional tenant grant.
/// stdio and single-tenant HTTP construct `tenant: None` — that branch is
/// byte-identical to the legacy global-pin path.
#[derive(Debug, Clone)]
struct RequestScope {
    anchor: AnchorScope,
    tenant: Option<TenantCtx>,
}

impl RequestScope {
    fn process() -> Self {
        RequestScope {
            anchor: AnchorScope::Process,
            tenant: None,
        }
    }
}

/// Process-wide stdio session anchor: the pinned identity this MCP session
/// observed at initialize (or first healthy pinned observation), plus the
/// mismatch-audit dedupe pair. See [`anchor`].
#[derive(Debug, Default)]
struct ProcessAnchorState {
    anchor: Option<SessionAnchor>,
    last_reported_mismatch: Option<(String, String)>,
}

fn process_anchor() -> &'static Mutex<ProcessAnchorState> {
    static STATE: OnceLock<Mutex<ProcessAnchorState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(ProcessAnchorState::default()))
}

/// Where the current MCP session stores its identity anchor.
#[derive(Debug, Clone)]
enum AnchorScope {
    /// stdio transport — one anchor per process.
    Process,
    /// HTTP transport — per `Mcp-Session-Id`, file-backed via [`HttpSessionMap`].
    Http(String),
    /// Anchorless read-only context (GET /mcp capabilities probe without an
    /// `Mcp-Session-Id`). Never used for POSTs: stateless JSON-RPC requests
    /// share the process-level anchor ([`AnchorScope::Process`]) so provider
    /// `tools/call` stays pin-swap protected even without the header.
    None,
}

impl AnchorScope {
    fn get(&self) -> Option<SessionAnchor> {
        match self {
            AnchorScope::Process => process_anchor()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .anchor
                .clone(),
            AnchorScope::Http(id) => http_session_map()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .anchor(id),
            AnchorScope::None => None,
        }
    }

    /// Compare-and-set against a healthy full observation (see [`anchor::decide`]).
    fn observe(&self, obs: &SessionAnchor, allow_establish: bool) -> Option<AnchorDecision> {
        match self {
            AnchorScope::Process => {
                let mut state = process_anchor().lock().unwrap_or_else(|e| e.into_inner());
                anchor::decide(&mut state.anchor, obs, allow_establish)
            }
            AnchorScope::Http(id) => http_session_map()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .observe_anchor(id, obs, allow_establish),
            AnchorScope::None => None,
        }
    }

    /// Initialize-only overwrite (explicit re-initialize adopts the current pin).
    fn reset(&self, new_anchor: Option<SessionAnchor>) {
        match self {
            AnchorScope::Process => {
                let mut state = process_anchor().lock().unwrap_or_else(|e| e.into_inner());
                state.anchor = new_anchor;
                state.last_reported_mismatch = None;
            }
            AnchorScope::Http(id) => {
                let mut map = http_session_map().lock().unwrap_or_else(|e| e.into_inner());
                let _ = map.reset_anchor(id, new_anchor);
            }
            AnchorScope::None => {}
        }
    }

    /// Mismatch audit dedupe: true when this (anchored_session_id,
    /// current_session_id) pair has not been reported yet.
    fn note_mismatch(&self, anchored: &SessionAnchor, current: &SessionAnchor) -> bool {
        let key = anchor::mismatch_key(anchored, current);
        match self {
            AnchorScope::Process => {
                let mut state = process_anchor().lock().unwrap_or_else(|e| e.into_inner());
                if state.last_reported_mismatch.as_ref() == Some(&key) {
                    return false;
                }
                state.last_reported_mismatch = Some(key);
                true
            }
            AnchorScope::Http(id) => http_session_map()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .note_mismatch(id, key),
            AnchorScope::None => false,
        }
    }
}

/// Audit an anchor event — aliases/tenants/binding_ids/session_ids only,
/// never secrets. Best-effort (anchor enforcement never depends on audit IO).
fn audit_anchor_event(op: &str, alias: &str, detail: Value) {
    if let Ok(s) = store() {
        let _ = s.audit_deferred(op, alias, Some(detail));
    }
}

/// Current healthy pinned identity for anchor establishment / initialize
/// adoption. Requires `drift.ok` and a loaded unfrozen session — an anchor is
/// never established from an unhealthy runtime.
fn current_healthy_anchor() -> Option<SessionAnchor> {
    let s = store().ok()?;
    // One pin pass: a healthy drift check already proves seal, expiry, broker
    // authority and every pinned binding — following it with a require_active
    // + per-alias binding loads would re-read the session, re-verify the
    // seal, re-ask the broker and re-parse the same bindings for one verdict.
    let resolved = s.resolve_active_session().ok()??;
    let (_drift, checked) = s.check_drift_and_freeze_checked(&resolved).ok()?;
    let (session, bindings) = checked?;
    if session.is_frozen() {
        return None;
    }
    Some(anchor::observation(&session, &bindings))
}

/// `pin_changed` refusal body + deduped `mcp.anchor_mismatch` audit.
/// Session-local: never mutates or freezes the store session.
fn pin_changed_refusal(
    scope: &AnchorScope,
    anchored: &SessionAnchor,
    current: &SessionAnchor,
    underlying_issues: &[String],
) -> Value {
    if scope.note_mismatch(anchored, current) {
        audit_anchor_event(
            "mcp.anchor_mismatch",
            &anchored.binding_alias,
            json!({
                "anchored": anchor::identity_json(anchored),
                "current": anchor::identity_json(current),
                "underlying_issues": underlying_issues,
            }),
        );
    }
    tool_text(
        anchor::pin_changed_error(anchored, current, underlying_issues),
        true,
    )
}

/// Anchor context for `not_pinned` refusals: distinguishes "pin vanished after
/// this session anchored" from "never pinned". Unpinned observations never
/// clear the anchor — a later re-pin to a different alias still refuses.
fn attach_anchor_context(body: &mut Value, session_anchor: Option<&SessionAnchor>) {
    if let Some(a) = session_anchor {
        body["anchor"] = json!({
            "anchored_alias": a.binding_alias,
            "anchored_tenant": a.tenant,
            "anchored_session_id": a.session_id,
        });
        body["hint"] = json!(format!(
            "previous pin `{}` vanished (locus leave?); this session stays locked to it. \
             Human: `locus enter {}` to restore, or re-initialize this client after pinning a different alias.",
            a.binding_alias, a.binding_alias
        ));
    }
}

/// Current pin identity for health surfaces — built from the SAME inputs the
/// provider gate compares against: a full observation (mode + namespaces)
/// when the active session + bindings load, else the primary-only drift
/// identity, else `None` (unpinned / vanished pin).
fn current_identity_observation(s: &Store) -> Option<SessionAnchor> {
    if let Ok(Some((session, bindings))) = active_session_bindings() {
        return Some(anchor::observation(&session, &bindings));
    }
    let drift = s.check_drift_and_freeze().ok()?;
    anchor::drift_observation(&drift)
}

/// Gate-equivalent identity comparison for health surfaces: full
/// `same_identity` when a full observation is available; primary-only
/// (`same_primary_identity`) only when just the drift identity exists (empty
/// mode). No observation never matches (fail closed) — health surfaces must
/// report unhealthy whenever provider tools would refuse with `pin_changed`.
fn anchor_matches_current(a: &SessionAnchor, current: Option<&SessionAnchor>) -> bool {
    match current {
        Some(obs) if obs.mode.is_empty() && obs.namespaces.is_empty() => {
            a.same_primary_identity(obs)
        }
        Some(obs) => a.same_identity(obs),
        None => false,
    }
}

/// Additive `mcp_anchor` block for control tools (omitted when no anchor
/// exists). Returns the report plus whether the current pin matches the
/// anchored identity — using the SAME comparison as the provider gate
/// (`anchor_matches_current`), so a mode/namespace identity change that would
/// refuse provider tools also reads as a mismatch here. `who` is display-only.
fn mcp_anchor_report(
    a: &SessionAnchor,
    who: Option<&locus_core::Whoami>,
    current: Option<&SessionAnchor>,
) -> (Value, bool) {
    let matches = anchor_matches_current(a, current);
    let hint = if matches {
        Value::Null
    } else if who.is_some() {
        json!(format!(
            "global pin changed after this MCP session anchored to `{}`; re-initialize this client to adopt, or `locus enter {}` to restore",
            a.binding_alias, a.binding_alias
        ))
    } else {
        json!(format!(
            "previous pin `{}` vanished; this session stays locked to it",
            a.binding_alias
        ))
    };
    (
        json!({
            "anchored_alias": a.binding_alias,
            "anchored_tenant": a.tenant,
            "anchored_binding_id": a.binding_id,
            "anchored_session_id": a.session_id,
            "current_alias": who.map(|w| w.binding_alias.clone()),
            "current_tenant": who.map(|w| w.tenant.clone()),
            "match": matches,
            "hint": hint,
        }),
        matches,
    )
}

/// Default HTTP bind when `--http` / `LOCUS_MCP_HTTP=1` without an address.
const DEFAULT_HTTP_ADDR: &str = "127.0.0.1:8742";

/// MCP HTTP session idle TTL. Clients must re-initialize after expiry.
/// Shared with the operator reconcile surface (`locus mcp list`) via locus-core.
const HTTP_SESSION_TTL: Duration = locus_core::http_sessions::DEFAULT_HTTP_SESSION_TTL;
/// Cap concurrent opaque `Mcp-Session-Id` entries (memory + on-disk resume map).
const HTTP_SESSION_MAX: usize = 256;

/// Max HTTP request body accepted pre-auth (413 above this) — prevents a
/// trivial OOM DoS via a huge Content-Length before the token check runs.
/// Shared by the stdio transport: [`read_message`] refuses Content-Length
/// frames above this before allocating (the parent is a trusted channel
/// today, but the cap costs nothing and fails closed on a corrupt frame).
const HTTP_MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
/// Max total bytes for the request line + headers (431 above this).
const HTTP_MAX_HEADER_BYTES: usize = 32 * 1024;
/// Max number of header fields (431 above this).
const HTTP_MAX_HEADER_COUNT: usize = 128;

/// Serialized JSON-RPC body size (bytes) above which SSE prefers multi-message
/// (progress / progressive text chunks + final complete response).
const DEFAULT_SSE_MULTI_THRESHOLD: usize = 4096;
/// Progressive `locus.sse.chunk` text slice size when multi-message SSE is used.
const DEFAULT_SSE_CHUNK_BYTES: usize = 2048;
/// Default tick interval for GET `/mcp/sse` hub heartbeats.
const DEFAULT_SSE_SESSION_INTERVAL: Duration = Duration::from_secs(5);

/// Wire framing chosen per message so mixed clients stay happy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framing {
    /// `Content-Length: N\r\n\r\n{body}` (MCP stdio transport).
    ContentLength,
    /// Single JSON object terminated by `\n`.
    Ndjson,
}

#[derive(Debug, Clone)]
struct RunMode {
    /// When set, serve HTTP JSON-RPC instead of stdio.
    http_addr: Option<SocketAddr>,
    /// Explicit multi-tenant opt-in (HTTP only; stdio + MT is a parse error).
    multi_tenant: bool,
    swarm: Option<PathBuf>,
    peers: Option<PathBuf>,
    routes: route::Routes,
}

pub fn main_entry() {
    if route::is_upstream_child() {
        eprintln!(
            "locus-mcp: refusing recursive multiplexor launch from an upstream worker: \
             a provider child cannot start `locus-mcp`; remove `locus-mcp`/`locus mcp` from \
             that binding's `[binding.providers.upstream]` command (inspect with `locus binding show <alias>`) \
             and start the multiplexor once from your MCP client config"
        );
        std::process::exit(1);
    }
    if let Some(result) = locus_core::run_authority_anchor_server_if_requested() {
        if let Err(error) = result {
            eprintln!("authority anchor error: {error}");
            std::process::exit(1);
        }
        return;
    }
    let debug = std::env::args().skip(1).any(|a| a == "--debug");
    if debug {
        std::env::set_var("RUST_LIB_BACKTRACE", "1");
    }
    // MCP servers must not pollute stdout with logs (stdio mode).
    if let Err(e) = run() {
        if debug {
            eprintln!("locus-mcp error: {e:?}");
        } else {
            eprintln!("locus-mcp error: {e:#}");
        }
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let mode = parse_run_mode(std::env::args().skip(1))?;
    if let Some(path) = &mode.peers {
        store()?.require_local_control("serve peers")?;
        peers::configure(path)?;
    }
    if let Some(path) = &mode.swarm {
        let graph = locus_core::SwarmGraph::load(path)?;
        store()?.require_local_control("serve swarm")?;
        SWARM_BROKER
            .set(SwarmBroker::new(graph))
            .map_err(|_| anyhow::anyhow!("swarm broker already initialized"))?;
    }
    ROUTES
        .set(mode.routes)
        .map_err(|_| anyhow::anyhow!("MCP routes were already configured"))?;
    if mode.multi_tenant {
        // Multi-tenant validation authenticates EVERY tenant's sealed session
        // per request; executor capabilities are single-session, so the
        // documented MT launch requirement is the operator control capability
        // in the server env (validation_auth's control fallback). Fail closed
        // when absent — every provider validation will refuse.
        MULTI_TENANT.store(true, Ordering::SeqCst);
        // The singleton worker manager serves EVERY grant concurrently in MT
        // mode: disable single-tenant focus-teardown semantics so tenant A's
        // tools/call can never kill tenant B's live workers.
        worker_manager()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_multi_session(true);
        if std::env::var(locus_core::CONTROL_CAPABILITY_ENV)
            .map(|v| v.trim().is_empty())
            .unwrap_or(true)
        {
            eprintln!(
                "locus-mcp: warning — multi-tenant mode without {} in the environment: \
                 tenant session validation will fail closed for every grant",
                locus_core::CONTROL_CAPABILITY_ENV
            );
        }
    } else {
        // Single-tenant agent-facing transports narrow to executor-only
        // validation authority (unchanged legacy behavior).
        locus_core::restrict_validation_to_executor();
    }
    // An orphaned server keeps serving the pinned identity — stdin EOF alone
    // cannot end a launch whose stdin outlives the launcher (inherited stdio,
    // HTTP transport). Anchor lifetime on the parent process instead.
    lifecycle::arm_parent_watchdog();
    match mode.http_addr {
        Some(addr) => run_http(addr),
        None => run_stdio(),
    }
}

/// Parse CLI + env for transport selection.
///
/// ```text
/// locus-mcp                         # stdio (default)
/// locus-mcp --http                  # 127.0.0.1:8742
/// locus-mcp --http 127.0.0.1:9000
/// LOCUS_MCP_HTTP=1 locus-mcp        # same as --http
/// LOCUS_MCP_HTTP_ADDR=127.0.0.1:9…  # address when HTTP enabled via env
/// ```
fn parse_run_mode(args: impl IntoIterator<Item = String>) -> Result<RunMode> {
    let args: Vec<String> = args.into_iter().collect();
    let mut http_flag = false;
    let mut http_arg: Option<String> = None;
    let mut multi_tenant_flag = false;
    let mut swarm = None;
    let mut peers = None;
    let mut routes = route::Routes::default();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "--peers" => {
                if peers.is_some() {
                    bail!(
                        "--peers may only be supplied once: pass a single manifest file with \
                         `locus-mcp --http --multi-tenant --peers <engines.json>`"
                    );
                }
                let path = args.get(i + 1).filter(|p| !p.starts_with('-')).context(
                    "--peers requires an engine manifest path: pass the file path, e.g. \
                         `locus-mcp --http --multi-tenant --peers <engines.json>`",
                )?;
                peers = Some(PathBuf::from(path));
                i += 1;
            }
            "--swarm" => {
                if swarm.is_some() {
                    bail!(
                        "--swarm may only be supplied once: pass a single graph file with \
                         `locus-mcp --http --multi-tenant --swarm <graph.json>`"
                    );
                }
                let path = args.get(i + 1).filter(|p| !p.starts_with('-')).context(
                    "--swarm requires a graph manifest path: pass the file path, e.g. \
                         `locus-mcp --http --multi-tenant --swarm <graph.json>`",
                )?;
                swarm = Some(PathBuf::from(path));
                i += 1;
            }
            "--route" => {
                i += 1;
                let provider = args.get(i).context(
                    "--route requires a provider name: pass a bound provider, e.g. \
                     `locus-mcp --route github` (check names with `locus binding list`)",
                )?;
                routes.insert(provider)?;
            }
            "--multi-tenant" => {
                multi_tenant_flag = true;
            }
            "--debug" => {}
            "--http" | "-H" => {
                http_flag = true;
                if let Some(next) = args.get(i + 1) {
                    if !next.starts_with('-') && next.contains(':') {
                        http_arg = Some(next.clone());
                        i += 1;
                    }
                }
            }
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            "--version" | "-V" => {
                // Not a protocol session: the process exits before serving.
                println!("locus-mcp {VERSION}");
                std::process::exit(0);
            }
            other if other.starts_with("--http=") => {
                http_flag = true;
                http_arg = Some(other.trim_start_matches("--http=").to_string());
            }
            other if other.starts_with("--route=") => {
                routes.insert(&other["--route=".len()..])?;
            }
            other => {
                bail!(
                    "unknown argument '{other}': not a `locus-mcp` option — \
                     run `locus-mcp --help` to see supported flags"
                );
            }
        }
        i += 1;
    }

    let env_http = locus_core::env_truthy("LOCUS_MCP_HTTP");
    let multi_tenant = multi_tenant_flag || locus_core::env_truthy("LOCUS_MCP_MULTI_TENANT");
    if peers.is_some() && (!multi_tenant || (!http_flag && !env_http)) {
        bail!(
            "--peers requires --http and --multi-tenant: peer relay only runs on the multi-tenant HTTP transport — \
             run `locus-mcp --http --multi-tenant --peers <engines.json>`"
        );
    }
    if swarm.is_some() && (!multi_tenant || (!http_flag && !env_http)) {
        bail!(
            "--swarm requires --http and --multi-tenant: swarm graph routing only runs on the multi-tenant HTTP transport — \
             run `locus-mcp --http --multi-tenant --swarm <graph.json>`"
        );
    }
    if multi_tenant && routes.is_enabled() {
        bail!(
            "--route cannot be combined with --multi-tenant: --route narrows providers on a single pinned binding — \
             drop `--route` for multi-tenant HTTP or drop `--multi-tenant` for single-pin routing"
        );
    }
    if !http_flag && !env_http {
        if multi_tenant {
            // Fail closed: multi-tenant is meaningless without per-request
            // tenant tokens, which only the HTTP transport carries.
            bail!(
                "--multi-tenant requires --http: stdio has no per-request tenant token header — \
                 run `locus-mcp --http --multi-tenant` (mint grants with `locus mcp mint -b <alias>`)"
            );
        }
        return Ok(RunMode {
            http_addr: None,
            multi_tenant: false,
            swarm: None,
            peers: None,
            routes,
        });
    }

    let addr_str = http_arg
        .or_else(|| std::env::var("LOCUS_MCP_HTTP_ADDR").ok())
        .unwrap_or_else(|| DEFAULT_HTTP_ADDR.to_string());
    let addr: SocketAddr = addr_str
        .parse()
        .with_context(|| format!("invalid HTTP bind address: {addr_str}"))?;
    if peers.is_some() {
        peers::validate_bind(addr)?;
    }
    Ok(RunMode {
        http_addr: Some(addr),
        multi_tenant,
        swarm,
        peers,
        routes,
    })
}

fn print_help() {
    eprintln!(
        "locus-mcp {VERSION} — MCP multiplexor (pin-scoped tools)\n\n\
         Usage:\n\
           locus-mcp                 stdio MCP (Claude Code / Cursor default)\n\
           locus-mcp --route PROVIDER  only selected pinned upstreams (repeatable; needs supervision)\n\
           locus-mcp --http [ADDR]   Streamable-HTTP-lite on ADDR (default {DEFAULT_HTTP_ADDR})\n\
           locus-mcp --http --multi-tenant   per-request tenant routing via\n\
                                     X-Locus-Tenant-Token (mint: `locus mcp mint`)\n\
           locus-mcp --http --multi-tenant --swarm GRAPH.json   graph-node tool grants\n\
           locus-mcp --http --multi-tenant --peers ENGINES.json   local peer relay\n\
           locus-mcp --debug         include full error chain and stack backtrace on stderr\n\
           locus-mcp --version       print the version and exit\n\n\
         HTTP endpoints:\n\
           GET  /health              unauthenticated liveness\n\
           GET  /mcp                 capabilities + tool names (token; values-free)\n\
           GET  /mcp/sse             session_ok SSE ticks (token; hub heartbeat)\n\
           POST /mcp                 JSON-RPC 2.0 (token; Accept: application/json\n\
                                     and/or text/event-stream; mints/binds Mcp-Session-Id;\n\
                                     multi-event SSE for large tools/call)\n\
           DELETE /mcp               terminate Mcp-Session-Id (token)\n\n\
         Env:\n\
           LOCUS_MCP_HTTP=1            enable HTTP (same as --http)\n\
           LOCUS_MCP_HTTP_ADDR         bind address when HTTP enabled\n\
           LOCUS_MCP_HTTP_TOKEN        required bearer/token for HTTP auth\n\
           LOCUS_MCP_HTTP_ALLOW_REMOTE=1  allow non-loopback bind (default: loopback only)\n\
           LOCUS_MCP_SSE_MULTI_BYTES   multi-message SSE threshold (default 4096)\n\
           LOCUS_MCP_SSE_CHUNK_BYTES   progressive text chunk size (default 2048)\n\
           LOCUS_MCP_SSE_INTERVAL      GET /mcp/sse tick interval (default 5s)\n\
           LOCUS_HOME                  store root (pin + bindings + http-sessions)\n\
           LOCUS_MCP_SESSION_DIR       override HTTP Mcp-Session-Id disk map\n\
                                       (default: $LOCUS_HOME/http-sessions)\n\
           LOCUS_WORKER_IDLE_SECS      optional idle teardown for upstream workers\n\
           LOCUS_WORKER_SANDBOX=1      require supported OS isolation or fail closed\n\
           LOCUS_WORKER_SANDBOX_NO_NETWORK=1  opt-in deny network (bwrap/Seatbelt)\n"
    );
}

fn run_stdio() -> Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut seen_content_length = false;

    loop {
        let Some((parsed, framing)) = read_frame(&mut reader)? else {
            break; // EOF
        };
        seen_content_length |= framing == Framing::ContentLength;

        let (response, framing) = match parsed {
            Ok(msg) => (dispatch_rpc(&msg, &RequestScope::process()), framing),
            // JSON-RPC 2.0: an unparseable message gets a Parse error with a
            // null id (the id cannot be known), never silence.
            Err(e) => (
                Some(parse_error_response(&e)),
                parse_error_framing(seen_content_length, framing),
            ),
        };
        if let Some(response) = response {
            write_message(&mut stdout, &response, framing)?;
        }
    }
    Ok(())
}

/// Framing for a Parse error reply. Once the client has spoken
/// Content-Length, stray bytes (e.g. the tail left by a too-short
/// Content-Length) read back as an NDJSON line must still be answered with a
/// Content-Length frame: a bare JSON line would land in the client's header
/// parser and desync every later response.
fn parse_error_framing(seen_content_length: bool, frame: Framing) -> Framing {
    if seen_content_length {
        Framing::ContentLength
    } else {
        frame
    }
}

/// Dispatch one JSON-RPC request/notification.
/// Returns `None` for notifications (no response).
fn dispatch_rpc(msg: &Value, scope: &RequestScope) -> Option<Value> {
    // A JSON-RPC batch (array) or any non-object used to fall through as a
    // "notification" and get no reply at all, leaving the client waiting
    // forever. Batching was removed from MCP in 2025-06-18; answer with an
    // explicit Invalid Request instead of silence.
    if !msg.is_object() {
        let message = if msg.is_array() {
            "invalid request: JSON-RPC batches are not supported; send one message per frame"
        } else {
            "invalid request: expected a JSON-RPC object"
        };
        return Some(json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": rpc_error(-32600, message.into()),
        }));
    }
    // A response to a server-initiated request (no method, has result/error).
    // locus-mcp sends no requests, so there is nothing to correlate; never
    // answer a response with "method not found".
    if msg.get("method").is_none() && (msg.get("result").is_some() || msg.get("error").is_some()) {
        return None;
    }
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(json!({}));

    if id.is_none() {
        handle_notification(method, &params);
        return None;
    }

    let swarm = SWARM_BROKER.get().is_some();
    let result = match method {
        "initialize" => {
            let mut result = handle_initialize(&params, scope);
            match peers::initialize(&params, scope) {
                Ok(Some(peer)) => {
                    result["_meta"] = json!({"locus_peer": peer});
                    Ok(result)
                }
                Ok(None) => Ok(result),
                Err(()) => Err(rpc_error(-32602, "peer registration refused".into())),
            }
        }
        "ping" => Ok(json!({})),
        "tools/list" => handle_tools_list(scope),
        "tools/call" => handle_tools_call(&params, scope),
        // Swarm grants name tools only. Do not expose alternate context
        // surfaces that bypass those explicit per-agent grants.
        "resources/list" if swarm => Ok(json!({"resources": []})),
        "prompts/list" if swarm => Ok(json!({"prompts": []})),
        "resources/read" | "prompts/get" if swarm => {
            Err(rpc_error(-32601, "method unavailable in swarm mode".into()))
        }
        "resources/list" => handle_resources_list(scope),
        "resources/read" => handle_resources_read(&params, scope),
        "prompts/list" => handle_prompts_list(scope),
        "prompts/get" => handle_prompts_get(&params, scope),
        other => Err(rpc_error(-32601, format!("method not found: {other}"))),
    };

    Some(match result {
        Ok(r) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": r,
        }),
        Err(err) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": err,
        }),
    })
}

// ─── HTTP transport (Streamable-HTTP-lite: POST /mcp + GET /mcp[/sse] + /health) ──

/// How the client wants the MCP response encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HttpResponseMode {
    /// Single JSON object (`Content-Type: application/json`) — default / preferred.
    Json,
    /// SSE stream (`text/event-stream`): single event, or multi-message when the
    /// JSON-RPC body is large / `tools/call` exceeds the multi threshold.
    Sse,
}

/// Values-free pin summary for optional HTTP session disk annotation.
fn current_http_session_pin_summary() -> Option<HttpSessionPinSummary> {
    let s = store().ok()?;
    let w = s.whoami().ok()?;
    Some(HttpSessionPinSummary {
        binding_alias: Some(w.binding_alias),
        tenant: Some(w.tenant),
        mode: Some(w.mode),
        seal_ok: Some(w.seal_ok),
    })
}

fn http_session_map() -> &'static Mutex<HttpSessionMap> {
    static MAP: OnceLock<Mutex<HttpSessionMap>> = OnceLock::new();
    MAP.get_or_init(|| {
        // HARD partition: multi-tenant records live under http-sessions-mt/
        // so a single-tenant binary can never resume tenant-bound records
        // (unknown id → 404 fail closed) and vice versa.
        type PinSummaryFn = fn() -> Option<HttpSessionPinSummary>;
        let (dir, pin_fn): (_, Option<PinSummaryFn>) = if multi_tenant() {
            (resolve_http_session_dir_mt(), None)
        } else {
            (
                resolve_http_session_dir(),
                Some(current_http_session_pin_summary as PinSummaryFn),
            )
        };
        Mutex::new(
            HttpSessionMap::new(HTTP_SESSION_TTL, HTTP_SESSION_MAX)
                .with_persist_dir(dir)
                .with_pin_summary_fn(pin_fn),
        )
    })
}

/// Per-grant HTTP session cap (`LOCUS_MCP_SESSIONS_PER_GRANT`, default 8) so
/// one tenant cannot starve the global HTTP_SESSION_MAX.
fn sessions_per_grant() -> usize {
    std::env::var("LOCUS_MCP_SESSIONS_PER_GRANT")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|n: &usize| *n > 0)
        .unwrap_or(8)
}

/// Resolve `Mcp-Session-Id` for an authenticated MCP HTTP request.
///
/// - Missing header + `mint_if_missing` → mint (initialize / first POST path).
/// - Present valid → touch idle TTL and reuse.
/// - Present unknown/expired → fail closed (`Unknown`).
/// - Present empty → `Invalid`.
fn resolve_mcp_http_session(
    map: &mut HttpSessionMap,
    headers: &[(String, String)],
    mint_if_missing: bool,
) -> Result<Option<String>, HttpSessionError> {
    match header_value(headers, "mcp-session-id").map(str::trim) {
        Some("") => Err(HttpSessionError::Invalid),
        Some(id) => {
            if map.touch(id) {
                Ok(Some(id.to_string()))
            } else {
                Err(HttpSessionError::Unknown)
            }
        }
        None if mint_if_missing => map.mint().map(Some),
        None => Ok(None),
    }
}

fn session_error_body(err: &HttpSessionError) -> (u16, Value) {
    match err {
        HttpSessionError::Unknown => (
            404,
            json!({
                "error": "unknown_session",
                "hint": "Mcp-Session-Id not found or expired; POST initialize without the header to mint a new session",
            }),
        ),
        HttpSessionError::Invalid => (
            400,
            json!({
                "error": "invalid_session",
                "hint": "Mcp-Session-Id must be a non-empty opaque id",
            }),
        ),
        HttpSessionError::Capacity => (
            503,
            json!({
                "error": "session_capacity",
                "hint": "Too many concurrent MCP HTTP sessions; retry later or DELETE /mcp with an idle Mcp-Session-Id",
            }),
        ),
    }
}

/// Bind/auth refusals for HTTP mode, checked before any socket opens.
/// Returns the trimmed shared token. `0.0.0.0` and every other non-loopback
/// address take the same refusal; the token value never appears in an error.
fn http_preflight(addr: SocketAddr, allow_remote: bool, raw_token: &str) -> Result<String> {
    if !locus_core::loopback::is_exact_loopback_ip(addr.ip()) && !allow_remote {
        bail!(
            "refusing non-loopback bind {addr}: HTTP mode listens on loopback only by default; \
             use `locus-mcp --http 127.0.0.1:{port}`, or opt in with \
             `LOCUS_MCP_HTTP_ALLOW_REMOTE=1` if you have a firewall or TLS proxy in front",
            port = addr.port()
        );
    }
    let token = raw_token.trim();
    if token.is_empty() {
        bail!(
            "LOCUS_MCP_HTTP_TOKEN is not set: HTTP mode refuses to start without a shared \
             secret; run `export LOCUS_MCP_HTTP_TOKEN=\"$(openssl rand -hex 32)\"` and \
             retry, then send it as `Authorization: Bearer <token>`"
        );
    }
    Ok(token.to_string())
}

fn format_http_bind_error(addr: SocketAddr, err: &io::Error) -> String {
    match err.kind() {
        io::ErrorKind::AddrInUse => format!(
            "cannot bind HTTP MCP server on {addr}: port {} is already in use by another process — \
             stop the existing listener or pick another address with `locus-mcp --http 127.0.0.1:<port>`",
            addr.port()
        ),
        io::ErrorKind::PermissionDenied => format!(
            "cannot bind HTTP MCP server on {addr}: permission denied binding port {} — \
             pick an unprivileged port (>= 1024), e.g. `locus-mcp --http {DEFAULT_HTTP_ADDR}`",
            addr.port()
        ),
        _ => format!(
            "cannot bind HTTP MCP server on {addr}: {err} — \
             pick another address with `locus-mcp --http 127.0.0.1:<port>`"
        ),
    }
}

fn run_http(addr: SocketAddr) -> Result<()> {
    if peers::enabled() {
        peers::validate_bind(addr)?;
    }
    let token = http_preflight(
        addr,
        locus_core::env_truthy("LOCUS_MCP_HTTP_ALLOW_REMOTE"),
        &std::env::var("LOCUS_MCP_HTTP_TOKEN").unwrap_or_default(),
    )?;

    let listener = TcpListener::bind(addr)
        .map_err(|err| anyhow::anyhow!("{}", format_http_bind_error(addr, &err)))?;
    eprintln!(
        "locus-mcp: HTTP listening on http://{addr}  (GET|POST|DELETE /mcp, GET /mcp/sse, GET /health)  token auth + Mcp-Session-Id"
    );

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let token = token.clone();
                // Detach per connection so health checks aren't blocked by tools/call.
                thread::spawn(move || {
                    if let Err(e) = handle_http_connection(stream, &token) {
                        eprintln!("locus-mcp http: {e:#}");
                    }
                });
            }
            Err(e) => eprintln!("locus-mcp http accept: {e}"),
        }
    }
    Ok(())
}

fn handle_http_connection(mut stream: TcpStream, expected_token: &str) -> Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let mut reader = io::BufReader::new(stream.try_clone().context("clone stream")?);
    // Size caps run pre-auth and fail closed with an explicit HTTP status
    // (never an unbounded allocation or a silently dropped connection).
    let (method, path, headers, body) = match read_http_request(&mut reader) {
        Ok(req) => req,
        Err(HttpReadError::PayloadTooLarge { content_length }) => {
            let body = json!({
                "error": "payload_too_large",
                "hint": format!(
                    "Content-Length {content_length} exceeds max {HTTP_MAX_BODY_BYTES} bytes"
                ),
            });
            return write_http_json(&mut stream, 413, &body, None);
        }
        Err(HttpReadError::HeadersTooLarge) => {
            let body = json!({
                "error": "request_header_fields_too_large",
                "hint": format!(
                    "headers exceed {HTTP_MAX_HEADER_COUNT} fields / {HTTP_MAX_HEADER_BYTES} bytes"
                ),
            });
            return write_http_json(&mut stream, 431, &body, None);
        }
        Err(HttpReadError::Fatal(e)) => return Err(e),
    };

    let path_only = path.split('?').next().unwrap_or(path.as_str());
    let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
    let accept_caps = http_accept_caps(&headers);
    let response_mode = http_response_mode_from_caps(accept_caps);
    let is_mcp_path = path_only == "/mcp" || path_only == "/mcp/" || path_only == "/jsonrpc";

    // Health is unauthenticated so orchestrators can probe liveness without the token.
    if method.eq_ignore_ascii_case("GET")
        && (path_only == "/health" || path_only == "/healthz" || path_only == "/")
    {
        let body = json!({
            "ok": true,
            "service": "locus-mcp",
            "version": VERSION,
            "transport": "streamable-http-lite",
            "endpoints": {
                "health": "GET /health",
                "capabilities": "GET /mcp (token)",
                "session_sse": "GET /mcp/sse (token)",
                "rpc": "POST /mcp (token, JSON-RPC 2.0)",
                "session": "Mcp-Session-Id header (minted on initialize)"
            },
        });
        return write_http_json(&mut stream, 200, &body, None);
    }

    // CORS preflight is credential-less by spec (browsers strip Authorization
    // and custom headers on OPTIONS), so answer it BEFORE the token gates.
    // Static allow-lists only — no state is read or written here.
    if method.eq_ignore_ascii_case("OPTIONS") {
        return write_http_response(
            &mut stream,
            204,
            "text/plain",
            b"",
            Some(vec![
                ("Access-Control-Allow-Origin", "*"),
                (
                    "Access-Control-Allow-Headers",
                    "Authorization, Content-Type, Accept, X-Locus-Token, X-Locus-Tenant-Token, Mcp-Session-Id",
                ),
                (
                    "Access-Control-Expose-Headers",
                    "Mcp-Session-Id, X-Locus-Streamable",
                ),
                ("Access-Control-Allow-Methods", "GET, POST, DELETE, OPTIONS"),
            ]),
        );
    }

    if !http_token_ok(&headers, expected_token) {
        let body = json!({
            "error": "unauthorized",
            "hint": "set Authorization: Bearer <LOCUS_MCP_HTTP_TOKEN> or X-Locus-Token header",
        });
        return write_http_json(&mut stream, 401, &body, Some("unauthorized"));
    }

    // Multi-tenant: EVERY /mcp surface additionally requires a verified
    // per-tenant grant token (layered on the unchanged server token above).
    // Possession of an Mcp-Session-Id alone is never authority.
    let is_sse_path = path_only == "/mcp/sse" || path_only == "/mcp/sse/";
    let tenant_ctx: Option<TenantCtx> = if multi_tenant() && (is_mcp_path || is_sse_path) {
        let s = match store() {
            Ok(s) => s,
            Err(_) => {
                let body = json!({ "error": "store_unavailable" });
                return write_http_json(&mut stream, 500, &body, None);
            }
        };
        // Lazy TTL reconcile: every authenticated MT request purges expired
        // sessions AND tears down workers for grants whose last session died
        // by idle timeout (a vanished client must not leave credential-
        // bearing worker processes alive until restart).
        reconcile_expired_tenant_sessions();
        match resolve_tenant_grant(&s, &headers) {
            Ok(t) => Some(t),
            Err(err) => {
                match &err {
                    // Expired (MAC-verified) and definitively dead (revoked /
                    // deleted) grants both sweep: drop the grant's HTTP
                    // sessions and tear down its credential-bearing workers.
                    GrantAuthError::Expired { grant_id, .. }
                    | GrantAuthError::DeadGrant { grant_id } => {
                        sweep_dead_grant_sessions(grant_id);
                    }
                    GrantAuthError::Invalid => {}
                }
                return write_http_json(&mut stream, err.status(), &err.body(), None);
            }
        }
    } else {
        None
    };

    // Reject Accept that cannot receive either JSON or SSE (streamable clients list both).
    // GET /mcp/sse is SSE-only — require event-stream (or */* / missing).
    if path_only == "/mcp/sse" || path_only == "/mcp/sse/" {
        if let Some(accept) = header_value(&headers, "accept") {
            let lower = accept.to_ascii_lowercase();
            if !lower.trim().is_empty()
                && !lower.contains("*/*")
                && !lower.contains("text/event-stream")
            {
                let body = json!({
                    "error": "not_acceptable",
                    "hint": "GET /mcp/sse requires Accept: text/event-stream",
                });
                return write_http_json(&mut stream, 406, &body, None);
            }
        }
    } else if let Some(accept) = header_value(&headers, "accept") {
        if !http_accept_allows_mcp(accept) {
            let body = json!({
                "error": "not_acceptable",
                "hint": "Accept must allow application/json and/or text/event-stream (MCP streamable HTTP)",
            });
            return write_http_json(&mut stream, 406, &body, None);
        }
    }

    if method.eq_ignore_ascii_case("GET") && is_sse_path {
        return handle_mcp_sse_session_stream(&mut stream, query, tenant_ctx.as_ref());
    }

    if method.eq_ignore_ascii_case("GET") && is_mcp_path {
        // Capabilities probe: session optional. Unknown id fails closed.
        // MT: ownership is verified BEFORE any TTL touch — a cross-tenant
        // probe must never refresh the victim session's idle timer.
        let session_id = if let Some(t) = tenant_ctx.as_ref() {
            match header_value(&headers, "mcp-session-id").map(str::trim) {
                Some("") => {
                    let (status, body) = session_error_body(&HttpSessionError::Invalid);
                    return write_http_json(&mut stream, status, &body, None);
                }
                Some(id) => {
                    if let Some((status, body)) = verify_session_tenant(id, t) {
                        return write_http_json(&mut stream, status, &body, None);
                    }
                    Some(id.to_string())
                }
                None => None,
            }
        } else {
            let mut map = http_session_map().lock().unwrap_or_else(|e| e.into_inner());
            match resolve_mcp_http_session(&mut map, &headers, false) {
                Ok(id) => id,
                Err(err) => {
                    let (status, body) = session_error_body(&err);
                    return write_http_json(&mut stream, status, &body, None);
                }
            }
        };
        // Auth'd capabilities probe — tool *names* only, never secret values.
        // Read-only anchor report when an Mcp-Session-Id was presented.
        let anchor_scope = match session_id.as_deref() {
            Some(id) => AnchorScope::Http(id.to_string()),
            None => AnchorScope::None,
        };
        let caps = http_mcp_capabilities(&RequestScope {
            anchor: anchor_scope,
            tenant: tenant_ctx.clone(),
        });
        return write_http_mcp_body(
            &mut stream,
            200,
            &caps,
            response_mode,
            session_id.as_deref(),
            None,
        );
    }

    if method.eq_ignore_ascii_case("DELETE") && is_mcp_path {
        // Explicit session teardown (MCP streamable HTTP).
        let provided = header_value(&headers, "mcp-session-id").map(str::trim);
        match provided {
            None | Some("") => {
                let body = json!({
                    "error": "invalid_session",
                    "hint": "DELETE /mcp requires a non-empty Mcp-Session-Id header",
                });
                return write_http_json(&mut stream, 400, &body, None);
            }
            Some(id) => {
                // MT: only the owning tenant may terminate its session.
                if let Some(t) = tenant_ctx.as_ref() {
                    if let Some((status, body)) = verify_session_tenant(id, t) {
                        return write_http_json(&mut stream, status, &body, None);
                    }
                }
                let removed = {
                    let mut map = http_session_map().lock().unwrap_or_else(|e| e.into_inner());
                    map.remove(id)
                };
                if removed {
                    peers::remove(id);
                    if let Some(t) = tenant_ctx.as_ref() {
                        maybe_teardown_grant_workers(t);
                    }
                    return write_http_response(&mut stream, 204, "text/plain", b"", None);
                }
                let (status, body) = session_error_body(&HttpSessionError::Unknown);
                return write_http_json(&mut stream, status, &body, None);
            }
        }
    }

    if method.eq_ignore_ascii_case("POST") && is_mcp_path {
        // Content-Type: prefer application/json; allow missing (legacy CI) and
        // application/*+json. Reject clearly wrong types fail-closed.
        if let Some(ct) = header_value(&headers, "content-type") {
            if !http_content_type_ok(ct) {
                let body = json!({
                    "error": "unsupported_media_type",
                    "hint": "Content-Type must be application/json (or application/*+json)",
                });
                return write_http_json(&mut stream, 415, &body, None);
            }
        }

        // Parse JSON-RPC before any session work: garbage must not mint or
        // persist session state (capacity wedge), and parse failures get an
        // explicit 400 instead of a dropped connection.
        let msg: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => {
                return write_http_json(&mut stream, 400, &parse_error_response(&e), None);
            }
        };
        let rpc_method = msg.get("method").and_then(|m| m.as_str());

        // Bind an existing Mcp-Session-Id when the header is present; mint only
        // on initialize so arbitrary POSTs cannot exhaust session capacity.
        // MT: every session is grant-bound; stateless POSTs are refused.
        let session_id = if let Some(t) = tenant_ctx.as_ref() {
            match header_value(&headers, "mcp-session-id").map(str::trim) {
                Some("") => {
                    let (status, body) = session_error_body(&HttpSessionError::Invalid);
                    return write_http_json(&mut stream, status, &body, None);
                }
                Some(id) => {
                    // Ownership BEFORE any TTL mutation: verify_session_tenant
                    // touches only after the grant match, so a cross-tenant
                    // probe (403) can never keep the victim session alive.
                    // Unknown ids still 404 exactly as before.
                    if let Some((status, body)) = verify_session_tenant(id, t) {
                        return write_http_json(&mut stream, status, &body, None);
                    }
                    Some(id.to_string())
                }
                None if rpc_method == Some("initialize") => match mint_tenant_http_session(t) {
                    Ok(id) => Some(id),
                    Err((status, body)) => {
                        return write_http_json(&mut stream, status, &body, None);
                    }
                },
                None => {
                    // NO ambient fallthrough: tenantless / stateless provider
                    // POSTs never reach dispatch in multi-tenant mode.
                    let body = json!({
                        "error": "session_required",
                        "hint": "multi-tenant mode requires an Mcp-Session-Id (POST initialize with your tenant token first)",
                    });
                    return write_http_json(&mut stream, 400, &body, None);
                }
            }
        } else {
            let mut map = http_session_map().lock().unwrap_or_else(|e| e.into_inner());
            let mint_if_missing = rpc_method == Some("initialize");
            match resolve_mcp_http_session(&mut map, &headers, mint_if_missing) {
                Ok(id) => id,
                Err(err) => {
                    let (status, body) = session_error_body(&err);
                    return write_http_json(&mut stream, status, &body, None);
                }
            }
        };

        // Optional strictness: refuse sessionless provider tools/call outright
        // (default off — stateless CI POSTs keep working, protected by the
        // shared process-level anchor below; conforming streamable-HTTP
        // clients always carry the header).
        if session_id.is_none()
            && rpc_method == Some("tools/call")
            && locus_core::env_truthy("LOCUS_MCP_HTTP_REQUIRE_SESSION")
        {
            let tool = msg
                .get("params")
                .and_then(|p| p.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or("");
            if !tool.starts_with("locus_") {
                let body = json!({
                    "error": "session_required",
                    "hint": "LOCUS_MCP_HTTP_REQUIRE_SESSION=1: provider tools/call requires an Mcp-Session-Id (POST initialize first)",
                });
                return write_http_json(&mut stream, 400, &body, None);
            }
        }

        // Stateless POSTs (no Mcp-Session-Id, non-initialize) share the
        // process-level anchor: provider tools/call stays pin-swap protected
        // (fail closed) without breaking legacy stateless clients — the same
        // decide() machinery, one anchor per server process (stdio parity).
        let anchor_scope = match session_id.as_deref() {
            Some(id) => AnchorScope::Http(id.to_string()),
            None => AnchorScope::Process,
        };
        // A fresh initialize without the header (stateless client) is the
        // adoption path for the shared process anchor too — mirrors stdio,
        // where initialize re-anchors the process. Session-bound initializes
        // only reset their own session anchor. Never in MT (tenant anchors
        // are pre-set at mint and write-once).
        if tenant_ctx.is_none()
            && rpc_method == Some("initialize")
            && header_value(&headers, "mcp-session-id").is_none()
        {
            AnchorScope::Process.reset(current_healthy_anchor());
        }
        let request_scope = RequestScope {
            anchor: anchor_scope,
            tenant: tenant_ctx.clone(),
        };
        match dispatch_rpc(&msg, &request_scope) {
            Some(response) => {
                // When Accept lists both JSON and SSE, still upgrade large tools/call
                // to multi-message SSE so hubs get progressive chunks without SSE-only Accept.
                let mode = resolve_post_response_mode(accept_caps, rpc_method, &response);
                write_http_mcp_body(
                    &mut stream,
                    200,
                    &response,
                    mode,
                    session_id.as_deref(),
                    rpc_method,
                )
            }
            None => {
                // Notification — 202 Accepted, empty JSON object (still respect Accept).
                write_http_mcp_body(
                    &mut stream,
                    202,
                    &json!({}),
                    response_mode,
                    session_id.as_deref(),
                    rpc_method,
                )
            }
        }
    } else {
        let body = json!({
            "error": "not_found",
            "hint": "GET /health · GET /mcp (capabilities) · GET /mcp/sse (session ticks) · POST /mcp (JSON-RPC 2.0) · DELETE /mcp (session)",
        });
        write_http_json(&mut stream, 404, &body, None)
    }
}

/// MT cross-check: a presented `Mcp-Session-Id` must be bound to the SAME
/// grant that authenticated this request. Tenantless records (single-tenant /
/// pre-MT) are refused too — fail closed both directions. Audited.
fn verify_session_tenant(id: &str, t: &TenantCtx) -> Option<(u16, Value)> {
    // Read-only lookup FIRST: the idle TTL is refreshed (touch) only after
    // the session's bound grant matched the authenticated grant — a
    // cross-tenant probe must never extend the victim session's lifetime.
    let (known, bound) = {
        let mut map = http_session_map().lock().unwrap_or_else(|e| e.into_inner());
        let known = map.peek_known(id);
        let bound = if known { map.tenant_of(id) } else { None };
        if known && bound.as_ref().is_some_and(|rec| rec.grant_id == t.grant_id) {
            // Ownership proven — now (and only now) refresh the idle TTL.
            let _ = map.touch(id);
        }
        (known, bound)
    };
    if !known {
        // Unknown / expired / deleted id: 404, same as single-tenant.
        return Some(session_error_body(&HttpSessionError::Unknown));
    }
    match bound {
        Some(rec) if rec.grant_id == t.grant_id => None,
        _ => {
            if let Ok(s) = store() {
                let _ = s.audit_deferred(
                    "mcp.tenant_mismatch",
                    &t.binding_alias,
                    Some(json!({
                        "grant_id": t.grant_id,
                        "http_session_id": id,
                    })),
                );
            }
            Some((
                403,
                json!({
                    "error": "tenant_mismatch",
                    "hint": "Mcp-Session-Id is not bound to this tenant grant; POST initialize with your tenant token to mint your own session",
                }),
            ))
        }
    }
}

/// Mint a tenant-bound `Mcp-Session-Id`: grant binding + values-free pin
/// summary + PRE-SET anchor from the grant session's observation — identity
/// is fixed before the first tools/call (zero wrong-account window).
fn mint_tenant_http_session(t: &TenantCtx) -> std::result::Result<String, (u16, Value)> {
    let scope = RequestScope {
        anchor: AnchorScope::None,
        tenant: Some(t.clone()),
    };
    let (session, bindings) = match resolve_scope_session(&scope) {
        Ok(Some(sb)) => sb,
        _ => return Err((401, GrantAuthError::Invalid.body())),
    };
    let obs = anchor::observation(&session, &bindings);
    let pin = Some(HttpSessionPinSummary {
        binding_alias: Some(session.binding_alias.clone()),
        tenant: Some(session.tenant.clone()),
        mode: Some(if session.is_namespaced() {
            "namespaced".into()
        } else {
            "exclusive".into()
        }),
        seal_ok: Some(true),
    });
    let tenant = HttpSessionTenant {
        grant_id: t.grant_id.clone(),
        session_id: t.session_id.clone(),
        binding_alias: t.binding_alias.clone(),
        tenant: t.tenant.clone(),
    };
    let minted = {
        let mut map = http_session_map().lock().unwrap_or_else(|e| e.into_inner());
        map.mint_for_grant(tenant, pin, Some(obs), sessions_per_grant())
    };
    match minted {
        Ok(id) => {
            if let Ok(s) = store() {
                let _ = s.audit_deferred(
                    "mcp.tenant_session_bound",
                    &t.binding_alias,
                    Some(json!({
                        "grant_id": t.grant_id,
                        "http_session_id": id,
                        "session_id": t.session_id,
                    })),
                );
            }
            Ok(id)
        }
        Err(err) => Err(session_error_body(&err)),
    }
}

/// Tear down the grant session's workers once its LAST live HTTP session died
/// (DELETE / TTL purge / grant death). Worker keying is per session_id, so
/// other tenants are untouched.
fn maybe_teardown_grant_workers(t: &TenantCtx) {
    let live = {
        let map = http_session_map().lock().unwrap_or_else(|e| e.into_inner());
        map.live_count_for_grant(&t.grant_id)
    };
    if live == 0 {
        let mut mgr = worker_manager().lock().unwrap_or_else(|e| e.into_inner());
        let _ = mgr.teardown_session(&t.session_id);
    }
}

/// Purge TTL-expired sessions and tear down workers for any grant whose LAST
/// live session died by idle timeout — the documented "TTL purge" teardown
/// trigger. Driven lazily from every authenticated MT request; grants are
/// deduped and only torn down when zero live sessions remain.
fn reconcile_expired_tenant_sessions() {
    let removed = {
        let mut map = http_session_map().lock().unwrap_or_else(|e| e.into_inner());
        map.purge_expired(SystemTime::now())
    };
    if removed.is_empty() {
        return;
    }
    let mut seen: Vec<String> = Vec::new();
    for t in removed {
        if seen.iter().any(|g| g == &t.grant_id) {
            continue;
        }
        seen.push(t.grant_id.clone());
        let ctx = TenantCtx {
            grant_id: t.grant_id,
            session_id: t.session_id,
            binding_alias: t.binding_alias,
            tenant: t.tenant,
        };
        maybe_teardown_grant_workers(&ctx);
    }
}

/// Sweep every HTTP session of a dead (expired/revoked) grant and tear down
/// its workers. Audited as `mcp.grant_expired_swept` when anything dropped.
fn sweep_dead_grant_sessions(grant_id: &str) {
    let removed = {
        let mut map = http_session_map().lock().unwrap_or_else(|e| e.into_inner());
        map.remove_where_tenant(|t| t.grant_id != grant_id)
    };
    if removed.is_empty() {
        return;
    }
    let mut torn_down: Vec<String> = Vec::new();
    for t in &removed {
        if !torn_down.iter().any(|s| s == &t.session_id) {
            let mut mgr = worker_manager().lock().unwrap_or_else(|e| e.into_inner());
            let _ = mgr.teardown_session(&t.session_id);
            torn_down.push(t.session_id.clone());
        }
    }
    if let Ok(s) = store() {
        let _ = s.audit_deferred(
            "mcp.grant_expired_swept",
            removed
                .first()
                .map(|t| t.binding_alias.as_str())
                .unwrap_or("-"),
            Some(json!({
                "grant_id": grant_id,
                "http_sessions_dropped": removed.len(),
            })),
        );
    }
}

/// Values-free multi-tenant GET /mcp body: THIS grant's pin summary and
/// catalog names only — capabilities never aggregate identity across tenants.
fn http_mcp_capabilities_tenant(scope: &RequestScope, t: &TenantCtx) -> Value {
    let (pin, anchor_ok) = match store() {
        Ok(s) => {
            let _ = scope_drift(&s, scope);
            let pin = match scope_whoami(&s, scope) {
                Ok(w) => json!({
                    "pinned": true,
                    "binding_alias": w.binding_alias,
                    "tenant": w.tenant,
                    "mode": w.mode,
                    "frozen": w.frozen,
                    "providers": w.providers.iter().map(|p| json!({
                        "provider": p.provider,
                        "account": p.account,
                    })).collect::<Vec<_>>(),
                }),
                Err(_) => json!({
                    "pinned": false,
                    "hint": "grant unavailable — operator must re-mint (`locus mcp mint`)",
                }),
            };
            let anchor_ok = match scope.anchor.get() {
                Some(a) => {
                    anchor_matches_current(&a, scope_identity_observation(&s, scope).as_ref())
                }
                None => true,
            };
            (pin, anchor_ok)
        }
        Err(_) => (json!({ "pinned": false }), false),
    };
    let tool_names: Vec<String> = match handle_tools_list(scope) {
        Ok(listed) => listed
            .get("tools")
            .and_then(|t| t.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| t.get("name").and_then(|n| n.as_str()).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        Err(_) if SWARM_BROKER.get().is_some() => Vec::new(),
        Err(_) => control_tools(false).into_iter().map(|t| t.name).collect(),
    };
    json!({
        "ok": true,
        "service": "locus-mcp",
        "version": VERSION,
        "mode": if SWARM_BROKER.get().is_some() { "swarm" } else { "multi_tenant" },
        "transport": "streamable-http-lite",
        "protocolVersion": "2024-11-05",
        "capabilities": if SWARM_BROKER.get().is_some() {
            json!({"tools": {"listChanged": true}})
        } else {
            json!({
                "tools": { "listChanged": true },
                "resources": { "subscribe": false, "listChanged": true },
                "prompts": { "listChanged": true }
            })
        },
        "grant_id": t.grant_id,
        "pin": pin,
        "tools": tool_names,
        "anchor_ok": anchor_ok,
    })
}

/// Values-free GET /mcp body: pin summary + tool names + advertised capabilities.
/// `scope` is used for a read-only anchor report only — GET never establishes
/// or resets an anchor.
fn http_mcp_capabilities(scope: &RequestScope) -> Value {
    if let Some(t) = &scope.tenant {
        return http_mcp_capabilities_tenant(scope, t);
    }
    let _ = maybe_mcp_auto_pin();

    let pin = match store() {
        Ok(s) => {
            // One check_pin performs the drift heartbeat and proves the same
            // session + seal + authority + binding whoami() would re-verify.
            let whoami = s.check_pin().ok().flatten().and_then(|p| p.whoami.ok());
            match whoami {
                Some(w) => json!({
                    "pinned": true,
                    "binding_alias": w.binding_alias,
                    "tenant": w.tenant,
                    "mode": w.mode,
                    "frozen": w.frozen,
                    // Provider + account names only — no credential refs or secret values.
                    "providers": w.providers.iter().map(|p| json!({
                        "provider": p.provider,
                        "account": p.account,
                    })).collect::<Vec<_>>(),
                }),
                None => json!({
                    "pinned": false,
                    "hint": "Human must `locus pin <alias>` / `locus enter <alias>` (or CI mint). Agents cannot pin."
                }),
            }
        }
        Err(_) => json!({
            "pinned": false,
            "hint": "Store unavailable under LOCUS_HOME"
        }),
    };

    // Tool *names* only via the same exclusive catalog as tools/list — no schemas,
    // descriptions, or secret-bearing fields. Scope::None keeps this probe
    // read-only with respect to anchors (the global catalog is reported;
    // anchor_ok below carries the per-session verdict).
    let tool_names: Vec<String> = match handle_tools_list(&RequestScope {
        anchor: AnchorScope::None,
        tenant: None,
    }) {
        Ok(listed) => listed
            .get("tools")
            .and_then(|t| t.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| t.get("name").and_then(|n| n.as_str()).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        Err(_) => control_tools(false).into_iter().map(|t| t.name).collect(),
    };

    let mut caps = json!({
        "ok": true,
        "service": "locus-mcp",
        "version": VERSION,
        "transport": "streamable-http-lite",
        "protocolVersion": "2024-11-05",
        "capabilities": {
            "tools": { "listChanged": true },
            "resources": { "subscribe": false, "listChanged": true },
            "prompts": { "listChanged": true }
        },
        "pin": pin,
        "tools": tool_names,
        "endpoints": {
            "health": "GET /health",
            "capabilities": "GET /mcp",
            "session_sse": "GET /mcp/sse",
            "rpc": "POST /mcp",
            "session_delete": "DELETE /mcp"
        },
        "content_types": {
            "request": ["application/json"],
            "response": ["application/json", "text/event-stream"]
        },
        "streamable": {
            "mode": "json-preferred",
            "sse": "multi-message-for-large-tools-call",
            "session_sse": "GET /mcp/sse heartbeats session_ok ticks",
            "multi_threshold_bytes": sse_multi_threshold(),
            "session": {
                "header": "Mcp-Session-Id",
                "ttl_seconds": HTTP_SESSION_TTL.as_secs(),
                "max_sessions": HTTP_SESSION_MAX,
                "mint": "POST initialize without Mcp-Session-Id header",
                "storage": "memory-cache-plus-disk",
                "disk": "$LOCUS_HOME/http-sessions or LOCUS_MCP_SESSION_DIR",
                "disk_fields": "id + timestamps + optional pin summary (never secrets)"
            },
            "note": "Mcp-Session-Id file-backed resume + multi-message SSE for large tools/call landed. Multi-tenant remote multiplexor still open."
        }
    });

    // Values-free per-session anchor verdict — only when an Mcp-Session-Id
    // header was presented (sessionless probes keep the exact legacy shape).
    if matches!(scope.anchor, AnchorScope::Http(_)) {
        match scope.anchor.get() {
            Some(a) => {
                // Same identity comparison as the provider gate — a
                // mode/namespace change must read anchor_ok=false too.
                let anchor_ok = match store().ok() {
                    Some(s) => {
                        anchor_matches_current(&a, current_identity_observation(&s).as_ref())
                    }
                    None => false,
                };
                caps["anchor_ok"] = json!(anchor_ok);
                caps["anchor"] = json!({ "alias": a.binding_alias });
            }
            None => {
                caps["anchor_ok"] = json!(true);
            }
        }
    }
    caps
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Parsed Accept capabilities for streamable MCP responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HttpAcceptCaps {
    json: bool,
    sse: bool,
}

fn http_accept_caps(headers: &[(String, String)]) -> HttpAcceptCaps {
    let Some(accept) = header_value(headers, "accept") else {
        // Missing Accept → JSON legacy clients.
        return HttpAcceptCaps {
            json: true,
            sse: false,
        };
    };
    let lower = accept.to_ascii_lowercase();
    if lower.trim().is_empty() || lower.contains("*/*") {
        return HttpAcceptCaps {
            json: true,
            sse: true,
        };
    }
    HttpAcceptCaps {
        json: lower.contains("application/json"),
        sse: lower.contains("text/event-stream"),
    }
}

/// Streamable HTTP Accept: allow `application/json` and/or `text/event-stream`.
/// Also allows `*/*` and empty (legacy clients).
fn http_accept_allows_mcp(accept: &str) -> bool {
    let lower = accept.to_ascii_lowercase();
    if lower.trim().is_empty() || lower.contains("*/*") {
        return true;
    }
    lower.contains("application/json") || lower.contains("text/event-stream")
}

/// Prefer JSON when the client lists it (or omits Accept). SSE when the client
/// accepts event-stream and does **not** list application/json.
fn http_response_mode_from_caps(caps: HttpAcceptCaps) -> HttpResponseMode {
    if caps.sse && !caps.json {
        HttpResponseMode::Sse
    } else {
        HttpResponseMode::Json
    }
}

/// POST response mode: SSE-only Accept → SSE; both allowed → JSON unless
/// body exceeds multi threshold and SSE is allowed.
fn resolve_post_response_mode(
    caps: HttpAcceptCaps,
    rpc_method: Option<&str>,
    response: &Value,
) -> HttpResponseMode {
    if caps.sse && !caps.json {
        return HttpResponseMode::Sse;
    }
    if caps.sse && should_use_multi_sse(rpc_method, response) {
        return HttpResponseMode::Sse;
    }
    HttpResponseMode::Json
}

fn http_content_type_ok(content_type: &str) -> bool {
    let main = content_type
        .split(';')
        .next()
        .unwrap_or(content_type)
        .trim()
        .to_ascii_lowercase();
    main.is_empty()
        || main == "application/json"
        || main == "application/json-rpc"
        || main.ends_with("+json")
}

/// Accepts `X-Locus-Token` / `X-Locus-MCP-Token`, or `Authorization` with the
/// `Bearer` scheme only. A raw (schemeless) token in `Authorization` was
/// accepted through v0.4.0 as a CI convenience; it is rejected now so proxies
/// and log scrubbers can rely on the header always carrying a scheme.
fn http_token_ok(headers: &[(String, String)], expected: &str) -> bool {
    for (k, v) in headers {
        let k = k.to_ascii_lowercase();
        if (k == "x-locus-token" || k == "x-locus-mcp-token")
            && locus_core::constant_time_eq(v.trim().as_bytes(), expected.as_bytes())
        {
            return true;
        }
        if k == "authorization" {
            let v = v.trim();
            if let Some(rest) = v
                .strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
            {
                if locus_core::constant_time_eq(rest.trim().as_bytes(), expected.as_bytes()) {
                    return true;
                }
            }
        }
    }
    false
}

fn sse_multi_threshold() -> usize {
    std::env::var("LOCUS_MCP_SSE_MULTI_BYTES")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|n: &usize| *n > 0)
        .unwrap_or(DEFAULT_SSE_MULTI_THRESHOLD)
}

fn sse_chunk_bytes() -> usize {
    std::env::var("LOCUS_MCP_SSE_CHUNK_BYTES")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|n: &usize| *n > 0)
        .unwrap_or(DEFAULT_SSE_CHUNK_BYTES)
}

fn sse_session_interval() -> Duration {
    let raw = std::env::var("LOCUS_MCP_SSE_INTERVAL").unwrap_or_default();
    parse_sse_interval(&raw).unwrap_or(DEFAULT_SSE_SESSION_INTERVAL)
}

fn parse_sse_interval(s: &str) -> Option<Duration> {
    let s = s.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    if let Ok(n) = s.parse::<u64>() {
        return Some(Duration::from_secs(n.max(1)));
    }
    if let Some(num) = s.strip_suffix('s') {
        let n: u64 = num.parse().ok()?;
        return Some(Duration::from_secs(n.max(1)));
    }
    if let Some(num) = s.strip_suffix('m') {
        let n: u64 = num.parse().ok()?;
        return Some(Duration::from_secs(n.saturating_mul(60).max(1)));
    }
    None
}

fn query_flag(query: &str, name: &str) -> bool {
    for part in query.split('&') {
        let part = part.trim();
        if part == name {
            return true;
        }
        if let Some((k, v)) = part.split_once('=') {
            if k == name {
                return locus_core::config::parse_env_bool(v) == Some(true);
            }
        }
    }
    false
}

fn query_value<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    for part in query.split('&') {
        if let Some((k, v)) = part.split_once('=') {
            if k == name {
                return Some(v);
            }
        }
    }
    None
}

/// Whether this JSON-RPC response should use multi-message SSE framing.
fn should_use_multi_sse(rpc_method: Option<&str>, response: &Value) -> bool {
    let bytes = serde_json::to_vec(response).map(|b| b.len()).unwrap_or(0);
    let threshold = sse_multi_threshold();
    if bytes >= threshold {
        return true;
    }
    // tools/call: multi when over a soft floor, or primary text exceeds chunk size.
    if rpc_method == Some("tools/call") {
        if bytes >= threshold / 2 && threshold > 1 {
            return true;
        }
        if let Some(text) = extract_tool_result_text(response) {
            if text.len() >= sse_chunk_bytes() {
                return true;
            }
        }
    }
    false
}

/// Pull the first text content blob from a tools/call JSON-RPC response (if any).
fn extract_tool_result_text(response: &Value) -> Option<&str> {
    response
        .get("result")?
        .get("content")?
        .as_array()?
        .iter()
        .find_map(|c| {
            if c.get("type").and_then(|t| t.as_str()) == Some("text") {
                c.get("text").and_then(|t| t.as_str())
            } else {
                None
            }
        })
}

/// Split `text` into ~`chunk_size` byte slices on UTF-8 char boundaries.
fn split_text_chunks(text: &str, chunk_size: usize) -> Vec<String> {
    if chunk_size == 0 || text.is_empty() {
        return vec![text.to_string()];
    }
    let mut out = Vec::new();
    let mut buf = String::new();
    for ch in text.chars() {
        buf.push(ch);
        if buf.len() >= chunk_size {
            out.push(std::mem::take(&mut buf));
        }
    }
    if !buf.is_empty() {
        out.push(buf);
    }
    out
}

/// Build the ordered list of JSON-RPC messages for an SSE response body.
///
/// Multi-message layout (JSON-RPC correct: intermediate events are notifications
/// without `id`; final event is the complete response with the original `id`):
/// 1. optional `notifications/message` progress (start)
/// 2. optional progressive text chunks for large tool results
/// 3. final complete JSON-RPC response (authoritative)
fn build_sse_rpc_messages(body: &Value, rpc_method: Option<&str>) -> Vec<Value> {
    if !should_use_multi_sse(rpc_method, body) {
        return vec![body.clone()];
    }

    let mut events = Vec::new();
    let rpc_id = body.get("id").cloned().unwrap_or(Value::Null);
    let total_bytes = serde_json::to_vec(body).map(|b| b.len()).unwrap_or(0);

    events.push(json!({
        "jsonrpc": "2.0",
        "method": "notifications/message",
        "params": {
            "level": "info",
            "data": {
                "kind": "locus.sse.progress",
                "phase": "start",
                "rpc_id": rpc_id,
                "rpc_method": rpc_method,
                "bytes": total_bytes
            }
        }
    }));

    // Progressive text chunks for large tools/call bodies (display only).
    // Final event always carries the complete JSON-RPC result for correctness.
    // Char-aware packing keeps UTF-8 intact at chunk boundaries.
    if let Some(text) = extract_tool_result_text(body) {
        let chunk_size = sse_chunk_bytes();
        if text.len() >= chunk_size {
            let chunks = split_text_chunks(text, chunk_size);
            let total = chunks.len();
            for (index, chunk) in chunks.into_iter().enumerate() {
                events.push(json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/message",
                    "params": {
                        "level": "info",
                        "data": {
                            "kind": "locus.sse.chunk",
                            "index": index,
                            "total": total,
                            "text": chunk
                        }
                    }
                }));
            }
        }
    }

    // Authoritative final JSON-RPC response (keeps id + full result/error).
    events.push(body.clone());
    events
}

fn encode_sse_messages(messages: &[Value]) -> Result<Vec<u8>> {
    let mut sse = Vec::new();
    for msg in messages {
        let json_bytes = serde_json::to_vec(msg)?;
        sse.extend_from_slice(b"event: message\ndata: ");
        sse.extend_from_slice(&json_bytes);
        sse.extend_from_slice(b"\n\n");
    }
    Ok(sse)
}

/// Compact values-free session tick for GET `/mcp/sse` (hub heartbeat over HTTP).
///
/// Shape mirrors `locus watch` NDJSON: `session_ok`, pin alias, doctor verdict,
/// safe_next action — never secrets or credential refs.
fn http_session_tick(tenant: Option<&TenantCtx>) -> Value {
    if let Some(t) = tenant {
        // Tenant ticks are computed from THAT grant's drift only — the tick
        // never aggregates or leaks the operator pin or other tenants.
        let scope = RequestScope {
            anchor: AnchorScope::None,
            tenant: Some(t.clone()),
        };
        let drift = store().ok().and_then(|s| scope_drift(&s, &scope).ok());
        let (session_ok, alias, frozen, pinned, issues) = match drift {
            Some(d) => (d.ok, d.binding_alias.clone(), d.frozen, d.pinned, d.issues),
            None => (false, None, false, false, vec!["store_unavailable".into()]),
        };
        return json!({
            "jsonrpc": "2.0",
            "method": "notifications/message",
            "params": {
                "level": "info",
                "data": {
                    "kind": "locus.session_tick",
                    "scope": "tenant",
                    "grant_id": t.grant_id,
                    "session_ok": session_ok,
                    "whoami": alias,
                    "doctor_verdict": if session_ok { "SAFE" } else { "UNSAFE" },
                    "safe_next": if session_ok { "proceed" } else { "remint_grant" },
                    "pinned": pinned,
                    "frozen": frozen,
                    "issues": issues,
                    "version": VERSION
                }
            }
        });
    }
    let pack = match store() {
        // Real external facts (Phantom PATH probe + unresolved phm refs) so the
        // tick matches `locus verify session --json`; gather failure ⇒ fail closed.
        Ok(s) => gather_doctor_external(&s, cwd())
            .ok()
            .and_then(|external| verify_session(&s, &cwd(), external).ok()),
        Err(_) => None,
    };

    match pack {
        Some(pack) => {
            let whoami_alias = pack.whoami.as_ref().map(|w| w.binding_alias.clone());
            let pinned =
                whoami_alias.is_some() || pack.doctor.pin.is_some() || pack.doctor.runtime.pinned;
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/message",
                "params": {
                    "level": "info",
                    "data": {
                        "kind": "locus.session_tick",
                        "session_ok": pack.session_ok,
                        "whoami": whoami_alias,
                        "doctor_verdict": pack.doctor.verdict.as_str(),
                        "safe_next": pack.safe_next.action,
                        "pinned": pinned,
                        "frozen": pack.doctor.runtime.frozen,
                        "version": VERSION
                    }
                }
            })
        }
        None => json!({
            "jsonrpc": "2.0",
            "method": "notifications/message",
            "params": {
                "level": "info",
                "data": {
                    "kind": "locus.session_tick",
                    "session_ok": false,
                    "whoami": null,
                    "doctor_verdict": "UNSAFE",
                    "safe_next": "init",
                    "pinned": false,
                    "frozen": false,
                    "version": VERSION,
                    "hint": "store unavailable under LOCUS_HOME"
                }
            }
        }),
    }
}

/// Long-lived (or `?once=1`) SSE stream of session_ok ticks for hub heartbeats.
///
/// Auth is checked by the caller before this runs. Fail closed: no soft-allow path.
fn handle_mcp_sse_session_stream(
    stream: &mut TcpStream,
    query: &str,
    tenant: Option<&TenantCtx>,
) -> Result<()> {
    let once = query_flag(query, "once");
    let interval = query_value(query, "interval")
        .and_then(parse_sse_interval)
        .unwrap_or_else(sse_session_interval);

    // Long-lived streams need a generous write timeout; read side stays idle.
    let _ = stream.set_write_timeout(Some(Duration::from_secs(120)));
    write_http_sse_headers(
        stream,
        200,
        &[
            ("Cache-Control", "no-cache"),
            ("X-Locus-Streamable", "sse-session"),
        ],
    )?;
    // Comment preamble so proxies flush headers.
    stream.write_all(b": locus-mcp session stream\n\n")?;
    stream.flush()?;

    loop {
        let tick = http_session_tick(tenant);
        write_sse_event(stream, "message", &tick)?;
        if once {
            break;
        }
        // Keepalive comment between ticks (clients ignore `:` lines).
        stream.write_all(b": heartbeat\n\n")?;
        stream.flush()?;
        thread::sleep(interval);
        // Next write failure (client gone) ends the loop via ? below.
    }
    Ok(())
}

/// Pre-auth HTTP read failures that map to explicit status codes (fail closed).
#[derive(Debug)]
enum HttpReadError {
    /// Declared Content-Length exceeds [`HTTP_MAX_BODY_BYTES`] → 413.
    PayloadTooLarge { content_length: usize },
    /// Request line + headers exceed byte/count caps → 431.
    HeadersTooLarge,
    /// IO / framing error — nothing sane to answer; connection is dropped.
    Fatal(anyhow::Error),
}

#[allow(clippy::type_complexity)]
fn read_http_request<R: BufRead>(
    reader: &mut R,
) -> std::result::Result<(String, String, Vec<(String, String)>, Vec<u8>), HttpReadError> {
    // Budget the whole header section (request line included) so a huge line
    // without a newline cannot allocate unboundedly before the token check.
    let mut limited = io::Read::take(&mut *reader, HTTP_MAX_HEADER_BYTES as u64);
    let mut request_line = String::new();
    limited
        .read_line(&mut request_line)
        .map_err(|e| HttpReadError::Fatal(anyhow::Error::new(e).context("read request line")))?;
    if request_line.is_empty() {
        return Err(HttpReadError::Fatal(anyhow::anyhow!("empty HTTP request")));
    }
    if !request_line.ends_with('\n') && limited.limit() == 0 {
        return Err(HttpReadError::HeadersTooLarge);
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Err(HttpReadError::Fatal(anyhow::anyhow!(
            "malformed request line: {request_line:?}"
        )));
    }
    let method = parts[0].to_string();
    let path = parts[1].to_string();

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        let n = limited
            .read_line(&mut line)
            .map_err(|e| HttpReadError::Fatal(anyhow::Error::new(e).context("read header")))?;
        if n == 0 {
            // EOF (truncated request) or header byte budget exhausted.
            return Err(if limited.limit() == 0 {
                HttpReadError::HeadersTooLarge
            } else {
                HttpReadError::Fatal(anyhow::anyhow!("truncated HTTP headers"))
            });
        }
        if !line.ends_with('\n') && limited.limit() == 0 {
            return Err(HttpReadError::HeadersTooLarge);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if headers.len() >= HTTP_MAX_HEADER_COUNT {
            return Err(HttpReadError::HeadersTooLarge);
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_string();
            let val = v.trim().to_string();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse().unwrap_or(0);
            }
            headers.push((key, val));
        }
    }

    // Cap before allocating the body buffer (pre-auth OOM guard).
    if content_length > HTTP_MAX_BODY_BYTES {
        return Err(HttpReadError::PayloadTooLarge { content_length });
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader
            .read_exact(&mut body)
            .map_err(|e| HttpReadError::Fatal(anyhow::Error::new(e).context("read HTTP body")))?;
    }
    Ok((method, path, headers, body))
}

fn write_http_json(
    stream: &mut TcpStream,
    status: u16,
    body: &Value,
    _reason: Option<&str>,
) -> Result<()> {
    write_http_json_with_session(stream, status, body, None)
}

fn write_http_json_with_session(
    stream: &mut TcpStream,
    status: u16,
    body: &Value,
    session_id: Option<&str>,
) -> Result<()> {
    let bytes = serde_json::to_vec(body)?;
    let mut extra: Vec<(&str, &str)> = Vec::new();
    if let Some(id) = session_id {
        extra.push(("Mcp-Session-Id", id));
    }
    write_http_response(
        stream,
        status,
        "application/json",
        &bytes,
        if extra.is_empty() { None } else { Some(extra) },
    )
}

/// Write an MCP HTTP body as `application/json` or SSE `event: message` frame(s).
fn write_http_mcp_body(
    stream: &mut TcpStream,
    status: u16,
    body: &Value,
    mode: HttpResponseMode,
    session_id: Option<&str>,
    rpc_method: Option<&str>,
) -> Result<()> {
    match mode {
        HttpResponseMode::Json => write_http_json_with_session(stream, status, body, session_id),
        HttpResponseMode::Sse => {
            let messages = build_sse_rpc_messages(body, rpc_method);
            let multi = messages.len() > 1;
            let sse = encode_sse_messages(&messages)?;
            let tag = if multi { "sse-multi" } else { "sse-single" };
            let mut extra: Vec<(&str, &str)> =
                vec![("Cache-Control", "no-cache"), ("X-Locus-Streamable", tag)];
            if let Some(id) = session_id {
                extra.push(("Mcp-Session-Id", id));
            }
            write_http_response(stream, status, "text/event-stream", &sse, Some(extra))
        }
    }
}

fn http_status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        406 => "Not Acceptable",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "OK",
    }
}

fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    extra_headers: Option<Vec<(&str, &str)>>,
) -> Result<()> {
    let reason = http_status_reason(status);
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(extra) = extra_headers {
        for (k, v) in extra {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    Ok(())
}

/// SSE response headers without Content-Length (long-lived stream until client disconnect).
fn write_http_sse_headers(
    stream: &mut TcpStream,
    status: u16,
    extra: &[(&str, &str)],
) -> Result<()> {
    let reason = http_status_reason(status);
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n"
    );
    for (k, v) in extra {
        // Avoid duplicating Cache-Control if callers pass it.
        if k.eq_ignore_ascii_case("cache-control") || k.eq_ignore_ascii_case("content-type") {
            continue;
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn write_sse_event(stream: &mut TcpStream, event: &str, data: &Value) -> Result<()> {
    let json_bytes = serde_json::to_vec(data)?;
    stream.write_all(format!("event: {event}\ndata: ").as_bytes())?;
    stream.write_all(&json_bytes)?;
    stream.write_all(b"\n\n")?;
    stream.flush()?;
    Ok(())
}

/// Read one line with a hard byte cap. Fails closed when `limit` bytes arrive
/// with no `\n` terminator — an unbounded `read_line` would otherwise grow the
/// buffer until a corrupt or hostile parent stream OOMs the process (the same
/// scenario the Content-Length cap exists to prevent). Returns `Ok(None)` on
/// EOF at a line boundary; a final unterminated line within the cap is
/// returned as-is (matching `read_line`).
fn read_line_bounded<R: BufRead>(reader: &mut R, limit: usize) -> Result<Option<String>> {
    let mut buf = Vec::new();
    // limit + 1 so exactly-`limit` bytes ending in `\n` still pass while
    // `limit` bytes with no terminator in sight is detectable and refused.
    let mut limited = io::Read::take(&mut *reader, limit as u64 + 1);
    let n = limited.read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if !buf.ends_with(b"\n") && buf.len() > limit {
        bail!("stdio line exceeds max {limit} bytes with no newline; refusing (fail closed)");
    }
    let line = String::from_utf8(buf).context("stdio line utf-8")?;
    Ok(Some(line))
}

/// JSON-RPC 2.0 Parse error (-32700). The id is always null: it cannot be
/// read from a message that does not parse. The serde error carries only a
/// position, never the offending bytes.
fn parse_error_response(e: &serde_json::Error) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": Value::Null,
        "error": { "code": -32700, "message": format!("parse error: {e}") },
    })
}

/// Read one MCP message, skipping frames that are not valid JSON.
#[cfg(test)]
fn read_message<R: BufRead>(reader: &mut R) -> Result<Option<(Value, Framing)>> {
    loop {
        match read_frame(reader)? {
            None => return Ok(None),
            Some((Ok(msg), framing)) => return Ok(Some((msg, framing))),
            Some((Err(_), _)) => continue,
        }
    }
}

/// Read one MCP frame. Supports Content-Length headers and NDJSON lines.
///
/// A frame whose bytes were read intact but are not JSON is returned as an
/// inner `Err` so the caller can answer it with a Parse error and keep
/// serving; framing/size violations stay outer errors (fail closed).
///
/// Every line read is byte-capped via [`read_line_bounded`] (NDJSON/first
/// lines at [`HTTP_MAX_BODY_BYTES`], header lines at
/// [`HTTP_MAX_HEADER_BYTES`], header count at [`HTTP_MAX_HEADER_COUNT`]) so a
/// hostile stream can neither OOM the process with a newline-free flood nor
/// exhaust the stack — blank/garbage lines loop instead of recursing.
type Frame = (std::result::Result<Value, serde_json::Error>, Framing);

fn read_frame<R: BufRead>(reader: &mut R) -> Result<Option<Frame>> {
    loop {
        // The first line may itself be a whole NDJSON message, so it gets the
        // body-size cap rather than the (smaller) header-line cap.
        let Some(first) = read_line_bounded(reader, HTTP_MAX_BODY_BYTES)? else {
            return Ok(None);
        };
        let trimmed = first.trim();
        if trimmed.is_empty() {
            // Skip blank lines (common between framed messages)
            continue;
        }

        // Content-Length framed: headers until blank line, then body bytes.
        if trimmed.to_ascii_lowercase().starts_with("content-length:")
            || trimmed.to_ascii_lowercase().starts_with("content-type:")
        {
            let mut content_length: Option<usize> = None;
            let mut header_count = 0usize;
            let mut line = first;
            loop {
                let lower = line.trim().to_ascii_lowercase();
                if lower.starts_with("content-length:") {
                    let v = lower
                        .trim_start_matches("content-length:")
                        .trim()
                        .parse::<usize>()
                        .context("Content-Length parse")?;
                    content_length = Some(v);
                }
                // blank line ends headers
                if line.trim().is_empty() {
                    break;
                }
                header_count += 1;
                if header_count > HTTP_MAX_HEADER_COUNT {
                    bail!(
                        "stdio frame exceeds {HTTP_MAX_HEADER_COUNT} header lines; refusing (fail closed)"
                    );
                }
                // Header lines get the same per-line cap as HTTP headers.
                match read_line_bounded(reader, HTTP_MAX_HEADER_BYTES)? {
                    Some(next) => line = next,
                    None => return Ok(None),
                }
            }
            let len = content_length.context("Content-Length header missing")?;
            // Same cap as HTTP (`HTTP_MAX_BODY_BYTES`), enforced before the
            // allocation: a corrupt or hostile frame must not OOM the process.
            // Framing is unrecoverable after a refused length (the body bytes
            // would be reinterpreted as headers), so fail closed and stop
            // serving.
            if len > HTTP_MAX_BODY_BYTES {
                bail!(
                    "stdio Content-Length {len} exceeds max {HTTP_MAX_BODY_BYTES} bytes; refusing frame (fail closed)"
                );
            }
            let mut buf = vec![0u8; len];
            reader
                .read_exact(&mut buf)
                .context("read Content-Length body")?;
            let parsed = serde_json::from_slice::<Value>(&buf);
            if let Err(e) = &parsed {
                eprintln!("locus-mcp: bad json: {e}");
            }
            return Ok(Some((parsed, Framing::ContentLength)));
        }

        // NDJSON: first non-empty line is the JSON object.
        let parsed = serde_json::from_str::<Value>(trimmed);
        if let Err(e) = &parsed {
            // stderr only; the Parse error response goes out on stdout.
            eprintln!("locus-mcp: bad json: {e}");
        }
        return Ok(Some((parsed, Framing::Ndjson)));
    }
}

fn write_message<W: Write>(out: &mut W, msg: &Value, framing: Framing) -> Result<()> {
    let body = serde_json::to_vec(msg)?;
    match framing {
        Framing::ContentLength => {
            // MCP stdio uses CRLF headers + raw body (no trailing newline required).
            write!(out, "Content-Length: {}\r\n\r\n", body.len())?;
            out.write_all(&body)?;
        }
        Framing::Ndjson => {
            out.write_all(&body)?;
            out.write_all(b"\n")?;
        }
    }
    out.flush()?;
    Ok(())
}

/// Notifications never receive a JSON-RPC response.
fn handle_notification(method: &str, _params: &Value) {
    match method {
        "notifications/initialized" | "initialized" => {
            // Client finished initialize handshake — ready for tools/list etc.
            // No server-side state required (initialize already ran the advisory auto-pin probe).
        }
        "notifications/cancelled" => {}
        _ => {
            // Ignore unknown notifications (forward-compatible).
        }
    }
}

/// One actionable message for every surface of a server launched without an
/// executor capability (the plain `locus-mcp` client entry): it cannot observe
/// the pin, and re-pinning or `locus doctor` (which runs with the operator's
/// capability and reports healthy) never helps.
const EXECUTOR_AUTHORITY_HINT: &str = "This locus-mcp has no executor capability for the current pin, so it cannot observe the pin and provider tools stay unavailable (re-pinning alone will not help). Human: launch it as `locus mcp --supervised`, or restart it that way after a re-pin (needs LOCUS_CONTROL_CAPABILITY and a live pin in the launching environment), or run the agent under `locus exec`. Agents: locus_verify_session / locus_safe_next.";

const EXECUTOR_AUTHORITY_ISSUE: &str = "executor_authority_unavailable";

fn has_executor_authority_issue(issues: &[String]) -> bool {
    issues.iter().any(|i| i == EXECUTOR_AUTHORITY_ISSUE)
}

/// `initialize.instructions` pin line when `whoami` fails. A server with no
/// executor capability (the plain client entry) cannot observe the pin at all:
/// telling the agent it is "unpinned" sends the human to re-pin, which never
/// helps.
fn unpinned_instruction_line(e: &locus_core::LocusError) -> &'static str {
    if matches!(e, locus_core::LocusError::ExecutorAuthorityUnavailable(_)) {
        "• Pin not observable — this locus-mcp has no executor capability for the current pin, so only locus_* control tools are available even if a human has pinned (re-pinning alone will not help). Ask the human to launch it as `locus mcp --supervised` (restart it after a re-pin) or to run the agent under `locus exec`. There is no ambient personal fallthrough."
    } else {
        "• Currently unpinned — only locus_* control tools are available. There is no ambient personal fallthrough."
    }
}

/// Hint for a provider `tools/call` refused because the runtime is unhealthy
/// for a reason other than unpinned / seal / frozen / expired.
fn runtime_unhealthy_hint(issues: &[String]) -> &'static str {
    if has_executor_authority_issue(issues) {
        EXECUTOR_AUTHORITY_HINT
    } else {
        "Identity drift detected. Human: `locus doctor` (or `locus verify session`), then re-pin if needed. Agents: call locus_heartbeat."
    }
}

fn rpc_error(code: i64, message: String) -> Value {
    json!({ "code": code, "message": message })
}

// ─── Initialize / agent instructions ────────────────────────────────────────

/// Crisp agent rules for `initialize.instructions` — pin state reflects the
/// operator-sealed store (the server never pins on its own).
fn agent_instructions(session_anchor: Option<&SessionAnchor>) -> String {
    // When the caller just adopted an anchor, the pin was proven healthy by
    // this request's drift check — a `whoami()` here would pay the same pin
    // verification (session read, seal check, broker round trip, binding
    // parses) a second time for an identical line.
    let pin_line = match session_anchor {
        Some(a) => format!(
            "• Active pin: `{}` (tenant `{}`, mode {}). Catalog is exclusive to this binding — no ambient accounts.",
            a.binding_alias,
            a.tenant,
            a.mode
        ),
        None => match store() {
            Ok(s) => match s.whoami() {
                Ok(w) => format!(
                    "• Active pin: `{}` (tenant `{}`, mode {}). Catalog is exclusive to this binding — no ambient accounts.",
                    w.binding_alias,
                    w.tenant,
                    w.mode
                ),
                Err(e) => unpinned_instruction_line(&e).into(),
            },
            Err(_) => "• Store unavailable — treat session as unpinned.".into(),
        },
    };

    let mut lines: Vec<String> = vec![
        "Locus identity plane — tools are hard-scoped to the active sealed pin.".into(),
        pin_line,
        "• ALWAYS call locus_whoami or locus_safe_next (or read locus://session) before infrastructure mutations when context is unclear.".into(),
        "• You CANNOT pin or switch tenants. Use locus_request_pin / locus_enter_hint; surface the command so a human runs `locus pin <alias>` / `locus enter <alias>`.".into(),
        "• When stuck, unpinned, approval-blocked, or doctor-unhealthy: call locus_safe_next — it returns the single best next action.".into(),
        "• Hub session pack: locus_verify_session returns doctor + whoami + safe_next + session_ok (same as `locus verify session --json`). Gate on session_ok; available unpinned.".into(),
        "• Frozen scopes (project_ref, team_id, account_id, orgs/repos) cannot be overridden — provider-native and camelCase alias spellings (projectId, teamId, owner/org, …) are frozen too; scope freeze on mismatch is expected and correct.".into(),
        "• Resources always reflect current pin: locus://session, locus://doctor, locus://bindings. Prompt: locus_context. Re-read after pin changes.".into(),
        "• Never invent alternate project_ref/team/org. Never claim you re-pinned. Never log or request raw secrets.".into(),
    ];
    if let Some(a) = session_anchor {
        lines.push(format!(
            "• This MCP session is anchored to `{}`; if the global pin changes, provider tools refuse until the client re-initializes.",
            a.binding_alias
        ));
    }
    lines.join("\n")
}

/// MCP protocol revisions this server speaks, newest first. Everything
/// locus-mcp uses (tools, resources, prompts, listChanged, instructions) is
/// unchanged across them.
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// MCP version negotiation: echo the client's requested revision when we
/// support it; otherwise answer our latest and let the client decide whether
/// to continue (spec: lifecycle / version negotiation).
fn negotiate_protocol_version(params: &Value) -> &'static str {
    let requested = params.get("protocolVersion").and_then(Value::as_str);
    SUPPORTED_PROTOCOL_VERSIONS
        .iter()
        .copied()
        .find(|v| Some(*v) == requested)
        .unwrap_or(SUPPORTED_PROTOCOL_VERSIONS[0])
}

fn handle_initialize(params: &Value, scope: &RequestScope) -> Value {
    let protocol_version = negotiate_protocol_version(params);
    if SWARM_BROKER.get().is_some() {
        return json!({
            "protocolVersion": protocol_version,
            "serverInfo": { "name": "locus-mcp", "version": VERSION },
            "capabilities": { "tools": { "listChanged": true } },
            "instructions": "Locus swarm broker: your authenticated tenant grant maps to one operator-configured graph node. Only tools listed for that node may be called. Unmapped grants have zero tools. Tool arguments and headers cannot select another agent or tenant. All normal session, policy, scope and approval gates still apply.",
        });
    }
    if let Some(t) = &scope.tenant {
        // Tenant sessions: the anchor was pre-set at session mint from the
        // grant session's observation and is write-once — re-initialize never
        // rotates it, and the global pin is never consulted.
        return json!({
            "protocolVersion": protocol_version,
            "capabilities": {
                "tools": { "listChanged": true },
                "resources": { "subscribe": false, "listChanged": true },
                "prompts": { "listChanged": true }
            },
            "serverInfo": {
                "name": "locus-mcp",
                "version": VERSION
            },
            "instructions": tenant_agent_instructions(t)
        });
    }
    let scope = &scope.anchor;
    // Advisory auto-pin probe once at MCP start (see maybe_mcp_auto_pin): it
    // audits the workspace default but never pins — instructions reflect the
    // operator-controlled pin state only.
    let _ = maybe_mcp_auto_pin();

    // Anchor adoption: an explicit initialize re-anchors this MCP session to
    // the current healthy pinned identity (the identity a human already made
    // globally active — agents still cannot pin), or clears the anchor when
    // unpinned/unhealthy. Audited when it replaces a different identity.
    let old_anchor = scope.get();
    let new_anchor = current_healthy_anchor();
    let replaced_identity = match (&old_anchor, &new_anchor) {
        (Some(o), Some(n)) => !o.same_identity(n),
        (Some(_), None) => true,
        _ => false,
    };
    if replaced_identity {
        if let Some(old) = old_anchor.as_ref() {
            audit_anchor_event(
                "mcp.anchor_reset",
                &old.binding_alias,
                json!({
                    "old": anchor::identity_json(old),
                    "new": new_anchor.as_ref().map(anchor::identity_json),
                }),
            );
        }
    } else if old_anchor.is_none() {
        if let Some(new) = new_anchor.as_ref() {
            audit_anchor_event(
                "mcp.anchor_established",
                &new.binding_alias,
                json!({ "anchor": anchor::identity_json(new) }),
            );
        }
    }
    scope.reset(new_anchor.clone());

    // listChanged=true: catalog may change after a human pin/leave; clients should re-list.
    json!({
        "protocolVersion": protocol_version,
        "capabilities": {
            "tools": { "listChanged": true },
            "resources": { "subscribe": false, "listChanged": true },
            "prompts": { "listChanged": true }
        },
        "serverInfo": {
            "name": "locus-mcp",
            "version": VERSION
        },
        "instructions": agent_instructions(new_anchor.as_ref())
    })
}

fn store() -> Result<Store> {
    // `Store::open` re-pays canonicalize + private-home checks + nine
    // directory probes + a seal-key read on every call, and handlers call
    // this per RPC — some paths more than once. One process serves one
    // home, so cache the opened store keyed by the resolved LOCUS_HOME; a
    // changed home (test envs) re-opens. The store holds no pin state —
    // sessions, pins and grants are still read from disk per request.
    static STORE: Mutex<Option<(PathBuf, Store)>> = Mutex::new(None);
    let home = locus_home().context("open locus store")?;
    let mut guard = STORE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((cached_home, cached)) = guard.as_ref() {
        if *cached_home == home {
            return Ok(cached.clone());
        }
    }
    let opened = Store::open(home.clone()).context("open locus store")?;
    *guard = Some((home, opened.clone()));
    Ok(opened)
}

/// Agent rules for a tenant session — identity comes from the grant only.
fn tenant_agent_instructions(t: &TenantCtx) -> String {
    let pin_line = match store() {
        Ok(s) => match scope_whoami(
            &s,
            &RequestScope {
                anchor: AnchorScope::None,
                tenant: Some(t.clone()),
            },
        ) {
            Ok(w) => format!(
                "• Tenant session: binding `{}` (tenant `{}`), grant `{}`. Catalog is exclusive to this binding — no ambient accounts, no other tenants.",
                w.binding_alias, w.tenant, t.grant_id
            ),
            Err(_) => format!(
                "• Tenant grant `{}` is unavailable — treat this session as unusable until the operator re-mints.",
                t.grant_id
            ),
        },
        Err(_) => "• Store unavailable — treat session as unpinned.".into(),
    };
    [
        "Locus identity plane (multi-tenant) — tools are hard-scoped to this session's grant.".to_string(),
        pin_line,
        "• You CANNOT pin, switch tenants, or select another grant. The tenant is fixed by the operator-minted grant token.".into(),
        "• Frozen scopes (project_ref, team_id, account_id, orgs/repos) cannot be overridden; scope freeze on mismatch is expected and correct.".into(),
        "• Never invent alternate project_ref/team/org. Never claim you re-pinned. Never log or request raw secrets or tenant tokens.".into(),
    ]
    .join("\n")
}

/// Active pin plus resolved bindings (alias, Binding) for exclusive or namespaced mode.
type ActiveBindings = locus_core::PinnedBindings;

/// Re-verify a tenant's grant + backing session on EVERY identity read so a
/// `locus mcp revoke` propagates within one in-flight call. Fail closed with
/// a machine-readable issue tag; the grant file is the source of truth.
fn tenant_grant_recheck(
    s: &Store,
    t: &TenantCtx,
) -> std::result::Result<locus_core::ResolvedSession, String> {
    match s.load_mcp_grant(&t.grant_id) {
        Ok(Some(g)) if !g.revoked && g.session_id == t.session_id => {
            if g.is_expired() {
                return Err("grant_expired".into());
            }
        }
        // Deleted / revoked / mismatched / unreadable — uniform tag.
        _ => return Err("grant_revoked".into()),
    }
    match s.load_session_by_id_resolved(&t.session_id) {
        Ok(Some(resolved)) => Ok(resolved),
        _ => Err("grant_session_missing".into()),
    }
}

/// All-false drift for a dead grant (revoked / expired / session missing).
fn tenant_dead_drift(issue: &str) -> locus_core::RuntimeDrift {
    locus_core::RuntimeDrift {
        pinned: true,
        seal_ok: false,
        authority_anchor_ok: false,
        backing_ok: false,
        backing_type: None,
        backing_path: None,
        authority: None,
        binding_present: false,
        binding_id_match: false,
        tenant_match: false,
        providers_match: false,
        frozen: false,
        expired: issue == "grant_expired",
        session_id: None,
        binding_alias: None,
        binding_id_session: None,
        binding_id_file: None,
        tenant_session: None,
        tenant_file: None,
        providers: Vec::new(),
        issues: vec![issue.to_string()],
        ok: false,
    }
}

/// THE single identity resolution point: tenant `None` compiles to today's
/// [`active_session_bindings`] path verbatim; tenant `Some` resolves the
/// grant's sealed session instead — `active.json` is never consulted.
fn resolve_scope_session(scope: &RequestScope) -> Result<Option<ActiveBindings>> {
    match &scope.tenant {
        None => active_session_bindings(),
        Some(t) => {
            let s = store()?;
            if let Err(issue) = tenant_grant_recheck(&s, t) {
                bail!("{issue}");
            }
            // Seal + expiry + session-authority validation, fail closed
            // (mirrors `require_active` for the active path).
            let session = s.require_session_by_id(&t.session_id)?;
            let mut bindings = Vec::new();
            for alias in session.all_aliases() {
                let b = s.load_binding(&alias)?;
                bindings.push((alias, b));
            }
            Ok(Some((session, bindings)))
        }
    }
}

/// Scope-aware drift heartbeat: tenant `None` → [`Store::check_drift_and_freeze`]
/// (identical); tenant `Some` → per-session `check_drift_and_freeze_for` — a
/// freeze writes ONLY that grant's session file.
fn scope_drift(s: &Store, scope: &RequestScope) -> locus_core::Result<locus_core::RuntimeDrift> {
    match &scope.tenant {
        None => s.check_drift_and_freeze(),
        Some(t) => match tenant_grant_recheck(s, t) {
            Ok(resolved) => s.check_drift_and_freeze_for(&resolved),
            Err(issue) => Ok(tenant_dead_drift(&issue)),
        },
    }
}

/// [`scope_drift`] plus, when the scope is healthy (`drift.ok`), the session
/// and bindings that drift check just accepted: exactly what
/// [`resolve_scope_session`] would load next, without a second pin read,
/// broker round trip and binding parse in the same request. Only these
/// checked bindings may supply the provider catalog or authorize dispatch.
fn scope_drift_checked(
    s: &Store,
    scope: &RequestScope,
) -> locus_core::Result<(locus_core::RuntimeDrift, Option<ActiveBindings>)> {
    let resolved = match &scope.tenant {
        None => s.resolve_active_session()?,
        Some(t) => match tenant_grant_recheck(s, t) {
            Ok(resolved) => Some(resolved),
            Err(issue) => return Ok((tenant_dead_drift(&issue), None)),
        },
    };
    match resolved {
        Some(resolved) => s.check_drift_and_freeze_checked(&resolved),
        None => Ok((locus_core::RuntimeDrift::unpinned(), None)),
    }
}

/// Scope-aware whoami: tenant `None` → [`Store::whoami`]; tenant `Some` →
/// the grant session's identity only.
fn scope_whoami(s: &Store, scope: &RequestScope) -> locus_core::Result<locus_core::Whoami> {
    match &scope.tenant {
        None => s.whoami(),
        Some(t) => {
            let resolved = tenant_grant_recheck(s, t).map_err(locus_core::LocusError::msg)?;
            s.whoami_for(&resolved)
        }
    }
}

/// [`Store::whoami`] for a session + bindings the request's drift check
/// already proved (`checked`): skips the session re-read, seal verify,
/// broker round trip and binding parse. When the pin is not `checked`
/// (unhealthy / unpinned) a fresh [`scope_whoami`] keeps the error surface
/// identical to running it directly.
fn checked_whoami(
    s: &Store,
    scope: &RequestScope,
    checked: Option<&ActiveBindings>,
) -> locus_core::Result<locus_core::Whoami> {
    match checked.and_then(|(session, bindings)| primary_binding(bindings).map(|b| (session, b))) {
        Some((session, binding)) => Store::whoami_from_parts(session.clone(), binding),
        None => scope_whoami(s, scope),
    }
}

/// Lazily shared `whoami` for a `call_control` request — computed at most
/// once, from the request's checked pin when available.
fn shared_whoami<'a>(
    s: &Store,
    scope: &RequestScope,
    checked: &Option<ActiveBindings>,
    cache: &'a mut Option<locus_core::Result<locus_core::Whoami>>,
) -> &'a locus_core::Result<locus_core::Whoami> {
    cache.get_or_insert_with(|| checked_whoami(s, scope, checked.as_ref()))
}

/// The request's shared drift heartbeat when the preflight produced one;
/// otherwise `scope_drift` now, so an error still surfaces as before.
fn take_drift(
    s: &Store,
    scope: &RequestScope,
    cache: &mut Option<locus_core::RuntimeDrift>,
) -> locus_core::Result<locus_core::RuntimeDrift> {
    match cache.take() {
        Some(drift) => Ok(drift),
        None => scope_drift(s, scope),
    }
}

/// Scope-aware current identity observation for health surfaces (the
/// tenantless branch is [`current_identity_observation`] verbatim).
fn scope_identity_observation(s: &Store, scope: &RequestScope) -> Option<SessionAnchor> {
    match &scope.tenant {
        None => current_identity_observation(s),
        Some(_) => {
            if let Ok(Some((session, bindings))) = resolve_scope_session(scope) {
                return Some(anchor::observation(&session, &bindings));
            }
            let drift = scope_drift(s, scope).ok()?;
            anchor::drift_observation(&drift)
        }
    }
}

/// Load active pin + all bindings (exclusive: one; namespaced: many).
/// Fails closed on invalid seal / expiry. Frozen sessions still return `Some`
/// so callers can emit `session_frozen` tool errors.
fn active_session_bindings() -> Result<Option<ActiveBindings>> {
    let s = store()?;
    match s.require_active() {
        Err(locus_core::LocusError::NotPinned) => Ok(None),
        Err(error) => Err(error.into()),
        Ok(session) => {
            let mut bindings = Vec::new();
            for alias in session.all_aliases() {
                let b = s.load_binding(&alias)?;
                bindings.push((alias, b));
            }
            Ok(Some((session, bindings)))
        }
    }
}

fn primary_binding(bindings: &[(String, Binding)]) -> Option<&Binding> {
    bindings.first().map(|(_, b)| b)
}

fn cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

// ─── MCP auto-pin ───────────────────────────────────────────────────────────

/// Whether the advisory auto-pin probe may run from workspace/cwd signals.
///
/// The knobs are parsed but currently **inert for authority**: the probe never
/// pins (see [`maybe_mcp_auto_pin`]); it only audits the refusal. Enabled when:
/// - `LOCUS_MCP_AUTO_PIN=1` (explicit), or
/// - `LOCUS_AUTO_PIN=cwd` / `clients.auto_pin=cwd`, or
/// - workspace `.locus.toml` has `require_pin = true`, or
/// - workspace has `default_binding`
///
/// Disabled when `LOCUS_MCP_AUTO_PIN=0|false|off`.
fn mcp_auto_pin_policy_enabled(home: &Path) -> locus_core::Result<bool> {
    if let Some(enabled) = locus_core::env_bool("LOCUS_MCP_AUTO_PIN") {
        return Ok(enabled);
    }

    if env_truthy_cwd("LOCUS_AUTO_PIN") {
        return Ok(true);
    }

    let cfg = load_config(home);
    if cfg
        .clients
        .auto_pin
        .as_deref()
        .map(|s| s.eq_ignore_ascii_case("cwd"))
        .unwrap_or(false)
    {
        return Ok(true);
    }

    // Preferred default: workspace with default_binding and/or require_pin.
    if let Some((_, ws)) = find_workspace(&cwd())? {
        if ws.require_pin {
            return Ok(true);
        }
        if ws
            .default_binding
            .as_ref()
            .map(|a| !a.is_empty())
            .unwrap_or(false)
        {
            return Ok(true);
        }
    }

    Ok(false)
}

fn env_truthy_cwd(key: &str) -> bool {
    std::env::var(key)
        .map(|v| v.trim().eq_ignore_ascii_case("cwd"))
        .unwrap_or(false)
}

/// Advisory workspace auto-pin probe when unpinned and policy allows.
///
/// MCP auto-pin is **advisory only — the server never pins**. The
/// `LOCUS_AUTO_PIN` / `LOCUS_MCP_AUTO_PIN` / workspace knobs are parsed, but
/// `Store::pin_auto_delegated` refuses: pinning requires operator authority,
/// and an agent-facing process cannot self-issue session authority (the
/// workspace `.locus.toml` is repo-local and agent-writable, and executor
/// grants are bound to an operator-supervised launch). Pending an explicit
/// operator-delegation design, the probe:
///
/// - Only runs when unpinned
/// - Only when workspace has `require_pin` or non-empty `default_binding`
/// - Resolves the workspace target read-only (never force past allowlist)
/// - Audits `session.auto_pin_denied` with the honest refusal reason
/// - Leaves the session unpinned (control tools + `locus_request_pin` only)
/// - At most once per process (initialize and/or first tools/list)
fn maybe_mcp_auto_pin() -> Option<String> {
    if AUTO_PIN_ATTEMPTED.swap(true, Ordering::SeqCst) {
        return None;
    }

    let s = match store() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("locus-mcp: auto-pin skipped (store): {e:#}");
            return None;
        }
    };

    // Already pinned → nothing to do; check before the config/workspace probe
    // so a pinned initialize skips the .locus.toml walk entirely.
    match s.active_session() {
        Ok(Some(_)) => return None,
        Ok(None) => {}
        Err(e) => {
            eprintln!("locus-mcp: auto-pin skipped (active session): {e}");
            return None;
        }
    }

    match mcp_auto_pin_policy_enabled(s.home()) {
        Ok(true) => {}
        Ok(false) => return None,
        Err(e) => {
            eprintln!("locus-mcp: auto-pin blocked (workspace): {e}");
            return None;
        }
    }

    let cwd = cwd();
    let ws = match find_workspace(&cwd) {
        Ok(ws) => ws,
        Err(e) => {
            eprintln!("locus-mcp: auto-pin blocked (workspace): {e}");
            return None;
        }
    };
    let (_, ref cfg) = ws?;
    // Only pin when workspace declares require_pin or default_binding.
    let has_default = cfg
        .default_binding
        .as_ref()
        .map(|a| !a.trim().is_empty())
        .unwrap_or(false);
    if !cfg.require_pin && !has_default {
        return None;
    }

    // Advisory-only resolve so the audit records which binding the workspace
    // suggested. Read-only: never forces past the allowlist, never pins.
    let advisory = s.resolve_auto_pin(&cwd).ok();
    match s.pin_auto_delegated(&cwd, Some("mcp-auto".into()), false) {
        Ok(session) => {
            // Unreachable today: pin_auto_delegated always refuses. Kept so a
            // future operator-delegation design slots in with the audit trail
            // already wired.
            let _ = s.audit_deferred(
                "session.auto_pin",
                &session.binding_alias,
                Some(json!({
                    "session_id": session.session_id,
                    "tenant": session.tenant,
                    "source": session.source,
                    "client": session.client,
                    "cwd": cwd.display().to_string(),
                    "reason": "mcp_auto_pin",
                })),
            );
            eprintln!(
                "locus-mcp: auto-pinned `{}` (tenant {}) from workspace",
                session.binding_alias, session.tenant
            );
            Some(session.binding_alias)
        }
        Err(e) => {
            // Honest fail-closed: leave unpinned, audit the refusal, and point
            // agents at control tools + locus_request_pin.
            let advisory_alias = advisory.as_ref().map(|t| t.alias.as_str());
            let _ = s.audit_deferred(
                "session.auto_pin_denied",
                advisory_alias.unwrap_or("-"),
                Some(json!({
                    "cwd": cwd.display().to_string(),
                    "advisory_binding": advisory_alias,
                    "reason": e.to_string(),
                })),
            );
            eprintln!("locus-mcp: auto-pin unavailable (staying unpinned): {e}");
            None
        }
    }
}

// ─── Resources ──────────────────────────────────────────────────────────────

const RESOURCE_SESSION: &str = "locus://session";
const RESOURCE_DOCTOR: &str = "locus://doctor";
const RESOURCE_BINDINGS: &str = "locus://bindings";

/// Live pin tag for resource/prompt descriptions — the request scope's
/// identity (tenant grant when present, operator pin otherwise).
fn pin_label_for_catalog(scope: &RequestScope) -> String {
    match store() {
        Ok(s) => {
            let _ = scope_drift(&s, scope);
            match scope_whoami(&s, scope) {
                Ok(w) => format!("locus:{}", w.binding_alias),
                Err(_) => "locus:unpinned".into(),
            }
        }
        Err(_) => "locus:unpinned".into(),
    }
}

fn handle_resources_list(scope: &RequestScope) -> std::result::Result<Value, Value> {
    // Run the once-per-process advisory auto-pin probe before describing resources.
    if scope.tenant.is_none() {
        let _ = maybe_mcp_auto_pin();
    }
    let pin = pin_label_for_catalog(scope);
    Ok(json!({
        "resources": [
            {
                "uri": RESOURCE_SESSION,
                "name": "session",
                "title": "Active Locus pin (whoami)",
                "description": format!(
                    "[{pin}] Current pin whoami JSON: tenant, binding, providers, frozen scopes. Live after human pin/leave. Never includes secrets."
                ),
                "mimeType": "application/json"
            },
            {
                "uri": RESOURCE_DOCTOR,
                "name": "doctor",
                "title": "Locus doctor lite",
                "description": format!(
                    "[{pin}] Doctor-lite / runtime drift: pin health, seal, freeze, workspace. Never includes secrets."
                ),
                "mimeType": "application/json"
            },
            {
                "uri": RESOURCE_BINDINGS,
                "name": "bindings",
                "title": "Configured bindings",
                "description": format!(
                    "[{pin}] Binding summaries (alias, tenant, providers). No secrets."
                ),
                "mimeType": "application/json"
            }
        ]
    }))
}

fn handle_resources_read(
    params: &Value,
    scope: &RequestScope,
) -> std::result::Result<Value, Value> {
    // Run the once-per-process advisory auto-pin probe (if initialize was skipped).
    if scope.tenant.is_none() {
        let _ = maybe_mcp_auto_pin();
    }
    let uri = params
        .get("uri")
        .and_then(|u| u.as_str())
        .ok_or_else(|| rpc_error(-32602, "missing resource uri".into()))?;

    let body = match uri {
        RESOURCE_SESSION => resource_session_json(scope)?,
        RESOURCE_DOCTOR => resource_doctor_json(scope)?,
        RESOURCE_BINDINGS => resource_bindings_json(scope)?,
        other => {
            return Err(rpc_error(-32002, format!("resource not found: {other}")));
        }
    };

    let text = serde_json::to_string(&body).unwrap_or_else(|_| body.to_string());
    Ok(json!({
        "contents": [{
            "uri": uri,
            "mimeType": "application/json",
            "text": text
        }]
    }))
}

fn resource_session_json(scope: &RequestScope) -> std::result::Result<Value, Value> {
    let s = store().map_err(|e| rpc_error(-32000, e.to_string()))?;
    let _ = scope_drift(&s, scope);
    let who_result = scope_whoami(&s, scope);
    let mut body = match &who_result {
        Ok(w) => serde_json::to_value(w).unwrap_or(json!({})),
        Err(locus_core::LocusError::ExecutorAuthorityUnavailable(_)) => json!({
            "pinned": Value::Null,
            "status": EXECUTOR_AUTHORITY_ISSUE,
            "hint": EXECUTOR_AUTHORITY_HINT,
        }),
        Err(_) => json!({
            "pinned": false,
            "hint": "No active pin. Human: `locus pin <alias>` or `locus enter <alias>`. Agents: locus_request_pin / locus_enter_hint."
        }),
    };
    let who = who_result.ok();
    if let Some(t) = &scope.tenant {
        body["grant_id"] = json!(t.grant_id);
    }
    // Additive anchor block (omitted when this session has no anchor).
    if let Some(a) = scope.anchor.get() {
        let current = scope_identity_observation(&s, scope);
        let (report, _) = mcp_anchor_report(&a, who.as_ref(), current.as_ref());
        body["mcp_anchor"] = report;
    }
    Ok(body)
}

fn resource_doctor_json(scope: &RequestScope) -> std::result::Result<Value, Value> {
    let s = store().map_err(|e| rpc_error(-32000, e.to_string()))?;
    if let Some(t) = &scope.tenant {
        // Tenant sessions get their own drift verdict only — the full doctor
        // report describes the OPERATOR store (global pin, all bindings) and
        // must never aggregate identity across tenants.
        let drift = scope_drift(&s, scope).map_err(|e| rpc_error(-32000, e.to_string()))?;
        return Ok(json!({
            "scope": "tenant",
            "grant_id": t.grant_id,
            "ok": drift.ok,
            "runtime": drift,
        }));
    }
    // Full structured report with real external facts (Phantom PATH probe +
    // unresolved phm refs) so it matches `locus doctor --json`. Never secrets.
    let external =
        gather_doctor_external(&s, cwd()).map_err(|e| rpc_error(-32000, e.to_string()))?;
    let report = build_doctor_report(&s, external).map_err(|e| rpc_error(-32000, e.to_string()))?;
    Ok(serde_json::to_value(report).unwrap_or(json!({})))
}

/// Agent-facing text for `locus_request_pin` / `locus_enter_hint` when the
/// alias names no binding: say so, name the closest configured alias when the
/// miss looks like a typo (the agent may retry with it), and point the human at
/// binding setup instead of a `locus enter` that cannot succeed.
fn unknown_binding_message(s: &Store, alias: &str) -> (String, Option<String>) {
    let aliases: Vec<String> = s
        .list_bindings()
        .map(|list| list.into_iter().map(|b| b.alias).collect())
        .unwrap_or_default();
    let suggestion = locus_core::nearest_alias(alias, &aliases).map(str::to_owned);
    let did_you_mean = suggestion
        .as_deref()
        .map(|best| format!("Did you mean `{best}`? "))
        .unwrap_or_default();
    (
        format!(
            "There is no binding `{alias}`, so there is nothing to pin. {did_you_mean}Agents cannot pin or create bindings. \
             Human: run `locus binding list` to see configured aliases, or `locus binding add {alias}` to create it, \
             then `locus enter <alias>`."
        ),
        suggestion,
    )
}

fn resource_bindings_json(scope: &RequestScope) -> std::result::Result<Value, Value> {
    let s = store().map_err(|e| rpc_error(-32000, e.to_string()))?;
    let list = s
        .list_bindings()
        .map_err(|e| rpc_error(-32000, e.to_string()))?;
    if scope.tenant.is_some() {
        // Tenants must never enumerate each other: only this grant's aliases.
        let aliases: Vec<String> = match resolve_scope_session(scope) {
            Ok(Some((session, _))) => session.all_aliases(),
            _ => Vec::new(),
        };
        let filtered: Vec<_> = list
            .into_iter()
            .filter(|b| aliases.iter().any(|a| a == &b.alias))
            .collect();
        return Ok(serde_json::to_value(filtered).unwrap_or(json!([])));
    }
    Ok(serde_json::to_value(list).unwrap_or(json!([])))
}

// ─── Prompts ────────────────────────────────────────────────────────────────

fn handle_prompts_list(scope: &RequestScope) -> std::result::Result<Value, Value> {
    if scope.tenant.is_none() {
        let _ = maybe_mcp_auto_pin();
    }
    let pin = pin_label_for_catalog(scope);
    Ok(json!({
        "prompts": [{
            "name": "locus_context",
            "title": "Locus identity context",
            "description": format!(
                "[{pin}] System prompt fragment: active tenant, frozen scopes, agents cannot pin. Re-fetch after pin changes."
            ),
            "arguments": []
        }]
    }))
}

fn handle_prompts_get(params: &Value, scope: &RequestScope) -> std::result::Result<Value, Value> {
    if scope.tenant.is_none() {
        let _ = maybe_mcp_auto_pin();
    }
    let name = params
        .get("name")
        .and_then(|n| n.as_str())
        .ok_or_else(|| rpc_error(-32602, "missing prompt name".into()))?;

    match name {
        "locus_context" => {
            let text = build_locus_context_prompt(scope);
            let pin = pin_label_for_catalog(scope);
            Ok(json!({
                "description": format!("[{pin}] Locus identity context for the agent system prompt"),
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": text
                    }
                }]
            }))
        }
        other => Err(rpc_error(-32602, format!("unknown prompt: {other}"))),
    }
}

fn build_locus_context_prompt(scope: &RequestScope) -> String {
    let s = match store() {
        Ok(s) => s,
        Err(e) => {
            return format!(
                "## Locus identity context\n\nStore unavailable ({e}). Treat session as unpinned. Agents cannot pin — ask the human to run `locus pin <alias>`."
            );
        }
    };
    let _ = scope_drift(&s, scope);

    let mut lines = vec![
        "## Locus identity context".into(),
        String::new(),
        "You are operating under the Locus identity plane. Credentials and account selectors are resolved at the gate — not in the prompt.".into(),
        String::new(),
        "### Hard rules".into(),
        "- You **cannot pin** or switch tenants. If the wrong account is active, ask the human to run `locus pin <alias>` / `locus enter <alias>` (or surface `locus_request_pin` / `locus_enter_hint`).".into(),
        "- Call `locus_whoami`, `locus_safe_next`, or read resource `locus://session` before infrastructure mutations.".into(),
        "- When stuck (unpinned, approval-blocked, freeze, doctor issues): call `locus_safe_next` for the single best next action.".into(),
        "- Do **not** invent or override frozen `project_ref`, `team_id`, orgs, or repos.".into(),
        "- Unpinned sessions only expose `locus_*` control tools — there is no ambient personal fallthrough.".into(),
        String::new(),
    ];

    match scope_whoami(&s, scope) {
        Ok(w) => {
            lines.push("### Active pin".into());
            if let Some(t) = &scope.tenant {
                lines.push(format!("- **grant_id**: `{}` (multi-tenant)", t.grant_id));
            }
            lines.push(format!("- **binding**: `{}`", w.binding_alias));
            lines.push(format!("- **tenant**: `{}`", w.tenant));
            lines.push(format!("- **binding_id**: `{}`", w.binding_id));
            lines.push(format!("- **session_id**: `{}`", w.session_id));
            lines.push(format!("- **seal_ok**: {}", w.seal_ok));
            lines.push(format!("- **frozen**: {}", w.frozen));
            if let Some(ref reason) = w.frozen_reason {
                lines.push(format!("- **frozen_reason**: {reason}"));
            }
            lines.push(format!("- **mode**: {}", w.mode));
            if !w.namespaces.is_empty() {
                lines.push(format!("- **namespaces**: {}", w.namespaces.join(", ")));
            }
            lines.push(format!("- **expires_at**: {}", w.expires_at));
            lines.push(String::new());
            lines.push("### Frozen scopes (providers)".into());
            if w.providers.is_empty() {
                lines.push("- (no providers on this binding)".into());
            } else {
                for p in &w.providers {
                    let mut scope_bits = Vec::new();
                    if let Some(ref r) = p.project_ref {
                        scope_bits.push(format!("project_ref={r}"));
                    }
                    if let Some(ref t) = p.team_id {
                        scope_bits.push(format!("team_id={t}"));
                    }
                    if let Some(ref a) = p.account_id {
                        scope_bits.push(format!("account_id={a}"));
                    }
                    if !p.orgs.is_empty() {
                        scope_bits.push(format!("orgs={}", p.orgs.join(",")));
                    }
                    if p.read_only == Some(true) {
                        scope_bits.push("read_only".into());
                    }
                    let scope = if scope_bits.is_empty() {
                        "(open within provider adapter)".into()
                    } else {
                        scope_bits.join("; ")
                    };
                    lines.push(format!(
                        "- **{}** account=`{}` credential=`{}` — {scope}",
                        p.provider, p.account, p.credential.source
                    ));
                }
            }
        }
        Err(locus_core::LocusError::ExecutorAuthorityUnavailable(_)) => {
            lines.push("### Active pin".into());
            lines.push("- **pinned**: unknown (not observable from this server)".into());
            lines.push(format!("- {EXECUTOR_AUTHORITY_HINT}"));
        }
        Err(_) => {
            lines.push("### Active pin".into());
            lines.push("- **pinned**: false".into());
            lines.push(
                "- No sealed session. Provider tools are unavailable until a human pins a binding."
                    .into(),
            );
        }
    }

    match find_workspace(&cwd()) {
        Ok(Some((path, cfg))) => {
            lines.push(String::new());
            lines.push("### Workspace".into());
            lines.push(format!("- **path**: `{}`", path.display()));
            if let Some(ref d) = cfg.default_binding {
                lines.push(format!("- **default_binding**: `{d}`"));
            }
            if !cfg.allowed_bindings.is_empty() {
                lines.push(format!(
                    "- **allowed_bindings**: {}",
                    cfg.allowed_bindings.join(", ")
                ));
            }
            lines.push(format!("- **require_pin**: {}", cfg.require_pin));
        }
        Ok(None) => {}
        Err(_) => {
            lines.push(String::new());
            lines.push("### Workspace".into());
            lines.push("- **status**: `unsafe` — policy is invalid or unreadable; do not use provider tools and run `locus doctor`.".into());
        }
    }

    lines.push(String::new());
    lines.push("### Resources".into());
    lines.push("- `locus://session` — whoami JSON".into());
    lines.push("- `locus://doctor` — doctor lite / drift".into());
    lines.push("- `locus://bindings` — configured binding summaries".into());

    lines.join("\n")
}

// ─── Tools list / call ──────────────────────────────────────────────────────

/// What to do when a provider worker cannot start or a call into it fails.
const WORKER_FAILED_HINT: &str = "The provider worker is not usable. Human: run `locus doctor` for the cause, check the binding's upstream with `locus upstream list`, and retry; the pin itself is unaffected.";

/// Error body for `locus_whoami`. A server launched without an executor
/// capability (the plain client entry) cannot observe the pin at all; it must
/// not claim `pinned: false` or tell the human to re-pin, which never helps.
fn whoami_error_body(e: &locus_core::LocusError) -> Value {
    if matches!(e, locus_core::LocusError::ExecutorAuthorityUnavailable(_)) {
        return json!({
            "pinned": Value::Null,
            "status": EXECUTOR_AUTHORITY_ISSUE,
            "error": e.to_string(),
            "hint": EXECUTOR_AUTHORITY_HINT,
        });
    }
    // A pin file exists but cannot be used (expired TTL, bad seal, dead
    // broker, unreadable session): report it as pinned-but-broken. `pinned:
    // false` reads as "no pin — just pin again", which names commands the
    // store refuses for exactly these states.
    if locus_core::recovery::is_stale_pin_error(e) {
        let alias = store()
            .ok()
            .and_then(|s| s.active_session().ok().flatten())
            .map(|sess| sess.binding_alias);
        return json!({
            "pinned": true,
            "expired": matches!(e, locus_core::LocusError::SessionExpired(_)),
            "error": e.to_string(),
            "hint": format!(
                "Pin present but unusable — human recovery: {}",
                locus_core::recovery::recovery_for_error(e, alias.as_deref())
            ),
        });
    }
    json!({
        "pinned": false,
        "error": e.to_string(),
        "hint": "Run `locus pin <alias>` in this workspace. Agents: locus_enter_hint."
    })
}

/// Map tools to MCP list payload; ensure `locus_whoami` first + locus tags.
fn tools_list_payload(mut tools: Vec<AdapterTool>, pin_alias: Option<&str>) -> Value {
    tag_tool_descriptions(&mut tools, pin_alias);
    ensure_whoami_first(&mut tools);
    let list: Vec<Value> = tools
        .into_iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": t.input_schema,
            })
        })
        .collect();
    json!({ "tools": list })
}

fn ensure_whoami_first(tools: &mut Vec<AdapterTool>) {
    if let Some(i) = tools.iter().position(|t| t.name == "locus_whoami") {
        if i != 0 {
            let t = tools.remove(i);
            tools.insert(0, t);
        }
    }
}

/// Prefix every tool description with `[locus:<alias|unpinned>]`.
fn tag_tool_descriptions(tools: &mut [AdapterTool], pin_alias: Option<&str>) {
    for t in tools.iter_mut() {
        if t.description.starts_with("[locus:") {
            continue;
        }
        let tag = if t.name.starts_with("locus_") {
            match pin_alias {
                Some(a) => format!("[locus:{a}]"),
                None => "[locus:unpinned]".into(),
            }
        } else if let Some((alias, _)) = split_namespaced_tool(&t.name) {
            format!("[locus:{alias}]")
        } else {
            match pin_alias {
                Some(a) => format!("[locus:{a}]"),
                None => "[locus:unpinned]".into(),
            }
        };
        // Drop legacy `[alias] ` prefix from namespaced soft-fail path if present.
        let rest = t.description.as_str();
        let rest = if rest.starts_with('[') && !rest.starts_with("[locus:") {
            if let Some(idx) = rest.find("] ") {
                &rest[idx + 2..]
            } else {
                rest
            }
        } else {
            rest
        };
        t.description = format!("{tag} {rest}");
    }
}

/// Policy-aware presentation shaping of the provider tool catalog.
///
/// Per tool: resolve the owning binding and the bare `provider.tool` name
/// (stripping the `alias__` namespace prefix so policy globs see the exact
/// string the call gate evaluates), then delegate to
/// [`locus_core::adapters::shape_catalog_tool`]:
/// - destructive tools of a `read_only = true` provider scope are omitted;
/// - `require_approval`-gated tools get a description marker.
///
/// Presentation only — call-time enforcement is untouched, and a hidden tool
/// invoked anyway still hits the same call-time denial. Control (`locus_*`)
/// tools never pass through here.
fn shape_provider_catalog(
    tools: Vec<AdapterTool>,
    session: &Session,
    bindings: &[(String, Binding)],
) -> Vec<AdapterTool> {
    let mut out = Vec::with_capacity(tools.len());
    for mut t in tools {
        // Resolve (binding, bare name) without holding a borrow on `t`.
        let resolved: Option<(&Binding, String)> = if session.is_namespaced() {
            split_namespaced_tool(&t.name).and_then(|(alias, bare)| {
                bindings
                    .iter()
                    .find(|(a, _)| a == alias)
                    .map(|(_, b)| (b, bare.to_string()))
            })
        } else {
            bindings.first().map(|(_, b)| (b, t.name.clone()))
        };
        let keep = match resolved {
            Some((binding, bare)) => {
                locus_core::adapters::shape_catalog_tool(binding, &bare, &mut t)
            }
            // Unresolvable owner (should not happen): leave listing untouched —
            // shaping is presentation-only and never a gate.
            None => true,
        };
        if keep {
            out.push(t);
        }
    }
    out
}

/// Unpinned / frozen / invalid seal ⇒ only locus_* control tools.
/// Healthy pin ⇒ control + provider tools (synthetic + upstream MCP when declared).
/// Namespaced multi-bind prefixes tools as `alias__tool`.
fn handle_tools_list(scope: &RequestScope) -> std::result::Result<Value, Value> {
    if let Some(broker) = SWARM_BROKER.get() {
        let s = store().map_err(|_| rpc_error(-32000, "swarm store unavailable".into()))?;
        // Even control tools disappear when the grant/session is unhealthy.
        // The existing catalog builder still enforces every binding policy and
        // anchor check; the graph is an additional intersection, never a union.
        let catalog = if swarm_scope_healthy(&s, scope) {
            handle_binding_tools_list(scope)?
        } else {
            json!({"tools": []})
        };
        return broker
            .filter_catalog(&s, scope.tenant.as_ref(), catalog)
            .map_err(|_| rpc_error(-32000, "swarm audit unavailable".into()));
    }
    handle_binding_tools_list(scope)
}

fn swarm_scope_healthy(s: &Store, scope: &RequestScope) -> bool {
    scope
        .tenant
        .as_ref()
        .is_some_and(|t| tenant_grant_recheck(s, t).is_ok())
        && scope_drift(s, scope).is_ok_and(|drift| drift.ok)
        && scope.anchor.get().is_none_or(|a| {
            anchor_matches_current(&a, scope_identity_observation(s, scope).as_ref())
        })
}

fn handle_binding_tools_list(scope: &RequestScope) -> std::result::Result<Value, Value> {
    // Advisory auto-pin probe when still unpinned (once per process; never
    // grants authority). Tenant scopes never touch the global pin.
    if scope.tenant.is_none() {
        let _ = maybe_mcp_auto_pin();
    }

    let s = store().map_err(|e| rpc_error(-32000, e.to_string()))?;
    // Heartbeat on every tools/list: freeze session if binding material drifted.
    let (drift, checked) =
        scope_drift_checked(&s, scope).map_err(|e| rpc_error(-32000, e.to_string()))?;

    // Control tools always. `locus_providers` when a pin exists (even frozen).
    let mut tools: Vec<AdapterTool> = control_tools(drift.pinned);
    let pin_alias = drift.binding_alias.clone();

    // Anchor check BEFORE the drift early-return so the catalog reflects the
    // anchored identity even when a cross-process re-pin staled the executor
    // grant (drift unhealthy but identity fields populated).
    let session_anchor = scope.anchor.get();
    if let (Some(anchored), true) = (&session_anchor, drift.pinned) {
        if let Some(current) = anchor::drift_observation(&drift) {
            if !anchored.same_primary_identity(&current) {
                return Ok(tools_list_payload(
                    control_tools(true),
                    Some(anchored.binding_alias.as_str()),
                ));
            }
        }
    }

    // Privileged provider catalog only when runtime is healthy (pinned, seal ok,
    // unfrozen, unexpired, binding matches). Fail closed otherwise.
    if !drift.ok {
        debug_assert!(tools.iter().all(|t| t.name.starts_with("locus_")));
        return Ok(tools_list_payload(tools, pin_alias.as_deref()));
    }

    if let Some((ref session, ref bindings)) = checked {
        // Belt + suspenders: frozen session never lists provider tools.
        if session.is_frozen() {
            return Ok(tools_list_payload(
                tools,
                Some(session.binding_alias.as_str()),
            ));
        }
        // Anchor observe on the healthy catalog path: establish on the first
        // healthy pinned observation; on mismatch collapse to control tools
        // tagged with the ANCHORED alias (fail closed, session-local).
        let obs = anchor::observation(session, bindings);
        match scope.anchor.observe(&obs, true) {
            Some(AnchorDecision::Mismatch { anchored }) => {
                if scope.anchor.note_mismatch(&anchored, &obs) {
                    audit_anchor_event(
                        "mcp.anchor_mismatch",
                        &anchored.binding_alias,
                        json!({
                            "anchored": anchor::identity_json(&anchored),
                            "current": anchor::identity_json(&obs),
                            "underlying_issues": [],
                        }),
                    );
                }
                return Ok(tools_list_payload(
                    tools,
                    Some(anchored.binding_alias.as_str()),
                ));
            }
            Some(AnchorDecision::Established) => {
                audit_anchor_event(
                    "mcp.anchor_established",
                    &obs.binding_alias,
                    json!({ "anchor": anchor::identity_json(&obs) }),
                );
            }
            Some(AnchorDecision::Repinned) => {
                audit_anchor_event(
                    "mcp.anchor_repin",
                    &obs.binding_alias,
                    json!({ "anchor": anchor::identity_json(&obs) }),
                );
            }
            Some(AnchorDecision::Match) | None => {}
        }
        tools.extend(peers::catalog(scope, bindings));
        let mgr = worker_manager()
            .lock()
            .map_err(|_| rpc_error(-32000, "worker manager lock poisoned".into()))?;
        routes()
            .validate(session, bindings)
            .map_err(|e| rpc_error(-32000, format!("invalid_route: {e}")))?;
        // Discovery is side-effect free: merge synthetic tools and schemas from
        // workers that were already started by an authorized call. Never spawn
        // a credential-bearing child from tools/list.
        tools.extend(shape_provider_catalog(
            mgr.tools_for_session(session, bindings)
                .into_iter()
                .filter(|tool| routes().allows_tool(&tool.name))
                .collect(),
            session,
            bindings,
        ));
        return Ok(tools_list_payload(
            tools,
            Some(session.binding_alias.as_str()),
        ));
    }
    Ok(tools_list_payload(tools, pin_alias.as_deref()))
}

/// Control tools publish closed schemas (`additionalProperties: false`); hold
/// calls to them before dispatch. An unknown `locus_*` name, a non-object
/// `arguments`, or a key the schema does not declare is a JSON-RPC -32602,
/// the same answer an unknown provider tool gets. Value checks (blank or
/// non-string `alias`, ...) stay in the tools so they can name the next step.
fn check_control_args(name: &str, args: &Value) -> std::result::Result<(), Value> {
    let Some(tool) = locus_core::control_tool(name, true) else {
        // A mistyped control name (`locus_whoam`) names the tool it was
        // probably meant to be, so the agent retries instead of listing.
        let names: Vec<String> = control_tools(true)
            .iter()
            .map(|t| t.name.to_string())
            .collect();
        let hint = locus_core::nearest_alias(name, &names)
            .map(|n| format!(" Did you mean `{n}`?"))
            .unwrap_or_default();
        return Err(rpc_error(
            -32602,
            format!("unknown tool `{name}`: control tools are listed by tools/list.{hint}"),
        ));
    };
    let Some(obj) = args.as_object() else {
        return Err(rpc_error(
            -32602,
            format!("invalid arguments for `{name}`: expected a JSON object"),
        ));
    };
    let declared = tool
        .input_schema
        .get("properties")
        .and_then(Value::as_object);
    let mut undeclared: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| !declared.is_some_and(|d| d.contains_key(*k)))
        .collect();
    if undeclared.is_empty() {
        return Ok(());
    }
    undeclared.sort_unstable();
    let mut allowed: Vec<&str> = declared
        .map(|d| d.keys().map(String::as_str).collect())
        .unwrap_or_default();
    allowed.sort_unstable();
    let allowed_owned: Vec<String> = allowed.iter().map(|k| k.to_string()).collect();
    let suggestions: Vec<String> = undeclared
        .iter()
        .filter_map(|k| {
            locus_core::nearest_alias(k, &allowed_owned).map(|near| format!("`{k}` -> `{near}`"))
        })
        .collect();
    let hint = if suggestions.is_empty() {
        String::new()
    } else {
        format!(" Did you mean {}?", suggestions.join(", "))
    };
    Err(rpc_error(
        -32602,
        format!(
            "invalid arguments for `{name}`: undeclared argument(s) [{}]; the schema allows [{}] (additionalProperties: false).{hint}",
            undeclared.join(", "),
            allowed.join(", ")
        ),
    ))
}

fn handle_tools_call(params: &Value, scope: &RequestScope) -> std::result::Result<Value, Value> {
    let name = params
        .get("name")
        .and_then(|n| n.as_str())
        .ok_or_else(|| rpc_error(-32602, "missing tool name".into()))?;
    if let Some(broker) = SWARM_BROKER.get() {
        let s = store().map_err(|_| rpc_error(-32000, "swarm store unavailable".into()))?;
        let healthy = swarm_scope_healthy(&s, scope);
        let allowed = broker
            .authorize_call(&s, scope.tenant.as_ref(), name, healthy)
            .map_err(|_| rpc_error(-32000, "swarm audit unavailable".into()))?;
        if !allowed {
            return Err(rpc_error(
                -32003,
                "tool unavailable for this swarm agent".into(),
            ));
        }
    }
    let args = match params.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(v) => v.clone(),
    };

    // Control tools (allowed even when frozen — whoami/status/heartbeat report freeze)
    if name.starts_with("locus_") {
        check_control_args(name, &args)?;
        return call_control(name, &args, scope);
    }

    // Every provider tool is `provider.tool` (namespaced: `alias__provider.tool`),
    // so a dotless name is unknown to every binding. Say so before the runtime
    // health checks: the answer needs no pin and reveals nothing about one.
    if !name.contains('.') {
        return Err(rpc_error(
            -32602,
            format!(
                "unknown tool `{name}`: provider tools are named `provider.tool` and control tools `locus_*`; see tools/list"
            ),
        ));
    }

    // Provider tools require a healthy pin
    let s = store().map_err(|e| rpc_error(-32000, e.to_string()))?;

    // Continuous drift check — freezes session if binding file mutated. A
    // healthy check also yields the session and bindings it accepted.
    let (drift, checked) =
        scope_drift_checked(&s, scope).map_err(|e| rpc_error(-32000, e.to_string()))?;

    // Tenant grant death (revoked / expired / swept) outranks every other
    // refusal — never a silent identity fallback.
    if let Some(t) = &scope.tenant {
        if let Some(issue) = drift
            .issues
            .iter()
            .find(|i| i.starts_with("grant_"))
            .cloned()
        {
            return Ok(tool_text(
                json!({
                    "error": issue,
                    "grant_id": t.grant_id,
                    "safe_next": format!("locus mcp mint --binding {}", t.binding_alias),
                    "hint": "this tenant grant is no longer valid; the operator must mint a fresh token",
                }),
                true,
            ));
        }
    }

    // Anchored-identity check BEFORE the drift early-returns: a cross-process
    // re-pin stales the executor grant, so drift is already unhealthy — the
    // wrong-account refusal (`pin_changed`) must outrank `runtime_unhealthy`.
    // RuntimeDrift carries identity fields even when unhealthy; drift.issues
    // ride along as underlying_issues so the authority-plane facts stay
    // visible. Establishment never happens here (unhealthy observations).
    let session_anchor = scope.anchor.get();
    if let (Some(anchored), true) = (&session_anchor, drift.pinned) {
        if let Some(current) = anchor::drift_observation(&drift) {
            if !anchored.same_primary_identity(&current) {
                return Ok(pin_changed_refusal(
                    &scope.anchor,
                    anchored,
                    &current,
                    &drift.issues,
                ));
            }
        }
    }

    // Fail closed on any unhealthy runtime (invalid seal, freeze, expiry, drift).
    if !drift.ok {
        if !drift.pinned {
            let mut body = json!({
                "error": "not_pinned",
                "issues": drift.issues,
                "hint": "Human must run: locus enter <alias> (or `locus pin <alias>`). Agents: locus_enter_hint / locus_request_pin."
            });
            attach_anchor_context(&mut body, session_anchor.as_ref());
            return Ok(tool_text(body, true));
        }
        if !drift.seal_ok {
            return Ok(tool_text(
                json!({
                    "error": "invalid_seal",
                    "issues": drift.issues,
                    "hint": "Session seal is invalid — `locus pin`/`enter` refuse it until cleared. Human: `locus leave --force` then `locus enter <alias>`.",
                }),
                true,
            ));
        }
        if drift.frozen {
            return Ok(tool_text(
                json!({
                    "error": "session_frozen: re-pin",
                    "reason": drift.issues,
                    "hint": "Binding changed under the active pin. Human: `locus enter <alias>` re-pins directly; if enter refuses, `locus leave --force` first.",
                }),
                true,
            ));
        }
        if drift.expired {
            if let Some(t) = &scope.tenant {
                return Ok(tool_text(
                    json!({
                        "error": "grant_expired",
                        "grant_id": t.grant_id,
                        "issues": drift.issues,
                        "safe_next": format!("locus mcp mint --binding {}", t.binding_alias),
                        "hint": "grant TTL elapsed; the operator must mint a fresh tenant token",
                    }),
                    true,
                ));
            }
            let recovery = locus_core::recovery::stale_pin_recovery(drift.binding_alias.as_deref());
            return Ok(tool_text(
                json!({
                    "error": "session_expired",
                    "issues": drift.issues,
                    "hint": format!(
                        "Pin TTL expired — `locus pin`/`enter` refuse an expired pin until it is \
                         cleared. Human: {recovery}"
                    ),
                }),
                true,
            ));
        }
        return Ok(tool_text(
            json!({
                "error": "runtime_unhealthy",
                "hint": runtime_unhealthy_hint(&drift.issues),
                "issues": drift.issues,
            }),
            true,
        ));
    }

    let Some((session, bindings)) = checked else {
        let mut body = json!({
            "error": "runtime_unhealthy",
            "hint": "The drift check did not return the pinned bindings. Run `locus verify session --json`."
        });
        attach_anchor_context(&mut body, session_anchor.as_ref());
        return Ok(tool_text(body, true));
    };

    if session.is_frozen() {
        return Ok(tool_text(
            json!({
                "error": "session_frozen: re-pin",
                "reason": session.frozen_reason,
                "hint": "Binding changed under the active pin. Human: `locus enter <alias>` re-pins directly; if enter refuses, `locus leave --force` first."
            }),
            true,
        ));
    }

    // Healthy-path anchor observe against the SAME loaded (session, bindings)
    // handed to the provider gate below (window identical to today's drift
    // window; no store mutation). Establish on first healthy observation;
    // same-identity re-pin (`locus enter <same>`) re-anchors silently;
    // different identity fails closed with `pin_changed`.
    let obs = anchor::observation(&session, &bindings);
    match scope.anchor.observe(&obs, true) {
        Some(AnchorDecision::Established) => {
            audit_anchor_event(
                "mcp.anchor_established",
                &obs.binding_alias,
                json!({ "anchor": anchor::identity_json(&obs) }),
            );
        }
        Some(AnchorDecision::Repinned) => {
            audit_anchor_event(
                "mcp.anchor_repin",
                &obs.binding_alias,
                json!({ "anchor": anchor::identity_json(&obs) }),
            );
        }
        Some(AnchorDecision::Mismatch { anchored }) => {
            return Ok(pin_changed_refusal(&scope.anchor, &anchored, &obs, &[]));
        }
        Some(AnchorDecision::Match) | None => {}
    }

    if name.starts_with("locus.peers.") {
        return peers::call(scope, &session, &bindings, name, &args);
    }

    // Resolve target binding + un-prefixed tool name for namespaced sessions.
    let (binding, tool_name): (&Binding, &str) = if session.is_namespaced() {
        match split_namespaced_tool(name) {
            Some((alias, rest)) => {
                let b = bindings
                    .iter()
                    .find(|(a, _)| a == alias)
                    .map(|(_, b)| b)
                    .ok_or_else(|| {
                        rpc_error(
                            -32602,
                            format!("unknown namespace alias `{alias}` for tool `{name}`"),
                        )
                    })?;
                // Alias must be in this session
                if !session.all_aliases().iter().any(|a| a == alias) {
                    return Ok(tool_text(
                        json!({
                            "error": "namespace_not_in_session",
                            "alias": alias,
                            "tool": name,
                            "namespaces": session.all_aliases(),
                            "hint": format!(
                                "`{alias}` is not pinned in this session. Call a tool under one of the pinned aliases, or ask the human to run `locus enter {alias}` (pinned: {}).",
                                session.all_aliases().join(", ")
                            ),
                        }),
                        true,
                    ));
                }
                (b, rest)
            }
            None => {
                return Ok(tool_text(
                    json!({
                        "error": "namespaced_tool_required",
                        "detail": "This session is namespaced; call tools as `alias__tool` (e.g. acme__github.scope).",
                        "tool": name,
                        "namespaces": session.all_aliases(),
                    }),
                    true,
                ));
            }
        }
    } else {
        let b = primary_binding(&bindings)
            .ok_or_else(|| rpc_error(-32000, "pinned session has no bindings".into()))?;
        (b, name)
    };

    // Routing is an additional restriction, applied before policy admission,
    // approval records, credentials, adapters, or workers can have effects.
    if let Err(error) = routes().validate(&session, &bindings) {
        return Ok(tool_text(
            json!({"error": "invalid_route", "detail": error.to_string(),
                "hint": "The --route selection does not match the pinned binding. Relaunch locus-mcp with a provider the binding lists (`locus binding show <alias>`), or run `locus mcp --supervised` without --route."}),
            true,
        ));
    }
    if !routes().allows_tool(tool_name) {
        return Ok(tool_text(
            json!({"error": "route_not_enabled", "tool": name,
                "hint": "This provider is not selected by the server's launch configuration. Human: relaunch locus-mcp with `--route <provider>` (see `locus topic mcp`), or call a tool of a routed provider."}),
            true,
        ));
    }

    let principal_owned = session.principal.clone();
    let gate = ApprovalGate {
        store: &s,
        session_id: &session.session_id,
        principal: principal_owned.as_deref(),
    };

    // Signed community admission precedes credentials, worker startup and routing.
    let args = if let Some(provider) = binding
        .providers
        .iter()
        .find(|provider| tool_name.starts_with(&format!("{}.", provider.provider)))
    {
        match provider.community_tool_args(&binding.policy, tool_name, &args) {
            Ok(scoped) => scoped,
            Err(error) => {
                return Ok(tool_text(
                    json!({"error":"community_admission_denied", "detail":error.to_string(), "tool":name}),
                    true,
                ))
            }
        }
    } else {
        args
    };

    let synthetic = tools_for_binding(binding);
    let is_synthetic = synthetic.iter().any(|t| t.name == tool_name);

    if is_synthetic {
        match call_tool_gated(binding, tool_name, &args, Some(gate)) {
            Ok(r) => {
                let ticket = if r.ok {
                    s.mint_capability_ticket(&session.session_id, &binding.id, tool_name)
                        .ok()
                } else {
                    None
                };
                let ticket_id = ticket.as_ref().map(|t| t.ticket_id.as_str());
                audit_tool_block(&s, &binding.alias, tool_name, &r.content);
                audit_tool_call(
                    &s,
                    scope,
                    &binding.alias,
                    tool_name,
                    &session.session_id,
                    ticket_id,
                    r.ok,
                );
                Ok(tool_text(r.content, !r.ok))
            }
            Err(e) => Ok(tool_text(
                scope_or_err(&s, &binding.alias, tool_name, &args, e),
                true,
            )),
        }
    } else {
        // Upstream (or unknown) tool: policy + worker fan-out.
        match enforce_policy(binding, tool_name, &args, Some(gate)) {
            Ok(Some(blocked)) => {
                audit_tool_block(&s, &binding.alias, tool_name, &blocked.content);
                Ok(tool_text(blocked.content, true))
            }
            Ok(None) => {
                let Some(provider) = tool_name.split('.').next().filter(|p| !p.is_empty()) else {
                    return Ok(tool_text(
                        json!({ "error": "invalid_tool_name", "tool": name }),
                        true,
                    ));
                };
                if let Err(error) = route::check_upstream(binding, provider) {
                    return Ok(tool_text(
                        json!({"error": "worker_ensure_failed", "detail": error.to_string(), "tool": name,
                            "hint": WORKER_FAILED_HINT}),
                        true,
                    ));
                }
                let mut mgr = worker_manager()
                    .lock()
                    .map_err(|_| rpc_error(-32000, "worker manager lock poisoned".into()))?;
                if let Err(e) = mgr.ensure_provider(&session, binding, provider) {
                    return Ok(tool_text(
                        json!({
                            "error": "worker_ensure_failed",
                            "detail": e.to_string(),
                            "tool": name,
                            "hint": WORKER_FAILED_HINT,
                        }),
                        true,
                    ));
                }
                let ticket = s
                    .mint_capability_ticket(&session.session_id, &binding.id, tool_name)
                    .ok();
                let ticket_id = ticket.as_ref().map(|t| t.ticket_id.as_str());
                match mgr.call_tool(&session, binding, tool_name, &args) {
                    Ok(r) => {
                        audit_tool_call(
                            &s,
                            scope,
                            &binding.alias,
                            tool_name,
                            &session.session_id,
                            ticket_id,
                            r.ok,
                        );
                        Ok(tool_text(r.content, !r.ok))
                    }
                    Err(e) => Ok(tool_text(
                        json!({ "error": e.to_string(), "tool": name, "hint": WORKER_FAILED_HINT }),
                        true,
                    )),
                }
            }
            Err(e) => Ok(tool_text(json!({ "error": e.to_string() }), true)),
        }
    }
}

/// Audit successful tools/call path with optional capability `ticket_id` (not a secret).
/// Multi-tenant requests additionally stamp grant_id + http_session_id.
fn audit_tool_call(
    s: &Store,
    scope: &RequestScope,
    alias: &str,
    tool: &str,
    session_id: &str,
    ticket_id: Option<&str>,
    ok: bool,
) {
    let mut detail = json!({
        "tool": tool,
        "session_id": session_id,
        "ticket_id": ticket_id,
        "ok": ok,
    });
    if let Some(t) = &scope.tenant {
        detail["grant_id"] = json!(t.grant_id);
        if let AnchorScope::Http(id) = &scope.anchor {
            detail["http_session_id"] = json!(id);
        }
    }
    let _ = s.audit_deferred("mcp.tools_call", alias, Some(detail));
}

fn audit_tool_block(s: &Store, alias: &str, tool: &str, content: &Value) {
    // Never log raw tool args — digests + meta only (secrets stay out of audit).
    if let Some(err) = content.get("error").and_then(|v| v.as_str()) {
        if err == "requires_approval" {
            let _ = s.audit_deferred(
                "mcp.require_approval",
                alias,
                Some(json!({
                    "tool": tool,
                    "status": "pending",
                    "approval_id": content.get("approval_id"),
                    "args_digest": content.get("args_digest"),
                    "dual_control": content.get("dual_control"),
                    "grants": content.get("grants"),
                    "required_grants": content.get("required_grants"),
                    "approval_authority": content.get("approval_authority"),
                    "authoritative_path_enabled": content.get("authoritative_path_enabled"),
                    "detail": content.get("detail"),
                })),
            );
        }
    }
}

fn scope_or_err(
    s: &Store,
    alias: &str,
    tool: &str,
    args: &Value,
    e: locus_core::LocusError,
) -> Value {
    let msg = e.to_string();
    if msg.contains("scope freeze") {
        // Digest only — raw args may contain secrets or PII
        let _ = s.audit_deferred(
            "mcp.scope_freeze",
            alias,
            Some(json!({
                "tool": tool,
                "error": msg,
                "args_digest": locus_core::args_digest(args),
            })),
        );
    }
    json!({ "error": msg })
}

fn call_control(
    name: &str,
    args: &Value,
    scope: &RequestScope,
) -> std::result::Result<Value, Value> {
    // The control schemas are closed (additionalProperties: false); a
    // misspelled or mistyped argument is a tool error the model can correct,
    // never silently ignored.
    if let Err(e) = validate_control_args(name, args) {
        return Ok(tool_text(
            json!({
                "error": e.to_string(),
                "hint": format!("Retry `{name}` with only the arguments in its tools/list inputSchema."),
            }),
            true,
        ));
    }
    let s = store().map_err(|e| rpc_error(-32000, e.to_string()))?;
    // One pin verification per request: the heartbeat below (detect drift and
    // freeze when identity control tools are polled) also hands back, on a
    // healthy pin, the exact session + bindings the whoami / anchor
    // observation / status bodies would each re-resolve, re-seal,
    // re-validate and re-parse — up to four independent pin passes per
    // anchored `locus_whoami`. `drift` and `who` stay lazily-shared so arms
    // that need a verdict reuse it and the rest never pay for it; anything
    // the checked pin can't prove falls back to the call the arm made before.
    let preflight = matches!(
        name,
        "locus_whoami"
            | "locus_status"
            | "locus_providers"
            | "locus_heartbeat"
            | "locus_safe_next"
            | "locus_verify_session"
    );
    let mut drift: Option<locus_core::RuntimeDrift> = None;
    let mut checked: Option<ActiveBindings> = None;
    let mut who: Option<locus_core::Result<locus_core::Whoami>> = None;
    if preflight {
        if let Ok((d, c)) = scope_drift_checked(&s, scope) {
            drift = Some(d);
            checked = c;
        }
    }
    // Additive `mcp_anchor` block for identity-reporting control tools —
    // omitted entirely when this MCP session has no anchor (keeps unpinned
    // response shapes untouched). (report, current_matches_anchor).
    let anchor_report: Option<(Value, bool)> = if matches!(
        name,
        "locus_whoami"
            | "locus_status"
            | "locus_heartbeat"
            | "locus_safe_next"
            | "locus_verify_session"
    ) {
        scope.anchor.get().map(|a| {
            let who = shared_whoami(&s, scope, &checked, &mut who).as_ref().ok();
            let current = checked
                .as_ref()
                .map(|(session, bindings)| anchor::observation(session, bindings))
                .or_else(|| scope_identity_observation(&s, scope));
            mcp_anchor_report(&a, who, current.as_ref())
        })
    } else {
        None
    };
    let attach_report = |mut body: Value| -> Value {
        if let Some((report, _)) = &anchor_report {
            body["mcp_anchor"] = report.clone();
        }
        body
    };
    // Anchored-identity mismatch while a *different* pin is globally active
    // (not merely unpinned) — drives safe_next / verify_session overrides.
    let anchor_mismatch_active = anchor_report
        .as_ref()
        .map(|(report, matches)| {
            !matches
                && report
                    .get("current_alias")
                    .map(|v| !v.is_null())
                    .unwrap_or(false)
        })
        .unwrap_or(false);
    match name {
        "locus_safe_next" => {
            if let Some(t) = &scope.tenant {
                // Tenant-scoped: derived from this grant's drift only — never
                // the operator store's global safe_next.
                let drift = take_drift(&s, scope, &mut drift)
                    .map_err(|e| rpc_error(-32000, e.to_string()))?;
                let dead = drift
                    .issues
                    .iter()
                    .find(|i| i.starts_with("grant_"))
                    .cloned();
                let (action, command, ready) = match (&dead, drift.ok) {
                    (Some(issue), _) => (
                        issue.clone(),
                        Some(format!("locus mcp mint --binding {}", t.binding_alias)),
                        false,
                    ),
                    (None, true) => ("proceed".to_string(), None, true),
                    (None, false) => (
                        "remint_grant".to_string(),
                        Some(format!("locus mcp mint --binding {}", t.binding_alias)),
                        false,
                    ),
                };
                let body = attach_report(json!({
                    "scope": "tenant",
                    "grant_id": t.grant_id,
                    "ready": ready,
                    "action": action,
                    "command": command,
                    "issues": drift.issues,
                }));
                return Ok(tool_text(body, !ready));
            }
            let next =
                compute_safe_next(&s, &cwd()).map_err(|e| rpc_error(-32000, e.to_string()))?;
            let mut body = attach_report(serde_json::to_value(&next).unwrap_or(json!({})));
            let mut is_err = !next.ready;
            // A `re_pin` verdict is not masked: the pin is observably broken
            // (expired / bad seal / frozen) and neither `locus enter
            // <anchored>` nor a supervised launch can clear it — the human
            // recovery wins.
            if anchor_mismatch_active && next.action != "re_pin" {
                // Session-local override: the only safe next action is to
                // re-initialize this client (or restore the anchored pin).
                let anchored_alias = anchor_report
                    .as_ref()
                    .and_then(|(r, _)| r["anchored_alias"].as_str())
                    .unwrap_or("")
                    .to_string();
                body["action"] = json!("reinitialize_client");
                body["ready"] = json!(false);
                body["command"] = json!(format!("locus enter {anchored_alias}"));
                is_err = true;
            } else if next.action != "re_pin" {
                if let Some(issues) = drift
                    .take()
                    .or_else(|| scope_drift(&s, scope).ok())
                    .map(|d| d.issues)
                    .filter(|issues| !next.ready && has_executor_authority_issue(issues))
                {
                    // Plain client entry: the pin is unobservable from this
                    // process. `locus doctor` (operator capability) reports
                    // healthy, so pointing there loops; name the real fix.
                    body["action"] = json!("launch_supervised");
                    body["command"] = json!("locus mcp --supervised");
                    body["message"] = json!(EXECUTOR_AUTHORITY_HINT);
                    body["issues"] = json!(issues);
                    is_err = true;
                }
            }
            // Informational: isError only when not ready so agents notice the gate.
            Ok(tool_text(body, is_err))
        }
        "locus_whoami" => match shared_whoami(&s, scope, &checked, &mut who) {
            Ok(w) => {
                let mut body = serde_json::to_value(w).unwrap_or(json!({}));
                if let Some(t) = &scope.tenant {
                    body["grant_id"] = json!(t.grant_id);
                }
                Ok(tool_text(attach_report(body), false))
            }
            Err(e) => Ok(tool_text(attach_report(whoami_error_body(e)), true)),
        },
        "locus_status" => {
            if let Some(t) = &scope.tenant {
                let drift = take_drift(&s, scope, &mut drift)
                    .map_err(|e| rpc_error(-32000, e.to_string()))?;
                let body = attach_report(json!({
                    "pinned": drift.pinned,
                    "scope": "tenant",
                    "grant_id": t.grant_id,
                    "binding": drift.binding_alias,
                    "tenant": drift.tenant_session,
                    "session_id": drift.session_id,
                    "seal_ok": drift.seal_ok,
                    "expired": drift.expired,
                    "frozen": drift.frozen,
                    "issues": drift.issues,
                }));
                return Ok(tool_text(body, false));
            }
            let active = match &checked {
                Some((session, _)) => Some(session.clone()),
                None => s
                    .active_session()
                    .map_err(|e| rpc_error(-32000, e.to_string()))?,
            };
            match active {
                None => Ok(tool_text(
                    attach_report(json!({ "pinned": false, "status": "unpinned" })),
                    false,
                )),
                Some(session) => {
                    // A checked pin already proved the seal inside the drift
                    // check; only the fallback path pays for `seal_key` again.
                    let seal_ok = if checked.is_some() {
                        true
                    } else {
                        let key = s.seal_key().map_err(|e| rpc_error(-32000, e.to_string()))?;
                        session.verify_seal(&key).is_ok()
                    };
                    // The HMAC seal alone does not make a pin usable: its
                    // authority anchor (broker) may be retired or unobservable
                    // from this process. Report the same runtime verdict the
                    // provider gate uses so `pinned: true, seal_ok: true`
                    // never reads as "ready" when every provider call refuses.
                    // Reuse the preflight's verdict when it produced one.
                    let drift = drift.take().or_else(|| scope_drift(&s, scope).ok());
                    let ok = drift.as_ref().is_some_and(|d| d.ok);
                    let issues = drift.as_ref().map(|d| d.issues.clone()).unwrap_or_default();
                    let hint = if ok {
                        None
                    } else if has_executor_authority_issue(&issues) {
                        Some(EXECUTOR_AUTHORITY_HINT)
                    } else {
                        Some("pin present but not usable — call locus_heartbeat / locus_safe_next; a human may need to re-pin (`locus enter <alias>`; if enter is refused, `locus leave --force` first)")
                    };
                    Ok(tool_text(
                        attach_report(json!({
                            "pinned": true,
                            "ok": ok,
                            "binding": session.binding_alias,
                            "tenant": session.tenant,
                            "session_id": session.session_id,
                            "seal_ok": seal_ok,
                            "authority_anchor_ok": drift.as_ref().is_some_and(|d| d.authority_anchor_ok),
                            "expired": session.is_expired(),
                            "frozen": session.frozen,
                            "frozen_reason": session.frozen_reason,
                            "mode": if session.is_namespaced() { "namespaced" } else { "exclusive" },
                            "namespaces": session.all_aliases(),
                            "issues": issues,
                            "hint": hint,
                        })),
                        !ok,
                    ))
                }
            }
        }
        "locus_heartbeat" => {
            // Doctor-lite: full RuntimeDrift + operator hint. Never secrets.
            let drift =
                take_drift(&s, scope, &mut drift).map_err(|e| rpc_error(-32000, e.to_string()))?;
            let hint = if drift.ok {
                None
            } else if !drift.pinned {
                Some("not pinned — human: `locus enter <alias>` (or `locus pin <alias>`)")
            } else if drift.frozen {
                Some("session frozen after drift — human: `locus enter <alias>` re-pins directly; if enter refuses, `locus leave --force` first")
            } else if !drift.seal_ok {
                Some("invalid seal — `locus pin`/`enter` refuse it until cleared — human: `locus leave --force` then `locus enter <alias>`")
            } else if drift.expired {
                Some("pin TTL expired — `locus pin`/`enter` refuse it until cleared — human: `locus leave --force` then `locus enter <alias>`")
            } else if has_executor_authority_issue(&drift.issues) {
                Some(EXECUTOR_AUTHORITY_HINT)
            } else {
                Some("runtime unhealthy — run `locus doctor`")
            };
            let body = attach_report(json!({
                "ok": drift.ok,
                "pinned": drift.pinned,
                "seal_ok": drift.seal_ok,
                "frozen": drift.frozen,
                "expired": drift.expired,
                "binding": drift.binding_alias,
                "tenant": drift.tenant_session,
                "binding_id_match": drift.binding_id_match,
                "tenant_match": drift.tenant_match,
                "providers_match": drift.providers_match,
                "issues": drift.issues,
                "providers": drift.providers,
                "hint": hint,
                "runtime": drift,
            }));
            // Informational probe — isError only when unhealthy so agents notice.
            Ok(tool_text(body, !drift.ok))
        }
        "locus_enter_hint" if scope.tenant.is_some() => Ok(tool_text(
            json!({
                "error": "tenant_fixed_by_grant",
                "hint": "this session's tenant is fixed by its operator-minted grant; a different binding needs a new grant token (`locus mcp mint`)",
            }),
            true,
        )),
        "locus_enter_hint" => {
            let alias = args
                .get("alias")
                .and_then(|a| a.as_str())
                .map(str::trim)
                .filter(|a| !a.is_empty());
            let (enter_cmd, pin_cmd) = match alias {
                Some(a) => (format!("locus enter {a}"), format!("locus pin {a}")),
                None => ("locus enter".into(), "locus pin".into()),
            };
            let exists = alias.map(|a| s.load_binding(a).is_ok());
            if let Some(a) = alias {
                let _ = s.audit_deferred(
                    "mcp.enter_hint",
                    a,
                    Some(json!({ "binding_exists": exists })),
                );
            }
            if let (Some(a), Some(false)) = (alias, exists) {
                let (message, suggestion) = unknown_binding_message(&s, a);
                return Ok(tool_text(
                    json!({
                        "agents_cannot_pin": true,
                        "alias": a,
                        "binding_exists": false,
                        "did_you_mean": suggestion,
                        "message": message,
                    }),
                    true,
                ));
            }
            let message = match alias {
                Some(_) => format!(
                    "Agents cannot pin. Ask the human to run `{enter_cmd}` (or `{pin_cmd}`) in a terminal, then continue."
                ),
                None => "Agents cannot pin. Ask the human to run `locus enter <alias>` (or `locus pin <alias>`) in a terminal.".into(),
            };
            Ok(tool_text(
                json!({
                    "agents_cannot_pin": true,
                    "command": enter_cmd,
                    "pin_command": pin_cmd,
                    "alias": alias,
                    "binding_exists": exists,
                    "message": message,
                }),
                false,
            ))
        }
        "locus_list_bindings" => {
            // Tenant scopes see only their own grant's aliases (never the
            // operator's full binding roster).
            let list = resource_bindings_json(scope)?;
            Ok(tool_text(list, false))
        }
        "locus_request_pin" if scope.tenant.is_some() => {
            let t = scope.tenant.as_ref().expect("guarded");
            let _ = s.audit_deferred(
                "mcp.request_pin",
                &t.binding_alias,
                Some(json!({ "refused": "tenant_fixed_by_grant", "grant_id": t.grant_id })),
            );
            Ok(tool_text(
                json!({
                    "error": "tenant_fixed_by_grant",
                    "grant_id": t.grant_id,
                    "hint": "this session's tenant is fixed by its operator-minted grant; the operator must mint a new grant token for a different binding (`locus mcp mint --binding <alias>`)",
                }),
                true,
            ))
        }
        "locus_request_pin" => {
            let alias = args
                .get("alias")
                .and_then(|a| a.as_str())
                .map(str::trim)
                .unwrap_or("");
            if alias.is_empty() {
                return Ok(tool_text(
                    json!({
                        "error": "alias required",
                        "hint": "pass {\"alias\": \"<binding alias>\"}; locus_list_bindings lists the configured aliases",
                    }),
                    true,
                ));
            }
            // Verify binding exists
            let exists = s.load_binding(alias).is_ok();
            let _ = s.audit_deferred("mcp.request_pin", alias, Some(json!({ "exists": exists })));
            if !exists {
                // Audited above for forensics, but there is nothing to pin:
                // no request is pending and no `locus enter` would succeed.
                let (message, suggestion) = unknown_binding_message(&s, alias);
                return Ok(tool_text(
                    json!({
                        "requested": alias,
                        "binding_exists": false,
                        "did_you_mean": suggestion,
                        "message": message,
                    }),
                    true,
                ));
            }
            Ok(tool_text(
                json!({
                    "requested": alias,
                    "binding_exists": exists,
                    "message": format!(
                        "Pin request recorded for `{alias}`. Agents cannot pin themselves. \
                         Human: run `locus enter {alias}` (or `locus pin {alias}`) in the terminal, then continue."
                    ),
                    "command": format!("locus enter {alias}"),
                    "pin_command": format!("locus pin {alias}"),
                }),
                false,
            ))
        }
        "locus_providers" => match shared_whoami(&s, scope, &checked, &mut who) {
            Ok(w) => Ok(tool_text(json!({ "providers": &w.providers }), false)),
            // Same body as locus_whoami so an unobservable pin names the
            // supervised launch instead of a bare error string.
            Err(e) => Ok(tool_text(whoami_error_body(e), true)),
        },
        "locus_verify_claim" => {
            let text = args
                .get("text")
                .or_else(|| args.get("claim"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|t| !t.is_empty());
            let Some(text) = text else {
                return Ok(tool_text(
                    json!({
                        "error": "text (or claim) required — free-text assertion to score",
                        "hint": "pass {\"text\": \"<the claim to score>\"}",
                    }),
                    true,
                ));
            };
            let who = scope_whoami(&s, scope).ok();
            let result = verify_claim(text, who.as_ref());
            let binding = who
                .as_ref()
                .map(|w| w.binding_alias.as_str())
                .unwrap_or("-");
            let _ = s.audit_deferred(
                "mcp.verify_claim",
                binding,
                Some(json!({
                    "confidence": result.confidence.as_str(),
                    "needs_tool": result.needs_tool,
                    "signals": result.signals,
                    // Truncate claim in audit — never store huge blobs.
                    "claim_len": result.claim.len(),
                    "claim_preview": result.claim.chars().take(120).collect::<String>(),
                })),
            );
            Ok(tool_text(
                serde_json::to_value(&result).unwrap_or(json!({})),
                false,
            ))
        }
        "locus_verify_session" => {
            if let Some(t) = &scope.tenant {
                // Tenant-scoped pack: this grant's drift + whoami only. The
                // full operator pack (global doctor / global pin) must never
                // reach a tenant session.
                let drift = take_drift(&s, scope, &mut drift)
                    .map_err(|e| rpc_error(-32000, e.to_string()))?;
                let who = shared_whoami(&s, scope, &checked, &mut who).as_ref().ok();
                let session_ok = drift.ok && who.is_some();
                let body = attach_report(json!({
                    "scope": "tenant",
                    "grant_id": t.grant_id,
                    "session_ok": session_ok,
                    "whoami": who,
                    "runtime": drift,
                    "safe_next": {
                        "action": if session_ok { "proceed" } else { "remint_grant" },
                        "ready": session_ok,
                        "command": if session_ok { Value::Null } else {
                            json!(format!("locus mcp mint --binding {}", t.binding_alias))
                        },
                    },
                }));
                let _ = s.audit_deferred(
                    "mcp.verify_session",
                    &t.binding_alias,
                    Some(json!({
                        "session_ok": session_ok,
                        "grant_id": t.grant_id,
                        "scope": "tenant",
                    })),
                );
                return Ok(tool_text(body, false));
            }
            // Same pack as `locus verify session --json`. Available unpinned.
            // isError only on hard store failures — agents/hub gate on session_ok.
            let external =
                gather_doctor_external(&s, cwd()).map_err(|e| rpc_error(-32000, e.to_string()))?;
            let pack = verify_session(&s, &cwd(), external)
                .map_err(|e| rpc_error(-32000, e.to_string()))?;
            let binding = pack
                .whoami
                .as_ref()
                .map(|w| w.binding_alias.as_str())
                .unwrap_or("-");
            let _ = s.audit_deferred(
                "mcp.verify_session",
                binding,
                Some(json!({
                    // Keys aligned with the CLI's `verify.session` audit event.
                    "session_ok": pack.session_ok,
                    "safe_next": pack.safe_next.action,
                    "doctor_verdict": pack.doctor.verdict,
                    "doctor_ok": pack.doctor.ok,
                    "has_whoami": pack.whoami.is_some(),
                })),
            );
            let mut body = attach_report(serde_json::to_value(&pack).unwrap_or(json!({})));
            if anchor_mismatch_active {
                // Hub gating: an anchored-identity mismatch is a per-session
                // failure even when the global pin itself is healthy. The hub
                // gates on session_ok — force it false; isError stays false
                // (the pack itself returned fine).
                let anchored_alias = anchor_report
                    .as_ref()
                    .and_then(|(r, _)| r["anchored_alias"].as_str())
                    .unwrap_or("")
                    .to_string();
                body["session_ok"] = json!(false);
                body["mcp_anchor_mismatch"] = json!(true);
                body["safe_next"]["action"] = json!("reinitialize_client");
                body["safe_next"]["ready"] = json!(false);
                body["safe_next"]["command"] = json!(format!("locus enter {anchored_alias}"));
            }
            Ok(tool_text(body, false))
        }
        other => Ok(tool_text(
            json!({
                "error": format!("unknown control tool: {other}"),
                "hint": "Call tools/list for the available tools; provider tools need a pin (`locus enter <alias>`, then `locus mcp --supervised`).",
            }),
            true,
        )),
    }
}

fn tool_text(value: Value, is_error: bool) -> Value {
    // Compact JSON only — pretty-print embeds raw newlines that break NDJSON stdio.
    let text = match &value {
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
    };
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error
    })
}

#[cfg(test)]
mod whoami_error_tests {
    use super::*;

    #[test]
    fn whoami_error_without_executor_authority_does_not_claim_unpinned() {
        let body = whoami_error_body(&locus_core::LocusError::ExecutorAuthorityUnavailable(
            "this process requires a supervised executor capability".into(),
        ));
        assert!(body["pinned"].is_null());
        assert_eq!(body["status"], "executor_authority_unavailable");
        let hint = body["hint"].as_str().unwrap();
        assert!(hint.contains("locus mcp --supervised"));
        assert!(!hint.contains("Run `locus pin"));

        let other = whoami_error_body(&locus_core::LocusError::NotPinned);
        assert_eq!(other["pinned"], false);
        assert!(other["hint"].as_str().unwrap().contains("locus pin"));
    }
}

#[cfg(test)]
mod multi_tenant_tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<RunMode> {
        parse_run_mode(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn parse_run_mode_multi_tenant_requires_http() {
        // stdio + --multi-tenant is a startup error (fail closed).
        let err = parse(&["--multi-tenant"]).expect_err("stdio+MT must fail");
        assert!(err.to_string().contains("--http"), "{err}");

        let ok = parse(&["--http", "127.0.0.1:9123", "--multi-tenant"]).unwrap();
        assert!(ok.multi_tenant);
        assert!(ok.http_addr.is_some());

        let plain = parse(&["--http", "127.0.0.1:9123"]).unwrap();
        assert!(!plain.multi_tenant);

        let stdio = parse(&[]).unwrap();
        assert!(!stdio.multi_tenant);
        assert!(stdio.http_addr.is_none());
    }

    #[test]
    fn swarm_transport_requires_http_multi_tenant_and_one_manifest() {
        for args in [
            vec!["--swarm", "graph.json"],
            vec!["--http", "--swarm", "graph.json"],
            vec!["--http", "--multi-tenant", "--swarm"],
            vec![
                "--http",
                "--multi-tenant",
                "--swarm",
                "a.json",
                "--swarm",
                "b.json",
            ],
        ] {
            assert!(parse(&args).is_err());
        }
        let mode = parse(&[
            "--http",
            "127.0.0.1:9123",
            "--multi-tenant",
            "--swarm",
            "graph.json",
        ])
        .unwrap();
        assert_eq!(mode.swarm.as_deref(), Some(Path::new("graph.json")));
    }

    /// Call-site completeness guard: every direct global-identity read in this
    /// file must live in one of the tenantless-only helpers
    /// (`current_healthy_anchor`, `current_identity_observation`,
    /// `current_http_session_pin_summary`, `agent_instructions`,
    /// `http_mcp_capabilities` single-tenant branch) or in the scope helpers'
    /// own tenant-None arms. Any NEW direct call risks leaking the OPERATOR
    /// pin into a tenant session — route it through `resolve_scope_session` /
    /// `scope_whoami` / `scope_drift` instead, then update these counts.
    #[test]
    fn global_identity_reads_stay_in_scope_helpers() {
        let src = include_str!("lib.rs");
        let bindings_needle = format!("{}{}", "active_session_", "bindings()");
        let drift_needle = format!("{}{}", "check_drift_", "and_freeze()");
        let whoami_needle = format!("{}{}", "s.", "whoami()");
        assert_eq!(
            src.matches(bindings_needle.as_str()).count(),
            3,
            "unexpected direct active-session read added outside scope helpers"
        );
        assert_eq!(
            src.matches(drift_needle.as_str()).count(),
            2,
            "unexpected direct drift read added outside scope helpers"
        );
        assert_eq!(
            src.matches(whoami_needle.as_str()).count(),
            3,
            "unexpected direct whoami read added outside scope helpers"
        );
    }

    /// Tenant refusal bodies and dead-grant drift stay values-free.
    #[test]
    fn tenant_dead_drift_shapes() {
        let d = tenant_dead_drift("grant_expired");
        assert!(!d.ok);
        assert!(d.expired);
        assert_eq!(d.issues, vec!["grant_expired".to_string()]);
        let d = tenant_dead_drift("grant_revoked");
        assert!(!d.ok);
        assert!(!d.expired);
    }
}

#[cfg(test)]
mod http_read_tests {
    use super::*;
    use std::io::Cursor;

    #[allow(clippy::type_complexity)]
    fn parse(
        raw: &[u8],
    ) -> std::result::Result<(String, String, Vec<(String, String)>, Vec<u8>), HttpReadError> {
        let mut reader = Cursor::new(raw.to_vec());
        read_http_request(&mut reader)
    }

    #[test]
    fn parses_simple_post_with_body() {
        let raw = b"POST /mcp HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\n\r\nabcd";
        let (method, path, headers, body) = parse(raw).expect("parse");
        assert_eq!(method, "POST");
        assert_eq!(path, "/mcp");
        assert!(headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("host") && v == "x"));
        assert_eq!(body, b"abcd");
    }

    #[test]
    fn oversized_content_length_rejected_before_allocation() {
        let raw = format!(
            "POST /mcp HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            HTTP_MAX_BODY_BYTES + 1
        );
        match parse(raw.as_bytes()) {
            Err(HttpReadError::PayloadTooLarge { content_length }) => {
                assert_eq!(content_length, HTTP_MAX_BODY_BYTES + 1);
            }
            other => panic!("expected PayloadTooLarge, got {other:?}"),
        }
        // At the cap exactly: no 413 (body read may still hit EOF -> Fatal).
        let raw = format!("POST /mcp HTTP/1.1\r\nContent-Length: {HTTP_MAX_BODY_BYTES}\r\n\r\n");
        assert!(matches!(
            parse(raw.as_bytes()),
            Err(HttpReadError::Fatal(_))
        ));
    }

    #[test]
    fn too_many_header_fields_rejected() {
        let mut raw = String::from("GET /mcp HTTP/1.1\r\n");
        for i in 0..(HTTP_MAX_HEADER_COUNT + 1) {
            raw.push_str(&format!("X-H-{i}: v\r\n"));
        }
        raw.push_str("\r\n");
        assert!(matches!(
            parse(raw.as_bytes()),
            Err(HttpReadError::HeadersTooLarge)
        ));
    }

    #[test]
    fn oversized_header_bytes_rejected() {
        // One giant header line without ever reaching the blank line.
        let mut raw = String::from("GET /mcp HTTP/1.1\r\n");
        raw.push_str("X-Big: ");
        raw.push_str(&"a".repeat(HTTP_MAX_HEADER_BYTES + 1024));
        raw.push_str("\r\n\r\n");
        assert!(matches!(
            parse(raw.as_bytes()),
            Err(HttpReadError::HeadersTooLarge)
        ));
    }

    #[test]
    fn giant_request_line_rejected() {
        let mut raw = String::from("GET /");
        raw.push_str(&"a".repeat(HTTP_MAX_HEADER_BYTES + 1024));
        raw.push_str(" HTTP/1.1\r\n\r\n");
        assert!(matches!(
            parse(raw.as_bytes()),
            Err(HttpReadError::HeadersTooLarge)
        ));
    }
}

#[cfg(test)]
mod stdio_framing_tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn oversized_stdio_content_length_rejected_before_allocation() {
        let raw = format!("Content-Length: {}\r\n\r\n", HTTP_MAX_BODY_BYTES + 1);
        let mut reader = Cursor::new(raw.into_bytes());
        let err = read_message(&mut reader).expect_err("oversized frame must fail closed");
        let msg = err.to_string();
        assert!(
            msg.contains("exceeds max"),
            "error must name the cap violation: {msg}"
        );
    }

    #[test]
    fn stdio_content_length_at_cap_is_not_rejected_by_the_cap() {
        // Exactly at the cap: the length check passes; the truncated body then
        // fails on read_exact (EOF), not on the cap.
        let raw = format!("Content-Length: {HTTP_MAX_BODY_BYTES}\r\n\r\n");
        let mut reader = Cursor::new(raw.into_bytes());
        let err = read_message(&mut reader).expect_err("truncated body errors on read");
        assert!(
            !err.to_string().contains("exceeds max"),
            "cap must not fire at exactly the limit: {err}"
        );
    }

    #[test]
    fn query_flag_uses_the_shared_boolean_tokens() {
        assert!(query_flag("once", "once"));
        assert!(query_flag("a=1&once= YES ", "once"));
        assert!(query_flag("once=On", "once"));
        assert!(!query_flag("once=0", "once"));
        assert!(!query_flag("once=maybe", "once"));
        assert!(!query_flag("onceish=1", "once"));
        assert!(!query_flag("", "once"));
    }

    #[test]
    fn normal_framed_message_still_parses() {
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let raw = format!("Content-Length: {}\r\n\r\n{body}", body.len());
        let mut reader = Cursor::new(raw.into_bytes());
        let (msg, framing) = read_message(&mut reader).unwrap().unwrap();
        assert_eq!(framing, Framing::ContentLength);
        assert_eq!(msg["method"], "ping");
    }

    #[test]
    fn newline_free_flood_rejected_without_unbounded_buffering() {
        // A giant line with no terminator must fail closed at the cap instead
        // of growing a String until the process OOMs. Keep the test cheap:
        // exercise the helper directly at a tiny limit, then confirm
        // read_message wires it up by feeding a just-over-cap prefix.
        let mut reader = Cursor::new(vec![b'a'; 64]);
        let err = read_line_bounded(&mut reader, 16).expect_err("must fail closed");
        assert!(
            err.to_string().contains("no newline"),
            "error must name the missing terminator: {err}"
        );

        // At the read_message level: limit + 1 bytes, no newline → error, and
        // the reader consumed only limit + 1 bytes (bounded), not everything.
        let mut big = vec![b'x'; HTTP_MAX_BODY_BYTES + 4096];
        big.push(b'\n');
        let mut reader = Cursor::new(big);
        let err = read_message(&mut reader).expect_err("oversized NDJSON line must fail closed");
        assert!(err.to_string().contains("no newline"), "{err}");
        assert_eq!(reader.position() as usize, HTTP_MAX_BODY_BYTES + 1);
    }

    #[test]
    fn oversized_header_line_rejected() {
        let mut raw = b"Content-Type: application/json\r\n".to_vec();
        raw.extend(vec![b'h'; HTTP_MAX_HEADER_BYTES + 1024]);
        let mut reader = Cursor::new(raw);
        let err = read_message(&mut reader).expect_err("oversized header line must fail closed");
        assert!(err.to_string().contains("no newline"), "{err}");
    }

    #[test]
    fn header_line_flood_rejected() {
        let mut raw = String::from("Content-Type: application/json\r\n");
        for _ in 0..(HTTP_MAX_HEADER_COUNT + 8) {
            raw.push_str("X-Filler: y\r\n");
        }
        let mut reader = Cursor::new(raw.into_bytes());
        let err = read_message(&mut reader).expect_err("header flood must fail closed");
        assert!(err.to_string().contains("header lines"), "{err}");
    }

    #[test]
    fn long_blank_line_run_loops_instead_of_recursing() {
        // Regression: blank/garbage lines used to recurse once per line, so a
        // long run could exhaust the stack. Must now parse the trailing
        // message without deep recursion.
        let mut raw = "\n".repeat(200_000);
        raw.push_str("not-json\n"); // garbage line is skipped, not fatal
        raw.push_str(r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#);
        raw.push('\n');
        let mut reader = Cursor::new(raw.into_bytes());
        let (msg, framing) = read_message(&mut reader).unwrap().unwrap();
        assert_eq!(framing, Framing::Ndjson);
        assert_eq!(msg["id"], 7);
    }

    #[test]
    fn parse_error_after_content_length_stays_content_length_framed() {
        // A too-short Content-Length leaves the body tail on the wire; it is
        // read back as an NDJSON garbage line. Its Parse error must not go out
        // as a bare JSON line to a Content-Length client.
        let body = r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#;
        let raw = format!("Content-Length: {}\r\n\r\n{body}\r\n", body.len() - 3);
        let mut reader = Cursor::new(raw.into_bytes());
        let mut seen = false;
        let mut framings = Vec::new();
        while let Some((parsed, framing)) = read_frame(&mut reader).unwrap() {
            seen |= framing == Framing::ContentLength;
            assert!(parsed.is_err());
            framings.push((framing, parse_error_framing(seen, framing)));
        }
        assert_eq!(
            framings,
            vec![
                (Framing::ContentLength, Framing::ContentLength),
                (Framing::Ndjson, Framing::ContentLength),
            ]
        );
        // A pure NDJSON client keeps NDJSON replies.
        assert_eq!(parse_error_framing(false, Framing::Ndjson), Framing::Ndjson);
    }

    #[test]
    fn unparseable_frames_surface_as_parse_errors_and_framing_survives() {
        let mut raw = String::from("not-json\n");
        raw.push_str("Content-Length: 5\r\n\r\n{bad}");
        raw.push_str(r#"{"jsonrpc":"2.0","id":8,"method":"ping"}"#);
        raw.push('\n');
        let mut reader = Cursor::new(raw.into_bytes());

        let (parsed, framing) = read_frame(&mut reader).unwrap().unwrap();
        assert_eq!(framing, Framing::Ndjson);
        let resp = parse_error_response(&parsed.expect_err("garbage line"));
        assert_eq!(resp["error"]["code"], -32700);
        assert_eq!(resp["id"], Value::Null);

        let (parsed, framing) = read_frame(&mut reader).unwrap().unwrap();
        assert_eq!(framing, Framing::ContentLength);
        assert!(parsed.is_err(), "garbage Content-Length body");

        let (parsed, _) = read_frame(&mut reader).unwrap().unwrap();
        assert_eq!(parsed.unwrap()["id"], 8);
    }

    #[test]
    fn bounded_line_at_exact_limit_with_newline_passes() {
        // limit bytes of payload + '\n' is exactly limit + 1 raw bytes and
        // must still be accepted (the cap is on unterminated growth).
        let mut raw = vec![b'a'; 16];
        raw.push(b'\n');
        let mut reader = Cursor::new(raw);
        let line = read_line_bounded(&mut reader, 17).unwrap().unwrap();
        assert_eq!(line.len(), 17);
    }
}

#[cfg(test)]
mod token_auth_tests {
    use super::*;

    fn h(k: &str, v: &str) -> Vec<(String, String)> {
        vec![(k.into(), v.into())]
    }

    #[test]
    fn bearer_authorization_accepted() {
        assert!(http_token_ok(
            &h("Authorization", "Bearer sekrit"),
            "sekrit"
        ));
        assert!(http_token_ok(
            &h("authorization", "bearer sekrit"),
            "sekrit"
        ));
        assert!(http_token_ok(&h("X-Locus-Token", "sekrit"), "sekrit"));
        assert!(http_token_ok(&h("X-Locus-MCP-Token", "sekrit"), "sekrit"));
    }

    #[test]
    fn raw_authorization_fallback_removed() {
        // Through v0.4.0 a schemeless Authorization value was accepted; the
        // fallback is gone — Bearer-only now.
        assert!(!http_token_ok(&h("Authorization", "sekrit"), "sekrit"));
        assert!(!http_token_ok(&h("authorization", "sekrit"), "sekrit"));
        // Other schemes never matched and still must not.
        assert!(!http_token_ok(
            &h("Authorization", "Basic sekrit"),
            "sekrit"
        ));
        // Wrong token still denied under Bearer.
        assert!(!http_token_ok(
            &h("Authorization", "Bearer wrong"),
            "sekrit"
        ));
        assert!(!http_token_ok(&[], "sekrit"));
    }
}

#[cfg(test)]
mod anchor_health_tests {
    use super::*;
    use crate::anchor::NamespaceAnchor;

    fn sample(alias: &str, id: &str, tenant: &str, mode: &str) -> SessionAnchor {
        SessionAnchor {
            binding_id: id.into(),
            binding_alias: alias.into(),
            tenant: tenant.into(),
            mode: mode.into(),
            namespaces: Vec::new(),
            session_id: "sess".into(),
            backing: None,
            anchored_at_unix: 1,
        }
    }

    /// Regression: health surfaces must use the SAME identity comparison as
    /// the provider gate — a mode/namespace change with identical primary
    /// identity refuses provider tools, so it must read as a mismatch here
    /// too (session_ok=false), not as healthy via primary-only matching.
    #[test]
    fn full_observation_trips_on_mode_and_namespace_changes() {
        let anchored = sample("acme", "bnd_acme", "acme-corp", "exclusive");

        // Same primary identity, different mode → provider gate refuses →
        // health must mismatch.
        let mode_changed = sample("acme", "bnd_acme", "acme-corp", "namespaced");
        assert!(anchored.same_primary_identity(&mode_changed));
        assert!(!anchor_matches_current(&anchored, Some(&mode_changed)));

        // Identical full identity matches.
        let same = sample("acme", "bnd_acme", "acme-corp", "exclusive");
        assert!(anchor_matches_current(&anchored, Some(&same)));

        // Namespace set change with identical primary identity mismatches.
        let mut ns_anchor = sample("acme", "bnd_acme", "acme-corp", "namespaced");
        ns_anchor.namespaces = vec![NamespaceAnchor {
            alias: "alpha".into(),
            binding_id: "bnd_alpha".into(),
            tenant: "alpha-corp".into(),
        }];
        let mut ns_changed = ns_anchor.clone();
        ns_changed.namespaces[0].tenant = "other-corp".into();
        assert!(ns_anchor.same_primary_identity(&ns_changed));
        assert!(!anchor_matches_current(&ns_anchor, Some(&ns_changed)));
        assert!(anchor_matches_current(&ns_anchor, Some(&ns_anchor.clone())));
    }

    /// Primary-only comparison applies only when just the drift identity
    /// exists (empty mode); no observation never matches (fail closed).
    #[test]
    fn drift_only_observation_compares_primary_and_none_never_matches() {
        let anchored = sample("acme", "bnd_acme", "acme-corp", "exclusive");

        let drift_same = sample("acme", "bnd_acme", "acme-corp", "");
        assert!(anchor_matches_current(&anchored, Some(&drift_same)));

        let drift_other = sample("beta", "bnd_beta", "beta-corp", "");
        assert!(!anchor_matches_current(&anchored, Some(&drift_other)));

        assert!(!anchor_matches_current(&anchored, None));
    }

    /// mcp_anchor_report carries the gate-equivalent verdict in `match`.
    #[test]
    fn anchor_report_match_follows_gate_comparison() {
        let anchored = sample("acme", "bnd_acme", "acme-corp", "exclusive");
        let mode_changed = sample("acme", "bnd_acme", "acme-corp", "namespaced");
        let (report, matches) = mcp_anchor_report(&anchored, None, Some(&mode_changed));
        assert!(!matches);
        assert_eq!(report["match"], serde_json::json!(false));

        let same = sample("acme", "bnd_acme", "acme-corp", "exclusive");
        let (report, matches) = mcp_anchor_report(&anchored, None, Some(&same));
        assert!(matches);
        assert_eq!(report["match"], serde_json::json!(true));
    }
}

#[cfg(test)]
mod http_session_tests {
    use super::*;
    use std::time::SystemTime;

    #[test]
    fn resolve_mints_when_missing_and_reuses_header() {
        let mut map = HttpSessionMap::new(Duration::from_secs(60), 8);
        let headers: Vec<(String, String)> = vec![];
        let minted = resolve_mcp_http_session(&mut map, &headers, true)
            .expect("mint")
            .expect("id");
        let with_id = vec![("Mcp-Session-Id".into(), minted.clone())];
        let reused = resolve_mcp_http_session(&mut map, &with_id, true)
            .expect("reuse")
            .expect("id");
        assert_eq!(minted, reused);
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn resolve_unknown_and_invalid_fail_closed() {
        let mut map = HttpSessionMap::new(Duration::from_secs(60), 8);
        let unknown = vec![(
            "mcp-session-id".into(),
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        )];
        assert_eq!(
            resolve_mcp_http_session(&mut map, &unknown, true),
            Err(HttpSessionError::Unknown)
        );
        let empty = vec![("Mcp-Session-Id".into(), "   ".into())];
        assert_eq!(
            resolve_mcp_http_session(&mut map, &empty, true),
            Err(HttpSessionError::Invalid)
        );
        assert_eq!(resolve_mcp_http_session(&mut map, &[], false), Ok(None));
    }

    #[test]
    fn session_error_status_codes() {
        assert_eq!(session_error_body(&HttpSessionError::Unknown).0, 404);
        assert_eq!(session_error_body(&HttpSessionError::Invalid).0, 400);
        assert_eq!(session_error_body(&HttpSessionError::Capacity).0, 503);
    }

    #[test]
    fn resolve_resumes_from_disk_after_memory_drop() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = HttpSessionMap::new(Duration::from_secs(60), 8)
            .with_persist_dir(Some(dir.path().to_path_buf()));
        let minted = resolve_mcp_http_session(&mut map, &[], true)
            .unwrap()
            .unwrap();
        map.clear_memory();
        let with_id = vec![("Mcp-Session-Id".into(), minted.clone())];
        let resumed = resolve_mcp_http_session(&mut map, &with_id, true)
            .expect("resume")
            .expect("id");
        assert_eq!(minted, resumed);
    }

    #[test]
    fn resolve_expired_disk_session_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = HttpSessionMap::new(Duration::from_millis(50), 8)
            .with_persist_dir(Some(dir.path().to_path_buf()));
        let id = map.mint().unwrap();
        map.insert_for_test(&id, SystemTime::now() - Duration::from_secs(10));
        map.clear_memory();
        let with_id = vec![("Mcp-Session-Id".into(), id)];
        assert_eq!(
            resolve_mcp_http_session(&mut map, &with_id, true),
            Err(HttpSessionError::Unknown)
        );
    }
}

#[cfg(test)]
mod catalog_shaping_tests {
    use super::*;
    use chrono::Duration as ChronoDuration;
    use locus_core::adapters::REQUIRES_APPROVAL_MARKER;
    use locus_core::binding::{BindingBody, Policy, ProviderBinding, Scope};
    use locus_core::seal::SealKey;
    use locus_core::session::{namespace_tool, PinSource, SessionMode};

    /// Production-shaped fixture: supabase pinned read_only with approval
    /// gates on deletes and prod deploys (mirrors the cmp pin).
    fn cmp_binding() -> Binding {
        Binding::from_body(BindingBody {
            id: "bnd_cmp".into(),
            alias: "cmp".into(),
            tenant: "cmp-co".into(),
            principal: None,
            description: None,
            policy: Policy {
                require_approval: vec!["*.delete*".into(), "vercel.deploy.*".into()],
                ..Policy::default()
            },
            providers: vec![
                ProviderBinding {
                    provider: "supabase".into(),
                    account: "cmp".into(),
                    credential_ref: "phm:SUPABASE_CMP".into(),
                    scope: Scope {
                        project_ref: Some("proj_cmp".into()),
                        read_only: Some(true),
                        ..Scope::default()
                    },
                    upstream: None,
                },
                ProviderBinding {
                    provider: "vercel".into(),
                    account: "cmp-vc".into(),
                    credential_ref: "phm:VERCEL_CMP".into(),
                    scope: Scope {
                        team_id: Some("team_cmp".into()),
                        ..Scope::default()
                    },
                    upstream: None,
                },
            ],
        })
    }

    fn session(mode: SessionMode) -> Session {
        let mut s = Session::new(
            "bnd_cmp",
            "cmp",
            "cmp-co",
            None,
            PinSource::Explicit,
            Some("test".into()),
            ChronoDuration::hours(1),
            "/tmp/unused-worker-home".into(),
            &SealKey::generate(),
        );
        if mode == SessionMode::Namespaced {
            s.namespaces = vec!["other".into()];
            s.namespace_fps = vec!["fp".into()];
        }
        s.mode = mode;
        s
    }

    #[test]
    fn exclusive_catalog_hides_read_only_destructive_and_annotates_gated() {
        let b = cmp_binding();
        let s = session(SessionMode::Exclusive);
        let shaped =
            shape_provider_catalog(tools_for_binding(&b), &s, &[("cmp".to_string(), b.clone())]);
        // read_only supabase: destructive tool omitted, reads survive.
        assert!(!shaped.iter().any(|t| t.name == "supabase.table.delete"));
        assert!(shaped.iter().any(|t| t.name == "supabase.scope"));
        // vercel not read_only: destructive tool listed, approval-annotated
        // (matches the `vercel.deploy.*` glob exactly as call-time does).
        let deploy = shaped
            .iter()
            .find(|t| t.name == "vercel.deploy.prod")
            .expect("vercel deploy stays listed");
        assert!(deploy.description.contains(REQUIRES_APPROVAL_MARKER));
        // Ungated read tool never annotated.
        let scope_tool = shaped.iter().find(|t| t.name == "vercel.scope").unwrap();
        assert!(!scope_tool.description.contains(REQUIRES_APPROVAL_MARKER));
    }

    #[test]
    fn namespaced_catalog_strips_prefix_before_policy_match() {
        let b = cmp_binding();
        let s = session(SessionMode::Namespaced);
        assert!(s.is_namespaced());
        let mut tools = tools_for_binding(&b);
        for t in &mut tools {
            t.name = namespace_tool("cmp", &t.name);
        }
        let shaped = shape_provider_catalog(tools, &s, &[("cmp".to_string(), b.clone())]);
        // Hidden under the alias prefix too.
        assert!(!shaped
            .iter()
            .any(|t| t.name == "cmp__supabase.table.delete"));
        assert!(shaped.iter().any(|t| t.name == "cmp__supabase.scope"));
        // `vercel.deploy.*` must match the BARE name (it would never match
        // the `cmp__`-prefixed spelling) — proves prefix stripping.
        let deploy = shaped
            .iter()
            .find(|t| t.name == "cmp__vercel.deploy.prod")
            .expect("namespaced vercel deploy stays listed");
        assert!(deploy.description.contains(REQUIRES_APPROVAL_MARKER));
    }

    #[test]
    fn shaping_without_binding_leaves_tools_untouched() {
        // Presentation shaping is never a gate: unresolvable owners pass
        // through unchanged (control catalogs never enter this path at all).
        let b = cmp_binding();
        let s = session(SessionMode::Exclusive);
        let tools = tools_for_binding(&b);
        let n = tools.len();
        let shaped = shape_provider_catalog(tools.clone(), &s, &[]);
        assert_eq!(shaped.len(), n);
        for (orig, out) in tools.iter().zip(shaped.iter()) {
            assert_eq!(orig.name, out.name);
            assert_eq!(orig.description, out.description);
        }
    }
}

#[cfg(test)]
mod lifecycle_hint_tests {
    use super::*;

    #[test]
    fn protocol_version_echoes_supported_and_falls_back_to_latest() {
        for v in SUPPORTED_PROTOCOL_VERSIONS {
            assert_eq!(
                negotiate_protocol_version(&json!({ "protocolVersion": v })),
                *v
            );
        }
        assert_eq!(
            negotiate_protocol_version(&json!({ "protocolVersion": "2030-01-01" })),
            SUPPORTED_PROTOCOL_VERSIONS[0]
        );
        assert_eq!(
            negotiate_protocol_version(&json!({})),
            SUPPORTED_PROTOCOL_VERSIONS[0]
        );
    }

    #[test]
    fn mistyped_control_tool_and_argument_name_the_nearest_match() {
        let err = check_control_args("locus_whoam", &json!({})).unwrap_err();
        let msg = err["message"].as_str().unwrap();
        assert!(msg.starts_with("unknown tool `locus_whoam`"), "{msg}");
        assert!(msg.ends_with("Did you mean `locus_whoami`?"), "{msg}");

        let err = check_control_args("locus_nonsense_tool", &json!({})).unwrap_err();
        assert!(
            !err["message"].as_str().unwrap().contains("Did you mean"),
            "{err}"
        );

        let err = check_control_args("locus_request_pin", &json!({"aliass": "acme"})).unwrap_err();
        let msg = err["message"].as_str().unwrap();
        assert_eq!(err["code"], json!(-32602), "{err}");
        assert!(msg.contains("undeclared argument(s) [aliass]"), "{msg}");
        assert!(msg.ends_with("Did you mean `aliass` -> `alias`?"), "{msg}");
    }

    #[test]
    fn dotless_tool_name_is_unknown_before_runtime_health() {
        for name in ["nonexistent_tool", "acme__bogus", "githubscope"] {
            let err = handle_tools_call(
                &json!({ "name": name, "arguments": {} }),
                &RequestScope::process(),
            )
            .unwrap_err();
            assert_eq!(err["code"], json!(-32602), "{name}: {err}");
            let msg = err["message"].as_str().unwrap();
            assert!(msg.starts_with(&format!("unknown tool `{name}`")), "{msg}");
        }
    }

    #[test]
    fn runtime_unhealthy_hints_name_real_commands() {
        let exec = runtime_unhealthy_hint(&["executor_authority_unavailable".into()]);
        assert!(exec.contains("locus mcp --supervised"), "{exec}");
        let other = runtime_unhealthy_hint(&["authority_anchor_unavailable".into()]);
        assert!(other.contains("locus doctor"), "{other}");
        // `locus heartbeat` is not a CLI command (the MCP tool is locus_heartbeat).
        assert!(!exec.contains("locus heartbeat") && !other.contains("locus heartbeat"));
    }

    #[test]
    fn instruction_line_distinguishes_unobservable_from_unpinned() {
        let unobservable = unpinned_instruction_line(
            &locus_core::LocusError::ExecutorAuthorityUnavailable("x".into()),
        );
        assert!(unobservable.contains("Pin not observable"));
        let unpinned = unpinned_instruction_line(&locus_core::LocusError::NotPinned);
        assert!(unpinned.contains("Currently unpinned"));
    }
}

#[cfg(test)]
mod http_preflight_tests {
    use super::http_preflight;

    #[test]
    fn http_refusals_name_the_exact_fix_and_never_echo_the_token() {
        for addr in ["0.0.0.0:8742", "192.0.2.7:8742"] {
            let err = http_preflight(addr.parse().unwrap(), false, "t")
                .unwrap_err()
                .to_string();
            assert!(err.contains("`locus-mcp --http 127.0.0.1:8742`"), "{err}");
            assert!(err.contains("`LOCUS_MCP_HTTP_ALLOW_REMOTE=1`"), "{err}");
        }
        assert!(http_preflight("0.0.0.0:1".parse().unwrap(), true, "t").is_ok());
        let err = http_preflight("127.0.0.1:1".parse().unwrap(), false, "   ")
            .unwrap_err()
            .to_string();
        assert!(err.contains("export LOCUS_MCP_HTTP_TOKEN="), "{err}");
        assert_eq!(
            http_preflight("[::1]:1".parse().unwrap(), false, " sekrit-value ").unwrap(),
            "sekrit-value"
        );
    }
}

//! Local identity dashboard HTTP server (`locus serve` / `locus dashboard`).
//!
//! - Binds **127.0.0.1 only**
//! - Never resolves or returns secret values (metadata / digests only)
//! - Optional `LOCUS_DASHBOARD_TOKEN` / `--token` bearer gate

use anyhow::{bail, Context, Result};
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use locus_core::{
    build_doctor_report, external_approval_authority_enabled, find_workspace, parse_ttl,
    phantom_on_path, DoctorExternal, Store, VERSION,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use tower_http::set_header::SetResponseHeaderLayer;

/// Embedded dashboard UI (built from apps/dashboard/public/index.html).
const DASHBOARD_HTML: &str = include_str!("../../../apps/dashboard/public/index.html");

/// Default listen port for `locus serve` / `locus dashboard`.
pub const DEFAULT_PORT: u16 = 8750;

#[derive(Clone)]
struct AppState {
    /// When set, every `/api/*` request must present this token.
    token: Option<Arc<str>>,
    /// Override store home (tests). Production uses `Store::open_default()`.
    home: Option<PathBuf>,
}

/// `--port 0` refusal shared by `locus serve` and `locus serve --swarm`:
/// a random port would leave clients unable to find the server.
pub(crate) fn port_zero_msg(swarm: bool) -> String {
    let swarm = if swarm { " --swarm <graph.json>" } else { "" };
    format!(
        "--port 0 is not allowed: clients need a fixed port to connect; omit --port for the \
         default ({DEFAULT_PORT}) or pick one, for example `locus serve{swarm} --port {DEFAULT_PORT}`"
    )
}

/// Format a dashboard `TcpListener::bind` error with what happened, why, and
/// the exact command to pick another port.
pub(crate) fn format_bind_error(addr: SocketAddr, err: &std::io::Error) -> String {
    match err.kind() {
        std::io::ErrorKind::AddrInUse => format!(
            "cannot bind dashboard on {addr}: port {} is already in use by another process — \
             stop the existing listener or pick another port with `locus serve --port <port>`",
            addr.port()
        ),
        std::io::ErrorKind::PermissionDenied => format!(
            "cannot bind dashboard on {addr}: permission denied binding port {} — \
             pick an unprivileged port (>= 1024), for example `locus serve --port {DEFAULT_PORT}`",
            addr.port()
        ),
        _ => format!(
            "cannot bind dashboard on {addr}: {err} — try another port with `locus serve --port <port>`"
        ),
    }
}

/// Run the local dashboard HTTP server (blocks until Ctrl-C / fatal error).
pub async fn run_serve(port: u16, token: Option<String>, open_browser: bool) -> Result<()> {
    if port == 0 {
        bail!("{}", port_zero_msg(false));
    }

    let state = AppState {
        token: token
            .filter(|t| !t.trim().is_empty())
            .map(|t| Arc::from(t.trim())),
        home: None,
    };

    let app = build_router(state.clone());

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|err| anyhow::anyhow!("{}", format_bind_error(addr, &err)))?;
    let bound = listener.local_addr().unwrap_or(addr);

    let url = format!("http://127.0.0.1:{}", bound.port());

    eprintln!("locus serve  {url}  (loopback only)");
    if state.token.is_some() {
        eprintln!("  auth      LOCUS_DASHBOARD_TOKEN required (Bearer / X-Locus-Token / ?token=)");
    } else {
        eprintln!("  auth      none (set LOCUS_DASHBOARD_TOKEN to require a shared secret)");
    }
    eprintln!("  ui        {url}/");
    eprintln!("  api       {url}/api/status · whoami · bindings · approvals · doctor · events");
    eprintln!("  stop      Ctrl-C");

    if open_browser {
        let open_url = browser_open_url(&url);
        if let Err(e) = try_open_browser(&open_url) {
            eprintln!("  browser   open failed: {e:#} — visit {url} manually");
        } else {
            eprintln!("  browser   opened {url}");
        }
        if state.token.is_some() {
            eprintln!("  browser   enter LOCUS_DASHBOARD_TOKEN in the page once (it is kept in that browser)");
        }
    }

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("dashboard server")?;
    eprintln!("locus serve  stopped");
    Ok(())
}

fn build_router(state: AppState) -> Router {
    let api = Router::new()
        .route("/status", get(api_status))
        .route("/whoami", get(api_whoami))
        .route("/bindings", get(api_bindings))
        .route("/approvals", get(api_approvals))
        .route("/doctor", get(api_doctor))
        .route("/events", get(api_events))
        .route("/approve/{id}/grant", post(api_grant))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    Router::new()
        .route("/", get(index))
        .route("/index.html", get(index))
        .route("/api/health", get(api_health))
        .nest("/api", api)
        .layer(SetResponseHeaderLayer::overriding(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .with_state(state)
}

async fn index() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        Html(DASHBOARD_HTML),
    )
}

async fn api_health() -> Json<Value> {
    Json(json!({
        "ok": true,
        "service": "locus-dashboard",
        "version": VERSION,
        "bind": "127.0.0.1",
    }))
}

async fn auth_middleware(
    State(state): State<AppState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    if let Some(ref expected) = state.token {
        if !token_matches(expected, req.headers(), req.uri().query()) {
            return json_err(
                StatusCode::UNAUTHORIZED,
                "unauthorized: dashboard token required",
            );
        }
    }
    // Method allowlist for API (defense in depth)
    match *req.method() {
        Method::GET | Method::POST | Method::HEAD | Method::OPTIONS => next.run(req).await,
        _ => json_err(StatusCode::METHOD_NOT_ALLOWED, "method not allowed"),
    }
}

fn token_matches(expected: &str, headers: &HeaderMap, query: Option<&str>) -> bool {
    let eq =
        |candidate: &str| locus_core::constant_time_eq(candidate.as_bytes(), expected.as_bytes());
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let auth = auth.trim();
        if let Some(rest) = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
        {
            if eq(rest.trim()) {
                return true;
            }
        }
        if eq(auth) {
            return true;
        }
    }
    if let Some(h) = headers
        .get("x-locus-token")
        .or_else(|| headers.get("X-Locus-Token"))
        .and_then(|v| v.to_str().ok())
    {
        if eq(h.trim()) {
            return true;
        }
    }
    if let Some(q) = query {
        for pair in q.split('&') {
            if let Some(v) = pair.strip_prefix("token=") {
                // URL-decoded light: + and %20 rarely used for tokens; compare raw first
                if eq(v) {
                    return true;
                }
                if let Ok(decoded) = urlencoding_decode(v) {
                    if eq(&decoded) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Minimal percent-decoder (tokens are usually unreserved).
fn urlencoding_decode(s: &str) -> Result<String, ()> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let h = |c: u8| -> Option<u8> {
                    match c {
                        b'0'..=b'9' => Some(c - b'0'),
                        b'a'..=b'f' => Some(c - b'a' + 10),
                        b'A'..=b'F' => Some(c - b'A' + 10),
                        _ => None,
                    }
                };
                match (h(bytes[i + 1]), h(bytes[i + 2])) {
                    (Some(a), Some(b)) => {
                        out.push((a << 4) | b);
                        i += 3;
                    }
                    _ => return Err(()),
                }
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

fn open_store(state: &AppState) -> std::result::Result<Store, (StatusCode, Json<Value>)> {
    let res = match &state.home {
        Some(h) => Store::open(h),
        None => Store::open_default(),
    };
    res.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("open store: {e}") })),
        )
    })
}

fn dashboard_capabilities(manual_state: &str) -> Value {
    json!({
        "reporting": "live_runtime",
        "scope": "locus_surfaces_only",
        "manual_cli_command_execution": {
            "state": "surface_dependent",
            "surface_states": {
                "locus exec": manual_state,
                "locus run": "available_with_explicit_binding",
                "locus ci run": "available_with_explicit_binding"
            }
        },
        "agent_command_execution": {
            "state": "not_exposed",
            "surface": "locus-mcp"
        },
        "provider_credential_injection": {
            "state": "surface_dependent",
            "surface_states": {
                "locus exec": if manual_state == "available" { "available_to_manual_cli_child" } else { manual_state },
                "locus run": "available_to_manual_cli_child_with_explicit_binding",
                "locus ci run": "available_to_manual_cli_child_with_explicit_binding"
            },
            "default_for_child_launch_surfaces": ["locus exec", "locus run", "locus ci run"],
            "no_resolve": {
                "classification": "recipe_expanded",
                "resolving_upstream": "fail_closed_before_child_worker_session_or_credential_effect",
                "credential_free_upstream": "allowed"
            }
        }
    })
}

async fn api_status(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let s = open_store(&state)?;
    let _ = s.check_drift_and_freeze();
    let require_pin = find_workspace(&crate::cwd())
        .map_err(store_err)?
        .map(|(_, cfg)| cfg.require_pin)
        .unwrap_or(false);

    match s.active_session().map_err(store_err)? {
        None => Ok(Json(json!({
            "pinned": false,
            "require_pin": require_pin,
            "capabilities": dashboard_capabilities("blocked_unpinned"),
        }))),
        Some(session) => {
            let key = s.seal_key().map_err(store_err)?;
            let seal_ok = session.verify_seal(&key).is_ok();
            let manual_state = if seal_ok && !session.frozen && !session.is_expired() {
                "available"
            } else {
                "blocked_unhealthy_session"
            };
            Ok(Json(json!({
                "pinned": true,
                "binding": session.binding_alias,
                "tenant": session.tenant,
                "session_id": session.session_id,
                "seal_ok": seal_ok,
                "frozen": session.frozen,
                "frozen_reason": session.frozen_reason,
                "expired": session.is_expired(),
                "require_pin": require_pin,
                "mode": if session.is_namespaced() { "namespaced" } else { "exclusive" },
                "namespaces": session.all_aliases(),
                "capabilities": dashboard_capabilities(manual_state),
            })))
        }
    }
}

async fn api_whoami(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let s = open_store(&state)?;
    let _ = s.check_drift_and_freeze();
    match s.whoami() {
        Ok(w) => serde_json::to_value(w).map(Json).map_err(store_err),
        Err(locus_core::LocusError::NotPinned) => Err((
            StatusCode::CONFLICT,
            Json(json!({ "error": "not pinned", "pinned": false })),
        )),
        Err(e) => Err(store_err(e)),
    }
}

async fn api_bindings(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let s = open_store(&state)?;
    let list = s.list_bindings().map_err(store_err)?;
    Ok(Json(json!({ "bindings": list })))
}

async fn api_approvals(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let s = open_store(&state)?;
    let pending = s.pending_approvals().map_err(store_err)?;
    let mut out = Vec::with_capacity(pending.len());
    for rec in pending {
        let dual = s.tool_requires_dual_control(&rec.binding, &rec.tool);
        let required = if dual { 2 } else { 1 };
        let mut v = serde_json::to_value(&rec).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
        })?;
        if let Some(obj) = v.as_object_mut() {
            obj.insert("dual_control".into(), json!(dual));
            obj.insert("required_grants".into(), json!(required));
            obj.insert("approval_authority".into(), json!("local_advisory"));
            obj.insert("authoritative_grants".into(), json!(0));
            obj.insert("required_authoritative_grants".into(), json!(required));
            obj.insert("authoritative_path_enabled".into(), json!(false));
            obj.insert("grants_progress".into(), json!(format!("0/{required}")));
            obj.insert("advisory_assertions".into(), json!(rec.grants.len()));
        }
        out.push(v);
    }
    Ok(Json(json!({
        "approvals": out,
        "approval_authority": "local_advisory",
        "authoritative_path_enabled": external_approval_authority_enabled(),
        "authority_blocker": locus_core::EXTERNAL_APPROVAL_AUTHORITY_BLOCKER,
        "peer_authenticated_os_broker_required": true,
        "non_agent_issue_capability_required": true
    })))
}

async fn api_doctor(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let s = open_store(&state)?;
    // build_doctor_report runs the drift check itself.
    let report = gather_doctor(&s).map_err(store_err)?;
    let v = serde_json::to_value(&report).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
    })?;
    Ok(Json(v))
}

#[derive(Debug, Deserialize)]
struct EventsQuery {
    #[serde(default = "default_events_last")]
    last: usize,
    op: Option<String>,
    binding: Option<String>,
}

fn default_events_last() -> usize {
    50
}

async fn api_events(
    State(state): State<AppState>,
    Query(q): Query<EventsQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let s = open_store(&state)?;
    let last = q.last.clamp(1, 500);
    let events = s
        .tail_audit_events(last, q.op.as_deref(), q.binding.as_deref())
        .map_err(store_err)?;
    Ok(Json(json!({ "events": events, "last": last })))
}

#[derive(Debug, Deserialize)]
struct GrantBody {
    principal: String,
    #[serde(default)]
    ttl: Option<String>,
}

async fn api_grant(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<GrantBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let s = open_store(&state)?;
    let principal = body.principal.trim();
    if principal.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "principal is required" })),
        ));
    }
    // Advisory grants never expire into an approval, so the TTL is only
    // validated: a malformed value is still a 400.
    if let Some(t) = body.ttl.as_deref().filter(|t| !t.trim().is_empty()) {
        parse_ttl(t).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            )
        })?;
    }

    let rec = s.grant_approval(&id, principal).map_err(|e| {
        let msg = e.to_string();
        let code = if msg.contains("not found") || msg.contains("NotFound") {
            StatusCode::NOT_FOUND
        } else if msg.contains("already") || msg.contains("denied") || msg.contains("required") {
            StatusCode::CONFLICT
        } else {
            StatusCode::BAD_REQUEST
        };
        (code, Json(json!({ "error": msg })))
    })?;

    let dual = s.tool_requires_dual_control(&rec.binding, &rec.tool);
    let required = if dual { 2 } else { 1 };
    let mut v = serde_json::to_value(&rec).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
    })?;
    if let Some(obj) = v.as_object_mut() {
        obj.insert("dual_control".into(), json!(dual));
        obj.insert("required_grants".into(), json!(required));
        obj.insert("approval_authority".into(), json!("local_advisory"));
        obj.insert("authoritative_grants".into(), json!(0));
        obj.insert("required_authoritative_grants".into(), json!(required));
        obj.insert("authoritative_path_enabled".into(), json!(false));
        obj.insert("grants_progress".into(), json!(format!("0/{required}")));
        obj.insert("advisory_assertions".into(), json!(rec.grants.len()));
        obj.insert("recorded_label".into(), json!(principal));
        obj.insert(
            "authority_blocker".into(),
            json!(locus_core::EXTERNAL_APPROVAL_AUTHORITY_BLOCKER),
        );
        obj.insert("peer_authenticated_os_broker_required".into(), json!(true));
        obj.insert("non_agent_issue_capability_required".into(), json!(true));
        obj.insert(
            "detail".into(),
            json!("Advisory evidence recorded; provider execution remains blocked."),
        );
    }
    Ok(Json(v))
}

fn gather_doctor(s: &Store) -> locus_core::Result<locus_core::DoctorReport> {
    // Process-cached phantom --version; skip unresolved_phm inventory on the
    // hot dashboard path (full inventory is for `locus doctor` / forensics).
    build_doctor_report(
        s,
        DoctorExternal {
            phantom_on_path: phantom_on_path(),
            unresolved_phm: Vec::new(),
            cwd: Some(crate::cwd()),
        },
    )
}

fn store_err(e: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": e.to_string() })),
    )
}

fn json_err(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "error": msg }))).into_response()
}

/// The URL handed to the OS browser opener. Never carries the dashboard
/// token: the opener (`open` / `xdg-open` / `gio` / `cmd /C start`) receives
/// it as an argv value, visible to other local users in `ps`, and a `?token=`
/// URL is also kept in browser history. The page's token gate asks for the
/// token once and stores it in that browser.
fn browser_open_url(base: &str) -> String {
    format!("{base}/")
}

fn try_open_browser(url: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(url)
            .spawn()
            .context("`open` could not start; re-run with `--no-open` to skip this")?;
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn()
            .context("`cmd /C start` could not start; re-run with `--no-open` to skip this")?;
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        // Linux / BSD
        if Command::new("xdg-open").arg(url).spawn().is_ok() {
            return Ok(());
        }
        if Command::new("gio").args(["open", url]).spawn().is_ok() {
            return Ok(());
        }
        bail!("no browser opener found (tried xdg-open, gio); open {url} in a browser yourself, or install xdg-utils and drop --open");
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn browser_open_url_never_carries_the_token() {
        let base = "http://127.0.0.1:8750";
        let opened = super::browser_open_url(base);
        assert_eq!(opened, "http://127.0.0.1:8750/");
        assert!(!opened.contains("token"), "{opened}");
        assert!(!opened.contains('?'), "{opened}");
    }

    #[test]
    fn run_serve_source_never_puts_the_token_in_the_opened_url() {
        // Guards the call site, not only the helper: the token must not be
        // formatted into any URL in run_serve.
        let src = include_str!("serve.rs");
        let run_serve = src
            .split("pub async fn run_serve")
            .nth(1)
            .and_then(|rest| rest.split("\nfn build_router").next())
            .expect("run_serve body");
        assert!(
            !run_serve.contains("token={"),
            "run_serve formats the token into a URL"
        );
        assert!(run_serve.contains("browser_open_url(&url)"));
    }

    fn hdrs(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        h
    }

    #[test]
    fn token_is_accepted_via_bearer_header_or_query_and_nothing_else() {
        let none = HeaderMap::new();
        assert!(token_matches(
            "t0k",
            &hdrs(&[("authorization", "Bearer t0k")]),
            None
        ));
        assert!(token_matches(
            "t0k",
            &hdrs(&[("authorization", "bearer  t0k ")]),
            None
        ));
        assert!(token_matches(
            "t0k",
            &hdrs(&[("x-locus-token", "t0k")]),
            None
        ));
        assert!(token_matches("t0k", &none, Some("a=1&token=t0k")));
        // Wrong, empty, truncated, extended and look-alike credentials.
        for bad in ["", "t0", "t0kk", "T0K"] {
            assert!(!token_matches(
                "t0k",
                &hdrs(&[("authorization", &format!("Bearer {bad}"))]),
                None
            ));
            assert!(!token_matches(
                "t0k",
                &hdrs(&[("x-locus-token", bad)]),
                None
            ));
            assert!(!token_matches("t0k", &none, Some(&format!("token={bad}"))));
        }
        assert!(!token_matches(
            "t0k",
            &hdrs(&[("authorization", "Basic t0k")]),
            None
        ));
        assert!(!token_matches("t0k", &none, Some("notatoken=t0k")));
        assert!(!token_matches("t0k", &none, None));
    }

    #[test]
    fn query_token_is_percent_decoded() {
        let none = HeaderMap::new();
        assert!(token_matches("a b/c", &none, Some("token=a%20b%2Fc")));
        assert!(token_matches("a b", &none, Some("token=a+b")));
        // Malformed escapes and invalid UTF-8 never match (and never panic).
        assert!(!token_matches("a", &none, Some("token=%zz")));
        assert!(!token_matches("a", &none, Some("token=%ff%fe")));
        assert_eq!(urlencoding_decode("%41%62").unwrap(), "Ab");
        assert_eq!(urlencoding_decode("100%").unwrap(), "100%");
        assert_eq!(urlencoding_decode("%4").unwrap(), "%4");
    }

    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use locus_core::{Binding, BindingBody, Policy, ProviderBinding, Scope};
    use tower::ServiceExt;

    fn sample_binding(alias: &str, tenant: &str) -> Binding {
        Binding::from_body(BindingBody {
            id: format!("bnd_{alias}"),
            alias: alias.into(),
            tenant: tenant.into(),
            description: Some("test".into()),
            principal: None,
            providers: vec![ProviderBinding {
                provider: "github".into(),
                account: "acme".into(),
                credential_ref: "phm:GH_TOKEN_ACME".into(),
                scope: Scope {
                    orgs: vec!["acme".into()],
                    ..Default::default()
                },
                upstream: None,
            }],
            policy: Policy {
                require_approval: vec!["*.delete*".into()],
                ..Policy::default()
            },
        })
    }

    fn temp_store() -> (tempfile::TempDir, Store, AppState) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let _ = s.seal_key().unwrap();
        let state = AppState {
            token: None,
            home: Some(dir.path().to_path_buf()),
        };
        (dir, s, state)
    }

    #[tokio::test]
    async fn health_is_public_and_status_works() {
        let (dir, s, state) = temp_store();
        let mut b = sample_binding("acme", "acme-corp");
        b.policy.require_approval = vec!["github.delete_repo".into()];
        b.policy.dual_control = vec!["github.delete_repo".into()];
        s.save_binding(&b).unwrap();

        let app = build_router(state);
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1 << 16)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["pinned"], false);
        assert_eq!(v["capabilities"]["reporting"], "live_runtime");
        assert_eq!(
            v["capabilities"]["manual_cli_command_execution"]["state"],
            "surface_dependent"
        );
        assert_eq!(
            v["capabilities"]["manual_cli_command_execution"]["surface_states"],
            json!({
                "locus exec": "blocked_unpinned",
                "locus run": "available_with_explicit_binding",
                "locus ci run": "available_with_explicit_binding"
            })
        );
        assert_eq!(
            v["capabilities"]["agent_command_execution"]["state"],
            "not_exposed"
        );
        assert_eq!(
            v["capabilities"]["provider_credential_injection"]["state"],
            "surface_dependent"
        );

        s.pin("acme", dir.path(), None, false).unwrap();
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(res.into_body(), 1 << 16)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["pinned"], true);
        assert_eq!(
            v["capabilities"]["manual_cli_command_execution"]["state"],
            "surface_dependent"
        );
        assert_eq!(
            v["capabilities"]["provider_credential_injection"]["state"],
            "surface_dependent"
        );
        assert_eq!(
            v["capabilities"]["manual_cli_command_execution"]["surface_states"],
            json!({
                "locus exec": "available",
                "locus run": "available_with_explicit_binding",
                "locus ci run": "available_with_explicit_binding"
            })
        );
        assert_eq!(
            v["capabilities"]["provider_credential_injection"]["surface_states"],
            json!({
                "locus exec": "available_to_manual_cli_child",
                "locus run": "available_to_manual_cli_child_with_explicit_binding",
                "locus ci run": "available_to_manual_cli_child_with_explicit_binding"
            })
        );
        assert_eq!(
            v["capabilities"]["provider_credential_injection"]["default_for_child_launch_surfaces"],
            json!(["locus exec", "locus run", "locus ci run"])
        );
        assert_eq!(
            v["capabilities"]["provider_credential_injection"]["no_resolve"]["resolving_upstream"],
            "fail_closed_before_child_worker_session_or_credential_effect"
        );
    }

    #[tokio::test]
    async fn token_gate_blocks_api() {
        let (_dir, _s, mut state) = temp_store();
        state.token = Some(Arc::from("secret-token"));
        let app = build_router(state);

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // HTML remains public (token only gates /api/* nested routes)
        let res = app
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/status")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn index_embeds_dashboard() {
        let app = build_router(AppState {
            token: None,
            home: None,
        });
        let res = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("Locus"));
        assert!(html.contains("dashboard"));
        assert!(html.contains("status.capabilities"));
        assert!(html.contains("surface_states"));
        assert!(html.contains("manual child launch"));
        assert!(html.contains("unknown / degraded"));
        assert!(!html.contains("manual_identity_only"));
    }

    #[tokio::test]
    async fn bindings_and_grant_no_secrets() {
        let (_dir, s, state) = temp_store();
        let mut b = sample_binding("acme", "acme-corp");
        b.policy.dual_control = vec!["github.delete_repo".into()];
        s.save_binding(&b).unwrap();

        let rec = s
            .create_pending_approval(
                "github.delete_repo",
                "acme",
                &json!({"x": 1}),
                "sess_test",
                "agent",
            )
            .unwrap();

        let app = build_router(state);

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/bindings")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(res.into_body(), 1 << 16)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("acme"));
        assert!(!text.contains("sk-"));
        assert!(!text.contains("ghp_"));

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/approve/{}/grant", rec.id))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"principal":"mason"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1 << 16)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["status"], "pending");
        assert_eq!(v["recorded_label"], "mason");
        assert_eq!(v["approval_authority"], "local_advisory");
        assert_eq!(v["authoritative_grants"], 0);
        assert_eq!(v["required_authoritative_grants"], 2);
        assert_eq!(v["authoritative_path_enabled"], false);
        assert_eq!(v["peer_authenticated_os_broker_required"], true);
        assert_eq!(v["non_agent_issue_capability_required"], true);
        assert_eq!(
            v["authority_blocker"],
            locus_core::EXTERNAL_APPROVAL_AUTHORITY_BLOCKER
        );
        let text = String::from_utf8_lossy(&body);
        assert!(!text.contains("ghp_"));
        assert!(!text.contains("sk-live"));

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/approve/{}/grant", rec.id))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"principal":"company_ceo"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1 << 16)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["status"], "pending");
        assert_eq!(v["advisory_assertions"], 2);
        assert_eq!(v["authoritative_grants"], 0);

        let persisted = s.load_approval(&rec.id).unwrap();
        assert_eq!(persisted.status, locus_core::ApprovalStatus::Pending);
        assert!(!persisted.is_valid_grant());
    }

    #[tokio::test]
    async fn doctor_returns_verdict_keys() {
        let (_dir, s, state) = temp_store();
        let b = sample_binding("personal", "personal");
        s.save_binding(&b).unwrap();

        let app = build_router(state);
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/doctor")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1 << 18)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert!(v.get("verdict").is_some());
        assert!(v.get("home").is_some());
        assert!(v.get("seal_ok").is_some());
        assert!(v.get("bindings").is_some());
        assert!(v.get("secrets").is_none());
        assert!(v.get("credentials").is_none());
    }

    async fn api_json(app: &axum::Router, uri: &str) -> (StatusCode, Value) {
        let res = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), 1 << 18)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn whoami_is_a_conflict_unpinned_and_identity_when_pinned() {
        let (dir, s, state) = temp_store();
        let b = sample_binding("acme", "acme-corp");
        s.save_binding(&b).unwrap();
        let app = build_router(state);

        // Unpinned is a client-visible state, not a server fault: the API
        // reports it as 409 with `pinned: false` (the dashboard treats any
        // error as unpinned, but the contract body is what callers read).
        let (status, v) = api_json(&app, "/api/whoami").await;
        assert_eq!(status, StatusCode::CONFLICT, "{v}");
        assert_eq!(v["pinned"], false);
        assert_eq!(v["error"], "not pinned");

        s.pin("acme", dir.path(), None, false).unwrap();
        let (status, v) = api_json(&app, "/api/whoami").await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["binding_alias"], "acme");
        assert_eq!(v["tenant"], "acme-corp");
        assert_eq!(v["seal_ok"], true);
        assert!(v["providers"].as_array().unwrap().len() == 1);
        // Whoami exposes credential presence/source metadata only; neither
        // locator names nor resolved values may appear.
        assert_eq!(v["providers"][0]["credential"]["source"], "phantom");
        assert!(v["providers"][0]["credential"]["present"].is_boolean());
        let text = v.to_string();
        assert!(
            !text.contains("phm:") && !text.contains("GH_TOKEN_ACME"),
            "locator leaked in /api/whoami: {text}"
        );
        assert!(!text.contains("ghp_") && !text.contains("sk-"), "{text}");
    }

    #[tokio::test]
    async fn whoami_reports_invalid_session_data_even_if_the_error_contains_unpinned() {
        let (dir, _store, state) = temp_store();
        std::fs::write(
            dir.path().join("sessions/active.json"),
            r#"{"mode":"unpinned-demo"}"#,
        )
        .unwrap();

        let (status, body) = api_json(&build_router(state), "/api/whoami").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(body.get("pinned").is_none());
    }

    #[tokio::test]
    async fn approvals_reports_pending_with_advisory_authority_fields() {
        let (_dir, s, state) = temp_store();
        let mut b = sample_binding("acme", "acme-corp");
        b.policy.dual_control = vec!["github.delete_repo".into()];
        s.save_binding(&b).unwrap();
        let app = build_router(state);

        let (status, v) = api_json(&app, "/api/approvals").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["approvals"], json!([]));
        assert_eq!(v["approval_authority"], "local_advisory");
        assert_eq!(v["peer_authenticated_os_broker_required"], true);
        assert_eq!(v["non_agent_issue_capability_required"], true);

        let rec = s
            .create_pending_approval(
                "github.delete_repo",
                "acme",
                &json!({"repo": "web"}),
                "sess_fixture",
                "agent",
            )
            .unwrap();
        let (status, v) = api_json(&app, "/api/approvals").await;
        assert_eq!(status, StatusCode::OK);
        let rows = v["approvals"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], rec.id.as_str());
        assert_eq!(rows[0]["dual_control"], true);
        assert_eq!(rows[0]["required_grants"], 2);
        assert_eq!(rows[0]["grants_progress"], "0/2");
        assert_eq!(rows[0]["advisory_assertions"], 0);
        assert_eq!(
            v["authority_blocker"],
            locus_core::EXTERNAL_APPROVAL_AUTHORITY_BLOCKER
        );
    }

    #[tokio::test]
    async fn events_clamps_last_and_filters_by_op_and_binding() {
        let (_dir, s, state) = temp_store();
        for i in 0..60 {
            s.audit("pin", "acme", Some(json!({"i": i}))).unwrap();
        }
        s.audit("leave", "beta", None).unwrap();
        let app = build_router(state);

        // Default window is 50 of the newest events.
        let (status, v) = api_json(&app, "/api/events").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["last"], 50);
        let events = v["events"].as_array().unwrap();
        assert_eq!(events.len(), 50);
        assert_eq!(events.last().unwrap()["op"], "leave");

        // `last` clamps into [1, 500] rather than erroring or paging.
        let (_, v) = api_json(&app, "/api/events?last=0").await;
        assert_eq!(v["last"], 1);
        assert_eq!(v["events"].as_array().unwrap().len(), 1);
        let (_, v) = api_json(&app, "/api/events?last=99999").await;
        assert_eq!(v["last"], 500);
        assert_eq!(v["events"].as_array().unwrap().len(), 61);

        // op and binding filters narrow the same log.
        let (_, v) = api_json(&app, "/api/events?op=leave").await;
        assert_eq!(v["events"].as_array().unwrap().len(), 1);
        let (_, v) = api_json(&app, "/api/events?binding=beta").await;
        assert_eq!(v["events"].as_array().unwrap().len(), 1);
        let (_, v) = api_json(&app, "/api/events?binding=acme&last=3").await;
        let events = v["events"].as_array().unwrap();
        assert_eq!(events.len(), 3);
        assert!(events.iter().all(|e| e["binding"] == "acme"));
    }

    #[tokio::test]
    async fn grant_rejects_empty_principal_bad_ttl_and_unknown_id() {
        let (_dir, s, state) = temp_store();
        let b = sample_binding("acme", "acme-corp");
        s.save_binding(&b).unwrap();
        let rec = s
            .create_pending_approval(
                "github.delete_repo",
                "acme",
                &json!({"repo": "web"}),
                "sess_fixture",
                "agent",
            )
            .unwrap();
        let app = build_router(state);

        let grant = |uri: String, body: &'static str| {
            let app = app.clone();
            async move {
                let res = app
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri(uri)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = res.status();
                let bytes = axum::body::to_bytes(res.into_body(), 1 << 16)
                    .await
                    .unwrap();
                (status, serde_json::from_slice::<Value>(&bytes).unwrap())
            }
        };

        let (status, v) = grant(
            format!("/api/approve/{}/grant", rec.id),
            r#"{"principal":"  "}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
        assert_eq!(v["error"], "principal is required");

        let (status, v) = grant(
            format!("/api/approve/{}/grant", rec.id),
            r#"{"principal":"mason","ttl":"not-a-ttl"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
        assert!(v["error"].as_str().unwrap().contains("invalid ttl"), "{v}");

        let (status, v) = grant(
            "/api/approve/apr_missing/grant".to_string(),
            r#"{"principal":"mason"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{v}");
    }

    #[tokio::test]
    async fn token_gate_accepts_query_x_locus_token_and_raw_authorization() {
        let (_dir, _s, mut state) = temp_store();
        state.token = Some(Arc::from("tok-123"));
        let app = build_router(state);

        for uri in [
            "/api/status?token=tok-123",
            "/api/status?unused=1&token=tok-123",
            "/api/status?token=wrong&token=tok-123",
            // Percent-decoding applies to the query credential too.
            "/api/status?token=tok%2d123",
        ] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{uri}");
        }
        for uri in [
            "/api/status?token=wrong",
            "/api/status?token=",
            "/api/status?tok=tok-123",
        ] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{uri}");
        }

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/status")
                    .header("x-locus-token", "tok-123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        // A bare Authorization value (no Bearer scheme) is also accepted.
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/status")
                    .header(header::AUTHORIZATION, "tok-123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[test]
    fn urlencoding_decode_handles_hex_plus_and_truncated_escapes() {
        assert_eq!(super::urlencoding_decode("a%20b").unwrap(), "a b");
        assert_eq!(super::urlencoding_decode("a+b").unwrap(), "a b");
        assert_eq!(super::urlencoding_decode("tok%2D123").unwrap(), "tok-123");
        // A truncated or invalid escape is left literal or errors — never panics.
        assert!(super::urlencoding_decode("tok%2").is_ok());
        assert!(super::urlencoding_decode("tok%zz").is_err());
        assert!(super::urlencoding_decode("tok%ff").is_err()); // invalid UTF-8
    }

    #[test]
    fn format_bind_error_explains_cause_and_names_port_flag() {
        let addr: SocketAddr = format!("127.0.0.1:{DEFAULT_PORT}").parse().unwrap();
        let in_use = super::format_bind_error(
            addr,
            &std::io::Error::new(std::io::ErrorKind::AddrInUse, "in use"),
        );
        assert!(in_use.contains("already in use"), "{in_use}");
        assert!(in_use.contains("`locus serve --port <port>`"), "{in_use}");

        let denied = super::format_bind_error(
            "127.0.0.1:80".parse().unwrap(),
            &std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        );
        assert!(denied.contains("permission denied"), "{denied}");
        assert!(
            denied.contains(&format!("`locus serve --port {DEFAULT_PORT}`")),
            "{denied}"
        );
    }

    #[tokio::test]
    async fn status_blocks_manual_exec_once_the_pin_has_drifted() {
        let (dir, s, state) = temp_store();
        s.save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        s.pin("acme", dir.path(), None, false).unwrap();
        let app = build_router(state);
        let (_, v) = api_json(&app, "/api/status").await;
        assert_eq!(v["frozen"], false, "{v}");

        // The binding changes under the pin: the next status poll freezes it
        // and must stop advertising `locus exec` as available.
        let mut drifted = sample_binding("acme", "acme-corp");
        drifted.providers[0].account = "someone-else".into();
        s.save_binding(&drifted).unwrap();
        let (status, v) = api_json(&app, "/api/status").await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["pinned"], true);
        assert_eq!(v["frozen"], true, "{v}");
        assert!(v["frozen_reason"].is_string(), "{v}");
        assert_eq!(
            v["capabilities"]["manual_cli_command_execution"]["surface_states"]["locus exec"],
            "blocked_unhealthy_session"
        );
        assert_eq!(
            v["capabilities"]["provider_credential_injection"]["surface_states"]["locus exec"],
            "blocked_unhealthy_session"
        );
    }

    #[tokio::test]
    async fn grant_conflicts_are_409_and_never_change_the_record() {
        let (_dir, s, state) = temp_store();
        s.save_binding(&sample_binding("acme", "acme-corp"))
            .unwrap();
        let open = |id: &str| s.load_approval(id).unwrap();
        let mk = |sess: &str| {
            s.create_pending_approval(
                "github.delete_repo",
                "acme",
                &json!({"repo": sess}),
                sess,
                "agent",
            )
            .unwrap()
        };
        let dup = mk("sess_a");
        let denied = mk("sess_b");
        s.deny_approval(&denied.id).unwrap();
        let app = build_router(state);

        let post = |id: String, body: &'static str| {
            let app = app.clone();
            async move {
                let res = app
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri(format!("/api/approve/{id}/grant"))
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = res.status();
                let bytes = axum::body::to_bytes(res.into_body(), 1 << 16)
                    .await
                    .unwrap();
                (status, serde_json::from_slice::<Value>(&bytes).unwrap())
            }
        };

        let (status, _) = post(dup.id.clone(), r#"{"principal":"mason"}"#).await;
        assert_eq!(status, StatusCode::OK);
        let (status, v) = post(dup.id.clone(), r#"{"principal":"mason"}"#).await;
        assert_eq!(status, StatusCode::CONFLICT, "{v}");
        assert_eq!(open(&dup.id).grants.len(), 1);

        let (status, v) = post(denied.id.clone(), r#"{"principal":"mason"}"#).await;
        assert_eq!(status, StatusCode::CONFLICT, "{v}");
        assert!(open(&denied.id).grants.is_empty());
    }
}

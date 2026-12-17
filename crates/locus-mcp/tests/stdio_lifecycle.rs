//! Integration: MCP lifecycle conformance over stdio (version negotiation,
//! non-object messages) and honest messages when the plain client entry
//! (`locus-mcp` with no executor capability) cannot observe a live pin.

use locus_core::{Binding, BindingBody, Policy, ProviderBinding, Scope, Store};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::tempdir;

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;
use common::mcp_bin;

/// NDJSON client. The executor capability is always cleared, as for the
/// plain entry `locus setup` writes into client configs.
struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl Client {
    fn spawn(home: &Path) -> Self {
        let mut child = Command::new(mcp_bin())
            .env("LOCUS_HOME", home)
            .env("LOCUS_MCP_AUTO_PIN", "0")
            .env(locus_core::EXECUTOR_CAPABILITY_ENV, "")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn locus-mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin: Some(stdin),
            stdout,
        }
    }

    fn send_raw(&mut self, line: &str) {
        self.stdin
            .as_mut()
            .unwrap()
            .write_all(line.as_bytes())
            .unwrap();
        self.stdin.as_mut().unwrap().write_all(b"\n").unwrap();
        self.stdin.as_mut().unwrap().flush().unwrap();
    }

    fn read(&mut self) -> Value {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).expect("read line");
        assert!(n > 0, "EOF before response");
        serde_json::from_str(line.trim()).expect("stdout carries only JSON-RPC")
    }

    fn request(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send_raw(
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string(),
        );
        let resp = self.read();
        assert_eq!(resp["id"], json!(id), "id mismatch: {resp}");
        resp
    }

    fn initialize(&mut self, protocol_version: Option<&str>) -> Value {
        let mut params = json!({
            "capabilities": {},
            "clientInfo": {"name": "lifecycle-test", "version": "0"}
        });
        if let Some(v) = protocol_version {
            params["protocolVersion"] = json!(v);
        }
        let resp = self.request(1, "initialize", params);
        self.send_raw(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        resp["result"].clone()
    }

    fn tool(&mut self, id: i64, name: &str) -> (Value, bool) {
        let resp = self.request(id, "tools/call", json!({"name": name, "arguments": {}}));
        let result = &resp["result"];
        let text = result["content"][0]["text"].as_str().unwrap_or("{}");
        (
            serde_json::from_str(text).expect("tool text is JSON"),
            result["isError"].as_bool().unwrap_or(false),
        )
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn pinned_home() -> tempfile::TempDir {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    store
        .save_binding(&Binding::from_body(BindingBody {
            id: "bnd_acme".into(),
            alias: "acme".into(),
            tenant: "acme-corp".into(),
            principal: None,
            description: None,
            policy: Policy::default(),
            providers: vec![ProviderBinding {
                provider: "github".into(),
                account: "acme-gh".into(),
                credential_ref: "phm:GH_TOKEN_ACME".into(),
                scope: Scope {
                    orgs: vec!["acme-corp".into()],
                    ..Scope::default()
                },
                upstream: None,
            }],
        }))
        .unwrap();
    store
        .pin("acme", dir.path(), Some("cli".into()), false)
        .unwrap();
    dir
}

#[test]
fn server_exits_promptly_when_stdin_closes() {
    let dir = tempdir().unwrap();
    let mut client = Client::spawn(dir.path());
    client.initialize(Some("2025-06-18"));
    assert_eq!(client.request(2, "ping", json!({}))["result"], json!({}));

    // Close the sole writer while retaining the child so we can observe exit.
    drop(client.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = client.child.try_wait().expect("wait for server") {
            assert!(status.success(), "server exited unsuccessfully: {status}");
            break;
        }
        if Instant::now() >= deadline {
            panic!("server did not exit within 5 seconds of stdin EOF");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn initialize_negotiates_protocol_version() {
    let dir = tempdir().unwrap();
    for (requested, expected) in [
        (Some("2024-11-05"), "2024-11-05"),
        (Some("2025-03-26"), "2025-03-26"),
        (Some("2025-06-18"), "2025-06-18"),
        // Newer or unknown revision: answer our latest; the client decides.
        (Some("2099-01-01"), "2025-06-18"),
        (None, "2025-06-18"),
    ] {
        let mut c = Client::spawn(dir.path());
        let result = c.initialize(requested);
        assert_eq!(
            result["protocolVersion"], expected,
            "requested {requested:?}: {result}"
        );
        // The session keeps working after negotiation.
        let pong = c.request(2, "ping", json!({}));
        assert_eq!(pong["result"], json!({}));
    }
}

#[test]
fn batch_and_non_object_messages_get_an_error_instead_of_silence() {
    let dir = tempdir().unwrap();
    let mut c = Client::spawn(dir.path());
    c.initialize(Some("2025-06-18"));

    c.send_raw(r#"[{"jsonrpc":"2.0","id":5,"method":"ping"}]"#);
    let resp = c.read();
    assert_eq!(resp["id"], Value::Null, "{resp}");
    assert_eq!(resp["error"]["code"], -32600, "{resp}");
    assert!(
        resp["error"]["message"].as_str().unwrap().contains("batch"),
        "{resp}"
    );

    c.send_raw("42");
    let resp = c.read();
    assert_eq!(resp["error"]["code"], -32600, "{resp}");

    // A client response (no method) is not answered; the next request is.
    c.send_raw(r#"{"jsonrpc":"2.0","id":99,"result":{}}"#);
    let pong = c.request(6, "ping", json!({}));
    assert_eq!(pong["result"], json!({}));
}

#[test]
fn unparseable_line_gets_parse_error_with_null_id_and_server_keeps_serving() {
    let dir = tempdir().unwrap();
    let mut c = Client::spawn(dir.path());
    c.initialize(Some("2025-06-18"));

    c.send_raw("this is not json {");
    let resp = c.read();
    assert_eq!(resp["jsonrpc"], "2.0", "{resp}");
    assert_eq!(resp["id"], Value::Null, "{resp}");
    assert_eq!(resp["error"]["code"], -32700, "{resp}");

    let pong = c.request(7, "ping", json!({}));
    assert_eq!(pong["result"], json!({}));
}

#[test]
fn plain_entry_with_live_pin_says_pin_is_unobservable_not_unpinned() {
    let dir = pinned_home();
    let mut c = Client::spawn(dir.path());
    let init = c.initialize(Some("2025-06-18"));
    let instructions = init["instructions"].as_str().unwrap();
    assert!(
        instructions.contains("Pin not observable") && instructions.contains("--supervised"),
        "{instructions}"
    );
    assert!(
        !instructions.contains("Currently unpinned"),
        "a live pin must not be described as unpinned: {instructions}"
    );

    // Provider call: actionable hint, never a nonexistent `locus heartbeat` CLI.
    let (body, is_err) = c.tool(2, "github.scope");
    assert!(is_err);
    assert_eq!(body["error"], "runtime_unhealthy", "{body}");
    let hint = body["hint"].as_str().unwrap();
    assert!(hint.contains("locus mcp --supervised"), "{hint}");
    assert!(!hint.contains("locus heartbeat"), "{hint}");

    // safe_next names the real fix instead of looping on `locus doctor`.
    let (body, is_err) = c.tool(3, "locus_safe_next");
    assert!(is_err);
    assert_eq!(body["action"], "launch_supervised", "{body}");
    assert_eq!(body["command"], "locus mcp --supervised", "{body}");
    assert!(body["issues"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i == "executor_authority_unavailable"));

    // locus_status no longer reads healthy when no provider call can succeed.
    let (body, is_err) = c.tool(4, "locus_status");
    assert!(is_err, "unusable pin must be flagged: {body}");
    assert_eq!(body["pinned"], true);
    assert_eq!(body["ok"], false, "{body}");
    assert!(body["hint"].as_str().unwrap().contains("--supervised"));

    let (body, _) = c.tool(5, "locus_heartbeat");
    assert!(body["hint"].as_str().unwrap().contains("--supervised"));

    // Resource + prompt agree.
    let res = c.request(6, "resources/read", json!({"uri": "locus://session"}));
    let text = res["result"]["contents"][0]["text"].as_str().unwrap();
    let session: Value = serde_json::from_str(text).unwrap();
    assert_eq!(
        session["status"], "executor_authority_unavailable",
        "{session}"
    );
    assert_eq!(session["pinned"], Value::Null);

    let prompt = c.request(7, "prompts/get", json!({"name": "locus_context"}));
    let text = prompt["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(text.contains("not observable"), "{text}");
    assert!(!text.contains("**pinned**: false"), "{text}");
}

#[test]
fn unpinned_plain_entry_still_says_unpinned() {
    let dir = tempdir().unwrap();
    let mut c = Client::spawn(dir.path());
    let init = c.initialize(Some("2025-06-18"));
    let instructions = init["instructions"].as_str().unwrap();
    assert!(
        instructions.contains("Currently unpinned"),
        "{instructions}"
    );
    let (body, _) = c.tool(2, "locus_status");
    assert_eq!(body["pinned"], false);
    let list = c.request(3, "tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    assert!(!tools.is_empty());
    assert!(tools
        .iter()
        .all(|t| t["name"].as_str().unwrap().starts_with("locus_")));
    let (body, is_error) = c.tool(4, "github.scope");
    assert!(is_error);
    assert_eq!(body["error"], "not_pinned");
    assert_eq!(body["issues"], json!(["not_pinned"]));
}

/// `locus-mcp --version` / `-V` print the version on stdout and exit 0
/// (previously "unknown argument: --version", exit 1).
#[test]
fn version_flag_prints_version_and_exits_zero() {
    for flag in ["--version", "-V"] {
        let out = Command::new(mcp_bin())
            .arg(flag)
            .stdin(Stdio::null())
            .output()
            .expect("run locus-mcp");
        assert!(out.status.success(), "{flag}: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            format!("locus-mcp {}", env!("CARGO_PKG_VERSION")),
            "{flag}"
        );
    }
}

#[test]
fn cli_errors_are_actionable_and_suppress_backtraces_unless_debug_is_set() {
    // Default (even with RUST_BACKTRACE=1): actionable message on stderr, empty stdout, no stack trace.
    let out = Command::new(mcp_bin())
        .arg("--multi-tenant")
        .env("RUST_BACKTRACE", "1")
        .env_remove("LOCUS_MCP_HTTP")
        .stdin(Stdio::null())
        .output()
        .expect("run locus-mcp");
    assert!(!out.status.success());
    assert!(out.stdout.is_empty(), "MCP stdout must stay sacred");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--multi-tenant requires --http"), "{err}");
    assert!(err.contains("`locus-mcp --http --multi-tenant`"), "{err}");
    assert!(
        !err.contains("Stack backtrace:") && !err.contains("stack backtrace"),
        "default stderr must not include a backtrace:\n{err}"
    );

    // With --debug (even with RUST_BACKTRACE=0): stderr includes Stack backtrace, stdout still empty.
    let debug = Command::new(mcp_bin())
        .args(["--debug", "--multi-tenant"])
        .env("RUST_BACKTRACE", "0")
        .env_remove("LOCUS_MCP_HTTP")
        .stdin(Stdio::null())
        .output()
        .expect("run locus-mcp --debug");
    assert!(!debug.status.success());
    assert!(debug.stdout.is_empty(), "MCP stdout must stay sacred");
    let debug_err = String::from_utf8_lossy(&debug.stderr);
    assert!(
        debug_err.contains("--multi-tenant requires --http")
            && debug_err.contains("Stack backtrace:"),
        "expected backtrace under --debug:\n{debug_err}"
    );
}

#[test]
fn http_bind_busy_recursive_launch_and_flag_errors_name_exact_fix_commands() {
    // Recursive launch from an upstream worker names where to remove it.
    let out = Command::new(mcp_bin())
        .env("LOCUS_MCP_UPSTREAM_CHILD", "1")
        .env("RUST_BACKTRACE", "1")
        .stdin(Stdio::null())
        .output()
        .expect("run locus-mcp");
    assert!(!out.status.success());
    assert!(out.stdout.is_empty(), "MCP stdout must stay sacred");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("refusing recursive multiplexor launch"),
        "{err}"
    );
    assert!(err.contains("`locus binding show <alias>`"), "{err}");
    assert!(!err.contains("Stack backtrace:"), "{err}");

    // Missing/duplicate flag values name exact commands without leaking backtraces.
    for (args, needle) in [
        (
            &["--peers"][..],
            "`locus-mcp --http --multi-tenant --peers <engines.json>`",
        ),
        (
            &["--peers", "a.json", "--peers", "b.json"][..],
            "`locus-mcp --http --multi-tenant --peers <engines.json>`",
        ),
        (
            &["--swarm"][..],
            "`locus-mcp --http --multi-tenant --swarm <graph.json>`",
        ),
        (
            &["--swarm", "a.json", "--swarm", "b.json"][..],
            "`locus-mcp --http --multi-tenant --swarm <graph.json>`",
        ),
        (&["--route"][..], "`locus-mcp --route github`"),
        (&["--route", "BAD"][..], "`locus-mcp --route github`"),
    ] {
        let out = Command::new(mcp_bin())
            .args(args)
            .env("RUST_BACKTRACE", "1")
            .stdin(Stdio::null())
            .output()
            .expect("run locus-mcp");
        assert!(!out.status.success(), "{args:?}");
        assert!(
            out.stdout.is_empty(),
            "{args:?}: MCP stdout must stay sacred"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(needle), "{args:?}: {err}");
        assert!(!err.contains("Stack backtrace:"), "{args:?}: {err}");
    }

    // Occupied HTTP bind port names the exact `--http` flag fix.
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = occupied.local_addr().unwrap().to_string();
    let out = Command::new(mcp_bin())
        .args(["--http", &addr])
        .env("LOCUS_MCP_HTTP_TOKEN", "test-token")
        .env("RUST_BACKTRACE", "1")
        .stdin(Stdio::null())
        .output()
        .expect("run locus-mcp --http");
    assert!(!out.status.success());
    assert!(out.stdout.is_empty(), "MCP stdout must stay sacred");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("already in use"), "{err}");
    assert!(err.contains("`locus-mcp --http 127.0.0.1:<port>`"), "{err}");
    assert!(!err.contains("Stack backtrace:"), "{err}");
    drop(occupied);
}

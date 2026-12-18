//! Helpers shared by the MCP integration tests (`mod common;`).
#![allow(dead_code)] // each test binary uses only a subset

use std::path::PathBuf;

/// Cargo supplies the executable for this integration test at compile time.
pub fn mcp_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_locus-mcp"))
}

/// Open (creating when needed) a store under `path`.
pub fn open_store(path: &std::path::Path) -> locus_core::Store {
    locus_core::Store::open(path).unwrap()
}

/// Fresh temp `LOCUS_HOME` plus an open store inside it. Keep the `TempDir`
/// alive for the test's scope — dropping it removes the home.
pub fn store_home() -> (tempfile::TempDir, locus_core::Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path());
    (dir, store)
}

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::Child;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

/// Reserve an ephemeral localhost address and release it so a child can bind
/// it. Another process can take it first, so callers retry on a bind
/// collision or confirm readiness against their own child.
pub fn free_addr() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("ephemeral bind");
    let addr = listener.local_addr().unwrap();
    drop(listener);
    addr
}

/// Pin one synthetic operator control capability (`hex_byte` repeated to 32
/// bytes of hex) for the whole test process, so this process's store and every
/// spawned server agree on it. One value per test binary.
pub fn fixed_control_cap(hex_byte: &str) -> &'static str {
    static CAP: OnceLock<String> = OnceLock::new();
    CAP.get_or_init(|| {
        let cap = hex_byte.repeat(32);
        std::env::set_var("LOCUS_CONTROL_CAPABILITY", &cap);
        cap
    })
}

/// Block until the child's `GET /health` answers ok. An early child exit (for
/// example a lost bind race) is `Err` with its stderr so the caller can retry;
/// a child that stays up but never becomes ready is killed and panics.
pub fn wait_until_healthy(child: &mut Child, addr: SocketAddr) -> Result<(), String> {
    fn stderr_of(child: &mut Child) -> String {
        let mut err = String::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = e.read_to_string(&mut err);
        }
        err
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!(
                "locus-mcp HTTP server did not become ready: {}",
                stderr_of(child)
            );
        }
        if let Ok(mut stream) = TcpStream::connect(addr) {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let _ = stream
                .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut buf = String::new();
            let _ = stream.read_to_string(&mut buf);
            if buf.contains("200") && buf.contains("\"ok\"") {
                return Ok(());
            }
        }
        thread::sleep(Duration::from_millis(50));
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!(
                "locus-mcp exited early {status}: {}",
                stderr_of(child)
            ));
        }
    }
}

/// One `Connection: close` HTTP/1.1 exchange. `headers` go out in order after
/// Host and Content-Length; returns `(status, response head, response body)`.
pub fn http_exchange(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    read_timeout: Duration,
) -> (u16, String, String) {
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream.set_read_timeout(Some(read_timeout)).unwrap();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    stream.write_all(body).unwrap();
    stream.flush().unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    parse_http_response(&raw)
}

/// Split a raw response into `(status, head, body)`; status 0 if unparseable.
pub fn parse_http_response(raw: &str) -> (u16, String, String) {
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw, ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, head.to_string(), body.to_string())
}

/// Case-insensitive header value from a response head.
pub fn header_lookup(headers: &str, name: &str) -> Option<String> {
    headers.lines().skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim()
            .eq_ignore_ascii_case(name)
            .then(|| v.trim().to_string())
    })
}

/// JSON-RPC request envelope with id 1.
pub fn rpc(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
}

pub fn rpc_initialize(id: i64) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0", "id": id, "method": "initialize", "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "locus-mcp-test", "version": "0" }
        }
    }))
    .unwrap()
}

pub fn rpc_tools_call(id: i64, tool: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": { "name": tool, "arguments": {} }
    }))
    .unwrap()
}

/// `(first content text, isError)` of a `tools/call` response body.
pub fn tool_result_text(body: &str) -> (String, bool) {
    let v: Value = serde_json::from_str(body).expect("jsonrpc body");
    let result = v.get("result").unwrap_or(&Value::Null);
    let is_error = result
        .get("isError")
        .and_then(|e| e.as_bool())
        .unwrap_or(false);
    let text = result["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_string();
    (text, is_error)
}

/// A JSON-RPC error, or a tool result flagged `isError`.
pub fn refused(response: &Value) -> bool {
    response.get("error").is_some() || response["result"]["isError"] == true
}

/// Write an executable script via a short-lived `/bin/sh` child so this
/// multi-threaded test binary never holds an open writable fd to `path`.
/// Avoids Linux `ETXTBSY` when sibling tests concurrently spawn processes.
#[cfg(unix)]
pub fn write_executable_script(path: &std::path::Path, body: &str, mode: u32) {
    let mode_octal = format!("{mode:o}");
    let status = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "umask 077 && rm -f -- \"$1\" && printf '%s' \"$2\" > \"$1\" && chmod \"$3\" \"$1\"",
            "sh",
        ])
        .arg(path)
        .arg(body)
        .arg(&mode_octal)
        .stdin(std::process::Stdio::null())
        .status()
        .expect("spawn /bin/sh to write executable test script");
    assert!(
        status.success(),
        "failed to write executable script {}: {status}",
        path.display()
    );
}

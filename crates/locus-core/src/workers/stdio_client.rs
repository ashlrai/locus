//! Minimal MCP client over a child process's stdio.
//!
//! Writes NDJSON (one JSON object per line), which most local MCP servers
//! accept, and reads either NDJSON or Content-Length framed messages.
//!
//! A dedicated reader thread owns the child's stdout and forwards decoded
//! messages over a channel. That is what makes the handshake deadline real:
//! a blocking `read_line` on a pipe cannot be interrupted, so a child that is
//! alive but silent would otherwise hang `locus enter` / `exec` forever.

use crate::error::{LocusError, Result};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Bound on `initialize` / `tools/list`. Tool calls are not bounded here:
/// upstream operations (deploys, migrations) may legitimately run long.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Largest single message accepted from a child. A hostile or broken
/// `Content-Length: 99999999999` must fail the call, not abort the process
/// on allocation.
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// One item from the reader thread: a decoded message, or a read error.
type Inbound = Result<Value>;

/// Upstream MCP server stayed silent past the read deadline.
pub(crate) const READ_TIMEOUT_MSG: &str = "upstream MCP server did not reply within 10s: run \
the `[binding.providers.upstream]` command from `locus binding show <alias>` by hand to check \
that it starts and speaks MCP on stdio (`locus doctor` checks the binding)";

/// Upstream MCP server closed stdout (exited or crashed) before answering.
pub(crate) const CHILD_EOF_MSG: &str =
    "upstream MCP server exited before replying (EOF on stdout): run the \
`[binding.providers.upstream]` command from `locus binding show <alias>` by hand to see why it \
stops (missing binary, bad args, or a missing credential env var)";

/// Appended to framing failures: the child spoke, but not MCP over stdio.
const PROTOCOL_FIX: &str = "the upstream process is not speaking MCP over stdio (something else \
wrote to stdout, or it is not an MCP server): run the `[binding.providers.upstream]` command from \
`locus binding show <alias>` by hand to see what it prints";

/// Live connection to one upstream MCP server process.
pub struct McpStdioClient {
    stdin: Mutex<ChildStdin>,
    inbox: Mutex<Receiver<Inbound>>,
    next_id: AtomicU64,
    /// Cached tools from last tools/list: name → schema meta (optional).
    tools: Mutex<Vec<UpstreamTool>>,
    initialized: Mutex<bool>,
    handshake_timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct UpstreamTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Why the reader stopped decoding a message.
enum ReadError {
    /// Bad line in an NDJSON stream: report it, the next line may be fine.
    Recoverable(LocusError),
    /// Framing is lost or the pipe failed: nothing after this can be trusted.
    Fatal(LocusError),
}

/// Read one message. `Ok(None)` is a clean EOF.
fn read_message(reader: &mut impl BufRead) -> std::result::Result<Option<Value>, ReadError> {
    use ReadError::{Fatal, Recoverable};
    let mut first = String::new();
    loop {
        first.clear();
        let n = read_bounded_line(reader, &mut first).map_err(Fatal)?;
        if n == 0 {
            return Ok(None);
        }
        if !first.trim().is_empty() {
            break;
        }
    }
    if !first
        .trim()
        .to_ascii_lowercase()
        .starts_with("content-length:")
    {
        return serde_json::from_str(first.trim())
            .map(Some)
            .map_err(|e| Recoverable(e.into()));
    }
    let mut content_length = None;
    let mut line = first;
    loop {
        let lower = line.trim().to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            content_length = Some(value.trim().parse::<usize>().map_err(|e| {
                Fatal(LocusError::msg(format!(
                    "bad Content-Length from upstream ({e}); {PROTOCOL_FIX}"
                )))
            })?);
        }
        if lower.is_empty() {
            break;
        }
        line.clear();
        if read_bounded_line(reader, &mut line).map_err(Fatal)? == 0 {
            return Err(Fatal(LocusError::msg(format!("upstream MCP server closed stdout in the middle of a message header; {PROTOCOL_FIX}"))));
        }
    }
    let len = content_length.ok_or_else(|| {
        Fatal(LocusError::msg(format!(
            "upstream MCP message has no Content-Length header; {PROTOCOL_FIX}"
        )))
    })?;
    if len > MAX_FRAME_BYTES {
        return Err(Fatal(LocusError::msg(format!(
            "mcp frame of {len} bytes exceeds the {MAX_FRAME_BYTES}-byte limit; {PROTOCOL_FIX}"
        ))));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).map_err(|e| {
        Fatal(LocusError::msg(format!(
            "upstream MCP message body was cut short ({e}); {PROTOCOL_FIX}"
        )))
    })?;
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|e| Recoverable(e.into()))
}

fn read_bounded_line(reader: &mut impl BufRead, buf: &mut String) -> Result<usize> {
    let n = reader
        .take(MAX_FRAME_BYTES as u64 + 1)
        .read_line(buf)
        .map_err(|e| {
            LocusError::msg(format!(
                "cannot read from the upstream MCP server ({e}); {PROTOCOL_FIX}"
            ))
        })?;
    if buf.len() > MAX_FRAME_BYTES {
        return Err(LocusError::msg(format!(
            "mcp line exceeds the {MAX_FRAME_BYTES}-byte limit; {PROTOCOL_FIX}"
        )));
    }
    Ok(n)
}

/// Pump decoded messages until EOF, a fatal read error, or the client drops.
fn pump(stdout: ChildStdout, tx: Sender<Inbound>) {
    let mut reader = BufReader::new(stdout);
    loop {
        let item = match read_message(&mut reader) {
            Ok(Some(msg)) => Ok(msg),
            Ok(None) => {
                let _ = tx.send(Err(LocusError::msg(CHILD_EOF_MSG)));
                return;
            }
            Err(ReadError::Recoverable(e)) => Err(e),
            Err(ReadError::Fatal(e)) => {
                let _ = tx.send(Err(e));
                return;
            }
        };
        if tx.send(item).is_err() {
            return;
        }
    }
}

impl McpStdioClient {
    /// Take ownership of child's stdin/stdout after spawn.
    pub fn from_child(child: &mut Child) -> Result<Self> {
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| LocusError::msg("child missing stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| LocusError::msg("child missing stdout"))?;
        let (tx, rx) = mpsc::channel();
        // Exits on child EOF (the owning ProcessGuard kills the child on
        // drop) or when this client, and with it the receiver, is dropped.
        std::thread::Builder::new()
            .name("locus-mcp-stdio-reader".into())
            .spawn(move || pump(stdout, tx))
            .map_err(|e| LocusError::msg(format!("spawn mcp reader: {e}")))?;
        Ok(Self {
            stdin: Mutex::new(stdin),
            inbox: Mutex::new(rx),
            next_id: AtomicU64::new(1),
            tools: Mutex::new(Vec::new()),
            initialized: Mutex::new(false),
            handshake_timeout: HANDSHAKE_TIMEOUT,
        })
    }

    #[cfg(test)]
    fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::SeqCst)
    }

    /// Write one NDJSON message.
    fn write_message(&self, msg: &Value) -> Result<()> {
        let mut stdin = self
            .stdin
            .lock()
            .map_err(|_| LocusError::msg("stdin lock poisoned"))?;
        let line = serde_json::to_string(msg)?;
        // A child that exited before reading closes the pipe: report it as the
        // same EOF the reader would, not a bare "Broken pipe".
        let pipe_err = |what: &str, e: std::io::Error| {
            if e.kind() == std::io::ErrorKind::BrokenPipe {
                LocusError::msg(CHILD_EOF_MSG)
            } else {
                LocusError::msg(format!("{what} mcp: {e}"))
            }
        };
        writeln!(stdin, "{line}").map_err(|e| pipe_err("write", e))?;
        stdin.flush().map_err(|e| pipe_err("flush", e))?;
        Ok(())
    }

    /// Answer a server→client request. The client advertises no
    /// capabilities, so only `ping` (which MCP requires) succeeds.
    fn answer_server_request(&self, id: &Value, method: &str) -> Result<()> {
        let reply = if method == "ping" {
            json!({"jsonrpc": "2.0", "id": id, "result": {}})
        } else {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "method not supported by locus"}
            })
        };
        self.write_message(&reply)
    }

    /// Wait for the response to `expect_id`, skipping notifications and
    /// stale responses and answering server requests. A server request may
    /// reuse our numeric id (ids are per-direction), so anything carrying a
    /// `method` is never taken as a response.
    fn read_response(&self, expect_id: u64, timeout: Option<Duration>) -> Result<Value> {
        let inbox = self
            .inbox
            .lock()
            .map_err(|_| LocusError::msg("mcp inbox lock poisoned"))?;
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            let received = match deadline {
                Some(deadline) => inbox
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .map_err(|e| match e {
                        RecvTimeoutError::Timeout => LocusError::msg(READ_TIMEOUT_MSG),
                        RecvTimeoutError::Disconnected => LocusError::msg(CHILD_EOF_MSG),
                    }),
                None => inbox.recv().map_err(|_| LocusError::msg(CHILD_EOF_MSG)),
            };
            let msg = received??;
            if let Some(method) = msg.get("method").and_then(Value::as_str) {
                if let Some(id) = msg.get("id") {
                    self.answer_server_request(id, method)?;
                }
                continue;
            }
            if msg.get("id").and_then(Value::as_u64) != Some(expect_id) {
                continue;
            }
            if let Some(err) = msg.get("error") {
                return Err(LocusError::msg(format!(
                    "upstream mcp error: {err} — the provider refused this call; check the tool \
                     arguments and that its credential env var is exported in the shell that \
                     pinned (`locus doctor` lists missing ones)"
                )));
            }
            return msg.get("result").cloned().ok_or_else(|| {
                LocusError::msg(
                    "the upstream MCP server replied without a `result` field (protocol \
                     violation) — run the provider's `[upstream]` command from `locus binding \
                     show <alias>` by hand to debug it",
                )
            });
        }
    }

    fn request(&self, method: &str, params: Value, timeout: Option<Duration>) -> Result<Value> {
        let id = self.next_id();
        self.write_message(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        self.read_response(id, timeout)
    }

    /// Initialize handshake + tools/list cache.
    pub fn handshake(&self) -> Result<Vec<UpstreamTool>> {
        let timeout = Some(self.handshake_timeout);
        let mut initialized = self
            .initialized
            .lock()
            .map_err(|_| LocusError::msg("init lock poisoned"))?;
        if !*initialized {
            let _ = self.request(
                "initialize",
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": { "name": "locus-worker", "version": env!("CARGO_PKG_VERSION") }
                }),
                timeout,
            )?;
            // notifications/initialized (no response expected)
            let _ = self.write_message(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized",
                "params": {}
            }));
            *initialized = true;
        }
        drop(initialized);

        let result = self.request("tools/list", json!({}), timeout)?;
        let tools: Vec<UpstreamTool> = result
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|t| {
                let name = t.get("name").and_then(Value::as_str).unwrap_or("");
                (!name.is_empty()).then(|| UpstreamTool {
                    name: name.to_string(),
                    description: t
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    input_schema: t
                        .get("inputSchema")
                        .cloned()
                        .unwrap_or(json!({"type": "object"})),
                })
            })
            .collect();
        *self
            .tools
            .lock()
            .map_err(|_| LocusError::msg("tools lock poisoned"))? = tools.clone();
        Ok(tools)
    }

    pub fn list_tools_cached(&self) -> Result<Vec<UpstreamTool>> {
        let guard = self
            .tools
            .lock()
            .map_err(|_| LocusError::msg("tools lock poisoned"))?;
        if guard.is_empty() {
            drop(guard);
            return self.handshake();
        }
        Ok(guard.clone())
    }

    pub fn call_tool(&self, name: &str, arguments: &Value) -> Result<Value> {
        // Ensure handshake once
        {
            let init = self
                .initialized
                .lock()
                .map_err(|_| LocusError::msg("init lock poisoned"))?;
            if !*init {
                drop(init);
                let _ = self.handshake()?;
            }
        }
        let result = self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
            None,
        )?;
        if !result.get("content").is_some_and(Value::is_array)
            || result.get("isError").is_some_and(|flag| !flag.is_boolean())
        {
            return Err(LocusError::msg(
                "the upstream MCP server returned a malformed tool result (missing `content` \
                 array or a non-boolean `isError`) — run the provider's `[upstream]` command \
                 from `locus binding show <alias>` by hand to debug it",
            ));
        }
        Ok(result)
    }
}

pub fn client_key(session_id: &str, provider: &str) -> String {
    format!("{session_id}:{provider}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn upstream_failures_say_how_to_diagnose_the_child() {
        for msg in [super::READ_TIMEOUT_MSG, super::CHILD_EOF_MSG] {
            assert!(msg.contains("`locus binding show <alias>`"), "{msg}");
            assert!(msg.contains("[binding.providers.upstream]"), "{msg}");
        }
        assert!(super::READ_TIMEOUT_MSG.contains("10s"));
    }

    use super::*;
    use crate::workers::ProcessGuard;
    use std::process::{Command, Stdio};

    /// Scripted MCP server. `MODE` selects a misbehaviour; the default path
    /// is a well-behaved NDJSON server with one `echo` tool.
    const MOCK: &str = r#"
import sys, json, time
MODE = sys.argv[1]
lists = 0
def send(o):
    body = json.dumps(o)
    if MODE == "framed":
        sys.stdout.write("Content-Length: %d\r\n\r\n%s" % (len(body.encode()), body))
    else:
        sys.stdout.write(body + "\n")
    sys.stdout.flush()
def recv():
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    return json.loads(line)
while True:
    msg = recv()
    mid = msg.get("id")
    method = msg.get("method", "")
    if mid is None:
        continue
    if method == "initialize":
        if MODE == "hang":
            time.sleep(60)
        if MODE == "eof":
            sys.exit(0)
        if MODE == "huge":
            sys.stdout.write("Content-Length: 99999999999\r\n\r\n{}")
            sys.stdout.flush()
            time.sleep(60)
        if MODE == "server_requests":
            # Our request ids and the server's are independent: reuse id 1.
            send({"jsonrpc": "2.0", "id": mid, "method": "ping"})
            pong = recv()
            send({"jsonrpc": "2.0", "id": "srv-2", "method": "roots/list"})
            refused = recv()
            ok = ("method" not in pong and pong.get("id") == mid and pong.get("result") == {}
                  and refused.get("id") == "srv-2" and refused["error"]["code"] == -32601)
            MODE = "answered" if ok else "unanswered"
        if MODE == "chatty":
            sys.stdout.write("\n")
            send({"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "info"}})
            send({"jsonrpc": "2.0", "id": 999, "result": {"stale": True}})
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "mock", "version": "0"}}})
    elif method == "tools/list":
        lists += 1
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
            {"name": "echo", "description": "echo %s %d" % (MODE, lists), "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
            {"name": "", "description": "nameless tools are dropped"},
            {"name": "bare"},
        ]}})
    elif method == "tools/call":
        if MODE == "garbage":
            MODE = "garbage_sent"
            sys.stdout.write("not json, a stray log line\n")
            sys.stdout.flush()
        args = msg.get("params", {}).get("arguments", {})
        if msg["params"]["name"] == "fail":
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32000, "message": "upstream said no"}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": args.get("text", "")}], "isError": False}})
    else:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": method}})
"#;

    /// Spawn the mock, or `None` when python3 is unavailable.
    fn spawn(mode: &str) -> Option<(ProcessGuard, McpStdioClient)> {
        let child = Command::new("python3")
            .args(["-u", "-c", MOCK, mode])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut guard = ProcessGuard::new(child);
        let client = McpStdioClient::from_child(guard.child_mut()).unwrap();
        Some((guard, client))
    }

    fn echo(client: &McpStdioClient, text: &str) -> Result<String> {
        let result = client.call_tool("echo", &json!({ "text": text }))?;
        Ok(result
            .pointer("/content/0/text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    fn names(tools: &[UpstreamTool]) -> Vec<&str> {
        tools.iter().map(|t| t.name.as_str()).collect()
    }

    #[test]
    fn handshake_lists_named_tools_and_calls_them() {
        let Some((_child, client)) = spawn("plain") else {
            return;
        };
        let tools = client.handshake().unwrap();
        assert_eq!(names(&tools), ["echo", "bare"]);
        assert_eq!(tools[0].description, "echo plain 1");
        assert_eq!(
            tools[0].input_schema["properties"]["text"]["type"],
            "string"
        );
        // A tool without inputSchema still gets a valid object schema.
        assert_eq!(tools[1].input_schema, json!({"type": "object"}));
        assert_eq!(tools[1].description, "");
        assert_eq!(echo(&client, "hello-locus").unwrap(), "hello-locus");
    }

    #[test]
    fn call_tool_handshakes_on_first_use() {
        let Some((_child, client)) = spawn("plain") else {
            return;
        };
        assert_eq!(echo(&client, "first").unwrap(), "first");
        // Handshake populated the cache; it is served without a new list.
        let cached = client.list_tools_cached().unwrap();
        assert_eq!(cached[0].description, "echo plain 1");
        assert_eq!(
            client.list_tools_cached().unwrap()[0].description,
            "echo plain 1"
        );
        // An explicit handshake refreshes without re-initializing.
        assert_eq!(client.handshake().unwrap()[0].description, "echo plain 2");
    }

    #[test]
    fn content_length_framed_servers_are_understood() {
        let Some((_child, client)) = spawn("framed") else {
            return;
        };
        assert_eq!(names(&client.handshake().unwrap()), ["echo", "bare"]);
        assert_eq!(echo(&client, "framed ü").unwrap(), "framed ü");
    }

    #[test]
    fn notifications_blank_lines_and_stale_ids_are_skipped() {
        let Some((_child, client)) = spawn("chatty") else {
            return;
        };
        assert_eq!(names(&client.handshake().unwrap()), ["echo", "bare"]);
        assert_eq!(echo(&client, "after noise").unwrap(), "after noise");
    }

    #[test]
    fn upstream_errors_fail_only_that_call() {
        let Some((_child, client)) = spawn("plain") else {
            return;
        };
        let err = client
            .call_tool("fail", &json!({}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("upstream mcp error"), "{err}");
        assert!(err.contains("upstream said no"), "{err}");
        assert_eq!(echo(&client, "still alive").unwrap(), "still alive");
    }

    #[test]
    fn a_stray_stdout_line_fails_one_call_not_the_connection() {
        let Some((_child, client)) = spawn("garbage") else {
            return;
        };
        client.handshake().unwrap();
        let err = echo(&client, "one").unwrap_err().to_string();
        assert!(!err.contains("EOF"), "{err}");
        // The late real response to "one" is skipped as stale; ids still match.
        assert_eq!(echo(&client, "two").unwrap(), "two");
    }

    #[test]
    fn server_requests_are_answered_not_mistaken_for_responses() {
        let Some((_child, client)) = spawn("server_requests") else {
            return;
        };
        let tools = client.handshake().unwrap();
        assert_eq!(tools[0].description, "echo answered 1");
    }

    #[test]
    fn child_exit_is_an_error_and_stays_one() {
        let Some((_child, client)) = spawn("eof") else {
            return;
        };
        let err = client.handshake().unwrap_err().to_string();
        assert!(err.contains("EOF"), "{err}");
        // Later calls fail fast too (EOF or broken pipe), never hang.
        assert!(client.call_tool("echo", &json!({})).is_err());
    }

    #[test]
    fn silent_child_times_out_instead_of_hanging() {
        let Some((_child, client)) = spawn("hang") else {
            return;
        };
        let client = client.with_handshake_timeout(Duration::from_millis(300));
        let started = Instant::now();
        let err = client.handshake().unwrap_err().to_string();
        assert!(err.contains("did not reply"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn oversized_frame_is_refused_without_allocating_it() {
        let Some((_child, client)) = spawn("huge") else {
            return;
        };
        let err = client.handshake().unwrap_err().to_string();
        assert!(err.contains("exceeds"), "{err}");
    }

    #[test]
    fn client_key_is_session_then_provider() {
        assert_eq!(client_key("ses_1", "github"), "ses_1:github");
    }

    /// Spawn `sh` that emits canned output for the client, then drains stdin.
    fn canned_server(output: &str) -> (super::super::ProcessGuard, McpStdioClient) {
        let child = Command::new("sh")
            .arg("-c")
            .arg(format!("printf '%s' '{output}'; cat >/dev/null"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("sh available");
        let mut guard = super::super::ProcessGuard::new(child);
        let client = McpStdioClient::from_child(guard.child_mut()).unwrap();
        (guard, client)
    }

    #[test]
    fn skips_notifications_blank_lines_and_foreign_ids() {
        let (_g, client) = canned_server(
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\"}\n\n\
             {\"jsonrpc\":\"2.0\",\"id\":99,\"result\":{\"wrong\":true}}\n\
             {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n",
        );
        let result = client
            .request("ping", json!({}), Some(super::HANDSHAKE_TIMEOUT))
            .unwrap();
        assert_eq!(result, json!({"ok": true}));
    }

    #[test]
    fn framing_failures_say_what_the_child_did_and_how_to_check_it() {
        use std::io::Cursor;
        for (wire, what) in [
            (
                "Content-Length: abc\r\n\r\n",
                "bad Content-Length from upstream",
            ),
            (
                "Content-Length: 5\r\n",
                "closed stdout in the middle of a message header",
            ),
            ("Content-Length: 5\r\n\r\nab", "body was cut short"),
        ] {
            let Err(super::ReadError::Fatal(e)) = super::read_message(&mut Cursor::new(wire))
            else {
                panic!("{wire:?} must be a fatal framing error");
            };
            let err = e.to_string();
            assert!(err.contains(what), "{err}");
            assert!(err.contains("not speaking MCP over stdio"), "{err}");
            assert!(err.contains("`locus binding show <alias>`"), "{err}");
        }
    }

    #[test]
    fn upstream_error_response_is_an_error_not_a_result() {
        let (_g, client) = canned_server(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32601,\"message\":\"nope\"}}\n",
        );
        let err = client
            .request("ping", json!({}), Some(super::HANDSHAKE_TIMEOUT))
            .unwrap_err()
            .to_string();
        assert!(err.contains("upstream mcp error"), "{err}");
        assert!(err.contains("nope"), "{err}");
    }

    #[test]
    fn reply_without_a_result_field_says_how_to_debug_the_server() {
        let (_g, client) =
            canned_server("{\"jsonrpc\":\"2.0\",\"id\":1,\"params\":{\"stray\":true}}\n");
        let err = client
            .request("ping", json!({}), Some(super::HANDSHAKE_TIMEOUT))
            .unwrap_err()
            .to_string();
        assert!(err.contains("without a `result` field"), "{err}");
        assert!(err.contains("`locus binding show <alias>`"), "{err}");
    }

    #[test]
    fn malformed_tool_result_says_how_to_debug_the_server() {
        // initialize + tools/list succeed; the tools/call result lacks `content`.
        let (_g, client) = canned_server(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\
             {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[]}}\n\
             {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"isError\":false}}\n",
        );
        let err = client
            .call_tool("echo", &json!({}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("malformed tool result"), "{err}");
        assert!(err.contains("`locus binding show <alias>`"), "{err}");
    }

    #[test]
    fn child_exit_before_reply_reports_eof() {
        let child = Command::new("true")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut guard = super::super::ProcessGuard::new(child);
        let client = McpStdioClient::from_child(guard.child_mut()).unwrap();
        let err = client
            .request("ping", json!({}), Some(super::HANDSHAKE_TIMEOUT))
            .unwrap_err()
            .to_string();
        assert!(err.contains("EOF") || err.contains("write mcp"), "{err}");
    }

    #[test]
    fn content_length_framed_reply_is_understood() {
        let body = r#"{"jsonrpc":"2.0","id":1,"result":{"framed":1}}"#;
        let framed = format!("Content-Length: {}\r\n\r\n{body}", body.len());
        let (_g, client) = canned_server(&framed);
        let result = client
            .request("ping", json!({}), Some(super::HANDSHAKE_TIMEOUT))
            .unwrap();
        assert_eq!(result, json!({"framed": 1}));
    }

    #[test]
    fn handshake_drops_unnamed_tools_and_defaults_the_schema() {
        let (_g, client) = canned_server(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\
             {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[{\"name\":\"\"},{\"description\":\"x\"},{\"name\":\"a\"}]}}\n",
        );
        let tools = client.handshake().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "a");
        assert_eq!(tools[0].description, "");
        assert_eq!(tools[0].input_schema, json!({"type": "object"}));
        // Cached: a second listing must not need the child to answer again.
        assert_eq!(client.list_tools_cached().unwrap().len(), 1);
    }

    #[test]
    fn client_key_is_session_scoped_per_provider() {
        assert_eq!(client_key("s1", "github"), "s1:github");
        assert_ne!(client_key("s1", "github"), client_key("s2", "github"));
        assert_ne!(client_key("s1", "github"), client_key("s1", "aws"));
    }
}

//! `locus serve` / `locus dashboard` over real HTTP: the token gate on
//! `/api/*`, the unauthenticated surface (page + health), the method
//! allowlist and response headers. Unit tests cover the token matcher; these
//! start the server so a routing or layering regression cannot hide.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;

const TOKEN: &str = "dash-token-0123456789";

struct Server {
    child: Child,
    port: u16,
    _root: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Reply {
    status: u16,
    headers: String,
    body: String,
}

fn start(token: Option<&str>) -> Server {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("locus");
    let cwd = root.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let base = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_locus"));
        cmd.args(args)
            .env("LOCUS_HOME", &home)
            .env("HOME", root.path())
            .env("NO_COLOR", "1")
            .env_remove("LOCUS_SESSION_ID")
            .env_remove("LOCUS_CONTROL_CAPABILITY")
            .env_remove("LOCUS_DASHBOARD_TOKEN")
            .current_dir(&cwd);
        cmd
    };
    let qs = base(&["quickstart"]).output().unwrap();
    assert!(qs.status.success(), "quickstart");

    // A free port; the server rebinds it a moment later.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut cmd = base(&["serve", "--port", &port.to_string()]);
    if let Some(t) = token {
        cmd.env("LOCUS_DASHBOARD_TOKEN", t);
    }
    let mut child = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The banner is printed once the listener is bound.
    let mut lines = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    lines.read_line(&mut line).unwrap();
    assert!(line.contains("loopback only"), "banner: {line}");
    // Keep draining so the server never blocks on a full stderr pipe.
    std::thread::spawn(move || {
        let mut sink = String::new();
        while lines.read_line(&mut sink).unwrap_or(0) > 0 {
            sink.clear();
        }
    });
    Server {
        child,
        port,
        _root: root,
    }
}

fn request(s: &Server, method: &str, path: &str, extra_headers: &[(&str, &str)]) -> Reply {
    let mut conn = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("Content-Length: 0\r\n\r\n");
    conn.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    conn.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("bad response: {raw}"));
    Reply {
        status,
        headers: head.to_ascii_lowercase(),
        body: body.to_string(),
    }
}

#[test]
fn api_requires_the_token_but_page_and_health_do_not() {
    let s = start(Some(TOKEN));

    let health = request(&s, "GET", "/api/health", &[]);
    assert_eq!(health.status, 200);
    assert!(health.body.contains("locus-dashboard"), "{}", health.body);

    let page = request(&s, "GET", "/", &[]);
    assert_eq!(page.status, 200);
    assert!(page.headers.contains("text/html"));
    assert!(
        !page.body.contains(TOKEN),
        "the page must never embed the token"
    );

    for path in ["/api/status", "/api/whoami", "/api/bindings", "/api/doctor"] {
        assert_eq!(request(&s, "GET", path, &[]).status, 401, "{path}");
        let wrong = request(&s, "GET", path, &[("Authorization", "Bearer nope")]);
        assert_eq!(wrong.status, 401, "{path}");
        assert!(!wrong.body.contains(TOKEN));
    }
}

#[test]
fn each_documented_token_spelling_is_accepted() {
    let s = start(Some(TOKEN));
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(
        request(&s, "GET", "/api/status", &[("Authorization", &bearer)]).status,
        200
    );
    assert_eq!(
        request(&s, "GET", "/api/status", &[("X-Locus-Token", TOKEN)]).status,
        200
    );
    assert_eq!(
        request(&s, "GET", &format!("/api/status?token={TOKEN}"), &[]).status,
        200
    );
    // Percent-encoding in the query still names the same token.
    let encoded = TOKEN.replace('-', "%2D");
    assert_eq!(
        request(&s, "GET", &format!("/api/status?token={encoded}"), &[]).status,
        200
    );
    // A prefix of the token is not the token.
    let short = &TOKEN[..TOKEN.len() - 1];
    assert_eq!(
        request(&s, "GET", &format!("/api/status?token={short}"), &[]).status,
        401
    );
}

#[test]
fn mutating_routes_and_odd_methods_stay_behind_the_gate() {
    let s = start(Some(TOKEN));
    // Auth is checked before routing: an anonymous grant never reaches the
    // approval store, whether or not the id exists.
    let grant = request(&s, "POST", "/api/approve/appr_none/grant", &[]);
    assert_eq!(grant.status, 401);
    // Authenticated, an unknown approval id is a client error, not a grant.
    let bearer = format!("Bearer {TOKEN}");
    let unknown = request(
        &s,
        "POST",
        "/api/approve/appr_none/grant",
        &[("Authorization", &bearer)],
    );
    assert!(
        (400..500).contains(&unknown.status),
        "unknown approval must be refused, got {}",
        unknown.status
    );
    // Methods outside the allowlist are refused even with a valid token.
    let del = request(&s, "DELETE", "/api/status", &[("Authorization", &bearer)]);
    assert_eq!(del.status, 405);
    assert_eq!(request(&s, "DELETE", "/api/status", &[]).status, 401);
}

#[test]
fn responses_are_uncacheable_and_unsniffable_and_open_mode_needs_no_token() {
    let s = start(None);
    for path in ["/", "/api/health", "/api/status"] {
        let r = request(&s, "GET", path, &[]);
        assert_eq!(r.status, 200, "{path}");
        assert!(r.headers.contains("cache-control: no-store"), "{path}");
        assert!(
            r.headers.contains("x-content-type-options: nosniff"),
            "{path}"
        );
    }
}

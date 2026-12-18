//! `locus mcp mint` → `list` → `revoke`: the operator lifecycle for
//! multi-tenant MCP grants, driven through the real binary.
//!
//! Contracts pinned here:
//! - mint prints the bearer token exactly once; nothing at rest or in `list`
//!   contains it (only its HMAC is stored);
//! - `list --json` reports the roster and live tenant HTTP sessions per grant
//!   from the same `-mt` session partition the server writes;
//! - `revoke` removes the grant and sweeps only that grant's session records,
//!   by id or by binding; repeating a revoke is a harmless warning;
//! - every grant command requires operator control authority.

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;
use common::stderr;
use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output};

struct Env {
    root: tempfile::TempDir,
    cap: String,
}

impl Env {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let env = Self {
            root,
            cap: String::new(),
        };
        let out = env.run_with(None, &["init", "--with-samples"]);
        assert!(out.status.success(), "{}", stderr(&out));
        let cap = std::fs::read_to_string(env.home().join("control_capability"))
            .unwrap()
            .trim()
            .to_owned();
        Self { cap, ..env }
    }

    fn home(&self) -> std::path::PathBuf {
        self.root.path().join("home")
    }

    /// `LOCUS_MCP_SESSION_DIR` base; multi-tenant records live in `<base>-mt`.
    fn sessions_mt(&self) -> std::path::PathBuf {
        self.root.path().join("sessions-mt")
    }

    fn run_with(&self, cap: Option<&str>, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_locus"));
        cmd.args(args)
            .current_dir(self.root.path())
            .env("HOME", self.root.path())
            .env("LOCUS_HOME", self.home())
            .env("LOCUS_MCP_SESSION_DIR", self.root.path().join("sessions"))
            .env("NO_COLOR", "1")
            .env_remove("LOCUS_CONTROL_CAPABILITY")
            .env_remove("LOCUS_SESSION_ID");
        if let Some(cap) = cap {
            cmd.env("LOCUS_CONTROL_CAPABILITY", cap);
        }
        cmd.output().expect("locus runs")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with(Some(&self.cap), args)
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        String::from_utf8(out.stdout).unwrap()
    }

    fn mint(&self, binding: &str, label: &str) -> Value {
        serde_json::from_str(&self.ok(&["mcp", "mint", "-b", binding, "--label", label])).unwrap()
    }

    fn list(&self) -> Vec<Value> {
        serde_json::from_str::<Value>(&self.ok(&["mcp", "list", "--json"]))
            .unwrap()
            .as_array()
            .unwrap()
            .clone()
    }
}

fn grant_id(grant: &Value) -> &str {
    grant["grant_id"].as_str().unwrap()
}

/// Same on-disk shape `locus-mcp --http --multi-tenant` persists.
fn write_session(dir: &Path, name: &str, grant_id: &str, last_seen_unix: u64) {
    std::fs::create_dir_all(dir).unwrap();
    let record = serde_json::json!({
        "v": 1,
        "id": "a".repeat(32),
        "created_at_unix": last_seen_unix,
        "last_seen_unix": last_seen_unix,
        "tenant": {
            "grant_id": grant_id,
            "session_id": "ses_fixture",
            "binding_alias": "fixture",
            "tenant": "fixture",
        },
    });
    std::fs::write(dir.join(name), record.to_string()).unwrap();
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn files_under(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(d).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out
}

#[test]
fn mint_list_revoke_lifecycle_sweeps_only_the_revoked_grants_sessions() {
    let env = Env::new();
    assert!(env.list().is_empty(), "fresh home has no grants");

    let personal = env.mint("personal", "job-a");
    let acme = env.mint("acme", "job-b");
    let (p_id, a_id) = (grant_id(&personal), grant_id(&acme));
    assert_ne!(p_id, a_id);
    assert_eq!(personal["binding"], "personal");
    assert_eq!(personal["tenant"], "personal");
    assert_eq!(personal["label"], "job-a");
    let token = personal["token"].as_str().unwrap();
    assert!(
        token.starts_with(&format!("lmt_{p_id}.")) && token.len() > p_id.len() + 5,
        "token is `lmt_<grant_id>.<secret>`"
    );

    // The token is shown exactly once: never at rest, never in the roster.
    let acme_token = acme["token"].as_str().unwrap();
    for path in files_under(&env.home()) {
        if path.extension().is_some_and(|e| e == "lock") {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains(token) && !text.contains(acme_token),
            "bearer token persisted in {}",
            path.display()
        );
    }
    let human = env.ok(&["mcp", "list"]);
    let roster = env.list();
    for shown in [human.as_str(), &serde_json::to_string(&roster).unwrap()] {
        assert!(!shown.contains(token) && !shown.contains(acme_token));
        assert!(shown.contains(p_id) && shown.contains(a_id));
    }
    assert_eq!(roster.len(), 2);
    for row in &roster {
        assert_eq!(row["revoked"], false);
        assert_eq!(row["expired"], false);
        assert_eq!(row["live_http_sessions"], 0);
    }

    // Live counts come from the `-mt` partition; expired records never count.
    let now = now_unix();
    let ttl = 30 * 60;
    let mt = env.sessions_mt();
    write_session(&mt, "p-live.json", p_id, now);
    write_session(&mt, "p-stale.json", p_id, now - ttl - 5);
    write_session(&mt, "a-live-1.json", a_id, now);
    write_session(&mt, "a-live-2.json", a_id, now);
    let live = |rows: &[Value], id: &str| {
        rows.iter()
            .find(|r| r["grant_id"] == id)
            .map(|r| r["live_http_sessions"].as_u64().unwrap())
    };
    let roster = env.list();
    assert_eq!(live(&roster, p_id), Some(1));
    assert_eq!(live(&roster, a_id), Some(2));
    assert!(env.ok(&["mcp", "list"]).contains("2 live session(s)"));

    // Revoke by id: the grant and ALL its records (live and stale) go; the
    // other grant and its sessions are untouched.
    let out = env.ok(&["mcp", "revoke", p_id]);
    assert!(out.contains(&format!("revoked grant {p_id}")), "{out}");
    assert!(!mt.join("p-live.json").exists());
    assert!(!mt.join("p-stale.json").exists());
    assert!(mt.join("a-live-1.json").exists() && mt.join("a-live-2.json").exists());
    let roster = env.list();
    assert_eq!(roster.len(), 1);
    assert_eq!(live(&roster, a_id), Some(2));

    // Idempotent: a repeated revoke warns and changes nothing.
    let again = env.run(&["mcp", "revoke", p_id]);
    assert!(again.status.success(), "{}", stderr(&again));
    assert!(String::from_utf8_lossy(&again.stdout).contains("unknown grant"));
    assert_eq!(env.list().len(), 1);

    // A binding with no grants matches nothing and keeps the rest.
    assert!(env
        .ok(&["mcp", "revoke", "--binding", "personal"])
        .contains("no matching grants"));
    assert_eq!(env.list().len(), 1);

    // Revoke by binding sweeps that binding's grants and their sessions.
    let out = env.ok(&["mcp", "revoke", "--binding", "acme"]);
    assert!(out.contains(&format!("revoked grant {a_id}")), "{out}");
    assert!(env.list().is_empty());
    assert!(!mt.join("a-live-1.json").exists() && !mt.join("a-live-2.json").exists());
    assert!(env
        .ok(&["mcp", "list"])
        .contains("no MCP grants (mint: `locus mcp mint --binding <alias>`)"));
}

#[test]
fn revoke_all_clears_every_grant() {
    let env = Env::new();
    let ids: Vec<String> = [("personal", "a"), ("personal", "b"), ("acme", "c")]
        .into_iter()
        .map(|(b, l)| grant_id(&env.mint(b, l)).to_owned())
        .collect();
    assert_eq!(env.list().len(), 3);
    let out = env.ok(&["mcp", "revoke", "--all"]);
    for id in &ids {
        assert!(out.contains(&format!("revoked grant {id}")), "{out}");
    }
    assert!(env.list().is_empty());
    assert!(env
        .ok(&["mcp", "revoke", "--all"])
        .contains("no matching grants"));
}

#[test]
fn grant_commands_require_operator_control_and_reject_unknown_bindings() {
    let env = Env::new();
    let grant = env.mint("personal", "keep");
    for args in [
        &["mcp", "mint", "-b", "personal"][..],
        &["mcp", "list", "--json"][..],
        &["mcp", "revoke", "--all"][..],
    ] {
        let out = env.run_with(None, args);
        assert!(
            !out.status.success(),
            "{args:?} must need control authority"
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        if args.contains(&"--json") {
            // Agent contract: `--json` failures are a `locus.error.v1` document.
            let doc: Value = serde_json::from_str(stdout.trim()).unwrap();
            assert_eq!(doc["schema"], "locus.error.v1");
            assert_eq!(doc["ok"], false);
        } else {
            assert!(stdout.is_empty(), "{args:?} leaked stdout");
        }
        assert!(
            !stdout.contains(grant_id(&grant)),
            "{args:?} leaked the roster"
        );
        assert!(
            stderr(&out).contains("LOCUS_CONTROL_CAPABILITY"),
            "{args:?}: {}",
            stderr(&out)
        );
    }
    // The refused revoke changed nothing.
    let roster = env.list();
    assert_eq!(roster.len(), 1);
    assert_eq!(roster[0]["grant_id"], grant["grant_id"]);

    // Minting against an unknown binding fails without creating a grant.
    let out = env.run(&["mcp", "mint", "-b", "does-not-exist"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty(), "no token for a failed mint");
    assert!(stderr(&out).contains("does-not-exist"), "{}", stderr(&out));
    assert_eq!(env.list().len(), 1);
}

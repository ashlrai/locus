//! `locus serve --swarm <graph>`: the operator launcher for the swarm broker
//! (docs/swarm-broker.md). A stand-in `--mcp-bin` records its argv and the
//! *names* of the variables it received, so these tests pin what the real
//! broker would be started with — and that every preflight refusal happens
//! before anything starts. Values are synthetic and never asserted on output.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;
use common::{stderr, write_executable_script};

const HTTP_TOKEN: &str = concat!("synthetic", "-swarm-http-token");
const SCOPED: &str = concat!("synthetic", "-scoped-credential");

struct Env {
    root: TempDir,
    cap: String,
}

impl Env {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        for dir in ["user", "project", "bin"] {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        let mut env = Self {
            root,
            cap: String::new(),
        };
        let qs = env.locus(&["quickstart"], &[]);
        assert!(qs.status.success(), "quickstart: {}", stderr(&qs));
        env.cap = common::read_cap(env.home()).trim().to_string();
        // The stand-in broker: argv and variable names only, then a
        // distinctive exit code the launcher must pass through.
        write_executable_script(
            &env.stub(),
            &format!(
                "#!/bin/sh\necho \"$@\" > '{log}.argv'\nenv | cut -d= -f1 | sort > '{log}.env'\nexit 7\n",
                log = env.log().display()
            ),
            0o755,
        );
        env
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("locus")
    }

    fn project(&self) -> PathBuf {
        self.root.path().join("project")
    }

    fn stub(&self) -> PathBuf {
        self.root.path().join("bin/locus-mcp-stub")
    }

    fn log(&self) -> PathBuf {
        self.root.path().join("bin/broker")
    }

    fn started(&self) -> bool {
        self.log().with_extension("argv").exists()
    }

    fn locus(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_locus"));
        cmd.args(args)
            .env("LOCUS_HOME", self.home())
            .env("HOME", self.root.path().join("user"))
            .env("NO_COLOR", "1")
            .env_remove("LOCUS_SESSION_ID")
            .env_remove("LOCUS_EXECUTOR_CAPABILITY")
            .env_remove("LOCUS_MCP_HTTP_TOKEN")
            .env_remove("LOCUS_CONTROL_CAPABILITY")
            .current_dir(self.project());
        if !self.cap.is_empty() {
            cmd.env("LOCUS_CONTROL_CAPABILITY", &self.cap);
        }
        for (k, v) in extra {
            cmd.env(k, v);
        }
        cmd.output().expect("locus binary runs")
    }

    fn mint(&self, alias: &str) -> String {
        let out = self.locus(&["mcp", "mint", "-b", alias, "--json"], &[]);
        assert!(out.status.success(), "mint {alias}: {}", stderr(&out));
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v["grant_id"].as_str().unwrap().to_string()
    }

    fn graph(&self, grants: &[&str]) -> PathBuf {
        let nodes: Vec<_> = grants
            .iter()
            .enumerate()
            .map(|(i, g)| serde_json::json!({"id": format!("agent-{i}"), "grant_id": g, "tools": []}))
            .collect();
        let path = self.project().join("graph.json");
        std::fs::write(
            &path,
            serde_json::json!({"version": 1, "nodes": nodes}).to_string(),
        )
        .unwrap();
        path
    }

    fn serve(&self, graph: &Path, extra: &[(&str, &str)]) -> Output {
        let stub = self.stub();
        self.locus(
            &[
                "serve",
                "--swarm",
                graph.to_str().unwrap(),
                "--port",
                "45999",
                "--mcp-bin",
                stub.to_str().unwrap(),
            ],
            extra,
        )
    }

    fn child_env_names(&self) -> Vec<String> {
        std::fs::read_to_string(self.log().with_extension("env"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn audit_phases(&self) -> Vec<String> {
        let mut phases = Vec::new();
        for entry in std::fs::read_dir(self.home().join("audit")).unwrap() {
            let text = std::fs::read_to_string(entry.unwrap().path()).unwrap_or_default();
            for line in text.lines() {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                    continue;
                };
                if v["op"] == "swarm.serve" {
                    phases.push(v["detail"]["phase"].as_str().unwrap_or("").to_string());
                }
            }
        }
        phases
    }

    fn write_binding(&self, alias: &str, credential_ref: &str) {
        std::fs::write(
            self.home().join(format!("bindings/{alias}.toml")),
            format!(
                "[binding]\nid = \"bnd_{alias}\"\nalias = \"{alias}\"\ntenant = \"{alias}\"\n\
                 [[binding.providers]]\nprovider = \"github\"\naccount = \"{alias}\"\n\
                 credential_ref = \"{credential_ref}\"\n"
            ),
        )
        .unwrap();
    }
}

#[test]
fn launches_the_broker_with_only_runtime_transport_and_graph_credentials() {
    let env = Env::new();
    let grant = env.mint("personal");
    let graph = env.graph(&[&grant]);
    let out = env.serve(
        &graph,
        &[
            ("LOCUS_MCP_HTTP_TOKEN", HTTP_TOKEN),
            // Named by the granted `personal` binding: forwarded.
            ("LOCUS_GH_TOKEN_PERSONAL", SCOPED),
            // Another binding's locator, ambient provider identity and
            // transport knobs: never forwarded.
            ("LOCUS_GH_TOKEN_ACME", SCOPED),
            ("GH_TOKEN", SCOPED),
            ("AWS_PROFILE", "ambient"),
            ("LOCUS_MCP_HTTP_ALLOW_REMOTE", "1"),
            ("LD_PRELOAD", "ambient-loader"),
        ],
    );
    assert_eq!(out.status.code(), Some(7), "broker exit passes through");
    assert!(
        stderr(&out).contains("swarm MCP broker on http://127.0.0.1:45999/mcp"),
        "{}",
        stderr(&out)
    );

    let canonical = graph.canonicalize().unwrap();
    let argv = std::fs::read_to_string(env.log().with_extension("argv")).unwrap();
    assert_eq!(
        argv.trim(),
        format!(
            "--http 127.0.0.1:45999 --multi-tenant --swarm {}",
            canonical.display()
        ),
        "loopback only, multi-tenant, absolute graph path"
    );

    let names = env.child_env_names();
    for required in [
        "LOCUS_HOME",
        "LOCUS_CONTROL_CAPABILITY",
        "LOCUS_MCP_HTTP_TOKEN",
        "LOCUS_GH_TOKEN_PERSONAL",
        "PATH",
        "HOME",
    ] {
        assert!(names.iter().any(|n| n == required), "{required}: {names:?}");
    }
    for forbidden in [
        "LOCUS_GH_TOKEN_ACME",
        "GH_TOKEN",
        "AWS_PROFILE",
        "LOCUS_MCP_HTTP_ALLOW_REMOTE",
        "LD_PRELOAD",
    ] {
        assert!(
            !names.iter().any(|n| n == forbidden),
            "{forbidden}: {names:?}"
        );
    }
    // Unset locators stay unset rather than appearing empty.
    assert!(!names.iter().any(|n| n == "LOCUS_SUPABASE_PERSONAL"));

    assert_eq!(env.audit_phases(), vec!["start", "exit"]);
    let text = format!("{}{}", common::stdout(&out), stderr(&out));
    assert!(
        !text.contains(HTTP_TOKEN) && !text.contains(SCOPED),
        "{text}"
    );
}

#[test]
fn every_preflight_refusal_starts_nothing() {
    let env = Env::new();
    let token = [("LOCUS_MCP_HTTP_TOKEN", HTTP_TOKEN)];

    // No HTTP token: the broker would refuse every client.
    let graph = env.graph(&[&env.mint("personal")]);
    for value in [None, Some("")] {
        let extra: Vec<(&str, &str)> = value
            .map(|v| vec![("LOCUS_MCP_HTTP_TOKEN", v)])
            .unwrap_or_default();
        let out = env.serve(&graph, &extra);
        assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
        assert!(
            stderr(&out).contains("LOCUS_MCP_HTTP_TOKEN is required for the swarm broker"),
            "{}",
            stderr(&out)
        );
    }

    // Missing, unparseable and wrongly-shaped manifests.
    let missing = env.project().join("absent.json");
    let out = env.serve(&missing, &token);
    assert!(
        stderr(&out).contains("swarm_manifest_unreadable"),
        "{}",
        stderr(&out)
    );
    let bad = env.project().join("bad.json");
    std::fs::write(
        &bad,
        "{\"version\":1,\"nodes\":[{\"id\":\"a\",\"grant_id\":\"../x\",\"tools\":[]}]}",
    )
    .unwrap();
    let out = env.serve(&bad, &token);
    assert!(
        stderr(&out).contains("swarm_manifest_grant_id_invalid"),
        "{}",
        stderr(&out)
    );

    // A revoked grant.
    let revoked = env.mint("personal");
    let out = env.locus(&["mcp", "revoke", &revoked], &[]);
    assert!(out.status.success(), "revoke: {}", stderr(&out));
    let out = env.serve(&env.graph(&[&revoked]), &token);
    assert!(
        stderr(&out).contains("swarm_grant_unavailable: "),
        "{}",
        stderr(&out)
    );

    // A grant whose binding drifted after it was minted.
    let drifted = env.mint("acme");
    let acme = env.home().join("bindings/acme.toml");
    let raw = std::fs::read_to_string(&acme).unwrap();
    std::fs::write(
        &acme,
        raw.replace("env:LOCUS_GH_TOKEN_ACME", "env:DRIFTED_ACME"),
    )
    .unwrap();
    let out = env.serve(&env.graph(&[&drifted]), &token);
    assert!(
        stderr(&out).contains("swarm_grant_session_unhealthy: "),
        "{}",
        stderr(&out)
    );

    // A binding that points a credential at a loader or Locus control name.
    for reserved in ["env:LD_PRELOAD", "env:LOCUS_SESSION_ID"] {
        env.write_binding("reserved", reserved);
        let grant = env.mint("reserved");
        let out = env.serve(&env.graph(&[&grant]), &token);
        assert!(
            stderr(&out).contains("swarm_credential_env_reserved: "),
            "{reserved}: {}",
            stderr(&out)
        );
    }

    assert!(
        !env.started(),
        "a refused preflight must never start the broker"
    );
    assert!(env.audit_phases().is_empty(), "{:?}", env.audit_phases());
}

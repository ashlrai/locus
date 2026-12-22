//! Encrypted binding-graph export/import.
//!
//! Team members share engagement *surfaces* (bindings + workspace templates +
//! policy) without sharing Phantom vault secrets. Only CredentialRefs are
//! serialized — never resolved secret values.
//!
//! # File format
//!
//! ```text
//! LOCUSGRAPH1\n
//! <base64( salt[16] || nonce[12] || ciphertext+tag )>
//! ```
//!
//! Passphrase → Argon2id → 32-byte key → ChaCha20-Poly1305 over JSON envelope.

use crate::binding::{validate_name_component, Binding, BindingBody};
use crate::error::{LocusError, Result};
use crate::workspace::WorkspaceConfig;
use argon2::{Algorithm, Argon2, Params, Version};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use chrono::Utc;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::io::{self, IsTerminal, Write};
use zeroize::Zeroizing;

/// Magic prefix for encrypted graph files (version 1).
pub const MAGIC: &[u8] = b"LOCUSGRAPH1\n";

/// Cleartext envelope schema version.
pub const GRAPH_VERSION: u32 = 1;

/// Env var for non-interactive passphrase supply.
pub const ENV_PASSPHRASE: &str = "LOCUS_GRAPH_PASSPHRASE";

const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;

/// Workspace template carried inside a graph export.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkspaceTemplate {
    pub name: String,
    pub config: WorkspaceConfig,
}

/// Optional metadata about the export source (never secrets).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GraphMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locus_version: Option<String>,
}

/// Cleartext binding-graph envelope (JSON after decrypt).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GraphEnvelope {
    pub version: u32,
    pub exported_at: String,
    /// Bindings with CredentialRefs only — no secret values.
    pub bindings: Vec<BindingBody>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspaces: Vec<WorkspaceTemplate>,
    #[serde(default)]
    pub meta: GraphMeta,
}

/// Summary returned after a successful export.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphExportResult {
    pub path: String,
    pub binding_aliases: Vec<String>,
    pub workspace_names: Vec<String>,
    pub exported_at: String,
}

/// Summary returned after a successful import.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphImportResult {
    pub bindings_imported: Vec<String>,
    pub bindings_skipped: Vec<String>,
    pub workspaces_imported: Vec<String>,
    pub workspaces_skipped: Vec<String>,
    pub source_host: Option<String>,
    pub exported_at: Option<String>,
}

/// Local graph surface for `locus graph list` (no secrets).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphListEntry {
    pub kind: String, // "binding" | "workspace"
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credentials: Vec<crate::credential::CredentialMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_binding: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_bindings: Vec<String>,
}

impl GraphEnvelope {
    /// Build an envelope from validated bindings + workspace templates.
    pub fn build(
        bindings: impl IntoIterator<Item = Binding>,
        workspaces: impl IntoIterator<Item = WorkspaceTemplate>,
        meta: GraphMeta,
    ) -> Result<Self> {
        let mut bodies = Vec::new();
        for b in bindings {
            b.validate()?;
            scrub_export_credential_refs(&b)?;
            bodies.push(binding_to_body(&b));
        }
        let mut wss: Vec<WorkspaceTemplate> = workspaces.into_iter().collect();
        for ws in &wss {
            validate_name_component("workspace name", &ws.name)?;
        }
        wss.sort_by(|a, b| a.name.cmp(&b.name));
        bodies.sort_by(|a, b| a.alias.cmp(&b.alias));

        Ok(Self {
            version: GRAPH_VERSION,
            exported_at: crate::time::now_rfc3339(),
            bindings: bodies,
            workspaces: wss,
            meta,
        })
    }

    pub fn to_json_bytes(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec_pretty(self)?)
    }

    pub fn from_json_bytes(data: &[u8]) -> Result<Self> {
        let env: Self = serde_json::from_slice(data)?;
        if env.version != GRAPH_VERSION {
            return Err(LocusError::msg(format!(
                "unsupported graph version {} (this locus reads version {GRAPH_VERSION}): the file was \
                 written by a different Locus release — re-export it with a matching release \
                 (`locus graph export --out <file>`), or upgrade this locus",
                env.version
            )));
        }
        for body in &env.bindings {
            let b = Binding::from_body(body.clone());
            b.validate()?;
            scrub_export_credential_refs(&b)?;
        }
        for ws in &env.workspaces {
            validate_name_component("workspace name", &ws.name)?;
        }
        Ok(env)
    }
}

fn binding_to_body(b: &Binding) -> BindingBody {
    BindingBody {
        id: b.id.clone(),
        alias: b.alias.clone(),
        tenant: b.tenant.clone(),
        principal: b.principal.clone(),
        description: b.description.clone(),
        policy: b.policy.clone(),
        providers: b.providers.clone(),
    }
}

/// Defense-in-depth validation with non-disclosing errors.
fn scrub_export_credential_refs(b: &Binding) -> Result<()> {
    for p in &b.providers {
        crate::credential::CredentialRef::validate(&p.credential_ref).map_err(|_| {
            let safe = crate::recovery::alias_or_placeholder(&b.alias);
            LocusError::msg(format!(
                "cannot export binding '{safe}': a provider `credential_ref` is not an explicit \
                 `env:VAR` or `phm:NAME` pointer, and Locus never exports raw values — fix it in \
                 `$LOCUS_HOME/bindings/{safe}.toml` (check with `locus doctor`), then re-run \
                 `locus graph export`"
            ))
        })?;
    }
    Ok(())
}

// ── Crypto ────────────────────────────────────────────────────────────────

/// Derive a 32-byte ChaCha20 key from passphrase + salt via Argon2id.
fn derive_key(passphrase: &str, salt: &[u8]) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    // Interactive-ish Argon2id. Tests use thinner params so parallel suites stay fast.
    #[cfg(test)]
    let (m_kib, t_cost) = (8 * 1024, 1u32); // 8 MiB, t=1
    #[cfg(not(test))]
    let (m_kib, t_cost) = (19 * 1024, 2u32); // ~OWASP interactive: 19 MiB, t=2
    let params = Params::new(m_kib, t_cost, 1, Some(KEY_LEN))
        .map_err(|e| LocusError::msg(format!("argon2 params: {e}")))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    argon
        .hash_password_into(passphrase.as_bytes(), salt, &mut key[..])
        .map_err(|e| LocusError::msg(format!("argon2 derive: {e}")))?;
    Ok(key)
}

/// An empty passphrase would encrypt the graph under a key anyone can derive.
fn empty_passphrase() -> LocusError {
    LocusError::msg(format!(
        "graph passphrase is empty: Locus will not encrypt or decrypt a binding graph without \
         one — type a passphrase at the prompt, or set a non-empty {ENV_PASSPHRASE} and re-run \
         the `locus graph` command"
    ))
}

/// The file starts like a graph export but its payload cannot be decoded.
fn damaged_graph(what: &str) -> LocusError {
    LocusError::msg(format!(
        "graph file is damaged ({what}): it was truncated or edited after export, and the \
         passphrase cannot recover it — copy the file again from where it was exported, or \
         write a fresh one with `locus graph export --out <file>`"
    ))
}

/// Encrypt cleartext JSON into a LOCUSGRAPH1 file blob.
pub fn encrypt_graph(plaintext: &[u8], passphrase: &str) -> Result<Vec<u8>> {
    if passphrase.is_empty() {
        return Err(empty_passphrase());
    }
    let mut salt = [0u8; SALT_LEN];
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut salt);
    rand::thread_rng().fill_bytes(&mut nonce_bytes);

    let key = derive_key(passphrase, &salt)?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key[..]));
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(nonce, plaintext)
        .map_err(|_| LocusError::msg("graph encryption failed: nothing was written; retry `locus graph export --out <file>`, and report it if it repeats (`locus doctor` shows the install state)"))?;

    let mut packed = Vec::with_capacity(SALT_LEN + NONCE_LEN + ciphertext.len());
    packed.extend_from_slice(&salt);
    packed.extend_from_slice(&nonce_bytes);
    packed.extend_from_slice(&ciphertext);

    let mut out = Vec::with_capacity(MAGIC.len() + packed.len() * 4 / 3 + 4);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(B64.encode(&packed).as_bytes());
    out.push(b'\n');
    Ok(out)
}

/// Decrypt a LOCUSGRAPH1 file blob to cleartext JSON bytes.
pub fn decrypt_graph(file_bytes: &[u8], passphrase: &str) -> Result<Vec<u8>> {
    if passphrase.is_empty() {
        return Err(empty_passphrase());
    }
    if !file_bytes.starts_with(MAGIC) {
        return Err(LocusError::msg(
            "not a Locus graph file (missing LOCUSGRAPH1 magic): only files written by \
             `locus graph export --out <file>` can be imported — check the path, or re-export",
        ));
    }
    let b64 = std::str::from_utf8(&file_bytes[MAGIC.len()..])
        .map_err(|_| damaged_graph("its payload is not text"))?
        .trim();
    if b64.is_empty() {
        return Err(damaged_graph("its payload is empty"));
    }
    let packed = B64
        .decode(b64)
        .map_err(|_| damaged_graph("its payload is not valid base64"))?;
    if packed.len() < SALT_LEN + NONCE_LEN + 16 {
        return Err(damaged_graph("its payload is too short"));
    }
    let salt = &packed[..SALT_LEN];
    let nonce_bytes = &packed[SALT_LEN..SALT_LEN + NONCE_LEN];
    let ciphertext = &packed[SALT_LEN + NONCE_LEN..];

    let key = derive_key(passphrase, salt)?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key[..]));
    let nonce = Nonce::from_slice(nonce_bytes);
    cipher.decrypt(nonce, ciphertext).map_err(|_| {
        LocusError::msg(format!(
            "graph decrypt failed: wrong passphrase or corrupt file — set {ENV_PASSPHRASE} to the \
                 passphrase used at export and re-run `locus graph import <file>`, or re-export \
                 with `locus graph export --out <file>`"
        ))
    })
}

/// Resolve passphrase from `LOCUS_GRAPH_PASSPHRASE` or interactive TTY prompt.
///
/// Non-TTY without env → error (fail closed for scripts).
pub fn resolve_passphrase() -> Result<Zeroizing<String>> {
    if let Ok(p) = std::env::var(ENV_PASSPHRASE) {
        if !p.is_empty() {
            return Ok(Zeroizing::new(p));
        }
    }
    if io::stdin().is_terminal() {
        eprint!("Graph passphrase: ");
        let _ = io::stderr().flush();
        let mut line = String::new();
        io::stdin().read_line(&mut line).map_err(|e| {
            LocusError::msg(format!(
                "cannot read the graph passphrase from the terminal ({e}); set \
                     {ENV_PASSPHRASE} in the environment and re-run the command"
            ))
        })?;
        let p = line.trim_end_matches(['\r', '\n']).to_string();
        if p.is_empty() {
            return Err(empty_passphrase());
        }
        return Ok(Zeroizing::new(p));
    }
    Err(LocusError::msg(format!(
        "graph passphrase unavailable: {ENV_PASSPHRASE} is not set and stdin is not a terminal, \
         so Locus cannot prompt — set it for the one command, e.g. \
         `{ENV_PASSPHRASE}=\"<passphrase>\" locus graph export`"
    )))
}

/// Default export filename with timestamp.
pub fn default_export_filename() -> String {
    let ts = Utc::now().format("%Y%m%dT%H%M%SZ");
    format!("locus-graph-{ts}.locusgraph")
}

/// Hostname for meta (best-effort; never fails).
pub fn source_host() -> Option<String> {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| hostname_from_uname().filter(|s| !s.is_empty()))
}

fn hostname_from_uname() -> Option<String> {
    let out = std::process::Command::new("hostname").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binding::{Policy, ProviderBinding, Scope};

    fn sample_binding(alias: &str, tenant: &str) -> Binding {
        Binding::from_body(BindingBody {
            id: format!("bnd_{alias}"),
            alias: alias.into(),
            tenant: tenant.into(),
            principal: None,
            description: Some(format!("{tenant} engagement")),
            policy: Policy {
                require_approval: vec!["*.delete*".into()],
                ..Policy::default()
            },
            providers: vec![ProviderBinding {
                provider: "github".into(),
                account: tenant.into(),
                credential_ref: format!("phm:GH_TOKEN_{}", alias.to_uppercase().replace('-', "_")),
                scope: Scope {
                    orgs: vec![tenant.into()],
                    ..Scope::default()
                },
                upstream: None,
            }],
        })
    }

    #[test]
    fn encrypt_decrypt_roundtrip() {
        let plain = br#"{"version":1,"hello":"world"}"#;
        let pass = "test-passphrase-xyz";
        let enc = encrypt_graph(plain, pass).unwrap();
        assert!(enc.starts_with(MAGIC));
        let dec = decrypt_graph(&enc, pass).unwrap();
        assert_eq!(dec, plain);
    }

    #[test]
    fn wrong_passphrase_fails() {
        let enc = encrypt_graph(b"secret-json", "correct").unwrap();
        let err = decrypt_graph(&enc, "wrong").unwrap_err().to_string();
        assert!(
            err.contains("decrypt") || err.contains("passphrase"),
            "unexpected: {err}"
        );
    }

    #[test]
    fn missing_magic_fails() {
        let err = decrypt_graph(b"not-a-graph", "x").unwrap_err().to_string();
        assert!(
            err.contains("magic") || err.contains("LOCUSGRAPH1"),
            "{err}"
        );
    }

    #[test]
    fn envelope_roundtrip_json() {
        let b = sample_binding("acme", "acme-corp");
        let ws = WorkspaceTemplate {
            name: "acme".into(),
            config: WorkspaceConfig {
                version: 1,
                default_binding: Some("acme".into()),
                allowed_bindings: vec!["acme".into(), "acme-ro".into()],
                require_pin: true,
                child_rss_cap_bytes: None,
            },
        };
        let env = GraphEnvelope::build(
            vec![b],
            vec![ws],
            GraphMeta {
                source_host: Some("test-host".into()),
                locus_version: Some(crate::VERSION.into()),
            },
        )
        .unwrap();
        let bytes = env.to_json_bytes().unwrap();
        // Cleartext must not contain raw secret material — only refs
        let s = String::from_utf8(bytes.clone()).unwrap();
        assert!(s.contains("phm:GH_TOKEN_ACME"));
        assert!(!s.contains("ghp_"));
        assert!(!s.contains("sk_"));
        let env2 = GraphEnvelope::from_json_bytes(&bytes).unwrap();
        assert_eq!(env.bindings, env2.bindings);
        assert_eq!(env.workspaces, env2.workspaces);
    }

    #[test]
    fn full_file_roundtrip() {
        let b = sample_binding("client-a", "client-a-corp");
        let env = GraphEnvelope::build(vec![b], vec![], GraphMeta::default()).unwrap();
        let plain = env.to_json_bytes().unwrap();
        let file = encrypt_graph(&plain, "test").unwrap();
        let plain2 = decrypt_graph(&file, "test").unwrap();
        let env2 = GraphEnvelope::from_json_bytes(&plain2).unwrap();
        assert_eq!(env.bindings[0].alias, env2.bindings[0].alias);
        assert_eq!(
            env.bindings[0].providers[0].credential_ref,
            env2.bindings[0].providers[0].credential_ref
        );
    }

    #[test]
    fn rejects_unsupported_credential_scheme() {
        let mut b = sample_binding("x", "t");
        b.providers[0].credential_ref = "raw:supersecrettokenvalue".into();
        let err = GraphEnvelope::build(vec![b], vec![], GraphMeta::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid credential_ref"), "{err}");
    }

    #[test]
    fn unsupported_version_names_the_fix_commands() {
        let mut env = GraphEnvelope::build(vec![], vec![], GraphMeta::default()).unwrap();
        env.version = GRAPH_VERSION + 1;
        let err = GraphEnvelope::from_json_bytes(&env.to_json_bytes().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&format!(
                "unsupported graph version {} (this locus reads version {GRAPH_VERSION})",
                GRAPH_VERSION + 1
            )),
            "{err}"
        );
        assert!(err.contains("`locus graph export --out <file>`"), "{err}");
        assert!(err.contains("upgrade this locus"), "{err}");
    }

    #[test]
    fn empty_graph_builds_and_roundtrips() {
        let env = GraphEnvelope::build(vec![], vec![], GraphMeta::default()).unwrap();
        assert_eq!(env.version, GRAPH_VERSION);
        assert!(env.bindings.is_empty());
        assert!(env.workspaces.is_empty());

        let bytes = env.to_json_bytes().unwrap();
        let env2 = GraphEnvelope::from_json_bytes(&bytes).unwrap();
        assert!(env2.bindings.is_empty());
        assert!(env2.workspaces.is_empty());
        assert_eq!(env2.version, GRAPH_VERSION);

        // Querying the empty graph by alias or workspace name finds nothing.
        assert!(!env2.bindings.iter().any(|b| b.alias == "acme"));
        assert!(!env2.workspaces.iter().any(|w| w.name == "acme"));

        // Survives the encrypted file path too.
        let file = encrypt_graph(&bytes, "test").unwrap();
        let env3 = GraphEnvelope::from_json_bytes(&decrypt_graph(&file, "test").unwrap()).unwrap();
        assert!(env3.bindings.is_empty() && env3.workspaces.is_empty());
    }

    #[test]
    fn empty_passphrase_rejected() {
        for err in [
            encrypt_graph(b"x", "").unwrap_err(),
            decrypt_graph(MAGIC, "").unwrap_err(),
        ] {
            let err = err.to_string();
            assert!(err.starts_with("graph passphrase is empty"), "{err}");
            assert!(err.contains(ENV_PASSPHRASE), "{err}");
            assert!(err.contains("`locus graph`"), "{err}");
        }
    }

    #[test]
    fn damaged_graph_files_say_what_is_wrong_and_how_to_replace_them() {
        let with_payload = |payload: &[u8]| [MAGIC, payload].concat();
        for (file, what) in [
            (with_payload(b""), "its payload is empty"),
            (with_payload(b"  \n"), "its payload is empty"),
            (with_payload(&[0xff, 0xfe]), "its payload is not text"),
            (
                with_payload(b"not*base64"),
                "its payload is not valid base64",
            ),
            (with_payload(b"AAAA"), "its payload is too short"),
        ] {
            let err = decrypt_graph(&file, "pw").unwrap_err().to_string();
            assert!(
                err.starts_with(&format!("graph file is damaged ({what})")),
                "{err}"
            );
            assert!(err.contains("truncated or edited after export"), "{err}");
            assert!(err.contains("`locus graph export --out <file>`"), "{err}");
        }
    }

    #[test]
    fn export_refuses_a_raw_credential_ref_and_names_the_binding_file() {
        let mut b = sample_binding("acme", "acme");
        b.providers[0].credential_ref = "ghp_rawtokenvalue".into();
        let err = scrub_export_credential_refs(&b).unwrap_err().to_string();
        assert!(err.starts_with("cannot export binding 'acme'"), "{err}");
        assert!(err.contains("`$LOCUS_HOME/bindings/acme.toml`"), "{err}");
        assert!(err.contains("`locus doctor`"), "{err}");
        assert!(err.contains("`locus graph export`"), "{err}");
        assert!(!err.contains("ghp_rawtokenvalue"), "{err}");
    }
}

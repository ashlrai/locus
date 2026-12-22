//! Behavior contract for the encrypted binding-graph file (`locus graph
//! export|import`): what an operator can rely on when a `.locusgraph` is copied
//! between machines or handed to an untrusted channel.
//!
//! Pinned: every export is freshly salted, any flipped byte makes the file
//! undecryptable (never silently altered), editor-style trailing whitespace is
//! harmless, a hostile (correctly encrypted) payload cannot smuggle a path
//! traversal name or a raw credential into the store, and the passphrase
//! resolver prefers the environment.

use locus_core::{
    decrypt_graph, encrypt_graph, resolve_passphrase, Binding, BindingBody, GraphEnvelope,
    GraphMeta, Policy, ProviderBinding, GRAPH_MAGIC, GRAPH_PASSPHRASE_ENV,
};

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;

fn binding(alias: &str, cred: &str) -> Binding {
    Binding::from_body(BindingBody {
        id: format!("bnd_{alias}"),
        alias: alias.into(),
        tenant: format!("tenant-{alias}"),
        principal: None,
        description: None,
        policy: Policy::default(),
        providers: vec![ProviderBinding::new("github", "acct", cred)],
    })
}

#[test]
fn every_export_is_freshly_salted_and_hides_the_plaintext() {
    let plain = b"{\"marker\":\"graph-plaintext-marker\"}";
    let a = encrypt_graph(plain, "pw").unwrap();
    let b = encrypt_graph(plain, "pw").unwrap();
    assert_ne!(a, b, "same input must not produce the same file twice");
    for file in [&a, &b] {
        assert!(file.starts_with(GRAPH_MAGIC));
        assert!(!String::from_utf8_lossy(file).contains("graph-plaintext-marker"));
        assert_eq!(decrypt_graph(file, "pw").unwrap(), plain);
    }
}

#[test]
fn any_flipped_payload_byte_is_refused_never_decrypted_to_something_else() {
    let file = encrypt_graph(b"{\"v\":1}", "pw").unwrap();
    let body = GRAPH_MAGIC.len();
    // Flip a base64 character in the salt, the nonce and the ciphertext/tag.
    for offset in [0usize, 24, 40, file.len() - body - 3] {
        let mut bad = file.clone();
        let i = body + offset;
        bad[i] = if bad[i] == b'A' { b'B' } else { b'A' };
        let err = decrypt_graph(&bad, "pw").unwrap_err().to_string();
        assert!(
            err.contains("decrypt failed") || err.contains("damaged"),
            "offset {offset}: {err}"
        );
    }
}

#[test]
fn trailing_whitespace_added_by_an_editor_or_mailer_is_harmless() {
    let file = encrypt_graph(b"hello", "pw").unwrap();
    for tail in [&b"\n"[..], b"\r\n", b"  \n\n"] {
        let padded = [file.as_slice(), tail].concat();
        assert_eq!(decrypt_graph(&padded, "pw").unwrap(), b"hello");
    }
}

#[test]
fn wrong_passphrase_error_never_echoes_the_passphrase() {
    let file = encrypt_graph(b"hello", "right-pass-phrase").unwrap();
    let err = decrypt_graph(&file, "wrong-pass-phrase")
        .unwrap_err()
        .to_string();
    assert!(!err.contains("wrong-pass-phrase") && !err.contains("right-pass-phrase"));
    assert!(err.contains(GRAPH_PASSPHRASE_ENV), "{err}");
}

#[test]
fn build_is_order_independent_and_reads_back_identically() {
    let build = |order: &[&str]| {
        GraphEnvelope::build(
            order.iter().map(|a| binding(a, "env:GH_TOKEN")),
            vec![],
            GraphMeta::default(),
        )
        .unwrap()
    };
    let a = build(&["zeta", "alpha", "mid"]);
    let b = build(&["mid", "zeta", "alpha"]);
    let aliases = |e: &GraphEnvelope| {
        e.bindings
            .iter()
            .map(|b| b.alias.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(aliases(&a), ["alpha", "mid", "zeta"]);
    assert_eq!(aliases(&a), aliases(&b));
    let back = GraphEnvelope::from_json_bytes(&a.to_json_bytes().unwrap()).unwrap();
    assert_eq!(back.bindings, a.bindings);
}

/// An attacker who knows the passphrase can write a perfectly valid
/// ciphertext: the decoded payload must still be validated on its own.
#[test]
fn a_hostile_but_correctly_encrypted_payload_cannot_write_outside_the_store() {
    let (_dir, store) = common::store_home();
    let good = GraphEnvelope::build(
        vec![binding("ok", "env:GH_TOKEN")],
        vec![],
        GraphMeta::default(),
    )
    .unwrap();
    let json = String::from_utf8(good.to_json_bytes().unwrap()).unwrap();

    let traversal = json.replace("\"alias\": \"ok\"", "\"alias\": \"../../escape\"");
    let raw_cred = json.replace("env:GH_TOKEN", "ghp_notAReference0123456789");
    assert_ne!(traversal, json);
    assert_ne!(raw_cred, json);

    for (what, payload) in [("traversal alias", traversal), ("raw credential", raw_cred)] {
        let path = _dir.path().join("hostile.locusgraph");
        std::fs::write(&path, encrypt_graph(payload.as_bytes(), "pw").unwrap()).unwrap();
        let err = store
            .graph_import_preview(&path, "pw", true)
            .expect_err(what)
            .to_string();
        assert!(!err.contains("ghp_notAReference"), "{what}: {err}");
        assert!(store.list_bindings().unwrap().is_empty(), "{what}");
    }
    assert!(!_dir.path().join("escape.toml").exists());
}

#[test]
fn passphrase_comes_from_the_environment_when_set() {
    let mut env = common::EnvGuard::acquire();
    env.set(GRAPH_PASSPHRASE_ENV, "from-env-passphrase");
    assert_eq!(&*resolve_passphrase().unwrap(), "from-env-passphrase");
}

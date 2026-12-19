//! Behavior contract of the adapter registry trust store
//! (`$LOCUS_HOME/trust/adapter-keys.toml` plus the `LOCUS_ADAPTER_TRUST_KEYS`
//! overlay): what an operator adds, what listings show, what is refused, and
//! that no HMAC secret ever reaches output.

use base64::Engine as _;
use ed25519_dalek::SigningKey;
use locus_core::{
    adapter_trust_keys_path, add_ed25519_trust_key, list_trust_keys_file,
    list_trust_keys_with_origin, load_merged_trust_keys, TrustKeyOrigin,
};
use std::fs;
use tempfile::tempdir;

const ENV: &str = "LOCUS_ADAPTER_TRUST_KEYS";
const SECRET_HEX: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";

fn pubkey(seed: u8) -> String {
    let key = SigningKey::from_bytes(&[seed; 32]).verifying_key();
    base64::engine::general_purpose::STANDARD.encode(key.to_bytes())
}

#[test]
fn add_persists_owner_only_and_replaces_by_case_insensitive_id() {
    let home = tempdir().unwrap();
    let first = add_ed25519_trust_key(home.path(), " Root ", &pubkey(1)).unwrap();
    assert!(!first.replaced);
    assert_eq!(first.key.id, "Root", "id is trimmed");
    assert_eq!(first.path, adapter_trust_keys_path(home.path()));

    let second = add_ed25519_trust_key(home.path(), "root", &pubkey(2)).unwrap();
    assert!(second.replaced, "same id in another case replaces");

    let keys = list_trust_keys_file(home.path()).unwrap();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].id, "root");
    assert_eq!(
        keys[0].ed25519_verifying_key().unwrap().to_bytes(),
        SigningKey::from_bytes(&[2; 32]).verifying_key().to_bytes(),
        "the later key wins"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&first.path), 0o600);
        assert_eq!(mode(first.path.parent().unwrap()), 0o700);
    }
}

#[test]
fn add_refuses_bad_ids_and_bad_keys_without_writing() {
    let home = tempdir().unwrap();
    for id in ["", "   ", "a:b", "a,b", "a;b"] {
        assert!(
            add_ed25519_trust_key(home.path(), id, &pubkey(1)).is_err(),
            "id {id:?} must be refused"
        );
    }
    for bad in ["", "not base64!", "AAAA", &pubkey(1)[..20]] {
        assert!(
            add_ed25519_trust_key(home.path(), "root", bad).is_err(),
            "key {bad:?} must be refused"
        );
    }
    // 32 zero bytes is a weak (low-order) point.
    let weak = base64::engine::general_purpose::STANDARD.encode([0u8; 32]);
    assert!(add_ed25519_trust_key(home.path(), "root", &weak).is_err());
    assert!(
        !adapter_trust_keys_path(home.path()).exists(),
        "a refused add must not create the trust file"
    );
}

#[test]
fn missing_file_is_empty_and_corrupt_file_is_loud_for_listing_but_trusts_nothing_when_merging() {
    let home = tempdir().unwrap();
    assert!(list_trust_keys_file(home.path()).unwrap().is_empty());

    add_ed25519_trust_key(home.path(), "root", &pubkey(1)).unwrap();
    let path = adapter_trust_keys_path(home.path());
    fs::write(&path, "this is = = not toml").unwrap();
    assert!(list_trust_keys_file(home.path()).is_err());
    assert!(list_trust_keys_with_origin(home.path()).is_err());
    // Adding must not clobber a file it cannot parse.
    assert!(add_ed25519_trust_key(home.path(), "other", &pubkey(2)).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "this is = = not toml");
}

/// Env-touching assertions share one test: the process environment is global.
#[test]
fn env_overlay_wins_by_id_and_hmac_secrets_never_reach_listings_or_errors() {
    let home = tempdir().unwrap();
    add_ed25519_trust_key(home.path(), "root", &pubkey(1)).unwrap();
    add_ed25519_trust_key(home.path(), "backup", &pubkey(3)).unwrap();

    std::env::set_var(
        ENV,
        format!("ROOT:ed25519:{}; ci:hmac-sha256:{SECRET_HEX}", pubkey(2)),
    );
    let listing = list_trust_keys_with_origin(home.path()).unwrap();
    let by_id = |id: &str| {
        listing
            .iter()
            .find(|l| l.id.eq_ignore_ascii_case(id))
            .unwrap()
    };
    assert_eq!(listing.len(), 3, "{listing:?}");
    assert_eq!(
        by_id("root").origin,
        TrustKeyOrigin::Env,
        "env replaces file"
    );
    assert_eq!(by_id("root").material, pubkey(2));
    assert_eq!(by_id("backup").origin, TrustKeyOrigin::File);
    assert_eq!(by_id("ci").scheme, "hmac-sha256");
    let rendered = format!("{listing:?}");
    assert!(!rendered.contains(SECRET_HEX), "{rendered}");
    assert_eq!(load_merged_trust_keys(home.path()).len(), 3);

    // Malformed env entries are errors that never echo the secret they hold.
    for raw in [
        format!("ci:{SECRET_HEX}"),                        // scheme omitted
        format!("ci:{SECRET_HEX}:hmac-sha256"),            // fields swapped
        format!("ci:hmac-sha256:{}", &SECRET_HEX[..40]),   // too short
        format!("ci:hmac-sha256:{}zz", &SECRET_HEX[..62]), // not hex
    ] {
        std::env::set_var(ENV, &raw);
        let err = list_trust_keys_with_origin(home.path())
            .expect_err(&raw)
            .to_string();
        assert!(
            !err.contains(&SECRET_HEX[..40]),
            "{raw:?} leaked into: {err}"
        );
    }

    // A bad overlay is skipped when merging: file keys stay, nothing is invented.
    std::env::set_var(ENV, "garbage");
    let merged = load_merged_trust_keys(home.path());
    assert_eq!(merged.len(), 2);
    std::env::remove_var(ENV);
}

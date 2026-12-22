//! Session seals — HMAC over session identity so pins cannot be forged.

use crate::error::{LocusError, Result};
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::Sha256;
use zeroize::{Zeroize, ZeroizeOnDrop};

type HmacSha256 = Hmac<Sha256>;

/// `bytes` fresh random bytes (thread-local CSPRNG) as lowercase hex
/// (`2 * bytes` chars). The one minting helper for opaque ids, nonces,
/// challenges and capabilities; prefix at the call site (`ses_`, `appr_`).
pub fn random_hex(bytes: usize) -> String {
    let mut value = vec![0_u8; bytes];
    rand::thread_rng().fill_bytes(&mut value);
    hex::encode(value)
}

/// Lowercase hex SHA-256 of `bytes` — the one-shot digest used for content
/// hashes, capability fingerprints and audit chain heads. Streaming callers
/// (multi-part `update` sequences) keep their own `Sha256` hasher.
pub fn sha256_hex(bytes: impl AsRef<[u8]>) -> String {
    use sha2::Digest;
    hex::encode(Sha256::digest(bytes.as_ref()))
}

/// Lowercase hex HMAC-SHA256 of `material` under `key` — the one keyed
/// digest used for session seals, authority-broker request/response MACs,
/// pin-history hashes and HMAC registry signatures (callers add any scheme
/// prefix such as `hmac-sha256:`).
pub fn hmac_sha256_hex(key: &[u8], material: impl AsRef<[u8]>) -> String {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(material.as_ref());
    hex::encode(mac.finalize().into_bytes())
}

/// Constant-time check that `tag` is the HMAC-SHA256 of `material` under `key`.
pub fn hmac_sha256_verify(key: &[u8], material: impl AsRef<[u8]>, tag: &[u8]) -> bool {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(material.as_ref());
    mac.verify_slice(tag).is_ok()
}

/// `value` is one or more ASCII hex digits, any case — the shared shape check
/// for ids, nonces, digests and secrets minted through [`random_hex`]. The
/// empty string is not hex: an absent id must never pass as a valid one.
pub fn is_hex(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// [`is_hex`] plus an exact length — most minted values are fixed-width.
pub fn is_hex_of_len(value: &str, len: usize) -> bool {
    value.len() == len && is_hex(value)
}

/// [`is_hex_of_len`] with lowercase digits only — for ids and secrets whose
/// on-disk name must be case-canonical (grant ids, token secrets).
pub fn is_lower_hex_of_len(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// 256-bit daemon sealing key. Zeroized on drop.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct SealKey([u8; 32]);

impl SealKey {
    pub fn generate() -> Self {
        let mut buf = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut buf);
        Self(buf)
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn from_hex(s: &str) -> Result<Self> {
        // One fixed message for every malformed input: `hex`'s own error
        // quotes the offending character, which would echo key material.
        hex::decode(s.trim())
            .ok()
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            .map(Self)
            .ok_or_else(|| LocusError::msg("seal key must be 32 bytes (64 hex characters); the key file under $LOCUS_HOME was edited or truncated: move it aside and run `locus init` to mint a new one, then `locus enter <alias>`"))
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    pub fn seal(&self, material: &str) -> String {
        format!("hmac-sha256:{}", hmac_sha256_hex(&self.0, material))
    }

    pub fn verify(&self, material: &str, seal: &str) -> bool {
        let expected = self.seal(material);
        constant_time_eq(expected.as_bytes(), seal.as_bytes())
    }
}

/// Constant-time equality over equal-length byte slices.
///
/// Returns `false` on length mismatch; otherwise XOR-folds every byte without
/// short-circuiting so equal-length secrets (HMACs, bearer tokens, capabilities)
/// do not leak byte positions via timing.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Canonical seal material for a session.
pub fn seal_material(
    session_id: &str,
    binding_id: &str,
    pinned_at: &str,
    expires_at: &str,
) -> String {
    format!("{session_id}|{binding_id}|{pinned_at}|{expires_at}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_roundtrip() {
        let key = SealKey::generate();
        let m = seal_material("ses_1", "bnd_a", "t0", "t1");
        let s = key.seal(&m);
        assert!(key.verify(&m, &s));
        assert!(!key.verify(&m, "hmac-sha256:deadbeef"));
        assert!(!key.verify("tampered", &s));
    }

    #[test]
    fn random_hex_is_lowercase_hex_of_the_requested_width_and_fresh() {
        for bytes in [0, 8, 12, 16, 32] {
            let value = random_hex(bytes);
            assert_eq!(value.len(), bytes * 2);
            assert!(value
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
        }
        assert_ne!(random_hex(16), random_hex(16));
    }

    #[test]
    fn sha256_hex_matches_known_vectors() {
        assert_eq!(
            sha256_hex(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc".as_slice()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn hmac_sha256_matches_rfc4231_and_verifies_in_constant_time() {
        // RFC 4231 test case 2.
        let tag = hmac_sha256_hex(b"Jefe", "what do ya want for nothing?");
        assert_eq!(
            tag,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        let raw = hex::decode(&tag).unwrap();
        assert!(hmac_sha256_verify(
            b"Jefe",
            "what do ya want for nothing?",
            &raw
        ));
        assert!(!hmac_sha256_verify(
            b"Jefe",
            "what do ya want for nothing!",
            &raw
        ));
        assert!(!hmac_sha256_verify(
            b"jefe",
            "what do ya want for nothing?",
            &raw
        ));
        assert!(!hmac_sha256_verify(
            b"Jefe",
            "what do ya want for nothing?",
            &raw[..31]
        ));
    }

    #[test]
    fn hex_roundtrip() {
        let key = SealKey::generate();
        let h = key.to_hex();
        let key2 = SealKey::from_hex(&h).unwrap();
        let m = "hello";
        assert_eq!(key.seal(m), key2.seal(m));
    }

    #[test]
    fn seal_matches_known_hmac_and_rejects_changed_identity() {
        let key = SealKey::from_bytes([0x0b; 32]);
        assert_eq!(
            key.seal("Hi There"),
            "hmac-sha256:198a607eb44bfbc69903a0f1cf2bbdc5ba0aa3f3d9ae3c1c7a3b1696a0b68cf7"
        );
        let material = seal_material("session", "binding", "start", "end");
        let seal = key.seal(&material);
        for changed in [
            seal_material("other", "binding", "start", "end"),
            seal_material("session", "other", "start", "end"),
            seal_material("session", "binding", "other", "end"),
            seal_material("session", "binding", "start", "other"),
        ] {
            assert!(!key.verify(&changed, &seal));
        }
        assert!(!SealKey::from_bytes([0x0c; 32]).verify(&material, &seal));
        let mut altered = seal.into_bytes();
        *altered.last_mut().unwrap() ^= 1;
        assert!(!key.verify(&material, std::str::from_utf8(&altered).unwrap()));
    }

    #[test]
    fn key_hex_validation_rejects_malformed_and_wrong_lengths() {
        for input in [
            "",
            "00",
            &"00".repeat(31),
            &"00".repeat(33),
            &"zz".repeat(32),
        ] {
            let err = SealKey::from_hex(input).err().unwrap().to_string();
            assert!(
                err.starts_with("seal key must be 32 bytes (64 hex characters); "),
                "{err}"
            );
            assert!(err.contains("`locus init`"), "{err}");
        }
        let hex = "ab".repeat(32);
        assert_eq!(
            SealKey::from_hex(&format!("  {hex}\n")).unwrap().to_hex(),
            hex
        );
    }

    #[test]
    fn constant_time_eq_handles_equal_mismatch_and_lengths() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"secret-token", b"secret-token"));
        assert!(!constant_time_eq(b"secret-token", b"Secret-token"));
        assert!(!constant_time_eq(b"secret-token", b"secret-tokeN"));
        assert!(!constant_time_eq(b"short", b"longer"));
        assert!(!constant_time_eq(b"", b"x"));
    }
}

//! Public contract of capability tickets: a ticket verifies only under the
//! key that minted it, only while fresh, and only with the fields it was
//! minted for.

use chrono::Duration;
use locus_core::seal::SealKey;
use locus_core::ticket::{
    mint_ticket, verify_ticket, CapabilityTicket, DEFAULT_TICKET_TTL_SECS, TICKET_ID_PREFIX,
};

fn mint(key: &SealKey) -> CapabilityTicket {
    mint_ticket(
        key,
        "ses_1",
        "bnd_acme",
        "github.scope",
        Some(Duration::seconds(60)),
    )
    .unwrap()
}

#[test]
fn a_fresh_ticket_verifies_under_its_own_key_and_survives_a_json_round_trip() {
    let key = SealKey::generate();
    let t = mint(&key);
    assert!(t.ticket_id.starts_with(TICKET_ID_PREFIX));
    assert!(!t.is_expired());
    verify_ticket(&key, &t).unwrap();
    // Audit logs carry tickets as JSON; the copy must verify identically.
    let back: CapabilityTicket = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
    assert_eq!(back, t);
    verify_ticket(&key, &back).unwrap();
}

#[test]
fn a_ticket_from_another_key_is_rejected_with_a_repin_hint() {
    let t = mint(&SealKey::generate());
    let err = verify_ticket(&SealKey::generate(), &t)
        .unwrap_err()
        .to_string();
    assert!(err.contains("locus enter"), "{err}");
}

#[test]
fn changing_any_bound_field_invalidates_the_ticket() {
    let key = SealKey::generate();
    let good = mint(&key);
    let mut cases = Vec::new();
    for tweak in ["session_id", "binding_id", "tool", "exp"] {
        let mut t = good.clone();
        match tweak {
            "session_id" => t.session_id = "ses_2".into(),
            "binding_id" => t.binding_id = "bnd_other".into(),
            "tool" => t.tool = "github.delete_repo".into(),
            _ => t.exp += 3600, // extending the lifetime must not work
        }
        cases.push((tweak, t));
    }
    for (tweak, t) in cases {
        assert!(
            verify_ticket(&key, &t).is_err(),
            "tampered {tweak} verified"
        );
    }
}

#[test]
fn malformed_and_expired_tickets_fail_closed() {
    let key = SealKey::generate();
    let good = mint(&key);

    for blank in ["session_id", "binding_id", "tool"] {
        let mut t = good.clone();
        match blank {
            "session_id" => t.session_id.clear(),
            "binding_id" => t.binding_id.clear(),
            _ => t.tool.clear(),
        }
        assert!(verify_ticket(&key, &t).is_err(), "blank {blank} verified");
    }

    let mut bad_prefix = good.clone();
    bad_prefix.ticket_id = bad_prefix.ticket_id.replacen("cap_", "tok_", 1);
    assert!(verify_ticket(&key, &bad_prefix).is_err());

    // Re-minting the same material with a past exp is still refused.
    let mut stale = good.clone();
    stale.exp = chrono::Utc::now().timestamp() - 5;
    stale.ticket_id = {
        let material = CapabilityTicket::material(
            &stale.session_id,
            &stale.binding_id,
            &stale.tool,
            stale.exp,
        );
        format!(
            "cap_{}",
            key.seal(&material).trim_start_matches("hmac-sha256:")
        )
    };
    assert!(stale.is_expired());
    let err = verify_ticket(&key, &stale).unwrap_err().to_string();
    assert!(err.contains("expired"), "{err}");
}

#[test]
fn minting_requires_every_identifier_and_defaults_a_missing_or_nonpositive_ttl() {
    let key = SealKey::generate();
    assert!(mint_ticket(&key, "", "b", "t", None).is_err());
    assert!(mint_ticket(&key, "s", "", "t", None).is_err());
    assert!(mint_ticket(&key, "s", "b", "", None).is_err());

    let now = chrono::Utc::now().timestamp();
    for ttl in [None, Some(Duration::zero()), Some(Duration::seconds(-9))] {
        let t = mint_ticket(&key, "s", "b", "t", ttl).unwrap();
        let life = t.exp - now;
        assert!(
            (DEFAULT_TICKET_TTL_SECS - 2..=DEFAULT_TICKET_TTL_SECS + 2).contains(&life),
            "ttl {ttl:?} gave a {life}s lifetime"
        );
        verify_ticket(&key, &t).unwrap();
    }
}

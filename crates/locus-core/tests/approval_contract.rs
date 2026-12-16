//! Behavior contracts for `locus_core::approval` — the records
//! `locus approve` writes and the `require_approval` / dual-control gate
//! reads on every gated tools/call.
//!
//! Pinned contract — **no local record is ever execution authority**:
//! `is_valid_grant`, `authoritative_grant_count` and
//! `is_expired_authenticated_grant` must keep returning the fail-closed
//! answer even on records shaped like a completed external approval. A
//! regression here turns a forged `approvals/*.json` file into a release
//! for destructive tools, so the behavior is pinned at the public API.

use chrono::{Duration, Utc};
use locus_core::approval::{
    external_approval_authority_enabled, mint_approval_id, required_grant_count,
    validate_approval_id, ApprovalAuthority, ApprovalGrant, ApprovalRecord, ApprovalStatus,
};
use serde_json::json;

fn grant(principal: &str, authority: ApprovalAuthority) -> ApprovalGrant {
    ApprovalGrant {
        principal: principal.into(),
        granted_at: Utc::now(),
        authority,
        envelope_id: None,
    }
}

fn record(status: ApprovalStatus) -> ApprovalRecord {
    ApprovalRecord {
        id: "appr_0123456789abcdef01234567".into(),
        tool: "supabase.table.delete".into(),
        binding: "acme".into(),
        args_digest: "sha256:00".into(),
        created_at: Utc::now(),
        status,
        session_id: "ses_test".into(),
        requester: "agent".into(),
        grants: vec![],
        expires_at: None,
        granted_at: None,
    }
}

#[test]
fn no_local_record_is_ever_execution_authority() {
    assert!(!external_approval_authority_enabled());

    // Pending, fully approved, and dual-approved records: none are a grant.
    let mut rec = record(ApprovalStatus::Pending);
    for (r, label) in [
        (rec.clone(), "pending"),
        (record(ApprovalStatus::Approved), "approved without grants"),
    ] {
        assert!(!r.is_valid_grant(), "{label}");
        assert_eq!(r.authoritative_grant_count(), 0, "{label}");
        assert!(!r.is_expired_authenticated_grant(), "{label}");
    }

    // Two local advisory grants still satisfy nothing — labels are not proof.
    rec.status = ApprovalStatus::Approved;
    rec.grants = vec![
        grant("alice", ApprovalAuthority::LocalAdvisory),
        grant("bob", ApprovalAuthority::LocalAdvisory),
    ];
    rec.granted_at = Some(Utc::now());
    rec.expires_at = Some(Utc::now() + Duration::hours(1));
    assert!(!rec.is_valid_grant());
    assert_eq!(rec.authoritative_grant_count(), 0);
    assert!(!rec.is_expired_authenticated_grant());

    // Even a record carrying the *external-authenticated* label, an envelope
    // id and a fresh expiry — i.e. the shape a forger would write — is not
    // authority while the verifier is disabled.
    rec.grants = vec![{
        let mut g = grant("mallory", ApprovalAuthority::ExternalAuthenticated);
        g.envelope_id = Some("env_forged".into());
        g
    }];
    assert!(!rec.is_valid_grant());
    assert_eq!(rec.authoritative_grant_count(), 0);
    // …and it reports *untrusted*, not "expired grant".
    assert!(!rec.is_expired_authenticated_grant());
}

#[test]
fn matches_call_requires_the_exact_tool_binding_and_digest() {
    let rec = record(ApprovalStatus::Approved);
    assert!(rec.matches_call("supabase.table.delete", "acme", "sha256:00"));

    // Any field deviation is a different call — no fuzzy matching.
    assert!(!rec.matches_call("supabase.table.read", "acme", "sha256:00"));
    assert!(!rec.matches_call("supabase.table.delete", "personal", "sha256:00"));
    assert!(!rec.matches_call("supabase.table.delete", "acme", "sha256:ff"));
    assert!(!rec.matches_call("supabase.table.delete ", "acme", "sha256:00"));
    assert!(!rec.matches_call("SUPABASE.TABLE.DELETE", "acme", "sha256:00"));
}

#[test]
fn grant_principals_and_membership_are_recorded_per_grant() {
    let mut rec = record(ApprovalStatus::Pending);
    assert!(rec.grant_principals().is_empty());
    assert!(!rec.has_grant_from("alice"));

    rec.grants = vec![
        grant("alice", ApprovalAuthority::LocalAdvisory),
        grant("bob", ApprovalAuthority::LocalAdvisory),
    ];
    assert_eq!(rec.grant_principals(), ["alice", "bob"]);
    assert!(rec.has_grant_from("alice"));
    assert!(rec.has_grant_from("bob"));
    assert!(!rec.has_grant_from("carol"));
    // Principal names are exact (no case folding) — a lookalike is not a grant.
    assert!(!rec.has_grant_from("Alice"));

    // An edited record can carry duplicate principals; the reported label
    // list stays distinct so progress strings never overstate them.
    rec.grants
        .push(grant("alice", ApprovalAuthority::LocalAdvisory));
    assert_eq!(rec.grant_principals(), ["alice", "bob"]);
}

#[test]
fn required_grant_count_is_one_or_two() {
    assert_eq!(required_grant_count(false), 1);
    assert_eq!(required_grant_count(true), 2);
}

#[test]
fn minted_ids_are_legal_unique_approval_ids() {
    let a = mint_approval_id();
    let b = mint_approval_id();
    assert_ne!(a, b);
    for id in [a, b] {
        assert!(id.starts_with("appr_"), "{id}");
        assert_eq!(id.len(), "appr_".len() + 24, "{id}");
        assert!(id["appr_".len()..]
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
        validate_approval_id(&id).unwrap();
    }
}

#[test]
fn persisted_status_and_authority_names_are_stable() {
    // These strings land in approvals/*.json and CLI output — do not rename.
    assert_eq!(ApprovalStatus::Pending.as_str(), "pending");
    assert_eq!(ApprovalStatus::Approved.as_str(), "approved");
    assert_eq!(ApprovalStatus::Denied.as_str(), "denied");
    assert_eq!(ApprovalAuthority::LocalAdvisory.as_str(), "local_advisory");
    assert_eq!(
        ApprovalAuthority::ExternalAuthenticated.as_str(),
        "external_authenticated"
    );
    assert_eq!(
        serde_json::to_value(ApprovalStatus::Approved).unwrap(),
        json!("approved")
    );
    // New grants default to advisory: there is no way to mint a local
    // "external_authenticated" assertion through the record defaults.
    let g: ApprovalGrant = serde_json::from_value(json!({
        "principal": "alice",
        "granted_at": "2026-01-01T00:00:00Z"
    }))
    .unwrap();
    assert_eq!(g.authority, ApprovalAuthority::LocalAdvisory);
}

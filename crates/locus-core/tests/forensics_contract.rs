//! Public contract for `export_forensics_pack`: the audit window, binding
//! filter and chain tip that an incident responder relies on. Uses only the
//! exported API plus `Store::audit`; no credential is ever resolved.

use locus_core::{export_forensics_pack, ForensicsExportOptions, Store, DEFAULT_AUDIT_LAST};
use serde_json::json;
use tempfile::tempdir;

fn pack(
    store: &Store,
    binding: Option<&str>,
    last: Option<usize>,
) -> locus_core::forensics::ForensicsPack {
    export_forensics_pack(
        store,
        ForensicsExportOptions {
            binding: binding.map(str::to_string),
            audit_last: last,
            doctor_external: None,
        },
    )
    .unwrap()
}

fn seed(store: &Store) {
    for i in 0..5 {
        store
            .audit("session.pin", "acme", Some(json!({"n": i})))
            .unwrap();
        store.audit("tool.call", "globex", None).unwrap();
    }
}

#[test]
fn audit_last_returns_the_newest_window_and_counts_it() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    seed(&store);
    let all = pack(&store, None, Some(100));
    let tail = pack(&store, None, Some(3));
    assert_eq!(tail.audit_event_count, 3);
    assert_eq!(tail.audit_events.len(), 3);
    assert_eq!(
        tail.audit_events.last().map(|e| (&e.ts, &e.op)),
        all.audit_events.last().map(|e| (&e.ts, &e.op)),
        "window must end at the newest event"
    );
    // A zero window never produces an empty, misleading pack.
    assert_eq!(pack(&store, None, Some(0)).audit_events.len(), 1);
    // Unset window falls back to the documented default (log is smaller here).
    assert_eq!(
        pack(&store, None, None).audit_events.len(),
        all.audit_events.len().min(DEFAULT_AUDIT_LAST)
    );
}

#[test]
fn binding_filter_scopes_events_but_the_chain_tip_covers_the_whole_log() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    seed(&store);
    let acme = pack(&store, Some("acme"), Some(100));
    assert_eq!(acme.filter_binding.as_deref(), Some("acme"));
    assert_eq!(acme.audit_events.len(), 5);
    assert!(acme.audit_events.iter().all(|e| e.binding == "acme"));
    assert!(acme.bindings.iter().all(|b| b.alias == "acme"));
    // The tip attests the log, not the filtered view: both exports agree.
    let unfiltered = pack(&store, None, Some(100));
    assert_eq!(acme.chain_tip, unfiltered.chain_tip);
}

#[test]
fn chain_tip_moves_with_every_append_and_is_sealed() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let empty = pack(&store, None, None).chain_tip;
    assert_eq!(empty.event_count, 0);
    assert!(empty.last_event_digest.is_none());

    store.audit("session.pin", "acme", None).unwrap();
    let one = pack(&store, None, None).chain_tip;
    assert_eq!(one.event_count, 1);
    let digest = one.last_event_digest.clone().unwrap();
    assert_eq!(digest.len(), 64);
    assert!(one
        .seal_hmac
        .as_deref()
        .unwrap()
        .starts_with("hmac-sha256:"));
    // Same log, same tip.
    assert_eq!(
        pack(&store, None, None).chain_tip.last_event_digest,
        Some(digest.clone())
    );

    store.audit("session.leave", "acme", None).unwrap();
    let two = pack(&store, None, None).chain_tip;
    assert_eq!(two.event_count, 2);
    assert_ne!(two.last_event_digest, Some(digest));
}

#[test]
fn detail_is_never_exported_and_corrupt_lines_do_not_break_the_pack() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    store
        .audit("session.pin", "acme", Some(json!({"note": "free text"})))
        .unwrap();
    let log = locus_core::audit_events_path(dir.path());
    let mut text = std::fs::read_to_string(&log).unwrap();
    text.push_str("{not json\n");
    std::fs::write(&log, text).unwrap();
    store.audit("session.leave", "acme", None).unwrap();

    let p = pack(&store, None, None);
    assert_eq!(p.audit_events.len(), 2, "corrupt line skipped, others kept");
    let body = serde_json::to_string(&p).unwrap();
    assert!(!body.contains("free text"), "{body}");
    assert_eq!(p.audit_events[0].detail.as_ref().unwrap()["redacted"], true);
}

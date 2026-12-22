//! Public contract of the SIEM export: stable schema, a provable `--since`
//! lower bound, and no credential material in any emitted line.

use locus_core::events::{export_events, EventsExportFormat, EventsExportOptions};
use locus_core::siem_export::{
    events_since, parse_since, redact_siem_value, SiemEvent, SIEM_SCHEMA,
};
use locus_core::store::AuditEvent;
use serde_json::{json, Value};

fn ev(ts: &str, op: &str, binding: &str, detail: Option<Value>) -> AuditEvent {
    AuditEvent {
        ts: ts.into(),
        op: op.into(),
        binding: binding.into(),
        detail,
    }
}

fn siem(events: &[AuditEvent], opts: EventsExportOptions) -> locus_core::Result<String> {
    export_events(
        events,
        &EventsExportOptions {
            format: EventsExportFormat::Siem,
            ..opts
        },
    )
}

#[test]
fn credential_shaped_detail_never_reaches_an_exported_line() {
    let events = [ev(
        "2026-08-09T12:00:00Z",
        "session.pin",
        "acme",
        Some(json!({
            "session_id": "ses_1",
            "password": "hunter2",
            "nested": {"api_key": "k-123", "seal_key": "abc", "ok": 7},
            "credential_ref": "phm:GH_TOKEN_ACME",
            "refs": ["env:STRIPE_KEY", "plain"],
            "note": "AKIAIOSFODNN7EXAMPLE",
        })),
    )];
    let body = siem(&events, EventsExportOptions::default()).unwrap();
    for leak in [
        "hunter2",
        "k-123",
        "phm:GH_TOKEN_ACME",
        "env:STRIPE_KEY",
        "AKIAIOSFODNN7EXAMPLE",
    ] {
        assert!(!body.contains(leak), "leaked {leak}: {body}");
    }
    let line: SiemEvent = serde_json::from_str(body.lines().next().unwrap()).unwrap();
    assert_eq!(line.schema, SIEM_SCHEMA);
    // Non-sensitive fields survive, and redacted ones stay visible by name.
    assert_eq!(line.detail["session_id"], "ses_1");
    assert_eq!(line.detail["nested"]["ok"], 7);
    assert_eq!(line.detail["password_redacted"], "<redacted>");
    assert_eq!(line.detail["nested"]["api_key_redacted"], "<redacted>");
    assert_eq!(line.detail["refs"], json!(["<redacted>", "plain"]));
}

#[test]
fn redaction_leaves_plain_scalars_alone_and_is_idempotent() {
    let v = json!({"n": 1, "b": true, "z": null, "s": "hello", "arr": [1, "x"]});
    assert_eq!(redact_siem_value(&v), v);
    let dirty = json!({"token": "t", "x": "phm:A"});
    let once = redact_siem_value(&dirty);
    assert_eq!(redact_siem_value(&once), once);
}

#[test]
fn since_is_an_inclusive_lower_bound_and_bad_bounds_are_errors() {
    let events = [
        ev("2026-08-09T12:00:00Z", "a", "x", None),
        ev("2026-08-09T13:00:00Z", "b", "x", None),
        ev("garbage", "c", "x", None),
    ];
    let kept = events_since(&events, &parse_since("2026-08-09T13:00:00Z").unwrap());
    assert_eq!(
        kept.iter().map(|e| e.op.as_str()).collect::<Vec<_>>(),
        ["b"]
    );
    for bad in ["", "yesterday", "2026-13-01"] {
        let err = siem(
            &events,
            EventsExportOptions {
                since: Some(bad.into()),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("--since"), "{bad}: {err}");
    }
}

#[test]
fn empty_input_exports_an_empty_body_and_each_event_is_one_line() {
    assert_eq!(siem(&[], EventsExportOptions::default()).unwrap(), "");
    let events: Vec<_> = (0..3)
        .map(|i| ev("2026-08-09T12:00:00Z", &format!("op.{i}"), "b", None))
        .collect();
    let body = siem(&events, EventsExportOptions::default()).unwrap();
    assert_eq!(body.lines().count(), 3);
    assert!(body.ends_with('\n'));
}

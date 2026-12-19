//! Timestamp helpers shared across audit, export and record producers.

/// Current time as RFC 3339 (`chrono::Utc::now().to_rfc3339()` — `+00:00`
/// offset, subsecond precision when nonzero). The one producer for
/// `created_at`/`exported_at`/`ts` fields across the crate; producers that
/// need a fixed-width whole-second form keep their own explicit
/// `to_rfc3339_opts` call.
pub fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

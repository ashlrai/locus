//! Timestamp helpers shared across audit, export and record producers.

/// Current time as RFC 3339 (`chrono::Utc::now().to_rfc3339()` — `+00:00`
/// offset, subsecond precision when nonzero). The one producer for
/// `created_at`/`exported_at`/`ts` fields across the crate; producers that
/// need a fixed-width whole-second form keep their own explicit
/// `to_rfc3339_opts` call.
pub fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Whole Unix seconds for `t`; `0` for a time before the epoch.
pub fn system_time_to_unix(t: std::time::SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Current whole Unix seconds (`0` if the clock reads before the epoch).
pub fn now_unix() -> u64 {
    system_time_to_unix(std::time::SystemTime::now())
}

/// Inverse of [`system_time_to_unix`]; `None` when `secs` overflows `SystemTime`.
pub fn unix_to_system_time(secs: u64) -> Option<std::time::SystemTime> {
    std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn unix_seconds_round_trip_and_clamp_pre_epoch_to_zero() {
        let t = UNIX_EPOCH + Duration::from_millis(1_700_000_000_999);
        assert_eq!(system_time_to_unix(t), 1_700_000_000);
        assert_eq!(
            unix_to_system_time(1_700_000_000),
            Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        );
        assert_eq!(system_time_to_unix(UNIX_EPOCH - Duration::from_secs(5)), 0);
        assert!(now_unix() > 1_700_000_000);
        assert_eq!(unix_to_system_time(u64::MAX), None);
    }

    /// Audit, export and record consumers parse this field: it must be valid
    /// RFC 3339, in UTC with an explicit `+00:00` offset, and the current time.
    #[test]
    fn now_rfc3339_is_the_current_utc_time_with_an_explicit_offset() {
        let before = now_unix();
        let stamp = now_rfc3339();
        let after = now_unix();
        assert!(stamp.ends_with("+00:00"), "{stamp}");
        let parsed = chrono::DateTime::parse_from_rfc3339(&stamp).unwrap();
        assert_eq!(parsed.offset().local_minus_utc(), 0);
        let secs = u64::try_from(parsed.timestamp()).unwrap();
        assert!((before..=after).contains(&secs), "{stamp}");
    }
}

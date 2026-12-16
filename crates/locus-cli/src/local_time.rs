//! Local wall-clock formatting for operator output.
//!
//! chrono's `Local` needs its `clock` feature, whose `iana-time-zone`
//! dependency links CoreFoundation on macOS. Loading that framework costs
//! about 2 ms of every `locus` and `locus-mcp` start, for a time-zone-name
//! fallback three output lines could reach. On Unix libc already answers the
//! question (`TZ`, then the system zone), so the workspace builds chrono
//! without `clock` and only non-Unix targets turn it back on.

use chrono::{DateTime, Utc};

/// `HH:MM` for `t` in the operator's local time zone; UTC if the platform
/// cannot convert it.
#[cfg(unix)]
pub fn hhmm(t: DateTime<Utc>) -> String {
    match local_tm(t) {
        Some(tm) => format!("{:02}:{:02}", tm.tm_hour, tm.tm_min),
        None => t.format("%H:%M").to_string(),
    }
}

#[cfg(unix)]
fn local_tm(t: DateTime<Utc>) -> Option<libc::tm> {
    let secs = libc::time_t::try_from(t.timestamp()).ok()?;
    // SAFETY: `tm` is plain C data for which all-zero is a valid value, and
    // `localtime_r` writes only through the two valid pointers it is given.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        (!libc::localtime_r(&secs, &mut tm).is_null()).then_some(tm)
    }
}

#[cfg(not(unix))]
pub fn hhmm(t: DateTime<Utc>) -> String {
    t.with_timezone(&chrono::Local).format("%H:%M").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hhmm_is_a_zero_padded_wall_clock_time() {
        let t = DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
            .unwrap()
            .with_timezone(&Utc);
        let out = hhmm(t);
        let (h, m) = out.split_once(':').expect("HH:MM");
        assert_eq!((h.len(), m.len()), (2, 2), "{out}");
        assert!(h.parse::<u32>().unwrap() < 24, "{out}");
        // Every zone offset is a multiple of 15 minutes.
        assert_eq!(m.parse::<u32>().unwrap() % 15, 4, "{out}");
    }
}

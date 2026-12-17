//! Value-free projection: never serialize audit strings, including timestamps.
//!
//! Read-only: the log path is resolved without opening the store, so this
//! feed never initializes `LOCUS_HOME` (no directories, no seal key). The
//! log is scanned once — corrupt lines skipped exactly like
//! `Store::read_audit_events` — retaining only fixed denial kinds and their
//! 1-based positions among parsed records.
use locus_core::{audit_events_path, locus_home, scan_audit_ops};
use serde::Serialize;
use std::ops::ControlFlow;

/// Parsed audit records scanned per call (default tail window; `--cursor` page).
const WINDOW: usize = 100;

/// Fixed texts (never a path or parser detail: this surface is value-free).
const UNAVAILABLE: &str =
    "denial feed unavailable: the audit log under $LOCUS_HOME could not be read — \
     run `locus doctor` to check the store, then retry `locus fleet-denials`";
const CURSOR_OUT_OF_RANGE: &str =
    "denial cursor out of range: the audit log now holds fewer records than the cursor \
     (it was reset or replaced) — restart paging with `locus fleet-denials` (no --cursor)";

#[derive(Serialize)]
struct Denial {
    position: usize,
    kind: &'static str,
}

#[derive(Serialize)]
struct Feed {
    schema: &'static str,
    denials: Vec<Denial>,
    next_cursor: usize,
    has_more: bool,
}

fn classify(op: &str) -> Option<&'static str> {
    if op.contains("scope_freeze") {
        Some("scope_freeze")
    } else if op.ends_with(".deny")
        || op.contains("denied")
        || op.ends_with(".refused")
        || op.ends_with(".require_approval")
    {
        Some("command_refused")
    } else {
        None
    }
}

/// One pass over the log: count parsed records, keep only denial positions.
/// With a cursor, stop once the page is provably full — later lines change
/// nothing the feed reports.
fn scan(cursor: Option<usize>) -> anyhow::Result<(usize, Vec<Denial>)> {
    let unavailable = || anyhow::anyhow!("{UNAVAILABLE}");
    let path = audit_events_path(&locus_home().map_err(|_| unavailable())?);
    let page_end = cursor.map(|c| c.saturating_add(WINDOW));
    let mut denials = Vec::new();
    let parsed = scan_audit_ops(&path, |parsed, op, _line| {
        if let Some(kind) = classify(op) {
            denials.push(Denial {
                position: parsed,
                kind,
            });
        }
        if page_end.is_some_and(|end| parsed > end) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .map_err(|_| unavailable())?
    .unwrap_or(0);
    Ok((parsed, denials))
}

pub(crate) fn run(cursor: Option<usize>) -> anyhow::Result<()> {
    // Suppress underlying paths and parse details on this value-free surface.
    let (parsed, mut denials) = scan(cursor)?;
    let start = cursor.unwrap_or_else(|| parsed.saturating_sub(WINDOW));
    anyhow::ensure!(start <= parsed, "{CURSOR_OUT_OF_RANGE}");
    let end = start.saturating_add(WINDOW).min(parsed);
    denials.retain(|d| start < d.position && d.position <= end);
    println!(
        "{}",
        serde_json::to_string(&Feed {
            schema: super::json_out::FLEET_DENIALS,
            denials,
            next_cursor: end,
            has_more: end < parsed,
        })?
    );
    Ok(())
}

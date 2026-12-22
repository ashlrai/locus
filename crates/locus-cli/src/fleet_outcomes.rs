//! Value-free command outcomes: what recent `exec` / `ci run` calls did.
//!
//! Read-only like `fleet-denials`: resolves the audit log and approvals
//! directory without opening the store, so `LOCUS_HOME` is never initialized.
//! Only fixed kinds, exit codes and numeric positions are emitted, never
//! commands, bindings, timestamps or spawn error text.
//!
//! Missing data is explicit, not guessed: no log means `"log": "missing"` and
//! empty lists; an outcome without an exit code (killed by a signal, or an
//! old record) is `"unknown"`; `pending_approvals` is `null` when the
//! approvals directory cannot be read.
use locus_core::{
    audit_events_path, list_approvals_in, locus_home, scan_audit_ops, ApprovalStatus, AuditEvent,
};
use serde::Serialize;
use std::collections::VecDeque;
use std::ops::ControlFlow;
use std::path::Path;

/// Parsed audit records inspected per call (the most recent ones).
const WINDOW: usize = 100;

/// Fixed text (never a path or parser detail: this surface is value-free).
const UNAVAILABLE: &str =
    "outcome feed unavailable: the audit log under $LOCUS_HOME could not be read — \
     run `locus doctor` to check the store, then retry `locus fleet-outcomes`";

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
enum Result {
    Succeeded,
    Failed,
    SpawnFailed,
    Unknown,
}

#[derive(Serialize)]
struct Outcome {
    position: usize,
    kind: &'static str,
    result: Result,
    exit: Option<i64>,
}

#[derive(Serialize, Default)]
struct Counts {
    succeeded: usize,
    failed: usize,
    spawn_failed: usize,
    unknown: usize,
}

#[derive(Serialize)]
struct Feed {
    schema: &'static str,
    log: &'static str,
    outcomes: Vec<Outcome>,
    counts: Counts,
    pending_approvals: Option<usize>,
}

fn kind(op: &str) -> Option<&'static str> {
    match op {
        "session.exec" => Some("exec"),
        "ci.run" => Some("ci"),
        _ => None,
    }
}

fn result_of(event: &AuditEvent) -> (Result, Option<i64>) {
    let detail = event.detail.as_ref();
    let spawn_failed = detail
        .and_then(|d| d.get("spawn_error"))
        .is_some_and(|v| !v.is_null());
    let exit = detail.and_then(|d| d.get("exit")).and_then(|v| v.as_i64());
    let result = match (spawn_failed, exit) {
        (true, _) => Result::SpawnFailed,
        (false, Some(0)) => Result::Succeeded,
        (false, Some(_)) => Result::Failed,
        (false, None) => Result::Unknown,
    };
    (result, exit)
}

/// Pending approval records, or `None` when the directory cannot be listed.
/// A missing directory is a real zero, not unknown data.
fn pending_approvals(home: &Path) -> Option<usize> {
    list_approvals_in(&locus_core::approvals_dir(home))
        .ok()
        .map(|recs| {
            recs.into_iter()
                .filter(|r| r.status == ApprovalStatus::Pending)
                .count()
        })
}

/// One pass: keep outcomes among the last `WINDOW` parsed records.
fn scan(path: &Path) -> anyhow::Result<Option<Vec<Outcome>>> {
    let unavailable = || anyhow::anyhow!("{UNAVAILABLE}");
    // (position, kind, raw line): only the retained lines are parsed in full,
    // after the pass. A long log is mostly exec records that fall out of the
    // window, so parsing each as it streams past built a JSON tree to discard.
    let mut recent: VecDeque<(usize, &'static str, String)> = VecDeque::with_capacity(WINDOW + 1);
    let present = scan_audit_ops(path, |parsed, op, line| {
        let floor = parsed.saturating_sub(WINDOW);
        while recent.front().is_some_and(|(pos, _, _)| *pos <= floor) {
            recent.pop_front();
        }
        if let Some(kind) = kind(op) {
            // Recycle an evicted buffer: no allocation per line once warm.
            let mut slot = if recent.len() >= WINDOW {
                recent.pop_front().map(|(_, _, l)| l).unwrap_or_default()
            } else {
                String::with_capacity(line.len())
            };
            slot.clear();
            slot.push_str(line);
            recent.push_back((parsed, kind, slot));
        }
        ControlFlow::Continue(())
    })
    .map_err(|_| unavailable())?
    .is_some();
    Ok(present.then(|| {
        recent
            .into_iter()
            .map(|(position, kind, line)| {
                let (result, exit) = match serde_json::from_str::<AuditEvent>(&line) {
                    Ok(event) => result_of(&event),
                    Err(_) => (Result::Unknown, None),
                };
                Outcome {
                    position,
                    kind,
                    result,
                    exit,
                }
            })
            .collect()
    }))
}

pub(crate) fn run() -> anyhow::Result<()> {
    let home = locus_home().map_err(|_| anyhow::anyhow!("{UNAVAILABLE}"))?;
    let scanned = scan(&audit_events_path(&home))?;
    let log = if scanned.is_some() {
        "present"
    } else {
        "missing"
    };
    let outcomes = scanned.unwrap_or_default();
    let mut counts = Counts::default();
    for o in &outcomes {
        match o.result {
            Result::Succeeded => counts.succeeded += 1,
            Result::Failed => counts.failed += 1,
            Result::SpawnFailed => counts.spawn_failed += 1,
            Result::Unknown => counts.unknown += 1,
        }
    }
    println!(
        "{}",
        serde_json::to_string(&Feed {
            schema: super::json_out::FLEET_OUTCOMES,
            log,
            outcomes,
            counts,
            pending_approvals: pending_approvals(&home),
        })?
    );
    Ok(())
}

#[cfg(test)]
#[path = "fleet_outcomes_tests.rs"]
mod tests;

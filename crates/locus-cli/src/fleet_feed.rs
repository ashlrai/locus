//! Read-only workbench resource observation. Never serialize sessions, bindings,
//! error messages, or caller-controlled identifiers into this surface.
//!
//! Read-only on disk too: the store is opened without creating it, so polling
//! never initializes `LOCUS_HOME` (no directories, no seal key).
use locus_core::{explicit_session_selected, locus_home, seal_key_path, sessions_dir, Store};
use serde::Serialize;
use std::path::Path;

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Pinned,
    Unpinned,
    Unhealthy,
}

#[derive(Serialize)]
struct Feed {
    schema: &'static str,
    kind: &'static str,
    state: State,
    session_ok: bool,
}

pub(crate) fn run() -> anyhow::Result<()> {
    let state = match locus_home() {
        Ok(home) => match Store::open_existing(&home) {
            Ok(store) => observe(&store),
            Err(_) if never_pinned(&home) => State::Unpinned,
            Err(_) => State::Unhealthy,
        },
        Err(_) => State::Unhealthy,
    };
    let feed = Feed {
        schema: super::json_out::FLEET_FEED,
        kind: "locus_session",
        session_ok: matches!(state, State::Pinned),
        state,
    };
    // Success means the observation was emitted, even for unhealthy sessions.
    println!("{}", serde_json::to_string(&feed)?);
    Ok(())
}

/// A home with no seal key and no pin file has nothing to verify: that is
/// "unpinned", not a fault. A pin file without its key, an unusable key, or a
/// selected session that cannot exist there stays unhealthy.
fn never_pinned(home: &Path) -> bool {
    let absent = |path: &Path| {
        std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    };
    !explicit_session_selected()
        && absent(&seal_key_path(home))
        && absent(&sessions_dir(home).join("active.json"))
}

fn observe(store: &Store) -> State {
    match store.require_active_resolved() {
        // require_active rejects expiry/freeze and verifies the seal +
        // authority anchor; whoami_from_parts then proves the binding still
        // exists — the same verdict whoami_for gives, without a second pin
        // read, seal check and broker round trip per poll.
        Ok(resolved) => {
            if store
                .load_binding(&resolved.session.binding_alias)
                .and_then(|binding| Store::whoami_from_parts(resolved.session.clone(), &binding))
                .is_ok()
            {
                State::Pinned
            } else {
                State::Unhealthy
            }
        }
        Err(locus_core::LocusError::NotPinned) if explicit_session_selected() => State::Unhealthy,
        Err(locus_core::LocusError::NotPinned) => State::Unpinned,
        Err(_) => State::Unhealthy,
    }
}

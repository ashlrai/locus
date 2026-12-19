//! Read-only workbench resource observation. Never serialize sessions, bindings,
//! error messages, or caller-controlled identifiers into this surface.
use locus_core::Store;
use serde::Serialize;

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
    let state = match super::store() {
        Ok(store) => observe(&store),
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
        Err(locus_core::LocusError::NotPinned) if locus_core::explicit_session_selected() => {
            State::Unhealthy
        }
        Err(locus_core::LocusError::NotPinned) => State::Unpinned,
        Err(_) => State::Unhealthy,
    }
}

//! The held peer message decision (Story 26.3; EXPERIENCE.md S-QUEUE · Peer message).
//!
//! One item per held message, keyed `peer-message:<peer>:<message>`. Its text is the verified
//! label, the reason it waits, the peer's own words inside a delimited body and the
//! consequence of releasing it; `y` releases exactly this message at the generation the card was
//! prepared against, `n` discards it, `Esc` is Later (the item and its count stay). Nothing
//! here talks to the daemon: a key hands the act to the conversation front door
//! ([`crate::adapters::tui::conversation_ui`]), which sends the frame the daemon judges at
//! dispatch (current writer, trusted-local).

use super::{
    Arrival, DecisionDraft, DecisionKey, DecisionKind, DecisionSubject, Raised, raise, settle,
};
use crate::adapters::tui::state::TuiState;

/// What the item remembers beside its text: exactly which message, of which receiving
/// session, at which version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerMessagePayload {
    pub peer: String,
    pub alias: String,
    pub message: String,
    pub incarnation: crate::domain::models::conversation_delivery::SessionIncarnation,
    pub generation: u64,
}

/// The source identity of one held message. A paired peer's ID is hex and has no `:`, so
/// its identity is `peer-message:<peer>:<message>` as always. A local principal's key
/// (`local:<id>`) has one, and a message ID may: that key is length-prefixed, so two
/// different (key, message) pairs can never spell the same identity, and the `#` of the
/// prefix cannot appear in a peer ID, so it cannot equal a paired one either.
#[must_use]
pub fn source_of(peer: &str, message: &str) -> String {
    if peer.contains(':') {
        format!("peer-message:{}#{peer}:{message}", peer.len())
    } else {
        format!("peer-message:{peer}:{message}")
    }
}

/// The item's identity.
#[must_use]
pub fn key_of(peer: &str, message: &str) -> DecisionKey {
    DecisionKey {
        kind: DecisionKind::PeerMessage,
        source: source_of(peer, message),
        conversation_id: None,
    }
}

/// Queue the item, or rewrite it in place. Arrivals are counted, never focused.
pub fn show(state: &mut TuiState, detail: String, payload: PeerMessagePayload) -> Raised {
    let summary = format!("{} sent a message that waits for you", payload.alias);
    let source = source_of(&payload.peer, &payload.message);
    let draft = DecisionDraft::new(DecisionKind::PeerMessage, detail)
        .source(source)
        .summary(summary)
        .subject(DecisionSubject::PeerMessage(Box::new(payload)));
    raise(state, draft, Arrival::Accumulate)
}

/// Every queued held-message item's identity, for the sweep after a fresh list.
#[must_use]
pub fn queued_keys(state: &TuiState) -> Vec<DecisionKey> {
    state
        .decisions
        .items()
        .filter(|item| item.kind == DecisionKind::PeerMessage)
        .map(|item| DecisionKey {
            kind: item.kind,
            source: item.source.clone(),
            conversation_id: item.conversation_id.clone(),
        })
        .collect()
}

/// Take the item out of the queue and close its frame if it is open.
pub fn remove(state: &mut TuiState, key: &DecisionKey) {
    state.decisions.remove(key);
    settle(state);
    state.needs_redraw = true;
}

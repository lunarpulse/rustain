//! The Pair decision (Story 26.2; EXPERIENCE.md S-LINK and S-QUEUE · Pair).
//!
//! One item, keyed `pair`, carries the whole pairing from *reading the link* to
//! *the outcome*: its body is a sanitized text the pairing front door
//! ([`crate::adapters::tui::pair_ui`]) rewrites in place as the pairing moves, and
//! its [`PairRail`] says which keys the frame offers now. Nothing here talks to the
//! network or to a session: a key records the person's act, and the host's tick
//! sends it.
//!
//! # Why one frame and not two
//!
//! The contract draws the link-reading step as its own Inspector and the words as
//! the decision. Here both are the same Needs-you item, so the paste, the words
//! and the outcome share one place that `Esc` sets aside (*Later*), the queue
//! counts, and a late result updates **without** taking focus from the composer
//! (an in-place update is raised as an accumulating arrival, which never opens a
//! frame).

use std::time::Instant;

use super::{
    Arrival, DecisionDraft, DecisionKey, DecisionKind, DecisionSubject, Raised, raise, settle,
};
use crate::adapters::tui::state::TuiState;

/// The source identity of the one pairing a host runs.
pub const SOURCE: &str = "pair";

/// Which keys the frame offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairRail {
    /// Waiting for a link or reading one: `Esc` cancels (the link stays unused
    /// before a claim).
    Link,
    /// The words are on screen: `y`, `n`, `Esc` is Later.
    Compare,
    /// This side confirmed: `n` and Later remain.
    Waiting,
    /// A cancellation was requested: only Later remains (it claims nothing yet).
    Cancelling,
    /// The pairing ended: `Esc` closes the item.
    Closing,
}

/// Set by the frame when the words were drawn: the moment a comparison may start
/// counting keys. Shared between the queue item and the host's pairing state so
/// that the drawing code, which only reads the state, can record it.
#[derive(Debug, Clone, Default)]
pub struct PaintMark(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl PaintMark {
    /// The words were drawn.
    pub fn mark(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// A new comparison begins: its words have not been drawn yet.
    pub fn reset(&self) {
        self.0.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether the current comparison's words have been drawn.
    #[must_use]
    pub fn is_marked(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl PartialEq for PaintMark {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PaintMark {}

/// What the Pair item remembers beside its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairPayload {
    /// The keys on offer.
    pub rail: PairRail,
    /// The first moment `y`/`n` count: 500 ms after the words appeared, so a key
    /// typed ahead of them can never answer them.
    pub armed_at: Option<Instant>,
    /// The three words, when they are on screen: the frame centres their row.
    pub words: Option<[String; 3]>,
    /// Set by the frame when it draws the words.
    pub painted: PaintMark,
}

/// The item's identity.
#[must_use]
pub fn key() -> DecisionKey {
    DecisionKey {
        kind: DecisionKind::Pair,
        source: SOURCE.to_owned(),
        conversation_id: None,
    }
}

/// Put the Pair item in the queue, or rewrite it in place. `arrival` decides focus:
/// the user's own act (the paste, `/pair`) opens it; every later update accumulates
/// and never takes focus.
pub fn show(
    state: &mut TuiState,
    detail: String,
    summary: String,
    payload: PairPayload,
    arrival: Arrival,
) -> Raised {
    let draft = DecisionDraft::new(DecisionKind::Pair, detail)
        .source(SOURCE)
        .summary(summary)
        .subject(DecisionSubject::Pair(Box::new(payload)));
    raise(state, draft, arrival)
}

/// The Pair item's payload, when it is queued.
#[must_use]
pub fn payload(state: &TuiState) -> Option<&PairPayload> {
    match &state.decisions.item(&key())?.subject {
        DecisionSubject::Pair(payload) => Some(payload),
        _ => None,
    }
}

/// Whether the Pair item is queued.
#[must_use]
pub fn queued(state: &TuiState) -> bool {
    state.decisions.contains_key(&key())
}

/// Whether the Pair frame is the one presenting now.
#[must_use]
pub fn presenting(state: &TuiState) -> bool {
    state.decisions.presenting(DecisionKind::Pair)
}

/// Take the item out of the queue and close its frame if it is open. Nothing is
/// decided: this is the end of the pairing, not an answer.
pub fn remove(state: &mut TuiState) {
    state.decisions.remove(&key());
    settle(state);
    state.needs_redraw = true;
}

/// Bring a deferred Pair item back in front (`/pair` while one is waiting).
pub fn reopen(state: &mut TuiState) {
    let key = key();
    if let Some(item) = state.decisions.item_mut(&key) {
        item.deferred = false;
    }
    crate::adapters::tui::presentation::reducer::focus_decision(state, key);
    state.needs_redraw = true;
}

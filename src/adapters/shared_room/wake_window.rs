//! How often one member may wake another member's agent (Story 28.6, unit 5).
//!
//! The target's host counts the namings it admitted for each pair of feeds. A naming is
//! counted once, when a live wake is admitted: catch-up, a repeated naming, a delivery on a
//! held item and a queue refusal are not counted by the caller. The window is half open: an
//! admission is out of it exactly [`WINDOW`] after it was made. [`LIMIT`] admissions inside it,
//! with no progress by the waker between them, make the pair held, and the caller publishes
//! one hold. A held pair counts nothing until the hold ends; a release (the target's operator
//! or the scheduled expiry) starts a fresh series, so one release never re-holds on the evidence
//! it ended.
//!
//! Time is a monotonic [`Instant`] the caller passes in; nothing here reads a clock or sleeps.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use super::object::{EntryHash, FeedKey};
use crate::domain::models::PeerId;

/// The length of the window, and how long a hold stands before it expires.
pub const WINDOW: Duration = Duration::from_secs(600);
/// The admissions inside one window that make a pair held.
pub const LIMIT: usize = 20;

#[derive(Default)]
struct Pair {
    /// The admissions of the current series: when, and which naming. Fewer than [`LIMIT`].
    admitted: VecDeque<(Instant, EntryHash)>,
    /// A hold stands for this pair.
    held: bool,
    /// The record has shown that hold standing, so its absence means it ended.
    seen: bool,
}

/// The wake counts of one host, per (waker feed, target feed).
#[derive(Default)]
pub struct WakeWindow {
    pairs: HashMap<(FeedKey, FeedKey), Pair>,
}

impl WakeWindow {
    /// Count the live wake of `naming` that `waker` made of `target` at `now`. `true` when this
    /// admission is the one that makes the pair held: the caller publishes the hold. A naming
    /// counted already, and any admission while the pair is held, count nothing.
    pub fn admitted(
        &mut self,
        waker: &FeedKey,
        target: &FeedKey,
        naming: EntryHash,
        now: Instant,
    ) -> bool {
        self.pairs
            .retain(|_, pair| pair.held || !pair.admitted.is_empty());
        let pair = self
            .pairs
            .entry((waker.clone(), target.clone()))
            .or_default();
        if pair.held {
            return false;
        }
        while pair
            .admitted
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= WINDOW)
        {
            pair.admitted.pop_front();
        }
        if pair.admitted.iter().any(|(_, seen)| *seen == naming) {
            return false;
        }
        pair.admitted.push_back((now, naming));
        if pair.admitted.len() < LIMIT {
            return false;
        }
        pair.admitted.clear();
        pair.held = true;
        pair.seen = false;
        true
    }

    /// The hold of the pair could not be written: the pair is not held, and its series starts
    /// again, so the next admissions can make it held and publish the hold once more.
    pub fn hold_unpublished(&mut self, waker: &FeedKey, target: &FeedKey) {
        if let Some(pair) = self.pairs.get_mut(&(waker.clone(), target.clone())) {
            pair.held = false;
            pair.seen = false;
            pair.admitted.clear();
        }
    }

    /// `waker` took, released or contributed: every series of it starts again.
    pub fn progressed(&mut self, waker: &PeerId) {
        for ((from, _), pair) in &mut self.pairs {
            if from.author == *waker {
                pair.admitted.clear();
            }
        }
    }

    /// Whether the hold of the pair stands, as far as this host has been told.
    #[must_use]
    pub fn held(&self, waker: &FeedKey, target: &FeedKey) -> bool {
        self.pairs
            .get(&(waker.clone(), target.clone()))
            .is_some_and(|pair| pair.held)
    }

    /// The record shows which holds of this host stand. A held pair whose hold stands has
    /// been seen; one that has been seen and does not stand any more (the target's operator
    /// released it, or it expired) ends here and its series starts fresh. A hold the record
    /// has not shown yet is not ended.
    pub fn settle(&mut self, standing: &[(FeedKey, FeedKey)]) {
        for (pair, state) in &mut self.pairs {
            if !state.held {
                continue;
            }
            if standing.contains(pair) {
                state.seen = true;
            } else if state.seen {
                state.held = false;
                state.seen = false;
                state.admitted.clear();
            }
        }
    }
}

#[cfg(test)]
#[path = "wake_window_tests.rs"]
mod tests;

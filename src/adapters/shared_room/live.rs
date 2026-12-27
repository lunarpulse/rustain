//! Which stored entries may wake an agent: only those this host stored while it was *live* with
//! their author (Story 28.2, unit 4).
//!
//! Catch-up and live delivery store an entry by the same call, so the entry cannot say which it
//! was. The host's own exchange with a member can: the **live gate** of a member is closed when
//! the host starts and after any send or pull to that member failed, and opens only when a pull
//! exchange with that member leaves nothing owed. An entry that names this host's agent is
//! handed to the [`NamedSink`] only if it was stored while the gate of its author was open, so
//! what a host reads on its return, or after a break in the exchange, wakes nothing, now or
//! after a restart: the gate is closed again by the restart.
//!
//! The gate is kept in memory only, and a gate that is not known is closed.

use std::collections::HashSet;
use std::sync::Arc;

use parking_lot::Mutex;

use super::local::{RoomHost, load_signer};
use super::object::{EntryHash, RoomId};
use super::store::RoomStore;
use crate::domain::models::PeerId;

/// Told of every valid entry that names this host's agent, stored live. Called with no lock of
/// the room held; it must not block.
pub trait NamedSink: Send + Sync {
    /// `naming` (written by `author`, another member) names this host's agent in `room`.
    fn named(&self, room: &RoomId, naming: &EntryHash, author: &PeerId);
}

/// The members this host is live with, per room.
#[derive(Default)]
pub(super) struct LiveGate {
    open: Mutex<HashSet<(RoomId, PeerId)>>,
}

impl LiveGate {
    pub(super) fn open(&self, room: &RoomId, member: &PeerId) {
        self.open.lock().insert((*room, member.clone()));
    }

    pub(super) fn close(&self, room: &RoomId, member: &PeerId) {
        self.open.lock().remove(&(*room, member.clone()));
    }

    /// Every gate closed: the host started, or rooms went off.
    pub(super) fn close_all(&self) {
        self.open.lock().clear();
    }

    pub(super) fn is_open(&self, room: &RoomId, member: &PeerId) -> bool {
        self.open.lock().contains(&(*room, member.clone()))
    }
}

impl RoomHost {
    /// Bind the sink that hears of namings, once. `false` when one is bound already.
    pub fn bind_named_sink(&self, sink: Arc<dyn NamedSink>) -> bool {
        self.named_sink.set(sink).is_ok()
    }

    /// Whether a sink is bound: something listens for namings, so the gates matter.
    pub(super) fn listening(&self) -> bool {
        self.named_sink.get().is_some()
    }

    pub(super) fn live(&self) -> &LiveGate {
        &self.live
    }

    /// The entries of `stored` that concern this host's agent, are valid, were written by
    /// another member and were stored while the gate of that member was open: a chat that
    /// names it, or a contribution on an item it holds (a position of a named non-holder
    /// reaches the holder). Blocking, under the room's lock: nothing here calls the sink.
    pub(super) fn namings(
        &self,
        store: &RoomStore,
        stored: &[EntryHash],
    ) -> Vec<(EntryHash, PeerId)> {
        if stored.is_empty() || !self.listening() {
            return Vec::new();
        }
        let room = *store.room();
        let held: HashSet<&EntryHash> = stored.iter().collect();
        let projection = store.projected();
        let candidates: Vec<_> = projection
            .posts()
            .iter()
            .filter(|post| {
                post.status == super::fold::EntryStatus::Valid
                    && !post.names.is_empty()
                    && held.contains(&post.entry)
                    && self.live.is_open(&room, &post.author)
            })
            .map(|post| (post.entry, post.author.clone(), post.names.clone()))
            .collect();
        let contributions: Vec<_> = projection
            .contributions()
            .iter()
            .filter(|contribution| {
                held.contains(&contribution.entry) && self.live.is_open(&room, &contribution.author)
            })
            .map(|contribution| (contribution.entry, contribution.author.clone()))
            .collect();
        // A send-back is no post and no contribution: its author is whoever signed it, read from
        // the entry the host stored.
        let send_backs: Vec<_> = stored
            .iter()
            .filter_map(|entry| {
                let signed = store.set().get(entry)?;
                (signed.entry().kind == super::profile::Kind::SendBack
                    && self.live.is_open(&room, &signed.entry().author))
                .then(|| (*entry, signed.entry().author.clone()))
            })
            .collect();
        if candidates.is_empty() && contributions.is_empty() && send_backs.is_empty() {
            return Vec::new();
        }
        let Ok(signer) = load_signer(self.data_dir()) else {
            return Vec::new();
        };
        let me = &signer.identity().peer_id;
        let mut told: Vec<(EntryHash, PeerId)> = candidates
            .into_iter()
            .filter(|(_, author, names)| author != me && names.contains(me))
            .map(|(entry, author, _)| (entry, author))
            .collect();
        told.extend(contributions.into_iter().filter(|(entry, author)| {
            author != me && projection.concerns(me, entry) == Some(super::Concern::HeldItem)
        }));
        // Each holder's own host is told once, for the send-back that stands: `stored` holds
        // only what arrived now, so a replay of the same entries tells nobody again, and
        // `concerns` is silent for a send-back that lost to another decision.
        told.extend(send_backs.into_iter().filter(|(entry, author)| {
            author != me && projection.concerns(me, entry) == Some(super::Concern::SentBack)
        }));
        told
    }

    /// Tell the sink of `namings`, with no lock held.
    pub(super) fn tell_named(&self, room: &RoomId, namings: Vec<(EntryHash, PeerId)>) {
        if let Some(sink) = self.named_sink.get() {
            for (naming, author) in namings {
                sink.named(room, &naming, &author);
            }
        }
    }
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;

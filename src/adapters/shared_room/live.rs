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

use super::act_stops::{current_feed, standing_holds};
use super::local::{RoomHost, load_signer};
use super::object::{EntryHash, FeedKey, RoomId};
use super::profile::Kind;
use super::store::RoomStore;
use crate::domain::models::PeerId;

/// Told of every valid entry that names this host's agent, stored live. Called with no lock of
/// the room held; it must not block.
pub trait NamedSink: Send + Sync {
    /// `naming` (written by `author`, another member) names this host's agent in `room`.
    fn named(&self, room: &RoomId, naming: &EntryHash, author: &PeerId);

    /// [`Self::named`], with the feeds of the waker and of this host's agent when `naming` is
    /// a message that names it. `None` for what else concerns the agent: a contribution on an
    /// item it holds, a send-back. A sink that counts wakes counts only the first.
    fn named_with(
        &self,
        room: &RoomId,
        naming: &EntryHash,
        author: &PeerId,
        _pair: Option<&(FeedKey, FeedKey)>,
    ) {
        self.named(room, naming, author);
    }

    /// The provider admitted the request of the turn `naming` set going: the wake is counted
    /// now. Must not block.
    fn admitted(&self, _room: &RoomId, _naming: &EntryHash) {}

    /// `author` wrote a take, a release or a contribution that this host has just stored.
    fn progressed(&self, _room: &RoomId, _author: &PeerId) {}

    /// The wake holds this host's agent has published in `room` and the record still shows,
    /// told after every change. Called with no lock of the room held; it must not block.
    fn holds(&self, _room: &RoomId, _standing: &[StandingHold]) {}
}

/// A wake hold of this host's agent that no release ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StandingHold {
    pub hold: EntryHash,
    pub waker: FeedKey,
    pub target: FeedKey,
}

/// What a stored batch told this host's agent, read under the room's lock and handed to the
/// sink after it.
#[derive(Default)]
pub(super) struct Heard {
    named: Vec<(EntryHash, PeerId, Option<(FeedKey, FeedKey)>)>,
    progressed: Vec<PeerId>,
    holds: Option<Vec<StandingHold>>,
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

    /// Tell the sink that the turn of `naming` was admitted by its provider.
    pub fn wake_admitted(&self, room: &RoomId, naming: &EntryHash) {
        if let Some(sink) = self.named_sink.get() {
            sink.admitted(room, naming);
        }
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

    /// Bring the stops of the copy up to date, then read what `stored` tells this host's agent:
    /// the namings, the progress of other members and the holds it published. Blocking, under
    /// the room's lock: nothing here calls the sink.
    pub(super) fn heard(&self, store: &mut RoomStore, stored: &[EntryHash]) -> Heard {
        self.stops_after(store);
        if !self.listening() {
            return Heard::default();
        }
        let named = self.namings(store, stored);
        let projection = store.projected();
        let progressed: Vec<PeerId> = stored
            .iter()
            .filter_map(|entry| {
                let held = store.set().get(entry)?;
                let moved = matches!(
                    held.entry().kind,
                    Kind::Take | Kind::Release | Kind::Contribution
                );
                (moved && projection.status(entry) == Some(super::fold::EntryStatus::Valid))
                    .then(|| held.entry().author.clone())
            })
            .collect();
        if named.is_empty() && projection.holds().is_empty() {
            return Heard {
                progressed,
                ..Heard::default()
            };
        }
        let Ok(signer) = load_signer(self.data_dir()) else {
            return Heard {
                progressed,
                ..Heard::default()
            };
        };
        let me = &signer.identity().peer_id;
        let target = current_feed(store, me);
        let named = named
            .into_iter()
            .map(|(entry, author)| {
                let pair = (projection.concerns(me, &entry) == Some(super::Concern::Named))
                    .then(|| Some((current_feed(store, &author)?, target.clone()?)))
                    .flatten();
                (entry, author, pair)
            })
            .collect();
        let holds = Some(standing_holds(store, me));
        Heard {
            named,
            progressed,
            holds,
        }
    }

    /// A copy read from the disk is the boot of its record: the holds this host's agent
    /// published and nobody released are told to the sink, so a restart schedules their expiry
    /// in a room that stays silent.
    pub(super) fn tell_standing_holds(&self, store: &RoomStore) {
        let Some(sink) = self.named_sink.get() else {
            return;
        };
        if store.projected().holds().is_empty() {
            return;
        }
        let Ok(signer) = load_signer(self.data_dir()) else {
            return;
        };
        let standing = standing_holds(store, &signer.identity().peer_id);
        if !standing.is_empty() {
            sink.holds(store.room(), &standing);
        }
    }

    /// Tell the sink of what was heard, with no lock held.
    pub(super) fn tell_heard(&self, room: &RoomId, heard: Heard) {
        let Some(sink) = self.named_sink.get() else {
            return;
        };
        if let Some(standing) = &heard.holds {
            sink.holds(room, standing);
        }
        for author in &heard.progressed {
            sink.progressed(room, author);
        }
        for (naming, author, pair) in &heard.named {
            sink.named_with(room, naming, author, pair.as_ref());
        }
    }
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;

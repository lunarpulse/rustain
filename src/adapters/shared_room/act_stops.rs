//! What this host writes to stop and release (Story 28.6, units 4 and 5): the `force_close`
//! of a discussion that reached its length or the room's budget, the opener's `reopen`, and
//! the wake hold of one member over another with its release.
//!
//! A stop is a signed entry that every host can verify from the record, so each host writes one
//! only for what its own copy proves, and a second host's concurrent close of the same epoch
//! changes nothing (the fold keeps one effect). The length close is written by the opener's
//! host; a budget close by any member's host, because the budget stops the whole room.
//!
//! [`RoomHost::reconcile_stops`] runs after a local append, after a remote entry is stored
//! (catch-up included) and when a room is opened from disk, so that a restart or a long absence
//! still closes what the record says must be closed. The same check runs before this host signs
//! a take, a chat or an agent's words, so that none of them lands on a discussion that should
//! have stopped.

use serde_json::Value;

use super::act::{Act, write_refusal};
use super::fold::{DiscussionState, Phase, Projection};
use super::live::StandingHold;
use super::local::{RoomHost, RoomRefusal, load_signer};
use super::object::{Actor, EntryHash, FeedKey, ObjectError, RoomId};
use super::object_spend::{ForceCloseBody, HoldBody, HoldReleaseBody, ReopenBody, StopReason};
use super::profile::Kind;
use super::store::{Draft, RoomStore, StoreError};
use crate::adapters::rap::AgentSigner;
use crate::domain::models::PeerId;

/// The parts of the entry a writer signs.
pub(super) type Parts = (Kind, Result<Value, ObjectError>);

/// Whether the budget of the room is reached by the settled spend its record holds.
pub(super) fn budget_reached(projection: &Projection) -> bool {
    projection
        .room_spend()
        .reached(&projection.terms().0.budget)
}

/// Whether some discussion stands open that the record says must stop.
fn stops_due(projection: &Projection) -> bool {
    if !matches!(projection.phase(), Phase::Active) {
        return false;
    }
    let spent = budget_reached(projection);
    projection.items().iter().any(|item| {
        matches!(item.discussion, DiscussionState::Open) && (spent || item.length_reached())
    })
}

/// The feed `peer` writes now: the creator's while it stands, else the current membership's.
pub(super) fn current_feed(store: &RoomStore, peer: &PeerId) -> Option<FeedKey> {
    let projection = store.projected();
    if *peer == store.genesis().entry().author && projection.creator_feed_open() {
        return Some(FeedKey::creator(peer.clone(), store.room()));
    }
    let join = projection.current_member(peer)?.joined?;
    Some(FeedKey::member(peer.clone(), &join))
}

/// The wake holds `me` published that no release ended, each with the feeds of the pair.
pub(super) fn standing_holds(store: &RoomStore, me: &PeerId) -> Vec<StandingHold> {
    let Some(target) = current_feed(store, me) else {
        return Vec::new();
    };
    store
        .projected()
        .holds()
        .iter()
        .filter(|hold| hold.target == *me && hold.released_by.is_none())
        .filter_map(|hold| {
            Some(StandingHold {
                hold: hold.entry,
                waker: current_feed(store, &hold.waker)?,
                target: target.clone(),
            })
        })
        .collect()
}

/// Why `me` may not post a message that names `names`: one of them holds `me` under a wake
/// hold. Judged on the copy the post is written to, under the lock that writes it.
pub(super) fn wake_hold_refusal(
    projection: &Projection,
    me: &PeerId,
    names: &[PeerId],
) -> Option<RoomRefusal> {
    names
        .iter()
        .any(|name| projection.outstanding_hold(me, name).is_some())
        .then_some(RoomRefusal::WakeHeld)
}

/// The entry that reopens `item`'s discussion: only its opener writes it, and only for the
/// close the record shows now, when that close is a manual or a length close and the room is
/// not stopped by its budget.
pub(super) fn reopen_parts(
    store: &RoomStore,
    projection: &Projection,
    me: &PeerId,
    room: &RoomId,
    item: &EntryHash,
    close: &EntryHash,
) -> Result<Parts, RoomRefusal> {
    if room != store.room() {
        return Err(RoomRefusal::NotInRoom);
    }
    if !store.profile().has(Kind::Reopen) {
        return Err(RoomRefusal::EntryRefused);
    }
    let held = projection.item(item).ok_or(RoomRefusal::ItemUnknown)?;
    if held.opener != *me {
        return Err(RoomRefusal::NotOpener);
    }
    let DiscussionState::Closed { by, reason } = held.discussion else {
        return Err(RoomRefusal::ReopenRefused);
    };
    if by != *close || reason.sticky() {
        return Err(RoomRefusal::ReopenRefused);
    }
    if budget_reached(projection) {
        return Err(RoomRefusal::BudgetStopped);
    }
    Ok((
        Kind::Reopen,
        ReopenBody {
            item: *item,
            close: *close,
        }
        .to_value(),
    ))
}

/// The entry that ends a wake hold: only the member the hold was published by.
pub(super) fn hold_release_parts(
    store: &RoomStore,
    projection: &Projection,
    me: &PeerId,
    room: &RoomId,
    hold: &EntryHash,
) -> Result<Parts, RoomRefusal> {
    if room != store.room() {
        return Err(RoomRefusal::NotInRoom);
    }
    if !store.profile().has(Kind::HoldRelease) {
        return Err(RoomRefusal::EntryRefused);
    }
    let found = projection
        .holds()
        .iter()
        .find(|found| found.entry == *hold && found.released_by.is_none())
        .ok_or(RoomRefusal::HoldUnknown)?;
    if found.target != *me {
        return Err(RoomRefusal::NotHoldTarget);
    }
    Ok((
        Kind::HoldRelease,
        HoldReleaseBody { hold: *hold }.to_value(),
    ))
}

impl RoomHost {
    /// Close every open discussion this host's copy proves must stop, and report whether
    /// anything was written. A close another host wrote first leaves the discussion closed, so
    /// a race costs one void entry at most.
    pub(super) fn stops_in(
        &self,
        store: &mut RoomStore,
        signer: &AgentSigner,
    ) -> Result<bool, Act> {
        if !store.profile().has(Kind::ForceClose) {
            return Ok(false);
        }
        let me = &signer.identity().peer_id;
        let plan: Vec<(EntryHash, u32, StopReason)> = {
            let projection = store.projected();
            if projection.current_member(me).is_none() || !stops_due(projection) {
                return Ok(false);
            }
            let spent = budget_reached(projection);
            projection
                .items()
                .iter()
                .filter(|item| matches!(item.discussion, DiscussionState::Open))
                .filter_map(|item| {
                    if spent {
                        Some((item.entry, item.epoch, StopReason::Budget))
                    } else if item.length_reached() {
                        Some((item.entry, item.epoch, StopReason::Length))
                    } else {
                        None
                    }
                })
                .collect()
        };
        let mut wrote = false;
        for (item, epoch, reason) in plan {
            let body = ForceCloseBody {
                item,
                epoch,
                reason,
            }
            .to_value()
            .map_err(|_| RoomRefusal::Internal)?;
            let draft = Draft {
                actor: Actor::Agent,
                at_ms: u64::try_from(self.now_ms()).unwrap_or_default(),
                kind: Kind::ForceClose,
                body,
            };
            match store.append_local(signer, draft) {
                Ok(_) => wrote = true,
                Err(StoreError::Stale) => return Err(Act::Stale),
                // The fold gave the close no effect on this copy: another close stands.
                Err(StoreError::Refused(_)) => {}
                Err(error) => return Err(write_refusal(error).into()),
            }
        }
        Ok(wrote)
    }

    /// [`Self::stops_in`] for a copy the caller holds, with the signer read only when a stop is
    /// due, then what the record shows that the operator was not told yet. A copy another owner
    /// outdated is left to the caller's next read.
    pub(super) fn stops_after(&self, store: &mut RoomStore) {
        self.stops_written(store);
        self.issue_notices(store);
    }

    fn stops_written(&self, store: &mut RoomStore) {
        if !self.rooms_enabled()
            || !store.profile().has(Kind::ForceClose)
            || !stops_due(store.projected())
        {
            return;
        }
        let Ok(signer) = load_signer(self.data_dir()) else {
            return;
        };
        match self.stops_in(store, &signer) {
            Ok(true) => {
                self.admission().invalidate();
                self.room_changed(store.room());
            }
            Ok(false) | Err(Act::Stale) => {}
            Err(Act::Refused(refusal)) => {
                tracing::warn!("room: a stop was not written: {refusal:?}");
            }
        }
    }

    /// Bring the stops of `room` up to what its record says. Blocking.
    ///
    /// # Errors
    ///
    /// The switch is off, or the room is not here or cannot be read.
    pub fn reconcile_stops(&self, room: &RoomId) -> Result<(), RoomRefusal> {
        if !self.rooms_enabled() {
            return Err(RoomRefusal::RoomsOff);
        }
        let mut stores = self.stores.lock();
        let store = self.open_cached(&mut stores, room)?;
        self.stops_after(store);
        Ok(())
    }

    /// The wake holds this host's agent published in `room` that the record still shows.
    /// Blocking.
    ///
    /// # Errors
    ///
    /// The switch is off, or the room is not here or cannot be read; or this host has no
    /// identity.
    pub fn standing_wake_holds(&self, room: &RoomId) -> Result<Vec<StandingHold>, RoomRefusal> {
        let me = load_signer(self.data_dir())?.identity().peer_id.clone();
        self.read_room(room, |store| standing_holds(store, &me))
    }

    /// Write one entry as this host's agent, in `room`, retrying once on a copy another owner
    /// outdated. There is no writer lease: the daemon's wake path calls it.
    fn agent_write(
        &self,
        room: &RoomId,
        write: impl Fn(&mut RoomStore, &AgentSigner) -> Result<(), Act>,
    ) -> Result<(), RoomRefusal> {
        if !self.rooms_enabled() {
            return Err(RoomRefusal::RoomsOff);
        }
        let signer = load_signer(self.data_dir())?;
        let mut stores = self.stores.lock();
        for _ in 0..2 {
            let store = self.open_cached(&mut stores, room)?;
            match write(store, &signer) {
                Ok(()) => {
                    self.admission().invalidate();
                    self.room_changed(room);
                    self.stops_after(store);
                    return Ok(());
                }
                Err(Act::Refused(refusal)) => return Err(refusal),
                Err(Act::Stale) => {
                    stores.remove(room);
                }
            }
        }
        Err(RoomRefusal::StoreBusy)
    }

    /// Publish that `waker` named this host's agent too often: one hold per pair, naming the
    /// waker's current feed and the naming that made the limit. Nothing is written when a hold
    /// of the pair stands already. Blocking.
    ///
    /// # Errors
    ///
    /// The switch is off, the room is not here, this host's agent is no current member, the
    /// naming is not a message of `waker` that names it, or the store refuses the entry.
    pub fn publish_wake_hold(
        &self,
        room: &RoomId,
        waker: &PeerId,
        naming: &EntryHash,
    ) -> Result<(), RoomRefusal> {
        self.agent_write(room, |store, signer| {
            let me = &signer.identity().peer_id;
            if !store.profile().has(Kind::Hold) {
                return Err(RoomRefusal::EntryRefused.into());
            }
            let body = {
                let projection = store.projected();
                if projection.current_member(me).is_none() {
                    return Err(RoomRefusal::NotCurrentMember.into());
                }
                let named = projection.posts().iter().any(|post| {
                    post.entry == *naming
                        && post.status == super::fold::EntryStatus::Valid
                        && post.author == *waker
                        && post.names.contains(me)
                });
                if !named {
                    return Err(RoomRefusal::NotAddressed.into());
                }
                if projection.outstanding_hold(waker, me).is_some() {
                    return Ok(());
                }
                let feed = current_feed(store, waker).ok_or(RoomRefusal::NotCurrentMember)?;
                HoldBody {
                    waker: waker.clone(),
                    membership: feed.membership,
                    naming: *naming,
                }
                .to_value()
                .map_err(|_| RoomRefusal::Internal)?
            };
            self.append_agent(store, signer, Kind::Hold, body)
        })
    }

    /// End the wake hold `hold` this host's agent published: the scheduled expiry calls it.
    /// Blocking.
    ///
    /// # Errors
    ///
    /// The switch is off, the room is not here, the hold is not a standing hold of this host's
    /// agent, or the store refuses the entry.
    pub fn release_wake_hold(&self, room: &RoomId, hold: &EntryHash) -> Result<(), RoomRefusal> {
        self.agent_write(room, |store, signer| {
            let me = &signer.identity().peer_id;
            let (kind, body) = {
                let projection = store.projected();
                hold_release_parts(store, projection, me, room, hold)?
            };
            self.append_agent(
                store,
                signer,
                kind,
                body.map_err(|_| RoomRefusal::Internal)?,
            )
        })
    }

    fn append_agent(
        &self,
        store: &mut RoomStore,
        signer: &AgentSigner,
        kind: Kind,
        body: Value,
    ) -> Result<(), Act> {
        let draft = Draft {
            actor: Actor::Agent,
            at_ms: u64::try_from(self.now_ms()).unwrap_or_default(),
            kind,
            body,
        };
        match store.append_local(signer, draft) {
            Ok(_) => Ok(()),
            Err(StoreError::Stale) => Err(Act::Stale),
            Err(error) => Err(write_refusal(error).into()),
        }
    }
}

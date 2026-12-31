//! What the approval fallback reads of this host's copy of a room, and the three entries it
//! writes (Story 28.5, F3 and F5): `approval_wait`, `approval_clear` and `fallback_applied`.
//!
//! Every judgment here is made on a fresh read of the room under the host's store lock, the way
//! admission judges a frame, so a removal, a succession or a permission change refuses the very
//! next question. The entries are written to this host's own feed by its agent identity; the
//! fold judges them again on every host. A written entry carries no call text.

use std::time::Instant;

use super::fold::EntryStatus;
use super::local::{RoomHost, RoomRefusal, load_signer, refusal_of};
use super::object::{Actor, EntryHash, RoomId, SuccessionBody, VerifiedEntry};
use super::object_approval::{
    ApprovalClearBody, ApprovalWaitBody, FallbackAppliedBody, FallbackOutcome, WaitClass,
};
use super::profile::Kind;
use super::store::Draft;
use super::wire::FallbackRefusal;
use crate::domain::models::PeerId;

/// One of this host's own published waits that the fold still shows open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenWait {
    pub wait: EntryHash,
    pub id: String,
    pub class: WaitClass,
}

impl RoomHost {
    /// The room `session` is bound to.
    ///
    /// # Errors
    ///
    /// Rooms are off, the session is bound to no room, or the room cannot be read.
    pub fn approval_room_of(&self, session: &str) -> Result<RoomId, RoomRefusal> {
        if !self.rooms_enabled() {
            return Err(RoomRefusal::RoomsOff);
        }
        let stores = self.stores.lock();
        self.room_of(&stores, session)
    }

    /// This host's own peer identity.
    ///
    /// # Errors
    ///
    /// The identity key cannot be read.
    pub fn approval_me(&self) -> Result<PeerId, RoomRefusal> {
        Ok(load_signer(self.data_dir())?.identity().peer_id.clone())
    }

    /// The room's current creator and protocol version, on a fresh read.
    ///
    /// # Errors
    ///
    /// Rooms are off or the room cannot be read.
    pub fn approval_creator(&self, room: &RoomId) -> Result<(PeerId, u16), RoomRefusal> {
        self.read_room(room, |store| {
            let projection = store.projected();
            (projection.creator().clone(), projection.version())
        })
    }

    /// Whether `asker` may ask this host about a wait now: the room is profile 7 or later, both
    /// hosts are current members, `asker` is the room's current creator, this member's operator
    /// has turned the fallback on both here and in the record, and this host has itself seen
    /// every holder waiting for the whole threshold ending at `now`. The first failing
    /// condition is the one named.
    ///
    /// # Errors
    ///
    /// The refusal that applies.
    pub fn approval_standing(
        &self,
        room: &RoomId,
        asker: &PeerId,
        now: Instant,
    ) -> Result<(), FallbackRefusal> {
        let me = self
            .approval_me()
            .map_err(|_| FallbackRefusal::Unavailable)?;
        self.read_room(room, |store| {
            let projection = store.projected();
            if !super::wire::approvals_known(projection.version())
                || projection.current_member(&me).is_none()
                || projection.current_member(asker).is_none()
            {
                return Err(FallbackRefusal::NotMember);
            }
            if projection.creator() != asker {
                return Err(FallbackRefusal::NotCreator);
            }
            if !(projection.fallback_allowed(&me) && store.fallback_local()) {
                return Err(FallbackRefusal::PermissionOff);
            }
            if !store.deadlock_eligible_at(now) {
                return Err(FallbackRefusal::TooSoon);
            }
            Ok(())
        })
        .map_err(|_| FallbackRefusal::Unavailable)?
    }

    /// The waits this host published in `room` that no `approval_clear` has closed.
    ///
    /// # Errors
    ///
    /// Rooms are off or the room cannot be read.
    pub fn approval_open_waits(&self, room: &RoomId) -> Result<Vec<OpenWait>, RoomRefusal> {
        let me = self.approval_me()?;
        self.read_room(room, |store| {
            store
                .projected()
                .approval_waits()
                .iter()
                .filter(|wait| wait.owner == me && !wait.cleared)
                .map(|wait| OpenWait {
                    wait: wait.entry,
                    id: wait.id.clone(),
                    class: wait.class,
                })
                .collect()
        })
    }

    /// The host that published `wait`, if the room holds such a wait: the one to ask.
    ///
    /// # Errors
    ///
    /// Rooms are off or the room cannot be read.
    pub fn approval_wait_owner(
        &self,
        room: &RoomId,
        wait: &EntryHash,
    ) -> Result<Option<PeerId>, RoomRefusal> {
        self.read_room(room, |store| {
            store
                .projected()
                .approval_waits()
                .iter()
                .find(|found| found.entry == *wait && !found.cleared)
                .map(|found| found.owner.clone())
        })
    }

    /// The entry that shows `creator` holds the creator's authority in this host's record now:
    /// the latest valid `succession` naming it, or the genesis for the founder. A `fallback_applied`
    /// written later carries it, so the authority it was accepted under is the one judged.
    ///
    /// # Errors
    ///
    /// Rooms are off or the room cannot be read.
    pub fn approval_authority_of(
        &self,
        room: &RoomId,
        creator: &PeerId,
    ) -> Result<Option<EntryHash>, RoomRefusal> {
        self.read_room(room, |store| {
            let projection = store.projected();
            let installed = store
                .set()
                .iter()
                .filter(|entry| entry.entry().kind == Kind::Succession)
                .filter(|entry| projection.status(&entry.hash()) == Some(EntryStatus::Valid))
                .filter(|entry| {
                    SuccessionBody::from_value(&entry.entry().body)
                        .is_ok_and(|body| body.successor == *creator)
                })
                .max_by_key(|entry| (entry.entry().at_ms, entry.hash()))
                .map(VerifiedEntry::hash);
            installed.or_else(|| {
                (store.genesis().entry().author == *creator).then(|| store.genesis().hash())
            })
        })
    }

    /// Whether this host's own `fallback_applied` for `wait` already stands in the record.
    ///
    /// # Errors
    ///
    /// Rooms are off or the room cannot be read.
    pub fn approval_applied_recorded(
        &self,
        room: &RoomId,
        wait: &EntryHash,
    ) -> Result<bool, RoomRefusal> {
        self.read_room(room, |store| {
            store
                .projected()
                .approval_waits()
                .iter()
                .any(|found| found.entry == *wait && found.applied.is_some())
        })
    }

    /// Whether the wait is closed in the record already.
    ///
    /// # Errors
    ///
    /// Rooms are off or the room cannot be read.
    pub fn approval_clear_recorded(
        &self,
        room: &RoomId,
        wait: &EntryHash,
    ) -> Result<bool, RoomRefusal> {
        self.read_room(room, |store| {
            store
                .projected()
                .approval_waits()
                .iter()
                .any(|found| found.entry == *wait && found.cleared)
        })
    }

    /// Publish one wait of this host's agent: its request ID and class, never the call.
    ///
    /// # Errors
    ///
    /// The room refuses the entry, or cannot be written.
    pub fn approval_publish_wait(
        &self,
        room: &RoomId,
        id: &str,
        class: WaitClass,
    ) -> Result<EntryHash, RoomRefusal> {
        let body = ApprovalWaitBody {
            id: id.to_owned(),
            class,
        }
        .to_value()
        .map_err(|_| RoomRefusal::EntryRefused)?;
        self.approval_append(room, Kind::ApprovalWait, body)
    }

    /// Publish that `wait` is over, however it ended.
    ///
    /// # Errors
    ///
    /// The room refuses the entry, or cannot be written.
    pub fn approval_publish_clear(
        &self,
        room: &RoomId,
        wait: EntryHash,
    ) -> Result<EntryHash, RoomRefusal> {
        let body = ApprovalClearBody { wait }
            .to_value()
            .map_err(|_| RoomRefusal::EntryRefused)?;
        self.approval_append(room, Kind::ApprovalClear, body)
    }

    /// Publish that this host accepted `creator`'s answer to `wait`. It says the host accepted
    /// the answer, not that the tool succeeded.
    ///
    /// # Errors
    ///
    /// The room refuses the entry, or cannot be written.
    pub fn approval_publish_applied(
        &self,
        room: &RoomId,
        wait: EntryHash,
        creator: PeerId,
        outcome: FallbackOutcome,
        authority: Option<EntryHash>,
    ) -> Result<EntryHash, RoomRefusal> {
        let body = FallbackAppliedBody {
            wait,
            creator,
            outcome,
            authority,
        }
        .to_value()
        .map_err(|_| RoomRefusal::EntryRefused)?;
        self.approval_append(room, Kind::FallbackApplied, body)
    }

    pub(super) fn approval_append(
        &self,
        room: &RoomId,
        kind: Kind,
        body: serde_json::Value,
    ) -> Result<EntryHash, RoomRefusal> {
        if !self.rooms_enabled() {
            return Err(RoomRefusal::RoomsOff);
        }
        let signer = load_signer(self.data_dir())?;
        let at_ms = u64::try_from(self.now_ms()).unwrap_or_default();
        let hash = self
            .with_room_mut(room, |store| {
                store
                    .append_local(
                        &signer,
                        Draft {
                            actor: Actor::Agent,
                            at_ms,
                            kind,
                            body: body.clone(),
                        },
                    )
                    .map(|entry| entry.hash())
            })
            .map_err(refusal_of)?;
        self.admission().invalidate();
        Ok(hash)
    }
}

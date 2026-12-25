//! Who may send this host a room frame (AD-2803, Story 28.1, slice 4 unit B).
//!
//! Ingress verifies the envelope, the replay position and the frame's shape, then asks
//! [`RoomAuthority::authorize`] whether the signer may send this operation for this room. The
//! answer is judged on **fresh state for every frame**: the room is opened and folded again, so a
//! removal, a leave or a rooms-off switch refuses the very next frame on a connection that is
//! already open. Nothing is cached between frames except a small hint that only decides whether an
//! unpaired endpoint may hold a room-scoped worker slot ([`RoomAuthority::may_open`]); the hint
//! never admits a frame.
//!
//! A permit names the room, the peer and what the peer is admitted for. It is not `Clone` and
//! [`RoomOps::handle`](super::RoomOps) takes it by value, so one frame uses it once.
//!
//! The refusal never tells a sender anything about the rooms this host holds: a room that does not
//! exist, a room the sender is not in and an invite that names someone else all answer
//! [`LinkRefusal::NotMember`].

use std::collections::HashSet;

use parking_lot::Mutex;

use super::fold::{MemberState, Projection};
use super::invites::{InviteBook, ReceivedState};
use super::local::{RoomHost, RoomRefusal};
use super::object::{EntryHash, InviteBody, RoomId, verify_entry};
use super::profile::Kind;
use super::store::ROOMS_DIR;
use super::wire::{Invite, LinkRefusal, RoomOp, RoomRequest, VerifiedHop};
use crate::domain::models::PeerId;

/// How long the member hint is answered from as it is, however often it is asked.
const REFRESH_MS: i64 = 1_000;
/// The age at which even a hit is no longer trusted and the hint is rebuilt.
const MAX_AGE_MS: i64 = 30_000;

/// What one frame is admitted for. Made by [`RoomAuthority::authorize`]; used once.
#[derive(Debug)]
pub struct RoomPermit {
    pub room: RoomId,
    pub peer: PeerId,
    pub scope: PermitScope,
}

/// The standing behind a [`RoomPermit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermitScope {
    /// The peer is a current member of the room and so is this host.
    Member,
    /// A paired peer, admitted for the one named invite and nothing else in the room.
    Bootstrap(EntryHash),
}

/// The host's judgment of a room frame.
pub trait RoomAuthority: Send + Sync {
    /// The live switch: whether rooms are on right now.
    fn enabled(&self) -> bool;

    /// Whether an endpoint that is not paired may hold a room-scoped worker slot. Cheap: it is
    /// answered from a hint that is rebuilt at most once per [`REFRESH_MS`], never from a disk
    /// walk per call. A `true` admits no frame.
    fn may_open(&self, endpoint: &PeerId) -> bool;

    /// Whether `hop`'s signer may send `request`, judged on this host's state **now**.
    ///
    /// # Errors
    ///
    /// The class of refusal the sender is told.
    fn authorize(
        &self,
        hop: &VerifiedHop,
        request: &RoomRequest,
    ) -> Result<RoomPermit, LinkRefusal>;
}

/// The peers that are current members of some room on this host, as of the last rebuild.
#[derive(Default)]
pub struct AdmissionCache {
    index: Mutex<Index>,
}

#[derive(Default)]
struct Index {
    generation: u64,
    built_ms: Option<i64>,
    peers: HashSet<PeerId>,
}

impl AdmissionCache {
    /// Whether `peer` was a current member at the last rebuild, rebuilding first when the hint
    /// is older than [`MAX_AGE_MS`], or older than [`REFRESH_MS`] and does not hold `peer`.
    ///
    /// The rebuild runs with no lock held: it reads rooms, and a writer that holds a room
    /// calls [`Self::invalidate`]. A change that lands while it runs leaves the hint stale, so
    /// the next question rebuilds it again.
    pub(super) fn contains(
        &self,
        peer: &PeerId,
        now_ms: i64,
        rebuild: impl FnOnce() -> HashSet<PeerId>,
    ) -> bool {
        let generation = {
            let index = self.index.lock();
            // `None` when never built, invalidated, or the clock went backwards.
            let age = index
                .built_ms
                .and_then(|built| now_ms.checked_sub(built))
                .filter(|age| *age >= 0);
            match age {
                Some(age) if age < REFRESH_MS => return index.peers.contains(peer),
                Some(age) if age < MAX_AGE_MS && index.peers.contains(peer) => return true,
                _ => {}
            }
            index.generation
        };
        let peers = rebuild();
        let found = peers.contains(peer);
        let mut index = self.index.lock();
        index.peers = peers;
        index.built_ms = (index.generation == generation).then_some(now_ms);
        found
    }

    /// Forget how old the hint is: the next question rebuilds it. Called after a local change
    /// of membership, so a member introduced a moment ago is not turned away for a second.
    pub(super) fn invalidate(&self) {
        let mut index = self.index.lock();
        index.generation = index.generation.wrapping_add(1);
        index.built_ms = None;
    }
}

impl RoomAuthority for RoomHost {
    fn enabled(&self) -> bool {
        self.rooms_enabled()
    }

    fn may_open(&self, endpoint: &PeerId) -> bool {
        self.rooms_enabled()
            && self
                .admission()
                .contains(endpoint, self.now_ms(), || current_members(self))
    }

    fn authorize(
        &self,
        hop: &VerifiedHop,
        request: &RoomRequest,
    ) -> Result<RoomPermit, LinkRefusal> {
        if !self.rooms_enabled() {
            return Err(LinkRefusal::RoomsOff);
        }
        let scope = judge(self, hop.signer(), request)?;
        Ok(RoomPermit {
            room: request.room,
            peer: hop.signer().clone(),
            scope,
        })
    }
}

/// Where the judgment reads a room from: the host's one open copy of it, as fresh as a reopen.
trait RoomSource {
    /// `read` on the projection of `room` as the files hold it now. The projection is folded
    /// once per change of the room, not once per frame.
    fn with_room<R>(
        &self,
        room: &RoomId,
        read: impl FnOnce(&Projection) -> R,
    ) -> Result<R, LinkRefusal>;

    /// The peer, the room and the state of the received invite `invite`, if this host holds it.
    fn held_invite(&self, invite: &EntryHash) -> Option<(PeerId, RoomId, ReceivedState)>;
}

impl RoomSource for RoomHost {
    fn with_room<R>(
        &self,
        room: &RoomId,
        read: impl FnOnce(&Projection) -> R,
    ) -> Result<R, LinkRefusal> {
        self.read_room(room, |store| read(store.projected()))
            .map_err(|refusal| match refusal {
                RoomRefusal::RoomsOff => LinkRefusal::RoomsOff,
                // Missing, unreadable and corrupt rooms answer alike: nothing is told.
                _ => LinkRefusal::NotMember,
            })
    }

    fn held_invite(&self, invite: &EntryHash) -> Option<(PeerId, RoomId, ReceivedState)> {
        let held = InviteBook::at(self.data_dir())
            .received_one(invite)
            .ok()??;
        Some((held.from, held.room, held.state))
    }
}

/// Every peer that is a current member of any room of `host`. A room that cannot be read
/// contributes nobody.
fn current_members(host: &RoomHost) -> HashSet<PeerId> {
    let mut peers = HashSet::new();
    let Ok(rooms) = std::fs::read_dir(host.data_dir().join(ROOMS_DIR)) else {
        return peers;
    };
    for entry in rooms.flatten() {
        let name = entry.file_name();
        let Some(room) = name.to_str().and_then(|name| RoomId::parse(name).ok()) else {
            continue;
        };
        let members = host.with_room(&room, |projection| {
            projection
                .members()
                .iter()
                .filter(|member| member.state == MemberState::Current)
                .map(|member| member.peer.clone())
                .collect::<Vec<_>>()
        });
        peers.extend(members.into_iter().flatten());
    }
    peers
}

/// What `sender` is admitted for with `request`, on the state `source` holds now.
fn judge(
    source: &impl RoomSource,
    sender: &PeerId,
    request: &RoomRequest,
) -> Result<PermitScope, LinkRefusal> {
    match &request.op {
        RoomOp::Heads { .. } | RoomOp::Pull(_) | RoomOp::Entries { .. } | RoomOp::Push { .. } => {
            member_scope(source, sender, request)
        }
        RoomOp::Invite(invite) => invite_scope(source, sender, request, invite),
        RoomOp::Answer { invite, .. } => answer_scope(source, sender, request, invite),
        // These two are judged against the invitee's own held invite: the inviter that sent
        // the invite may withdraw it, and may confirm or refuse an acceptance of it, and
        // only while the invite's own state still has a place for that.
        RoomOp::InviteVoid { invite, .. } => held_scope(source, sender, request, invite, |state| {
            state.is_open() || matches!(state, ReceivedState::Voided(_))
        }),
        RoomOp::JoinResult { invite, .. } => held_scope(source, sender, request, invite, |state| {
            !matches!(state, ReceivedState::Open | ReceivedState::Declined)
        }),
    }
}

/// A frame about an invite this host holds: the sender must be the peer that sent the invite,
/// the frame must name the invite's room, and the invite's state must allow the frame. A host
/// that holds no such invite answers as it answers for a room it is not in.
fn held_scope(
    source: &impl RoomSource,
    sender: &PeerId,
    request: &RoomRequest,
    invite: &EntryHash,
    allowed: impl FnOnce(&ReceivedState) -> bool,
) -> Result<PermitScope, LinkRefusal> {
    match source.held_invite(invite) {
        Some((from, room, state)) if from == *sender && room == request.room => {
            if allowed(&state) {
                Ok(PermitScope::Bootstrap(*invite))
            } else {
                Err(LinkRefusal::NotAuthorized)
            }
        }
        _ => Err(LinkRefusal::NotMember),
    }
}

/// A member-only operation: the sender and this host must both be current members.
fn member_scope(
    source: &impl RoomSource,
    sender: &PeerId,
    request: &RoomRequest,
) -> Result<PermitScope, LinkRefusal> {
    let (version, sender_in, host_in) = source.with_room(&request.room, |projection| {
        (
            projection.version(),
            projection.current_member(sender).is_some(),
            projection.current_member(&request.to).is_some(),
        )
    })?;
    if version != request.version {
        return Err(LinkRefusal::Malformed);
    }
    if !sender_in || !host_in {
        return Err(LinkRefusal::NotMember);
    }
    Ok(PermitScope::Member)
}

/// An invite sent to this host: the invite entry must be signed by the sender, belong to the
/// frame's room and name this host as the invitee; this host must not be in the room already.
fn invite_scope(
    source: &impl RoomSource,
    sender: &PeerId,
    request: &RoomRequest,
    invite: &Invite,
) -> Result<PermitScope, LinkRefusal> {
    let entry = verify_entry(invite.invite.as_bytes()).map_err(|_| LinkRefusal::Malformed)?;
    let signed = entry.entry();
    if signed.kind != Kind::Invite || signed.room != Some(request.room) {
        return Err(LinkRefusal::Malformed);
    }
    let body = InviteBody::from_value(&signed.body).map_err(|_| LinkRefusal::Malformed)?;
    if signed.author != *sender || body.invitee != request.to {
        return Err(LinkRefusal::NotMember);
    }
    let already_in = source
        .with_room(&request.room, |projection| {
            projection.current_member(&request.to).is_some()
        })
        .unwrap_or(false);
    if already_in {
        return Err(LinkRefusal::NotAuthorized);
    }
    Ok(PermitScope::Bootstrap(entry.hash()))
}

/// An answer to an invite this host sent: this host must be a member and the inviter, and the
/// sender the invitee the invite names. What the answer settles to is the join's to judge.
fn answer_scope(
    source: &impl RoomSource,
    sender: &PeerId,
    request: &RoomRequest,
    invite: &EntryHash,
) -> Result<PermitScope, LinkRefusal> {
    let allowed = source.with_room(&request.room, |projection| {
        projection.current_member(&request.to).is_some()
            && projection.invites().iter().any(|held| {
                held.entry == *invite && held.invitee == *sender && held.inviter == request.to
            })
    })?;
    if !allowed {
        return Err(LinkRefusal::NotMember);
    }
    Ok(PermitScope::Bootstrap(*invite))
}

#[cfg(test)]
#[path = "admission_tests.rs"]
mod tests;

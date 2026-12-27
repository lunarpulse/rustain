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

use super::evidence::verify_heads;
use super::fold::{MemberState, Projection};
use super::invites::{InviteBook, ReceivedState};
use super::local::{RoomHost, RoomRefusal};
use super::object::{EntryHash, FeedKey, InviteBody, RoomId, verify_entry};
use super::profile::{Kind, Profile};
use super::store::ROOMS_DIR;
use super::wire::{Invite, LinkRefusal, RoomOp, RoomRequest, VerifiedHop, bodies_known};
use crate::domain::models::PeerId;

/// How old the member hint may get before it is due for a rebuild.
const REFRESH_MS: i64 = 1_000;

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

    /// Whether an endpoint that is not paired is a current member of a room of this host, as the
    /// member hint last saw it. Never touches a disk and never waits: a hint that is not built
    /// yet answers `false`. A `true` admits no frame; it only lets the endpoint hold a
    /// room-scoped slot and have its room frames judged by [`Self::authorize`].
    fn may_open(&self, endpoint: &PeerId) -> bool;

    /// Whether the member hint is due for a rebuild. Cheap.
    fn members_stale(&self) -> bool {
        false
    }

    /// Rebuild the member hint if it is due. Blocking: reads rooms. The caller runs it off its
    /// dispatch loop and does not wait for it.
    fn refresh_members(&self) {}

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
    refreshing: bool,
    peers: HashSet<PeerId>,
}

impl Index {
    /// Due when never built, invalidated, older than [`REFRESH_MS`], or built on a clock that
    /// is ahead of this one.
    fn due(&self, now_ms: i64) -> bool {
        !self.refreshing
            && self
                .built_ms
                .and_then(|built| now_ms.checked_sub(built))
                .is_none_or(|age| !(0..REFRESH_MS).contains(&age))
    }
}

impl AdmissionCache {
    /// Whether `peer` was a current member at the last rebuild. Never waits for one.
    pub(super) fn knows(&self, peer: &PeerId) -> bool {
        self.index.lock().peers.contains(peer)
    }

    /// Whether [`Self::refresh`] would rebuild now.
    pub(super) fn stale(&self, now_ms: i64) -> bool {
        self.index.lock().due(now_ms)
    }

    /// Rebuild the hint if it is due and nobody is rebuilding it; `true` when it did.
    ///
    /// The rebuild runs with no lock held: it reads rooms, and a writer that holds a room
    /// calls [`Self::invalidate`]. A change that lands while it runs leaves the hint due, so
    /// the next call rebuilds it again.
    pub(super) fn refresh(&self, now_ms: i64, rebuild: impl FnOnce() -> HashSet<PeerId>) -> bool {
        let generation = {
            let mut index = self.index.lock();
            if !index.due(now_ms) {
                return false;
            }
            index.refreshing = true;
            index.generation
        };
        let peers = rebuild();
        let mut index = self.index.lock();
        index.peers = peers;
        index.built_ms = (index.generation == generation).then_some(now_ms);
        index.refreshing = false;
        true
    }

    /// Mark the hint due: the next refresh rebuilds it. Called after a local change of
    /// membership. The peers the hint holds stay until the rebuild replaces them.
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
        self.rooms_enabled() && self.admission().knows(endpoint)
    }

    fn members_stale(&self) -> bool {
        self.rooms_enabled() && self.admission().stale(self.now_ms())
    }

    fn refresh_members(&self) {
        if self.rooms_enabled() {
            self.admission()
                .refresh(self.now_ms(), || current_members(self));
        }
    }

    fn authorize(
        &self,
        hop: &VerifiedHop,
        request: &RoomRequest,
    ) -> Result<RoomPermit, LinkRefusal> {
        if !self.rooms_enabled() {
            return Err(LinkRefusal::RoomsOff);
        }
        let scope = match judge(self, hop.signer(), request) {
            Ok(scope) => scope,
            Err(LinkRefusal::NotMember) => {
                self.note_refused(hop.signer(), request);
                return Err(LinkRefusal::NotMember);
            }
            Err(other) => return Err(other),
        };
        Ok(RoomPermit {
            room: request.room,
            peer: hop.signer().clone(),
            scope,
        })
    }
}

impl RoomHost {
    /// A statement of a member this room's record shows removed, refused at the door: if it
    /// names a head of the member's own feed beyond what this copy holds of it, the member holds
    /// posts signed after or beside its removal, and the creator's screen says so. The entry is
    /// not stored and the answer is the one any stranger gets; only the removed members of this
    /// very room are looked at, one row each. Blocking.
    fn note_refused(&self, sender: &PeerId, request: &RoomRequest) {
        let RoomOp::Heads { statement } = &request.op else {
            return;
        };
        let Ok(heads) = verify_heads(statement.as_bytes()) else {
            return;
        };
        if heads.room() != &request.room || heads.attester() != sender {
            return;
        }
        let named = self
            .read_room(&request.room, |store| {
                let projection = store.projected();
                let member = projection
                    .members()
                    .iter()
                    .rev()
                    .find(|member| member.peer == *sender)
                    .filter(|member| matches!(member.state, MemberState::Removed { .. }))?;
                let head = heads
                    .refs()
                    .iter()
                    .find(|head| head.author == *sender && head.membership == member.membership)?;
                let key = FeedKey {
                    author: sender.clone(),
                    membership: member.membership,
                };
                let held = store.feed(&key).last().map(|entry| entry.entry().seq);
                held.is_none_or(|seq| head.seq > seq)
                    .then_some((head.entry, head.seq))
            })
            .ok()
            .flatten();
        if let Some((entry, seq)) = named {
            let mut refused = self.refused_posts.lock();
            let room = refused.entry(request.room).or_default();
            if room.get(sender).is_none_or(|(_, held)| seq > *held) {
                room.insert(sender.clone(), (entry, seq));
            }
        }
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
        // A body moves only between current members of a room whose profile has contributions;
        // in any other room the operation does not exist.
        RoomOp::Fetch { .. } | RoomOp::Body { .. } => {
            // Standing first, as everywhere: a stranger is told nothing of the room's profile.
            let scope = member_scope(source, sender, request)?;
            if !bodies_known(request.version) {
                return Err(LinkRefusal::Malformed);
            }
            Ok(scope)
        }
        // The fallback operations move only between current members of a profile-7 room; whether
        // the sender may ask or answer is the waiting host's own judgment at the effect.
        RoomOp::ApprovalDetail(_) | RoomOp::Fallback(_) => {
            let scope = member_scope(source, sender, request)?;
            if !super::wire::approvals_known(request.version) {
                return Err(LinkRefusal::Malformed);
            }
            Ok(scope)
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
        // A push is stored and judged, never served: a host whose own copy shows it removed from the
        // room still takes it from a current member, since that is how a removal a withdrawal
        // voided reaches the member it gives back. Nothing else is told or asked of it.
        let host_known = matches!(request.op, RoomOp::Push { .. })
            && Profile::for_genesis(projection.version())
                .is_ok_and(|profile| profile.has(Kind::CoopAppoint))
            && projection.members().iter().any(|member| {
                member.peer == request.to && matches!(member.state, MemberState::Removed { .. })
            });
        (
            projection.version(),
            projection.current_member(sender).is_some(),
            host_known || projection.current_member(&request.to).is_some(),
        )
    })?;
    // Standing first: a sender that is not a member is told nothing about the room's version.
    if !sender_in || !host_in {
        return Err(LinkRefusal::NotMember);
    }
    if version != request.version {
        return Err(LinkRefusal::Malformed);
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
    let (host_in, sender_in) = source
        .with_room(&request.room, |projection| {
            (
                projection.current_member(&request.to).is_some(),
                projection.current_member(sender).is_some(),
            )
        })
        .unwrap_or((false, false));
    // Only a member of the room is told anything about this host's place in it. And a member's
    // invite is taken even where this host's copy still shows it as a member: the copy may be
    // one that never received this host's removal, and refusing would leave the invitee with no
    // card while the invite is retried until it expires. The join judges the rest.
    if host_in && !sender_in {
        return Err(LinkRefusal::NotMember);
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

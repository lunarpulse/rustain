//! Sending one room frame to one member, and answering the frames a member sends (AD-2803,
//! AD-2805; Story 28.1, slice 4 unit C).
//!
//! # The route is the room's own
//!
//! A [`RoomRoute`] is a member's `PeerId`, its endpoint key and one relay, and only this module
//! can make one. It is handed to the transport with each frame ([`RoomTransport::send_room`])
//! and dropped with it: it is never installed in the pin list, the pairing journal, the saved
//! routes or the transport's own address table, so a key a room introduced gains no standing
//! outside the room.
//!
//! The relay comes from the member's pairing when a promoted pairing stands for it, else from
//! the record (the descriptor the member signed, or the invite that introduced it). The key
//! always comes from the record.
//!
//! # What a send needs
//!
//! The live switch, a route that is current when the frame is signed, and two current members:
//! this host's agent and the destination, judged on a fresh read of the room. The one
//! exception is a bootstrap frame (invite, void, join result) to a paired peer that is not a
//! member yet, and only for an invite this host's record names for that peer.
//!
//! # One attempt
//!
//! [`RoomLink::send`] makes one delivery attempt bounded by a wait; it never retries. The only
//! second transmission is the feed-position handshake every frame sender shares: a receiver
//! that expects another position says which, and the frame is signed again at that position,
//! once, within the same wait. A receiver's late answer, after the wait, is never read, so it
//! changes nothing. Retry timing belongs to the caller; [`Backoff`] is the schedule.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use parking_lot::Mutex;
use serde_json::Value;
use thiserror::Error;

use super::admission::{PermitScope, RoomPermit};
use super::fold::{Member, MemberState};
use super::invites::{InviteBook, InviteRefusal, ReceivedState};
use super::join::RoomJoin;
use super::local::{RoomHost, RoomRefusal};
use super::object::{EntryHash, FeedKey, InviteBody, RoomId, VerifiedEntry, verify_entry};
use super::profile::MAX_ENTRY_BYTES;
use super::store::RoomStore;
use super::sync::RoomSync;
use super::wire::{
    EncodeError, FeedWant, LinkRefusal, MAX_PAGE_BYTES, MAX_PAGE_OBJECTS, ObjectBytes, Pull,
    RoomOp, RoomReply, RoomRequest, encode_link,
};
use crate::adapters::rap::{AgentSigner, FeedLanes, entry_hash};
use crate::domain::clock::Clock;
use crate::domain::models::{
    AgentEnvelope, FeedPosition, FrameOutcome, FrameRefusal, FrameVerdict, PeerId,
};
use crate::domain::ports::PeerTransportError;

/// The longest a send waits for its answer.
pub const SEND_WAIT: Duration = Duration::from_secs(10);

/// The live rooms switch, read on every send.
pub type Switch = Arc<dyn Fn() -> bool + Send + Sync>;

/// Where one member is reached for one frame. Not `Clone`: it is made for a send and judged
/// again by that send.
#[derive(Debug, PartialEq, Eq)]
pub struct RoomRoute {
    peer: PeerId,
    key: [u8; 32],
    relay: String,
}

impl RoomRoute {
    /// A route to `peer`, whose endpoint key is `key`, through `relay`. `None` when the key
    /// is not the peer's or the relay is not one short line.
    fn new(peer: PeerId, key: [u8; 32], relay: String) -> Option<Self> {
        let line = !relay.is_empty() && relay.len() <= 256 && !relay.chars().any(char::is_control);
        (line && peer.matches_public_key(&key)).then_some(Self { peer, key, relay })
    }

    #[must_use]
    pub fn peer(&self) -> &PeerId {
        &self.peer
    }

    /// The member's endpoint key, which its `PeerId` is the hash of.
    #[must_use]
    pub fn public_key(&self) -> &[u8; 32] {
        &self.key
    }

    /// The canonical URL of the one relay this frame travels through.
    #[must_use]
    pub fn relay(&self) -> &str {
        &self.relay
    }
}

/// The transport as the room link uses it: one signed frame to one route.
///
/// The production implementation dials the route for this call only. Nothing it does may add
/// the route to any table the rest of the host reads.
#[async_trait]
pub trait RoomTransport: Send + Sync {
    async fn send_room(
        &self,
        route: &RoomRoute,
        envelope: AgentEnvelope<Value>,
    ) -> Result<FrameVerdict, PeerTransportError>;
}

/// The relay the promoted pairing with `peer` agreed, when one stands now.
pub trait PairedRoutes: Send + Sync {
    /// Reads files: called from a blocking worker.
    fn paired_relay(&self, peer: &PeerId) -> Option<String>;
}

/// What a route decision reads of a frame: where it goes and, for a bootstrap frame, the invite
/// it names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteAsk {
    pub room: RoomId,
    pub to: PeerId,
    /// The invite an invite, void, answer or join-result frame is about; `None` for any other
    /// frame.
    pub invite: Option<EntryHash>,
    /// The frame is the hand-over push: the one frame a member that left may still send, to
    /// hand over its `leave` (or the `succession` or `archive` that ended its membership), and
    /// the one a host may send a member it removed, to hand over the `remove`.
    pub handover: bool,
}

impl RouteAsk {
    fn of(request: &RoomRequest) -> Self {
        let invite = match &request.op {
            RoomOp::Invite(invite) => verify_entry(invite.invite.as_bytes())
                .ok()
                .map(|entry| entry.hash()),
            RoomOp::InviteVoid { invite, .. }
            | RoomOp::JoinResult { invite, .. }
            | RoomOp::Answer { invite, .. } => Some(*invite),
            _ => None,
        };
        Self {
            room: request.room,
            to: request.to.clone(),
            invite,
            handover: false,
        }
    }
}

/// Judges a frame against this host's copy of the room and finds where it goes.
pub trait RoomRoutes: Send + Sync {
    /// The route of `ask`, if this host may send it now. Blocking.
    ///
    /// # Errors
    ///
    /// Why it may not.
    fn route(&self, ask: &RouteAsk, local: &PeerId) -> Result<RoomRoute, SendError>;
}

/// Why no answer came back from a send. No variant carries received content.
#[derive(Debug, Error)]
pub enum SendError {
    #[error("shared rooms are off on this host")]
    RoomsOff,
    #[error("this host holds no such room")]
    UnknownRoom,
    #[error("this host's agent and the destination are not both current members")]
    NotMember,
    #[error("the destination has no route")]
    NoRoute,
    #[error("the route is not the destination's current route")]
    StaleRoute,
    #[error("the room could not be read")]
    StoreUnavailable,
    #[error("the frame could not be built: {0}")]
    Encode(#[from] EncodeError),
    #[error("the frame could not be sent: {0}")]
    Transport(PeerTransportError),
    #[error("no answer within the wait")]
    TimedOut,
    #[error("the frame was written but no readable answer came back")]
    Unanswered,
    #[error("the receiver refused the frame before it reached the room: {0:?}")]
    NotTaken(FrameRefusal),
    #[error("the receiver's answer was not a room answer")]
    BadAnswer,
    /// A page for this asker is being sent; this one replaced any older page waiting behind it.
    #[error("a page is already going to this member; this one waits behind it")]
    Coalesced,
    /// Too many members have a page going at once; this one was not sent.
    #[error("too many pages are going out at once")]
    Busy,
}

/// Pages of history that may be going out at once, over all askers.
pub const MAX_PAGES_IN_FLIGHT: usize = 16;

/// A claim on a keyed slot, released when the claimant is dropped, whether it finished or its
/// future was dropped half way (a timeout, a `select!`, an aborted task).
struct Claim<'a, K: std::hash::Hash + Eq, V> {
    map: &'a Mutex<HashMap<K, V>>,
    key: K,
    armed: bool,
}

impl<'a, K: std::hash::Hash + Eq, V> Claim<'a, K, V> {
    fn new(map: &'a Mutex<HashMap<K, V>>, key: K) -> Self {
        Self {
            map,
            key,
            armed: true,
        }
    }

    /// The claimant has released the slot itself, under the map's lock.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl<K: std::hash::Hash + Eq, V> Drop for Claim<'_, K, V> {
    fn drop(&mut self) {
        if self.armed {
            self.map.lock().remove(&self.key);
        }
    }
}

#[derive(Default)]
struct PageSlot {
    waiting: Option<RoomRequest>,
}

/// The retry schedule the caller of a send keeps: 1, 2, 4, … seconds, never above 60, back to
/// 1 after a success. Pure: it holds a count and no clock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Backoff {
    failures: u32,
}

impl Backoff {
    pub const FIRST: Duration = Duration::from_secs(1);
    pub const CEILING: Duration = Duration::from_secs(60);
    /// Failures after which the delay is at the ceiling.
    const DOUBLINGS: u32 = 6;

    #[must_use]
    pub const fn new() -> Self {
        Self { failures: 0 }
    }

    /// How long to wait before the next attempt.
    #[must_use]
    pub fn delay(&self) -> Duration {
        let factor = 1u64 << self.failures.min(Self::DOUBLINGS);
        Self::FIRST
            .saturating_mul(u32::try_from(factor).unwrap_or(u32::MAX))
            .min(Self::CEILING)
    }

    /// Record a failed attempt and return how long to wait before the next.
    pub fn failed(&mut self) -> Duration {
        let wait = self.delay();
        self.failures = self.failures.saturating_add(1);
        wait
    }

    /// Record a success: the next failure waits the first delay again.
    pub fn succeeded(&mut self) {
        self.failures = 0;
    }
}

/// What became of a head announcement.
#[derive(Debug)]
pub enum Announced {
    /// The statement was sent, and this was the answer.
    Sent(RoomReply),
    /// A send to this member is under way; this statement replaces any older one waiting and
    /// goes out when that send ends.
    Coalesced,
}

#[derive(Default)]
struct HeadSlot {
    in_flight: bool,
    waiting: Option<ObjectBytes>,
}

/// Sends room frames. One per daemon, built only when a peer transport exists.
pub struct RoomLink {
    signer: AgentSigner,
    local: PeerId,
    transport: Arc<dyn RoomTransport>,
    routes: Arc<dyn RoomRoutes>,
    enabled: Switch,
    clock: Arc<dyn Clock>,
    wait: Duration,
    /// The position each destination expects next in this host's frame feed, shared with every
    /// other sender of frames to the same peer.
    lanes: Arc<FeedLanes>,
    heads: Mutex<HashMap<(RoomId, PeerId), HeadSlot>>,
    /// The pages going out: one per (room, asker), at most `page_cap` over all of them.
    pages: Mutex<HashMap<(RoomId, PeerId), PageSlot>>,
    page_cap: usize,
}

impl RoomLink {
    #[must_use]
    pub fn new(
        signer: AgentSigner,
        transport: Arc<dyn RoomTransport>,
        routes: Arc<dyn RoomRoutes>,
        enabled: Switch,
        clock: Arc<dyn Clock>,
        wait: Duration,
    ) -> Self {
        Self {
            local: signer.identity().peer_id.clone(),
            signer,
            transport,
            routes,
            enabled,
            clock,
            wait,
            lanes: Arc::new(FeedLanes::default()),
            heads: Mutex::new(HashMap::new()),
            pages: Mutex::new(HashMap::new()),
            page_cap: MAX_PAGES_IN_FLIGHT,
        }
    }

    /// Sign against the feed positions every other sender of frames to the same peers uses,
    /// not against positions of this link's own: the receiver admits all of them in one chain.
    #[must_use]
    pub fn with_lanes(mut self, lanes: Arc<FeedLanes>) -> Self {
        self.lanes = lanes;
        self
    }

    #[cfg(test)]
    fn with_page_cap(mut self, cap: usize) -> Self {
        self.page_cap = cap;
        self
    }

    /// This host's agent key: the attester of its head statements.
    pub(super) fn signer(&self) -> &AgentSigner {
        &self.signer
    }

    /// The clock the send schedules read.
    pub(super) fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// The route `request` would travel, if this host may send it now.
    ///
    /// # Errors
    ///
    /// Rooms are off, or the room, the members or the route do not allow it.
    pub async fn route(&self, request: &RoomRequest) -> Result<RoomRoute, SendError> {
        self.route_as(request, false).await
    }

    /// The route of a hand-over: the push of the entry that ends this host's membership (its
    /// `leave`, `succession` or `archive`) or of the `remove` it wrote, which a host may send
    /// when it is no member, or to a member it removed.
    pub(super) async fn route_handover(
        &self,
        request: &RoomRequest,
    ) -> Result<RoomRoute, SendError> {
        self.route_as(request, matches!(request.op, RoomOp::Push { .. }))
            .await
    }

    async fn route_as(
        &self,
        request: &RoomRequest,
        handover: bool,
    ) -> Result<RoomRoute, SendError> {
        if !(self.enabled)() {
            return Err(SendError::RoomsOff);
        }
        let routes = Arc::clone(&self.routes);
        let local = self.local.clone();
        let mut ask = RouteAsk::of(request);
        ask.handover = handover;
        tokio::task::spawn_blocking(move || routes.route(&ask, &local))
            .await
            .map_err(|_| SendError::StoreUnavailable)?
    }

    /// Send `request` to the member `route` names: one attempt, bounded by the wait.
    ///
    /// Everything is judged again here: the switch, the room's members and the route. A
    /// route that is no longer current, or a member that left, sends nothing.
    ///
    /// # Errors
    ///
    /// See [`SendError`].
    pub async fn send(
        &self,
        route: &RoomRoute,
        request: RoomRequest,
    ) -> Result<RoomReply, SendError> {
        if request.to != route.peer {
            return Err(SendError::StaleRoute);
        }
        if matches!(request.op, RoomOp::Entries { .. }) {
            return self.send_page(route, request).await;
        }
        self.deliver(route, request, false).await
    }

    /// Send the push [`Self::route_handover`] routed.
    ///
    /// # Errors
    ///
    /// See [`SendError`].
    pub(super) async fn send_handover(
        &self,
        route: &RoomRoute,
        request: RoomRequest,
    ) -> Result<RoomReply, SendError> {
        if request.to != route.peer || !matches!(request.op, RoomOp::Push { .. }) {
            return Err(SendError::StaleRoute);
        }
        self.deliver(route, request, true).await
    }

    /// Send a page of history. At most one page goes to each (room, asker) at a time: a page
    /// that arrives while one is going replaces any older one waiting behind it, and goes out
    /// when that one ends, so an honest member's next page is never lost and a member that
    /// pulls faster than it reads costs two pages, not a queue. Over all askers at most
    /// `page_cap` pages are held.
    async fn send_page(
        &self,
        route: &RoomRoute,
        request: RoomRequest,
    ) -> Result<RoomReply, SendError> {
        let key = (request.room, request.to.clone());
        {
            let mut pages = self.pages.lock();
            if let Some(slot) = pages.get_mut(&key) {
                slot.waiting = Some(request);
                return Err(SendError::Coalesced);
            }
            if pages.len() >= self.page_cap {
                return Err(SendError::Busy);
            }
            pages.insert(key.clone(), PageSlot::default());
        }
        let mut claim = Claim::new(&self.pages, key.clone());
        let mut sent = self.deliver(route, request, false).await;
        loop {
            let next = {
                let mut pages = self.pages.lock();
                match pages.get_mut(&key).and_then(|slot| slot.waiting.take()) {
                    Some(next) if sent.is_ok() => next,
                    // Done, or failed: what waited is dropped with the failure.
                    _ => {
                        pages.remove(&key);
                        claim.disarm();
                        return sent;
                    }
                }
            };
            sent = match self.route(&next).await {
                Ok(route) => self.deliver(&route, next, false).await,
                Err(error) => Err(error),
            };
        }
    }

    /// One delivery attempt, judged afresh.
    async fn deliver(
        &self,
        route: &RoomRoute,
        request: RoomRequest,
        handover: bool,
    ) -> Result<RoomReply, SendError> {
        if self.route_as(&request, handover).await? != *route {
            return Err(SendError::StaleRoute);
        }
        let lane = self.lane(route.peer());
        let mut position = lane.lock().await;
        // The lane can be waited for; the switch may have turned off meanwhile.
        if !(self.enabled)() {
            return Err(SendError::RoomsOff);
        }
        match tokio::time::timeout(self.wait, self.exchange(route, &request, &mut position)).await {
            Ok(outcome) => outcome,
            Err(_) => Err(SendError::TimedOut),
        }
    }

    /// Announce this host's head statement to one member. A statement that arrives while one
    /// is going to the same member replaces any older one waiting: the member gets the
    /// newest, not each. A failure ends the call with the error and drops what waited; the
    /// caller signs its newest statement again when its schedule says so.
    ///
    /// # Errors
    ///
    /// See [`SendError`].
    pub async fn announce_heads(
        &self,
        room: RoomId,
        version: u16,
        to: &PeerId,
        statement: ObjectBytes,
    ) -> Result<Announced, SendError> {
        let key = (room, to.clone());
        {
            let mut slots = self.heads.lock();
            let slot = slots.entry(key.clone()).or_default();
            if slot.in_flight {
                slot.waiting = Some(statement);
                return Ok(Announced::Coalesced);
            }
            slot.in_flight = true;
        }
        let mut claim = Claim::new(&self.heads, key.clone());
        let mut statement = statement;
        let outcome = loop {
            let request = RoomRequest {
                version,
                room,
                to: to.clone(),
                op: RoomOp::Heads { statement },
            };
            let sent = match self.route(&request).await {
                Ok(route) => self.send(&route, request).await,
                Err(error) => Err(error),
            };
            let mut slots = self.heads.lock();
            let slot = slots.entry(key.clone()).or_default();
            match (sent, slot.waiting.take()) {
                (Ok(_), Some(newer)) => statement = newer,
                (sent, _) => {
                    slots.remove(&key);
                    claim.disarm();
                    break sent;
                }
            }
        };
        outcome.map(Announced::Sent)
    }

    fn lane(&self, peer: &PeerId) -> Arc<tokio::sync::Mutex<FeedPosition>> {
        self.lanes.lane(peer)
    }

    async fn exchange(
        &self,
        route: &RoomRoute,
        request: &RoomRequest,
        position: &mut FeedPosition,
    ) -> Result<RoomReply, SendError> {
        let mut guided = false;
        loop {
            let envelope = encode_link(&self.signer, request, position, self.clock.wall_now_ms())?;
            let sequence = envelope.header.sequence;
            let hash = entry_hash(&envelope.header).map_err(|e| SendError::Encode(e.into()))?;
            let verdict = self
                .transport
                .send_room(route, envelope)
                .await
                .map_err(SendError::Transport)?;
            match verdict.outcome() {
                FrameOutcome::Accepted => {
                    *position = FeedPosition::advanced(sequence, hash);
                    let answer = verdict.answer().ok_or(SendError::Unanswered)?;
                    return RoomReply::from_answer(answer).map_err(|_| SendError::BadAnswer);
                }
                FrameOutcome::Refused(FrameRefusal::FeedPositionMismatch) if !guided => {
                    let next = verdict
                        .guided_retry(position)
                        .ok_or(SendError::NotTaken(FrameRefusal::FeedPositionMismatch))?;
                    *position = next;
                    guided = true;
                }
                FrameOutcome::Refused(class) => return Err(SendError::NotTaken(class)),
                FrameOutcome::Unanswered => return Err(SendError::Unanswered),
            }
        }
    }
}

/// Finds a route from this host's copy of the room and the pairings.
pub struct StoreRoutes {
    host: Arc<RoomHost>,
    paired: Arc<dyn PairedRoutes>,
    /// The invites this host received: the only thing an invitee can route an answer by, since
    /// it holds no copy of the room before its join is confirmed.
    book: Option<Arc<InviteBook>>,
}

impl StoreRoutes {
    #[must_use]
    pub fn new(host: Arc<RoomHost>, paired: Arc<dyn PairedRoutes>) -> Self {
        Self {
            host,
            paired,
            book: None,
        }
    }

    /// Route an invitee's answer to the paired peer whose invite this host holds.
    #[must_use]
    pub fn with_book(mut self, book: Arc<InviteBook>) -> Self {
        self.book = Some(book);
        self
    }

    /// The route of an answer to an invite this host received and has not joined yet: the
    /// inviter's key from the invite entry it signed, the relay from the pairing. Nothing else
    /// is routable without a copy of the room.
    fn invitee_route(
        &self,
        ask: &RouteAsk,
        paired: Option<String>,
    ) -> Result<RoomRoute, SendError> {
        let book = self.book.as_ref().ok_or(SendError::UnknownRoom)?;
        let held = match ask.invite {
            Some(named) => book.received_one(&named).ok().flatten(),
            // A frame that names no invite: the one entry a host that never entered a room
            // owes the inviter, its `leave`.
            None => book.read().ok().and_then(|file| {
                file.received.into_iter().find(|held| {
                    held.room == ask.room
                        && held.from == ask.to
                        && held.leave.is_some()
                        && !held.leave_sent
                })
            }),
        }
        .ok_or(SendError::UnknownRoom)?;
        let answering = matches!(
            held.state,
            ReceivedState::Waiting
                | ReceivedState::Declined
                | ReceivedState::Withdrawn
                | ReceivedState::Refused(InviteRefusal::Expired)
        ) || (held.leave.is_some() && !held.leave_sent);
        if held.room != ask.room || held.from != ask.to || !answering {
            return Err(SendError::NotMember);
        }
        let entry = URL_SAFE_NO_PAD
            .decode(&held.invite)
            .ok()
            .and_then(|bytes| verify_entry(&bytes).ok())
            .ok_or(SendError::NoRoute)?;
        RoomRoute::new(
            ask.to.clone(),
            *entry.public_key(),
            paired.ok_or(SendError::NoRoute)?,
        )
        .ok_or(SendError::NoRoute)
    }
}

/// The endpoint key the invite entry `invite` introduced.
fn invited_key(store: &RoomStore, invite: &EntryHash) -> Option<([u8; 32], Option<String>)> {
    let entry = store.set().get(invite)?;
    let body = InviteBody::from_value(&entry.entry().body).ok()?;
    let key = URL_SAFE_NO_PAD
        .decode(&body.invitee_key)
        .ok()?
        .try_into()
        .ok()?;
    Some((key, body.invitee_relay))
}

/// The key of `member` and the relay its record gives.
fn recorded(store: &RoomStore, member: &Member) -> Option<([u8; 32], Option<String>)> {
    match member.invite {
        None => Some((
            *store.genesis().public_key(),
            member.descriptor.home_relay.clone(),
        )),
        Some(invite) => {
            let (key, introduced) = invited_key(store, &invite)?;
            Some((key, member.descriptor.home_relay.clone().or(introduced)))
        }
    }
}

impl RoomRoutes for StoreRoutes {
    fn route(&self, ask: &RouteAsk, local: &PeerId) -> Result<RoomRoute, SendError> {
        // Read before the room is: the pairing files are not read under the host's lock.
        let paired = self.paired.paired_relay(&ask.to);
        match self.host.read_room(&ask.room, |store| {
            resolve(store, ask, local, paired.clone())
        }) {
            Ok(Ok(route)) => Ok(route),
            // A copy kept from an earlier membership: this host is no member of it now, and
            // can still be an invitee answering an invite to it. What it may not do as a
            // non-member stays refused as before.
            Ok(Err(SendError::NotMember)) => self
                .invitee_route(ask, paired)
                .map_err(|_| SendError::NotMember),
            Ok(Err(other)) => Err(other),
            // No copy of the room here: this host can be an invitee answering.
            Err(RoomRefusal::NotInRoom) => self.invitee_route(ask, paired),
            Err(RoomRefusal::RoomsOff) => Err(SendError::RoomsOff),
            Err(_) => Err(SendError::StoreUnavailable),
        }
    }
}

fn resolve(
    store: &RoomStore,
    ask: &RouteAsk,
    local: &PeerId,
    paired: Option<String>,
) -> Result<RoomRoute, SendError> {
    let projection = store.projection();
    if projection.current_member(local).is_none() {
        // A member that left may push its last entries to the members that remain, and nothing
        // else.
        let left = projection.members().iter().any(|member| {
            member.peer == *local && matches!(member.state, MemberState::Left { .. })
        });
        // A host that lost its standing (this copy removed it) still owes the invitee of a join
        // it wrote, which the record voids, the entries that void it: the invitee's copy is
        // the only one that cannot see them, and no other host has a reason to send them.
        let owes = ask.handover && super::join::voided_invite_for(store, local, &ask.to).is_some();
        if !(ask.handover && left && projection.current_member(&ask.to).is_some()) && !owes {
            return Err(SendError::NotMember);
        }
    }
    // A member this host removed is still owed the `remove` and what leads to it.
    let target = projection.current_member(&ask.to).or_else(|| {
        if !ask.handover {
            return None;
        }
        projection
            .members()
            .iter()
            .rev()
            .find(|member| member.peer == ask.to)
            .filter(|member| match member.state {
                MemberState::Removed { entry } => store
                    .set()
                    .get(&entry)
                    .is_some_and(|held| held.entry().author == *local),
                _ => false,
            })
    });
    let (key, relay) = if let Some(member) = target {
        let (key, recorded) = recorded(store, member).ok_or(SendError::NoRoute)?;
        (key, paired.or(recorded))
    } else {
        // Bootstrap: a paired peer that is not a member, for an invite this host sent it. A
        // hand-over push names no invite: the join this host wrote for the peer and the record
        // voids is what makes it owed what voided the join.
        let named = match ask.invite {
            Some(named) => named,
            None if ask.handover => {
                super::join::voided_invite_for(store, local, &ask.to).ok_or(SendError::NotMember)?
            }
            None => return Err(SendError::NotMember),
        };
        projection
            .invites()
            .iter()
            .find(|invite| {
                invite.entry == named && invite.invitee == ask.to && invite.inviter == *local
            })
            .ok_or(SendError::NotMember)?;
        let (key, _) = invited_key(store, &named).ok_or(SendError::NoRoute)?;
        (key, paired)
    };
    RoomRoute::new(ask.to.clone(), key, relay.ok_or(SendError::NoRoute)?).ok_or(SendError::NoRoute)
}

/// What this host does with an operation a member sent, once admission has judged the frame.
#[async_trait]
pub trait RoomOps: Send + Sync {
    async fn handle(&self, permit: RoomPermit, request: RoomRequest) -> RoomReply;

    /// A paired peer sent an invite to a room of a version this build cannot serve. The frame
    /// was refused at the wire and is not decoded; this host may keep a card that says so.
    async fn newer_invite(&self, _from: PeerId, _room: RoomId, _version: u32) {}
}

/// The operations this build serves: the four join frames (through the join half, when one is
/// composed), and the member operations (`heads`, `pull`, `entries`, `push`) through the sync
/// half every `StoreOps` owns ([`RoomSync`]).
///
/// A host composed without the join half refuses the join frames with the closed refusal
/// [`LinkRefusal::NotAuthorized`]: nothing is stored and the sender learns this host does not
/// do that.
pub struct StoreOps {
    join: Option<Arc<RoomJoin>>,
    sync: Arc<RoomSync>,
    approvals: Option<Arc<super::approval_link::ApprovalLink>>,
}

impl StoreOps {
    #[must_use]
    pub fn new(host: Arc<RoomHost>, link: Arc<RoomLink>) -> Self {
        Self {
            sync: RoomSync::new(host, link),
            join: None,
            approvals: None,
        }
    }

    /// Serve the approval fallback frames (`approval_detail`, `fallback`) through `approvals`.
    /// Without it a profile-7 room's fallback frames are refused `NotAuthorized`.
    #[must_use]
    pub fn with_approvals(mut self, approvals: Arc<super::approval_link::ApprovalLink>) -> Self {
        self.approvals = Some(approvals);
        self
    }

    /// The sync half: head statements, catch-up and the loop that drives them.
    #[must_use]
    pub fn sync(&self) -> &Arc<RoomSync> {
        &self.sync
    }

    /// Serve the join frames through `join`.
    #[must_use]
    pub fn with_join(mut self, join: Arc<RoomJoin>) -> Self {
        self.join = Some(join);
        self
    }

    /// Wait until every background send of the sync half so far has finished.
    #[cfg(test)]
    pub(super) async fn settled(&self) {
        self.sync.settled().await;
    }
}

#[async_trait]
impl RoomOps for StoreOps {
    async fn newer_invite(&self, from: PeerId, room: RoomId, version: u32) {
        if let Some(join) = &self.join {
            join.keep_newer(from, room, version).await;
        }
    }

    async fn handle(&self, permit: RoomPermit, request: RoomRequest) -> RoomReply {
        if permit.room != request.room {
            return RoomReply::Refused(LinkRefusal::NotAuthorized);
        }
        match (permit.scope, &request.op) {
            (
                PermitScope::Bootstrap(_),
                RoomOp::Invite(_)
                | RoomOp::InviteVoid { .. }
                | RoomOp::Answer { .. }
                | RoomOp::JoinResult { .. },
            ) => match &self.join {
                Some(join) => join.handle(permit, request).await,
                None => RoomReply::Refused(LinkRefusal::NotAuthorized),
            },
            (PermitScope::Member, _) => {
                // A frame from a member proves it is reachable now: what waited on its backoff
                // is due.
                self.sync.heard(&request.room, &permit.peer);
                let (room, version, from) = (request.room, request.version, permit.peer);
                match request.op {
                    RoomOp::Push { entries } => self.sync.on_push(from, room, entries).await,
                    RoomOp::Entries { entries, .. } => {
                        self.sync.on_entries(from, room, entries).await
                    }
                    RoomOp::Pull(pull) => self.sync.serve(room, version, from, pull).await,
                    RoomOp::Heads { statement } => self.sync.on_heads(from, room, statement).await,
                    RoomOp::Fetch { hash } => self.sync.on_fetch(from, room, version, hash).await,
                    RoomOp::Body {
                        hash,
                        seq,
                        last,
                        bytes,
                    } => self.sync.on_body(from, room, hash, seq, last, bytes).await,
                    op @ (RoomOp::ApprovalDetail(_) | RoomOp::Fallback(_)) => {
                        match &self.approvals {
                            Some(approvals) => approvals.on_frame(from, room, version, op),
                            None => RoomReply::Refused(LinkRefusal::NotAuthorized),
                        }
                    }
                    _ => RoomReply::Refused(LinkRefusal::NotAuthorized),
                }
            }
            _ => RoomReply::Refused(LinkRefusal::NotAuthorized),
        }
    }
}

pub(super) fn refusal_of(refusal: RoomRefusal) -> LinkRefusal {
    match refusal {
        RoomRefusal::RoomsOff => LinkRefusal::RoomsOff,
        RoomRefusal::NotInRoom => LinkRefusal::UnknownRoom,
        RoomRefusal::RecordFull => LinkRefusal::TooLarge,
        RoomRefusal::EntryRefused => LinkRefusal::Malformed,
        // The room is closed or busy for this host: nothing is admitted into it.
        _ => LinkRefusal::NotAuthorized,
    }
}

/// What storing a page of entries did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Ingested {
    /// Entries newly stored, fork evidence included.
    pub stored: usize,
    /// Entries newly parked until their causes arrive.
    pub parked: usize,
}

impl Ingested {
    /// Whether the page moved the copy: something was stored, or something new is waiting for
    /// causes a pull by hash can ask for.
    pub(super) fn progress(self) -> bool {
        self.stored > 0 || self.parked > 0
    }
}

/// Verify every entry first, then store them: a page with one invalid entry stores none.
pub(super) fn ingest_all(
    host: &RoomHost,
    room: RoomId,
    entries: &[ObjectBytes],
) -> Result<Ingested, LinkRefusal> {
    let mut verified = Vec::with_capacity(entries.len());
    for bytes in entries {
        let entry = verify_entry(bytes.as_bytes()).map_err(|_| LinkRefusal::Malformed)?;
        if entry.room_id() != room {
            return Err(LinkRefusal::Malformed);
        }
        verified.push(entry);
    }
    let batch = host.ingest_batch(&room, &verified).map_err(refusal_of)?;
    Ok(Ingested {
        stored: batch.stored.len(),
        parked: batch.parked,
    })
}

/// The entries `pull` asks for, from this one room, unchanged, within the page bounds. `more`
/// says an asked-for entry did not fit.
pub(super) fn serve_page(
    host: &RoomHost,
    room: &RoomId,
    pull: &Pull,
) -> Result<(Vec<ObjectBytes>, bool), LinkRefusal> {
    host.read_room(room, |store| page_of(store, pull))
        .map_err(refusal_of)?
}

/// The first sequence of this host's chain of `want.feed` the asker lacks: one past the
/// highest entry the locator names that lies on this host's own chain (a locator entry of
/// another branch, or one this host does not hold, is no common ground), or the start of the
/// feed when the locator names something and none of it is common; `from_seq` when it names
/// nothing.
fn first_wanted(store: &RoomStore, want: &FeedWant) -> u64 {
    if want.locator.is_empty() {
        return want.from_seq;
    }
    want.locator
        .iter()
        .filter_map(|hash| {
            let entry = store.set().get(hash)?;
            if entry.feed_key() != want.feed {
                return None;
            }
            let seq = entry.entry().seq;
            let chained = store.feed_from(&want.feed, seq).next()?;
            (chained.hash() == *hash).then_some(seq)
        })
        .max()
        .map_or(0, |seq| seq.saturating_add(1))
}

/// One page of `pull`, in causal order.
///
/// The entries named by hash come first: a cause the asker waits on arrives before the chains
/// that lead to it, so it is parked for the length of one page at most. The asker then names,
/// for each feed, where it lacks the chain ([`first_wanted`]: after the last entry both hold,
/// so two branches of any length are bridged from their common entry). The page takes the next
/// entry of a feed whose causes are all held by the asker or already in the page (lowest hash
/// first among the ready ones), so every prefix of the page is closed under causes and the
/// asker stores the entries as it reads them, on its chain or as fork evidence, never parking
/// what comes in chain order. Fork evidence of the asked feeds follows the chains.
fn page_of(store: &RoomStore, pull: &Pull) -> Result<(Vec<ObjectBytes>, bool), LinkRefusal> {
    let max_objects = usize::from(pull.max_objects).clamp(1, MAX_PAGE_OBJECTS);
    let max_bytes = usize::try_from(pull.max_bytes)
        .unwrap_or(usize::MAX)
        .clamp(MAX_ENTRY_BYTES, MAX_PAGE_BYTES);
    let mut firsts: BTreeMap<FeedKey, u64> = BTreeMap::new();
    for want in &pull.feeds {
        let first = first_wanted(store, want);
        firsts
            .entry(want.feed.clone())
            .and_modify(|held| *held = (*held).min(first))
            .or_insert(first);
    }
    let mut cursors: Vec<_> = firsts
        .iter()
        .map(|(key, first)| store.feed_from(key, *first).peekable())
        .collect();
    let mut page: Vec<ObjectBytes> = Vec::new();
    let mut bytes = 0usize;
    let mut emitted: HashSet<EntryHash> = HashSet::new();
    let mut more = false;
    for entry in pull.hashes.iter().filter_map(|hash| store.set().get(hash)) {
        if emitted.contains(&entry.hash()) {
            continue;
        }
        if page.len() == max_objects || bytes.saturating_add(entry.bytes().len()) > max_bytes {
            return Ok((page, true));
        }
        bytes += entry.bytes().len();
        page.push(ObjectBytes::entry(entry.bytes().to_vec()).map_err(|_| LinkRefusal::TooLarge)?);
        emitted.insert(entry.hash());
    }
    let held_by_asker = |dep: &EntryHash, emitted: &HashSet<EntryHash>| {
        store.set().get(dep).is_none_or(|held| {
            firsts
                .get(&held.feed_key())
                .is_none_or(|first| held.entry().seq < *first || emitted.contains(dep))
        })
    };
    loop {
        // What went out by hash is not sent again with its chain.
        for cursor in &mut cursors {
            while cursor
                .next_if(|entry| emitted.contains(&entry.hash()))
                .is_some()
            {}
        }
        let mut best: Option<(usize, EntryHash)> = None;
        for (at, cursor) in cursors.iter_mut().enumerate() {
            if let Some(entry) = cursor.peek()
                && entry
                    .entry()
                    .deps
                    .iter()
                    .all(|dep| held_by_asker(dep, &emitted))
                && best.is_none_or(|(_, hash)| entry.hash() < hash)
            {
                best = Some((at, entry.hash()));
            }
        }
        let Some((at, _)) = best else {
            more = cursors.iter_mut().any(|cursor| cursor.peek().is_some());
            break;
        };
        let Some(entry) = cursors[at].peek().copied() else {
            break;
        };
        if page.len() == max_objects || bytes.saturating_add(entry.bytes().len()) > max_bytes {
            more = true;
            break;
        }
        bytes += entry.bytes().len();
        page.push(ObjectBytes::entry(entry.bytes().to_vec()).map_err(|_| LinkRefusal::TooLarge)?);
        emitted.insert(entry.hash());
        cursors[at].next();
    }
    if more {
        return Ok((page, true));
    }
    let mut forks: Vec<&VerifiedEntry> = store
        .fork_evidence()
        .filter(|entry| {
            firsts
                .get(&entry.feed_key())
                .is_some_and(|first| entry.entry().seq >= *first)
        })
        .collect();
    forks.sort_by_key(|entry| (entry.entry().seq, entry.hash()));
    for entry in forks {
        if emitted.contains(&entry.hash()) {
            continue;
        }
        if page.len() == max_objects || bytes.saturating_add(entry.bytes().len()) > max_bytes {
            return Ok((page, true));
        }
        bytes += entry.bytes().len();
        page.push(ObjectBytes::entry(entry.bytes().to_vec()).map_err(|_| LinkRefusal::TooLarge)?);
        emitted.insert(entry.hash());
    }
    Ok((page, false))
}

#[cfg(test)]
#[path = "link_tests.rs"]
mod tests;

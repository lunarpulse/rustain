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

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use parking_lot::Mutex;
use serde_json::Value;
use thiserror::Error;

use super::admission::{PermitScope, RoomPermit};
use super::fold::Member;
use super::invites::{InviteBook, ReceivedState};
use super::join::RoomJoin;
use super::local::{RoomHost, RoomRefusal};
use super::object::{EntryHash, FeedKey, InviteBody, RoomId, VerifiedEntry, verify_entry};
use super::profile::MAX_ENTRY_BYTES;
use super::store::RoomStore;
use super::wire::{
    EncodeError, LinkRefusal, MAX_PAGE_BYTES, MAX_PAGE_OBJECTS, ObjectBytes, Pull, RoomOp,
    RoomReply, RoomRequest, encode_link,
};
use crate::adapters::rap::{AgentSigner, entry_hash};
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
    /// The position each destination expects next in this host's frame feed.
    lanes: Mutex<HashMap<PeerId, Arc<tokio::sync::Mutex<FeedPosition>>>>,
    heads: Mutex<HashMap<(RoomId, PeerId), HeadSlot>>,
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
            lanes: Mutex::new(HashMap::new()),
            heads: Mutex::new(HashMap::new()),
        }
    }

    /// The route `request` would travel, if this host may send it now.
    ///
    /// # Errors
    ///
    /// Rooms are off, or the room, the members or the route do not allow it.
    pub async fn route(&self, request: &RoomRequest) -> Result<RoomRoute, SendError> {
        if !(self.enabled)() {
            return Err(SendError::RoomsOff);
        }
        let routes = Arc::clone(&self.routes);
        let local = self.local.clone();
        let ask = RouteAsk::of(request);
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
        if self.route(&request).await? != *route {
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
                    break sent;
                }
            }
        };
        outcome.map(Announced::Sent)
    }

    fn lane(&self, peer: &PeerId) -> Arc<tokio::sync::Mutex<FeedPosition>> {
        Arc::clone(
            self.lanes
                .lock()
                .entry(peer.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(FeedPosition::start()))),
        )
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
        let named = ask.invite.ok_or(SendError::UnknownRoom)?;
        let held = book
            .received_one(&named)
            .ok()
            .flatten()
            .ok_or(SendError::UnknownRoom)?;
        let answering = matches!(held.state, ReceivedState::Waiting | ReceivedState::Declined);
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
            Ok(route) => route,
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
        return Err(SendError::NotMember);
    }
    let (key, relay) = if let Some(member) = projection.current_member(&ask.to) {
        let (key, recorded) = recorded(store, member).ok_or(SendError::NoRoute)?;
        (key, paired.or(recorded))
    } else {
        // Bootstrap: a paired peer that is not a member, for an invite this host sent it.
        let named = ask.invite.ok_or(SendError::NotMember)?;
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
}

/// The operations this build serves: the four join frames (through the join half, when one is
/// composed), `push` and `entries` into the room's store, and `pull` out of it.
///
/// Catch-up belongs to a later slice. Until it lands, every other operation gets the closed
/// refusal [`LinkRefusal::NotAuthorized`]: nothing is stored, no answer pretends otherwise,
/// and the sender learns this host does not do that. A host composed without the join half
/// refuses the join frames the same way.
pub struct StoreOps {
    host: Arc<RoomHost>,
    link: Arc<RoomLink>,
    join: Option<Arc<RoomJoin>>,
    /// The pages being sent back, so a test can wait for them.
    tasks: tokio_util::task::TaskTracker,
}

impl StoreOps {
    #[must_use]
    pub fn new(host: Arc<RoomHost>, link: Arc<RoomLink>) -> Self {
        Self {
            host,
            link,
            join: None,
            tasks: tokio_util::task::TaskTracker::new(),
        }
    }

    /// Serve the join frames through `join`.
    #[must_use]
    pub fn with_join(mut self, join: Arc<RoomJoin>) -> Self {
        self.join = Some(join);
        self
    }

    /// Wait until every page sent back so far has finished.
    #[cfg(test)]
    pub(super) async fn settled(&self) {
        self.tasks.close();
        self.tasks.wait().await;
        self.tasks.reopen();
    }

    async fn push(&self, room: RoomId, entries: Vec<ObjectBytes>) -> RoomReply {
        let host = Arc::clone(&self.host);
        tokio::task::spawn_blocking(move || match ingest_all(&host, room, &entries) {
            Ok(()) => RoomReply::Accepted,
            Err(refusal) => RoomReply::Refused(refusal),
        })
        .await
        .unwrap_or(RoomReply::Refused(LinkRefusal::NotAuthorized))
    }

    /// Answer a pull with a page of the room's history as a frame of its own, sent after the
    /// pull itself has been answered.
    async fn pull(&self, room: RoomId, version: u16, asker: PeerId, pull: Pull) -> RoomReply {
        let host = Arc::clone(&self.host);
        let page = tokio::task::spawn_blocking(move || serve_page(&host, &room, &pull))
            .await
            .unwrap_or(Err(LinkRefusal::NotAuthorized));
        let (entries, more) = match page {
            Ok(page) => page,
            Err(refusal) => return RoomReply::Refused(refusal),
        };
        let link = Arc::clone(&self.link);
        self.tasks.spawn(async move {
            let request = RoomRequest {
                version,
                room,
                to: asker,
                op: RoomOp::Entries { entries, more },
            };
            let sent = match link.route(&request).await {
                Ok(route) => link.send(&route, request).await,
                Err(error) => Err(error),
            };
            if let Err(error) = sent {
                tracing::debug!(%error, "shared room: a page of history was not delivered");
            }
        });
        RoomReply::Accepted
    }
}

#[async_trait]
impl RoomOps for StoreOps {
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
            (PermitScope::Member, _) => match request.op {
                // A page of history answers a pull: it is stored as pushed entries are.
                RoomOp::Push { entries } | RoomOp::Entries { entries, .. } => {
                    self.push(request.room, entries).await
                }
                RoomOp::Pull(pull) => {
                    self.pull(request.room, request.version, permit.peer, pull)
                        .await
                }
                _ => RoomReply::Refused(LinkRefusal::NotAuthorized),
            },
            _ => RoomReply::Refused(LinkRefusal::NotAuthorized),
        }
    }
}

fn refusal_of(refusal: RoomRefusal) -> LinkRefusal {
    match refusal {
        RoomRefusal::RoomsOff => LinkRefusal::RoomsOff,
        RoomRefusal::NotInRoom => LinkRefusal::UnknownRoom,
        RoomRefusal::RecordFull => LinkRefusal::TooLarge,
        RoomRefusal::EntryRefused => LinkRefusal::Malformed,
        // The room is closed or busy for this host: nothing is admitted into it.
        _ => LinkRefusal::NotAuthorized,
    }
}

/// Verify every entry first, then store them: a page with one invalid entry stores none.
fn ingest_all(host: &RoomHost, room: RoomId, entries: &[ObjectBytes]) -> Result<(), LinkRefusal> {
    let mut verified = Vec::with_capacity(entries.len());
    for bytes in entries {
        let entry = verify_entry(bytes.as_bytes()).map_err(|_| LinkRefusal::Malformed)?;
        if entry.room_id() != room {
            return Err(LinkRefusal::Malformed);
        }
        verified.push(entry);
    }
    for entry in verified {
        host.ingest(&room, entry).map_err(refusal_of)?;
    }
    Ok(())
}

/// The entries `pull` asks for, from this one room, unchanged, within the page bounds. `more`
/// says an asked-for entry did not fit.
fn serve_page(
    host: &RoomHost,
    room: &RoomId,
    pull: &Pull,
) -> Result<(Vec<ObjectBytes>, bool), LinkRefusal> {
    host.read_room(room, |store| page_of(store, pull))
        .map_err(refusal_of)?
}

fn page_of(store: &RoomStore, pull: &Pull) -> Result<(Vec<ObjectBytes>, bool), LinkRefusal> {
    let max_objects = usize::from(pull.max_objects).clamp(1, MAX_PAGE_OBJECTS);
    let max_bytes = usize::try_from(pull.max_bytes)
        .unwrap_or(usize::MAX)
        .clamp(MAX_ENTRY_BYTES, MAX_PAGE_BYTES);
    let from_feeds = pull.feeds.iter().flat_map(|want| {
        let key: &FeedKey = &want.feed;
        store
            .feed(key)
            .filter(move |entry: &&VerifiedEntry| entry.entry().seq >= want.from_seq)
    });
    let by_hash = pull.hashes.iter().filter_map(|hash| store.set().get(hash));
    let mut seen = HashSet::new();
    let mut page = Vec::new();
    let mut bytes = 0usize;
    for entry in from_feeds.chain(by_hash) {
        if !seen.insert(entry.hash()) {
            continue;
        }
        if page.len() == max_objects || bytes.saturating_add(entry.bytes().len()) > max_bytes {
            return Ok((page, true));
        }
        bytes += entry.bytes().len();
        page.push(ObjectBytes::entry(entry.bytes().to_vec()).map_err(|_| LinkRefusal::TooLarge)?);
    }
    Ok((page, false))
}

#[cfg(test)]
#[path = "link_tests.rs"]
mod tests;

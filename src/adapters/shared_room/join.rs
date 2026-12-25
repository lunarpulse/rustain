//! Inviting a paired peer, and the join it answers with (AD-2803, AD-2804; Story 28.1,
//! slice 5).
//!
//! # The two halves
//!
//! The **inviter's** host owns the invite clock and the join. [`RoomJoin::offer`] checks that
//! this host is the room's creator, that the target is a current promoted pairing and no member,
//! and that a place may be free; it appends the signed invite, keeps a 24-hour deadline in the
//! [`InviteBook`] and sends the `invite` frame. When the answer comes it is verified against the
//! invite, the terms, the key and the deadline on receipt; under one room transaction it is
//! judged again and the join, or the signed refusal the design names, is appended; the result
//! goes back as `join_result`. The same answer twice gives the same result, because the result
//! is recovered from the book and from the record, never recomputed from a clock.
//!
//! The **invitee's** host judges an `invite` frame as a bootstrap from a paired peer, keeps it
//! in the book with no trace anywhere else, and shows it. `accept` signs the acceptance,
//! persists it, and stays `Waiting`, asking again on the backoff, until a join that verifies
//! arrives or a refusal does. Until then no room directory exists here: there is nothing to
//! read, pull or post. The join is verified on a scratch set before anything is written, then
//! the room is created from the genesis, bound to the accepting session, and filled with the
//! closure and the join.
//!
//! # What is judged where
//!
//! A frame is first judged by [`super::admission`] (who may send it) and then handled here.
//! Rooms off on this host: nothing is stored, shown or answered, and the sender is told so
//! with the class the inviter reads as "rooms are off there".
//!
//! # Clocks
//!
//! Deadlines are readings of the suspend-inclusive monotonic clock with their boot
//! ([`Monotonic`]). Retry times are readings of the injected [`Clock`]. The wall clock appears
//! only as display time in entries.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use parking_lot::Mutex;
use tokio_util::task::TaskTracker;

use super::admission::{PermitScope, RoomPermit};
use super::binding::{check_session, scan};
use super::fold::{EntryStatus, InviteState, MemberState, VerifiedSet, VoidReason, fold};
use super::invites::{
    BookError, Deadline, InviteBook, InviteVoid, MAX_SENT, ReceivedState, SentState, StoredAnswer,
    StoredReceived, StoredRoster, StoredSent, StoredTerms,
};
use super::link::{Backoff, RoomLink, SendError};
use super::local::{RoomHost, RoomRefusal};
use super::object::{
    Actor, Budget, EntryHash, FeedKey, GenesisBody, InviteBody, JoinBody, MemberDescriptor,
    ObjectError, RefusalReason, RefusedBody, RoomId, SignedAcceptance, Terms, UnsignedAcceptance,
    VerifiedEntry, sign_acceptance, verify_entry,
};
use super::profile::{Kind, MAX_ENTRY_BYTES, Profile};
use super::store::{Draft, RoomStore, StoreError};
use super::wire::{
    self, Answer, DeclineReason, FeedWant, Invite, JoinOutcome, JoinRefusal, LinkRefusal,
    MAX_PAGE_BYTES, MAX_PAGE_OBJECTS, ObjectBytes, Pull, RoomOp, RoomReply, RoomRequest,
    RosterLine,
};
use crate::adapters::rap::AgentSigner;
use crate::domain::clock::Clock;
use crate::domain::models::PeerId;
use crate::domain::services::pairing::ClockReading;

/// What the pairing of a peer gives an invite: the endpoint key and the relay its grant agreed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairedGrant {
    pub key: [u8; 32],
    pub relay: Option<String>,
}

/// The promoted pairings of this host, read fresh on every call.
pub trait PairedKeys: Send + Sync {
    /// The pairing that stands for `peer` now, if one does. Reads files: blocking.
    fn paired(&self, peer: &PeerId) -> Option<PairedGrant>;
}

/// This host's suspend-inclusive monotonic clock, with its boot.
pub trait Monotonic: Send + Sync {
    fn reading(&self) -> ClockReading;
}

/// The kernel's clock.
pub struct SystemMonotonic;

impl Monotonic for SystemMonotonic {
    fn reading(&self) -> ClockReading {
        crate::adapters::peer_authority::monotonic_reading()
    }
}

/// How often an accepted answer is asked about again once the inviter has taken it, in case the
/// confirmation was lost on its way.
const ASK_AGAIN: Duration = Backoff::CEILING;

/// One thing this host keeps trying until it is done.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Job {
    /// Deliver a sent invite.
    Invite(EntryHash),
    /// Tell an invitee its invite was voided.
    Void(EntryHash),
    /// Send (or send again) a received invite's answer.
    Answer(EntryHash),
}

/// How one attempt at a [`Job`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Attempt {
    /// Nothing is left to do.
    Done,
    /// It worked, and the job stays until its result arrives: ask again later.
    Again,
    /// It did not work; the backoff decides when to try next.
    Failed,
    /// The other host has rooms off.
    RoomsOff,
}

#[derive(Default)]
struct Retry {
    backoff: Backoff,
    next: Option<Instant>,
    inflight: bool,
}

/// What the answer to an invite settled to, judged inside one room transaction.
enum Decided {
    Joined {
        outcome: JoinOutcome,
        join: EntryHash,
        /// This call appended the join.
        fresh: bool,
    },
    Refused(JoinRefusal),
    /// The same invite, answered with a different acceptance than the one it joined with.
    Mismatch,
    /// The room is past what one page proves; nothing was written.
    TooLarge,
}

/// The join half of a host: both directions.
pub struct RoomJoin {
    host: Arc<RoomHost>,
    link: Arc<RoomLink>,
    book: Arc<InviteBook>,
    signer: AgentSigner,
    pairings: Arc<dyn PairedKeys>,
    mono: Arc<dyn Monotonic>,
    clock: Arc<dyn Clock>,
    schedule: Mutex<HashMap<Job, Retry>>,
    /// Whether anything may still need a retry or a review; cleared by a review that finds none.
    active: AtomicBool,
    tasks: TaskTracker,
}

type Judged<T> = Result<Result<T, RoomRefusal>, StoreError>;

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn unb64(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text).ok()
}

/// The canonical bytes of an acceptance statement: compact, sorted keys.
fn acceptance_bytes(acceptance: &SignedAcceptance) -> Result<Vec<u8>, ObjectError> {
    let value = serde_json::to_value(acceptance).map_err(|_| ObjectError::Malformed)?;
    serde_json::to_vec(&value).map_err(|_| ObjectError::Malformed)
}

/// An acceptance statement as received: its bytes are the canonical ones, its key is its
/// joiner's, its descriptor is within the room's profile and its signature verifies.
fn read_acceptance(bytes: &[u8], version: u16) -> Result<SignedAcceptance, ObjectError> {
    let parsed: SignedAcceptance =
        serde_json::from_slice(bytes).map_err(|_| ObjectError::Malformed)?;
    parsed.verify(version)?;
    if acceptance_bytes(&parsed)? != bytes {
        return Err(ObjectError::Noncanonical);
    }
    Ok(parsed)
}

fn store_refusal(error: StoreError) -> RoomRefusal {
    match error {
        StoreError::NotFound(_) => RoomRefusal::NotInRoom,
        StoreError::Busy(_) => RoomRefusal::StoreBusy,
        StoreError::NotMember => RoomRefusal::NotCurrentMember,
        StoreError::Quota(_) => RoomRefusal::RecordFull,
        StoreError::OutsideRoom | StoreError::BadChain(_) | StoreError::Refused(_) => {
            RoomRefusal::EntryRefused
        }
        other => {
            tracing::warn!(error = %other, "shared room: the join could not be stored");
            RoomRefusal::StoreFailed
        }
    }
}

fn book_refusal(error: &BookError) -> RoomRefusal {
    match error {
        BookError::Full => RoomRefusal::InviteBookFull,
        other => {
            tracing::warn!(error = %other, "shared room: the invite book refused a change");
            RoomRefusal::StoreFailed
        }
    }
}

/// The class a receiver is told when its own files cannot take a frame.
fn link_refusal(error: &BookError) -> LinkRefusal {
    match error {
        BookError::Full => LinkRefusal::TooLarge,
        _ => LinkRefusal::NotAuthorized,
    }
}

fn check_limit(limit: &Budget) -> Result<(), RoomRefusal> {
    if limit.tokens.is_none() && limit.cost_micros.is_none() {
        return Err(RoomRefusal::OwnLimitNoDimension);
    }
    if limit.tokens == Some(0) || limit.cost_micros == Some(0) {
        return Err(RoomRefusal::OwnLimitZero);
    }
    Ok(())
}

/// Every entry in the causal past of `target` that this copy holds, the genesis left out, oldest
/// position first.
fn past<'a>(store: &'a RoomStore, target: &EntryHash) -> Vec<&'a VerifiedEntry> {
    let genesis = store.genesis().hash();
    let mut seen = HashSet::from([*target, genesis]);
    let mut stack = vec![*target];
    let mut found = Vec::new();
    while let Some(hash) = stack.pop() {
        let Some(entry) = store.set().get(&hash) else {
            continue;
        };
        let body = entry.entry();
        for cause in body.prev.iter().chain(body.deps.iter()) {
            if seen.insert(*cause)
                && let Some(held) = store.set().get(cause)
            {
                found.push(held);
                stack.push(*cause);
            }
        }
    }
    found.sort_by_key(|entry| (entry.entry().seq, entry.hash()));
    found
}

/// The entries that prove `target`, as one frame carries them: its causal past within the page
/// bounds, `spent` bytes of the frame being used already.
fn closure_of(store: &RoomStore, target: &EntryHash, spent: usize) -> Vec<ObjectBytes> {
    let mut left = MAX_PAGE_BYTES.saturating_sub(spent);
    let mut closure = Vec::new();
    for entry in past(store, target) {
        let size = entry.bytes().len();
        if closure.len() == MAX_PAGE_OBJECTS || size > left {
            break;
        }
        let Ok(object) = ObjectBytes::entry(entry.bytes().to_vec()) else {
            break;
        };
        left -= size;
        closure.push(object);
    }
    closure
}

/// Whether the whole causal past of a join appended now fits one frame, so that the invitee
/// can verify it. A longer past needs the paged bootstrap of the catch-up slice.
fn provable(store: &RoomStore) -> bool {
    let tip = store.feed(&store.genesis().feed_key()).last();
    let Some(tip) = tip else {
        return false;
    };
    let found = past(store, &tip.hash());
    let bytes: usize = found
        .iter()
        .map(|entry| entry.bytes().len())
        .sum::<usize>()
        .saturating_add(tip.bytes().len())
        .saturating_add(2 * MAX_ENTRY_BYTES)
        .saturating_add(store.genesis().bytes().len());
    found.len() + 2 <= MAX_PAGE_OBJECTS && bytes <= MAX_PAGE_BYTES
}

/// The `join_result` that confirms the join entry `join` of this copy.
fn joined_outcome(store: &RoomStore, join: &EntryHash) -> Option<JoinOutcome> {
    let entry = store.set().get(join)?;
    let bytes = ObjectBytes::entry(entry.bytes().to_vec()).ok()?;
    Some(JoinOutcome::Joined {
        closure: closure_of(store, join, entry.bytes().len()),
        join: bytes,
    })
}

/// The `invite` frame of the invite entry `invite` of this copy.
fn invite_request(store: &RoomStore, invite: &EntryHash) -> Option<RoomRequest> {
    let entry = store.set().get(invite)?;
    let body = InviteBody::from_value(&entry.entry().body).ok()?;
    let genesis = ObjectBytes::entry(store.genesis().bytes().to_vec()).ok()?;
    let invite_bytes = ObjectBytes::entry(entry.bytes().to_vec()).ok()?;
    let projection = store.projected();
    let (terms, _) = projection.terms();
    let roster = projection
        .members()
        .iter()
        .filter(|member| member.state == MemberState::Current)
        .map(|member| RosterLine {
            peer: member.peer.clone(),
            operator_label: member.descriptor.operator_label.clone(),
            agent_name: member.descriptor.agent_name.clone(),
        })
        .collect();
    let spent = genesis.as_bytes().len() + invite_bytes.as_bytes().len();
    Some(RoomRequest {
        version: projection.version(),
        room: *projection.room(),
        to: body.invitee,
        op: RoomOp::Invite(Box::new(Invite {
            genesis,
            closure: closure_of(store, invite, spent),
            invite: invite_bytes,
            terms: wire::Terms {
                name: terms.name.clone(),
                topic: terms.topic.clone(),
                budget: terms.budget,
            },
            roster,
        })),
    })
}

fn refusal_reason(reason: JoinRefusal) -> Option<RefusalReason> {
    match reason {
        JoinRefusal::Expired => Some(RefusalReason::Expired),
        JoinRefusal::TermsChanged => Some(RefusalReason::TermsChanged),
        JoinRefusal::RoomFull => Some(RefusalReason::RoomFull),
        JoinRefusal::NotAuthority => Some(RefusalReason::NotAuthority),
        JoinRefusal::Archived | JoinRefusal::Ended => None,
    }
}

fn void_refusal(reason: VoidReason) -> JoinRefusal {
    match reason {
        VoidReason::TermsChanged(_) => JoinRefusal::TermsChanged,
        VoidReason::RoomFull => JoinRefusal::RoomFull,
        _ => JoinRefusal::NotAuthority,
    }
}

fn refused_state(reason: JoinRefusal) -> SentState {
    match reason {
        JoinRefusal::Expired => SentState::Expired,
        other => SentState::Refused(other.into()),
    }
}

impl RoomHost {
    /// Run `change` on the one open copy of `room` this host keeps, under its lock, so two
    /// changes to one room never interleave. A copy another owner outdated is read again from
    /// the signed files, once.
    fn with_room_mut<T>(
        &self,
        room: &RoomId,
        mut change: impl FnMut(&mut RoomStore) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut stores = self.stores.lock();
        for _ in 0..2 {
            let store = match stores.entry(*room) {
                std::collections::hash_map::Entry::Occupied(mut held) => {
                    if !held.get().is_current()? {
                        *held.get_mut() = RoomStore::open_verified(self.data_dir(), room)?;
                    }
                    held.into_mut()
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(RoomStore::open_verified(self.data_dir(), room)?)
                }
            };
            match change(store) {
                Err(StoreError::Stale) => {
                    stores.remove(room);
                }
                done => return done,
            }
        }
        Err(StoreError::Stale)
    }
}

impl RoomJoin {
    /// The join half over `host`'s rooms, sending through `link`. `signer` is this host's agent
    /// identity: it signs invites, joins, refusals and acceptances.
    #[must_use]
    pub fn new(
        host: Arc<RoomHost>,
        link: Arc<RoomLink>,
        book: Arc<InviteBook>,
        signer: AgentSigner,
        pairings: Arc<dyn PairedKeys>,
        mono: Arc<dyn Monotonic>,
        clock: Arc<dyn Clock>,
    ) -> Arc<Self> {
        Arc::new(Self {
            host,
            link,
            book,
            signer,
            pairings,
            mono,
            clock,
            schedule: Mutex::new(HashMap::new()),
            // The first review after a start finds what the last run left.
            active: AtomicBool::new(true),
            tasks: TaskTracker::new(),
        })
    }

    fn me(&self) -> &PeerId {
        &self.signer.identity().peer_id
    }

    fn wall_ms(&self) -> u64 {
        u64::try_from(self.host.now_ms()).unwrap_or_default()
    }

    /// Run file work off the async workers. `None` when the worker was lost.
    async fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> T + Send + 'static,
    ) -> Option<T> {
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || work(&this)).await.ok()
    }

    fn spawn(self: &Arc<Self>, work: impl Future<Output = ()> + Send + 'static) {
        self.tasks.spawn(work);
    }

    /// Wait until every background send started so far has finished.
    pub async fn settled(&self) {
        self.tasks.close();
        self.tasks.wait().await;
        self.tasks.reopen();
    }

    // ── the inviter ──────────────────────────────────────────────────────────────────────────

    /// Invite `to`, a paired peer, into `room`.
    ///
    /// The invite is in the record and the book when this returns `Ok`; its first delivery has
    /// been tried. An invite already open for the same peer is returned again, not issued twice.
    ///
    /// # Errors
    ///
    /// Rooms are off, this host is not the room's creator or no current member, the target is
    /// no current pairing or a member already, no place may be free, the book is full, the
    /// room is past what an invite can prove, or the invitee's host has rooms off.
    pub async fn offer(
        self: &Arc<Self>,
        room: &RoomId,
        to: &PeerId,
    ) -> Result<EntryHash, RoomRefusal> {
        let (room, to) = (*room, to.clone());
        let made = self
            .blocking(move |this| this.offer_blocking(&room, &to))
            .await
            .ok_or(RoomRefusal::Internal)??;
        self.active.store(true, Ordering::Release);
        self.host.invites_changed();
        match self.attempt(Job::Invite(made)).await {
            Some(Attempt::RoomsOff) => Err(RoomRefusal::PeerRoomsOff),
            _ => Ok(made),
        }
    }

    fn offer_blocking(&self, room: &RoomId, to: &PeerId) -> Result<EntryHash, RoomRefusal> {
        if !self.host.rooms_enabled() {
            return Err(RoomRefusal::RoomsOff);
        }
        let paired = self.pairings.paired(to).ok_or(RoomRefusal::NotPaired)?;
        let me = self.me().clone();
        let now = self.mono.reading();
        let held = self.book.read().map_err(|error| book_refusal(&error))?;
        if let Some(open) = held.sent.iter().find(|sent| {
            sent.room == *room
                && sent.to == *to
                && sent.state.is_open()
                && !sent.deadline.expired(&now)
        }) {
            return Ok(open.hash);
        }
        if held.sent.iter().filter(|sent| sent.state.is_open()).count() >= MAX_SENT {
            return Err(RoomRefusal::InviteBookFull);
        }
        let deadline = Deadline::after(&now).ok_or(RoomRefusal::StoreFailed)?;
        let wall = self.wall_ms();
        let key = b64(&paired.key);
        let judged: Judged<(EntryHash, u16)> = self.host.with_room_mut(room, |store| {
            let projection = store.projection();
            if projection.current_member(&me).is_none() {
                return Ok(Err(RoomRefusal::NotCurrentMember));
            }
            if projection.creator() != &me {
                return Ok(Err(RoomRefusal::NotCreator));
            }
            if projection.current_member(to).is_some() {
                return Ok(Err(RoomRefusal::AlreadyMember));
            }
            let members = projection
                .members()
                .iter()
                .filter(|member| member.state == MemberState::Current)
                .count();
            if members >= store.profile().max_members() {
                return Ok(Err(RoomRefusal::RoomFull));
            }
            if !provable(store) {
                return Ok(Err(RoomRefusal::InviteUnsupported));
            }
            let body = InviteBody {
                invitee: to.clone(),
                invitee_key: key.clone(),
                invitee_relay: paired.relay.clone(),
                terms_digest: projection.terms().0.digest(),
                issued_ms: wall,
            }
            .to_value()?;
            let entry = store.append_local(
                &self.signer,
                Draft {
                    actor: Actor::Operator,
                    at_ms: wall,
                    kind: Kind::Invite,
                    body,
                },
            )?;
            Ok(Ok((entry.hash(), projection.version())))
        });
        let (hash, version) = judged.map_err(store_refusal)??;
        self.host.admission().invalidate();
        self.book
            .update(|file| {
                file.add_sent(StoredSent {
                    hash,
                    to: to.clone(),
                    room: *room,
                    version,
                    deadline,
                    state: SentState::Sending,
                    notified: false,
                })
                .map(|()| ((), true))
            })
            .map_err(|error| book_refusal(&error))?;
        Ok(hash)
    }

    /// Settle an answer to an invite this host sent. The result is `None` for a decline.
    fn settle(
        &self,
        from: &PeerId,
        room: &RoomId,
        invite: &EntryHash,
        answer: &Answer,
        received: &ClockReading,
    ) -> Result<Option<(JoinOutcome, Option<EntryHash>)>, LinkRefusal> {
        if !self.host.rooms_enabled() {
            return Err(LinkRefusal::RoomsOff);
        }
        // A revoked pairing cannot answer, whatever the answer says.
        if self.pairings.paired(from).is_none() {
            return Err(LinkRefusal::NotMember);
        }
        let sent = self
            .book
            .sent_one(invite)
            .map_err(|error| link_refusal(&error))?
            .filter(|sent| sent.room == *room && sent.to == *from)
            .ok_or(LinkRefusal::NotMember)?;
        let bytes = match answer {
            Answer::Decline(reason) => {
                if sent.state.is_open() {
                    self.book
                        .change_sent(invite, |held| {
                            held.state = SentState::Declined((*reason).into());
                        })
                        .map_err(|error| link_refusal(&error))?;
                    self.host.invites_changed();
                }
                return Ok(None);
            }
            Answer::Accept(statement) => statement.as_bytes(),
        };
        let acceptance =
            read_acceptance(bytes, sent.version).map_err(|_| LinkRefusal::Malformed)?;
        if acceptance.invite != *invite || acceptance.joiner != *from {
            return Err(LinkRefusal::NotAuthorized);
        }
        let decided = match sent.state {
            SentState::Declined(_) | SentState::RoomsOff => {
                return Err(LinkRefusal::NotAuthorized);
            }
            SentState::Voided(reason) => Decided::Refused(match reason {
                InviteVoid::TermsChanged => JoinRefusal::TermsChanged,
                InviteVoid::Archived => JoinRefusal::Archived,
            }),
            SentState::Refused(reason) => Decided::Refused(reason.into()),
            SentState::Expired => Decided::Refused(JoinRefusal::Expired),
            SentState::Joined { join } => self.recover(room, invite, &join, &acceptance)?,
            SentState::Sending | SentState::Offered => {
                self.judge(room, invite, &sent, &acceptance, received)?
            }
        };
        match decided {
            Decided::Mismatch => Err(LinkRefusal::NotAuthorized),
            Decided::TooLarge => Err(LinkRefusal::TooLarge),
            Decided::Refused(reason) => {
                self.book
                    .change_sent(invite, |held| held.state = refused_state(reason))
                    .map_err(|error| link_refusal(&error))?;
                self.host.invites_changed();
                Ok(Some((JoinOutcome::Refused(reason), None)))
            }
            Decided::Joined {
                outcome,
                join,
                fresh,
            } => {
                self.book
                    .change_sent(invite, |held| held.state = SentState::Joined { join })
                    .map_err(|error| link_refusal(&error))?;
                self.host.invites_changed();
                Ok(Some((outcome, fresh.then_some(join))))
            }
        }
    }

    /// The result of a join that is in the record, for the same acceptance that made it.
    fn recover(
        &self,
        room: &RoomId,
        invite: &EntryHash,
        join: &EntryHash,
        acceptance: &SignedAcceptance,
    ) -> Result<Decided, LinkRefusal> {
        let decided = self
            .host
            .with_room_mut(room, |store| Ok(recovered(store, invite, join, acceptance)))
            .map_err(|_| LinkRefusal::NotAuthorized)?;
        decided.ok_or(LinkRefusal::NotAuthorized)
    }

    /// Judge an answer again, and append what it settles to, under the room's lock.
    fn judge(
        &self,
        room: &RoomId,
        invite: &EntryHash,
        sent: &StoredSent,
        acceptance: &SignedAcceptance,
        received: &ClockReading,
    ) -> Result<Decided, LinkRefusal> {
        let me = self.me().clone();
        let expired = sent.deadline.expired(received);
        let wall = self.wall_ms();
        let decided = self.host.with_room_mut(room, |store| {
            let projection = store.projection();
            let Some(held) = projection
                .invites()
                .iter()
                .find(|held| held.entry == *invite)
            else {
                return Ok(Decided::Refused(JoinRefusal::NotAuthority));
            };
            match held.state {
                InviteState::Joined { join } => {
                    return Ok(
                        recovered(store, invite, &join, acceptance).unwrap_or(Decided::Mismatch)
                    );
                }
                InviteState::Expired { .. } => return Ok(Decided::Refused(JoinRefusal::Expired)),
                InviteState::Void(found) => {
                    return Ok(Decided::Refused(void_refusal(found.reason)));
                }
                InviteState::Open => {}
            }
            if expired {
                return self.refuse(store, invite, JoinRefusal::Expired, wall);
            }
            if projection.current_member(&me).is_none() || projection.creator() != &me {
                return self.refuse(store, invite, JoinRefusal::NotAuthority, wall);
            }
            if acceptance.terms_digest != projection.terms().0.digest() {
                return self.refuse(store, invite, JoinRefusal::TermsChanged, wall);
            }
            if !provable(store) {
                return Ok(Decided::TooLarge);
            }
            let body = JoinBody {
                acceptance: acceptance.clone(),
            }
            .to_value()?;
            let appended = store.append_local(
                &self.signer,
                Draft {
                    actor: Actor::Operator,
                    at_ms: wall,
                    kind: Kind::Join,
                    body,
                },
            );
            match appended {
                Ok(entry) => {
                    let join = entry.hash();
                    let outcome = joined_outcome(store, &join).ok_or(StoreError::BadChain(
                        "the join entry is not in the stored set",
                    ))?;
                    Ok(Decided::Joined {
                        outcome,
                        join,
                        fresh: true,
                    })
                }
                Err(StoreError::Refused(reason)) => {
                    self.refuse(store, invite, void_refusal(reason), wall)
                }
                Err(StoreError::NotMember) => Ok(Decided::Refused(JoinRefusal::NotAuthority)),
                Err(other) => Err(other),
            }
        });
        self.host.admission().invalidate();
        decided.map_err(|error| {
            tracing::warn!(%error, "shared room: an answer could not be settled");
            LinkRefusal::NotAuthorized
        })
    }

    /// Refuse `invite`'s answer: the signed refusal the design names goes to the record, once,
    /// and the result is the typed refusal.
    fn refuse(
        &self,
        store: &mut RoomStore,
        invite: &EntryHash,
        reason: JoinRefusal,
        wall: u64,
    ) -> Result<Decided, StoreError> {
        if let Some(recorded) = refusal_reason(reason) {
            self.record_refusal(store, invite, recorded, wall)?;
        }
        Ok(Decided::Refused(reason))
    }

    /// Sign and append `refused(reason)` for `invite`, once.
    fn record_refusal(
        &self,
        store: &mut RoomStore,
        invite: &EntryHash,
        reason: RefusalReason,
        wall: u64,
    ) -> Result<(), StoreError> {
        let me = self.me();
        let held =
            store.projected().refusals().iter().any(|seen| {
                seen.attester == *me && seen.target == *invite && seen.reason == reason
            });
        if held {
            return Ok(());
        }
        store.append_local(
            &self.signer,
            Draft {
                actor: Actor::Operator,
                at_ms: wall,
                kind: Kind::Refused,
                body: RefusedBody {
                    target: *invite,
                    reason,
                }
                .to_value()?,
            },
        )?;
        Ok(())
    }

    /// Send the other members the entries that admit `invitee`, as AD-2803 has the inviter do.
    /// Best effort: a member that misses them learns the join by catch-up.
    async fn announce(
        self: &Arc<Self>,
        room: RoomId,
        invite: EntryHash,
        join: EntryHash,
        invitee: PeerId,
    ) {
        let me = self.me().clone();
        let chosen = self
            .blocking(move |this| {
                this.host
                    .read_room(&room, |store| {
                        let entries: Vec<ObjectBytes> = [invite, join]
                            .iter()
                            .filter_map(|hash| store.set().get(hash))
                            .filter_map(|entry| ObjectBytes::entry(entry.bytes().to_vec()).ok())
                            .collect();
                        let others: Vec<PeerId> = store
                            .projected()
                            .members()
                            .iter()
                            .filter(|member| member.state == MemberState::Current)
                            .map(|member| member.peer.clone())
                            .filter(|peer| *peer != me && *peer != invitee)
                            .collect();
                        (store.projected().version(), entries, others)
                    })
                    .ok()
            })
            .await
            .flatten();
        let Some((version, entries, others)) = chosen else {
            return;
        };
        for member in others {
            let sent = self
                .send(
                    &room,
                    version,
                    &member,
                    RoomOp::Push {
                        entries: entries.clone(),
                    },
                )
                .await;
            if let Err(error) = sent {
                tracing::debug!(%error, "shared room: a member was not told of a join");
            }
        }
    }

    // ── the invitee ──────────────────────────────────────────────────────────────────────────

    /// Say yes to `invite` for `session`, with `own_limit` as this member's limit.
    ///
    /// The acceptance is signed and persisted before anything is sent; the call returns
    /// [`ReceivedState::Waiting`] and the answer is sent in the background, again and again on
    /// the backoff until the inviter's host confirms or refuses. The session is bound to the
    /// invite from here on: it can be in no other room. An invite already accepted answers
    /// with its state.
    ///
    /// # Errors
    ///
    /// Rooms are off, the invite is unknown or no longer open, the limit has no positive
    /// dimension, the session is invalid or already in a room, or the files cannot be written.
    pub async fn accept(
        self: &Arc<Self>,
        invite: &EntryHash,
        session: &str,
        own_limit: Budget,
    ) -> Result<ReceivedState, RoomRefusal> {
        let (invite, session) = (*invite, session.to_owned());
        let state = self
            .blocking(move |this| this.accept_blocking(&invite, &session, own_limit))
            .await
            .ok_or(RoomRefusal::Internal)??;
        if state == ReceivedState::Waiting {
            self.active.store(true, Ordering::Release);
            self.host.invites_changed();
            self.kick(Job::Answer(invite));
        }
        Ok(state)
    }

    fn accept_blocking(
        &self,
        invite: &EntryHash,
        session: &str,
        own_limit: Budget,
    ) -> Result<ReceivedState, RoomRefusal> {
        if !self.host.rooms_enabled() {
            return Err(RoomRefusal::RoomsOff);
        }
        check_limit(&own_limit)?;
        let stored = self
            .book
            .received_one(invite)
            .map_err(|error| book_refusal(&error))?
            .ok_or(RoomRefusal::UnknownInvite)?;
        match stored.state {
            ReceivedState::Waiting | ReceivedState::Joined => return Ok(stored.state),
            ReceivedState::Open => {}
            _ => return Err(RoomRefusal::InviteNotOpen),
        }
        check_session(session).map_err(|_| RoomRefusal::NoSession)?;
        let entry = unb64(&stored.invite)
            .and_then(|bytes| verify_entry(&bytes).ok())
            .ok_or(RoomRefusal::Internal)?;
        let body =
            InviteBody::from_value(&entry.entry().body).map_err(|_| RoomRefusal::Internal)?;
        let labels = self.host.config.load().rooms.clone();
        let descriptor = MemberDescriptor {
            agent_name: labels.agent,
            domain: labels.domain,
            operator_label: labels.operator,
            home_relay: None,
            own_limit,
            supported_versions: (1..=Profile::HIGHEST_VERSION).collect(),
        };
        let acceptance = sign_acceptance(
            &self.signer,
            stored.version,
            UnsignedAcceptance {
                invite: *invite,
                terms_digest: body.terms_digest,
                descriptor,
            },
        )
        .map_err(|_| RoomRefusal::Internal)?;
        let statement = b64(&acceptance_bytes(&acceptance).map_err(|_| RoomRefusal::Internal)?);
        let rooms = self.book.rooms_dir();
        let session_owned = session.to_owned();
        self.book
            .update(|file| {
                if scan(&rooms, &session_owned)?.is_some()
                    || file.received.iter().any(|held| {
                        held.hash != *invite
                            && held.state == ReceivedState::Waiting
                            && held.session.as_deref() == Some(session_owned.as_str())
                    })
                {
                    return Ok((Err(RoomRefusal::AlreadyInRoom), false));
                }
                let Some(held) = file.received_mut(invite) else {
                    return Ok((Err(RoomRefusal::UnknownInvite), false));
                };
                match held.state {
                    ReceivedState::Open => {
                        held.state = ReceivedState::Waiting;
                        held.session = Some(session_owned);
                        held.answer = Some(StoredAnswer::Accept(statement));
                        held.answered = false;
                        Ok((Ok(ReceivedState::Waiting), true))
                    }
                    state @ (ReceivedState::Waiting | ReceivedState::Joined) => {
                        Ok((Ok(state), false))
                    }
                    _ => Ok((Err(RoomRefusal::InviteNotOpen), false)),
                }
            })
            .map_err(|error| book_refusal(&error))?
    }

    /// Say no to `invite`: the card ends and the inviter is told, again on the backoff until it
    /// has taken the answer.
    ///
    /// # Errors
    ///
    /// Rooms are off, the invite is unknown or was accepted, voided or refused, or the files
    /// cannot be written.
    pub async fn decline(
        self: &Arc<Self>,
        invite: &EntryHash,
        reason: DeclineReason,
    ) -> Result<(), RoomRefusal> {
        let invite = *invite;
        self.blocking(move |this| this.decline_blocking(&invite, reason))
            .await
            .ok_or(RoomRefusal::Internal)??;
        self.active.store(true, Ordering::Release);
        self.host.invites_changed();
        self.kick(Job::Answer(invite));
        Ok(())
    }

    fn decline_blocking(
        &self,
        invite: &EntryHash,
        reason: DeclineReason,
    ) -> Result<(), RoomRefusal> {
        if !self.host.rooms_enabled() {
            return Err(RoomRefusal::RoomsOff);
        }
        self.book
            .update(|file| {
                let Some(held) = file.received_mut(invite) else {
                    return Ok((Err(RoomRefusal::UnknownInvite), false));
                };
                match held.state {
                    ReceivedState::Open => {
                        held.state = ReceivedState::Declined;
                        held.answer = Some(StoredAnswer::Decline(reason.into()));
                        held.answered = false;
                        Ok((Ok(()), true))
                    }
                    ReceivedState::Declined => Ok((Ok(()), false)),
                    _ => Ok((Err(RoomRefusal::InviteNotOpen), false)),
                }
            })
            .map_err(|error| book_refusal(&error))?
    }

    // ── frames ───────────────────────────────────────────────────────────────────────────────

    /// Handle one join frame (`invite`, `invite_void`, `answer`, `join_result`) that admission
    /// let through. A permit that names another invite than the frame is refused.
    pub async fn handle(self: &Arc<Self>, permit: RoomPermit, request: RoomRequest) -> RoomReply {
        let PermitScope::Bootstrap(named) = permit.scope else {
            return RoomReply::Refused(LinkRefusal::NotAuthorized);
        };
        if permit.room != request.room {
            return RoomReply::Refused(LinkRefusal::NotAuthorized);
        }
        let (from, room, version) = (permit.peer, request.room, request.version);
        match request.op {
            RoomOp::Invite(invite) => self.on_invite(from, room, version, *invite).await,
            RoomOp::InviteVoid { invite, reason } if invite == named => {
                self.on_void(from, room, invite, reason).await
            }
            RoomOp::Answer { invite, answer } if invite == named => {
                self.on_answer(from, room, version, invite, answer).await
            }
            RoomOp::JoinResult { invite, outcome } if invite == named => {
                self.on_result(from, room, version, invite, outcome).await
            }
            _ => RoomReply::Refused(LinkRefusal::NotAuthorized),
        }
    }

    async fn on_invite(
        self: &Arc<Self>,
        from: PeerId,
        room: RoomId,
        version: u16,
        invite: Invite,
    ) -> RoomReply {
        let reply = self
            .blocking(move |this| this.receive_invite(&from, &room, version, &invite))
            .await
            .unwrap_or(RoomReply::Refused(LinkRefusal::NotAuthorized));
        if reply == RoomReply::Accepted {
            self.host.invites_changed();
        }
        reply
    }

    /// Verify an invite and keep it. Nothing outside the book is written, and with rooms off
    /// not even that.
    fn receive_invite(
        &self,
        from: &PeerId,
        room: &RoomId,
        version: u16,
        invite: &Invite,
    ) -> RoomReply {
        if !self.host.rooms_enabled() {
            return RoomReply::Refused(LinkRefusal::RoomsOff);
        }
        match self.keep_invite(from, room, version, invite) {
            Ok(()) => RoomReply::Accepted,
            Err(refusal) => RoomReply::Refused(refusal),
        }
    }

    fn keep_invite(
        &self,
        from: &PeerId,
        room: &RoomId,
        version: u16,
        invite: &Invite,
    ) -> Result<(), LinkRefusal> {
        let malformed = |_| LinkRefusal::Malformed;
        let genesis = verify_entry(invite.genesis.as_bytes()).map_err(malformed)?;
        if genesis.entry().kind != Kind::Genesis
            || genesis.room_id() != *room
            || genesis.entry().v != version
        {
            return Err(LinkRefusal::Malformed);
        }
        let entry = verify_entry(invite.invite.as_bytes()).map_err(malformed)?;
        let signed = entry.entry();
        if signed.kind != Kind::Invite
            || signed.room != Some(*room)
            || signed.v != version
            || signed.author != genesis.entry().author
            || signed.author != *from
        {
            return Err(LinkRefusal::Malformed);
        }
        let body = InviteBody::from_value(&signed.body).map_err(malformed)?;
        let identity = self.signer.identity();
        if body.invitee != identity.peer_id || body.invitee_key != b64(&identity.public_key) {
            return Err(LinkRefusal::NotMember);
        }
        let creation =
            GenesisBody::from_value(&genesis.entry().body, version).map_err(malformed)?;
        let terms = Terms {
            name: invite.terms.name.clone(),
            topic: invite.terms.topic.clone(),
            budget: invite.terms.budget,
        };
        if terms.digest() != body.terms_digest || terms.name != creation.name {
            return Err(LinkRefusal::Malformed);
        }
        for held in &invite.closure {
            let proof = verify_entry(held.as_bytes()).map_err(malformed)?;
            if proof.room_id() != *room {
                return Err(LinkRefusal::Malformed);
            }
        }
        let stored = StoredReceived {
            hash: entry.hash(),
            from: from.clone(),
            room: *room,
            version,
            genesis: b64(genesis.bytes()),
            invite: b64(entry.bytes()),
            terms: StoredTerms {
                name: terms.name,
                topic: terms.topic,
                budget: terms.budget,
            },
            inviter: creation.creator,
            roster: invite
                .roster
                .iter()
                .map(|line| StoredRoster {
                    peer: line.peer.clone(),
                    operator: line.operator_label.clone(),
                    agent: line.agent_name.clone(),
                })
                .collect(),
            received_at_ms: self.wall_ms(),
            state: ReceivedState::Open,
            session: None,
            answer: None,
            answered: false,
        };
        self.book
            .update(|file| {
                if file.received.iter().any(|held| held.hash == stored.hash) {
                    return Ok(((), false));
                }
                file.add_received(stored).map(|()| ((), true))
            })
            .map_err(|error| link_refusal(&error))
    }

    async fn on_void(
        self: &Arc<Self>,
        from: PeerId,
        room: RoomId,
        invite: EntryHash,
        reason: wire::VoidReason,
    ) -> RoomReply {
        let reply = self
            .blocking(move |this| this.receive_void(&from, &room, &invite, reason.into()))
            .await
            .unwrap_or(RoomReply::Refused(LinkRefusal::NotAuthorized));
        if reply == RoomReply::Accepted {
            self.host.invites_changed();
        }
        reply
    }

    fn receive_void(
        &self,
        from: &PeerId,
        room: &RoomId,
        invite: &EntryHash,
        reason: InviteVoid,
    ) -> RoomReply {
        if !self.host.rooms_enabled() {
            return RoomReply::Refused(LinkRefusal::RoomsOff);
        }
        let changed = self.book.update(|file| {
            let Some(held) = file.received_mut(invite) else {
                return Ok((false, false));
            };
            if held.from != *from || held.room != *room {
                return Ok((false, false));
            }
            if held.state.is_open() || matches!(held.state, ReceivedState::Voided(_)) {
                held.state = ReceivedState::Voided(reason);
            }
            Ok((true, true))
        });
        match changed {
            Ok(true) => RoomReply::Accepted,
            Ok(false) => RoomReply::Refused(LinkRefusal::NotMember),
            Err(error) => RoomReply::Refused(link_refusal(&error)),
        }
    }

    async fn on_answer(
        self: &Arc<Self>,
        from: PeerId,
        room: RoomId,
        version: u16,
        invite: EntryHash,
        answer: Answer,
    ) -> RoomReply {
        // The clock is read when the answer arrives, before any file is.
        let received = self.mono.reading();
        let to = from.clone();
        let settled = self
            .blocking(move |this| this.settle(&from, &room, &invite, &answer, &received))
            .await
            .unwrap_or(Err(LinkRefusal::NotAuthorized));
        match settled {
            Err(refusal) => RoomReply::Refused(refusal),
            Ok(None) => RoomReply::Accepted,
            Ok(Some((outcome, fresh))) => {
                let this = Arc::clone(self);
                self.spawn(async move {
                    let sent = this
                        .send(&room, version, &to, RoomOp::JoinResult { invite, outcome })
                        .await;
                    if let Err(error) = sent {
                        tracing::debug!(%error, "shared room: a join result was not delivered");
                    }
                    if let Some(join) = fresh {
                        this.announce(room, invite, join, to).await;
                    }
                });
                RoomReply::Accepted
            }
        }
    }

    async fn on_result(
        self: &Arc<Self>,
        from: PeerId,
        room: RoomId,
        version: u16,
        invite: EntryHash,
        outcome: JoinOutcome,
    ) -> RoomReply {
        let landed = self
            .blocking(move |this| this.receive_result(&from, &room, &invite, outcome))
            .await
            .unwrap_or(Err(LinkRefusal::NotAuthorized));
        match landed {
            Err(refusal) => RoomReply::Refused(refusal),
            Ok(None) => {
                self.host.invites_changed();
                RoomReply::Accepted
            }
            Ok(Some(inviter)) => {
                self.host.invites_changed();
                let this = Arc::clone(self);
                self.spawn(async move { this.pull_proof(room, version, inviter).await });
                RoomReply::Accepted
            }
        }
    }

    /// Take the inviter's result for an invite this host accepted. `Some(inviter)` when the join
    /// was verified and the room now exists here.
    fn receive_result(
        &self,
        from: &PeerId,
        room: &RoomId,
        invite: &EntryHash,
        outcome: JoinOutcome,
    ) -> Result<Option<PeerId>, LinkRefusal> {
        if !self.host.rooms_enabled() {
            return Err(LinkRefusal::RoomsOff);
        }
        let stored = self
            .book
            .received_one(invite)
            .map_err(|error| link_refusal(&error))?
            .filter(|held| held.from == *from && held.room == *room)
            .ok_or(LinkRefusal::NotMember)?;
        match outcome {
            JoinOutcome::Refused(reason) => {
                if stored.state.is_open() {
                    self.book
                        .change_received(invite, |held| {
                            held.state = ReceivedState::Refused(reason.into());
                        })
                        .map_err(|error| link_refusal(&error))?;
                }
                Ok(None)
            }
            JoinOutcome::Joined { join, closure } => {
                match stored.state {
                    ReceivedState::Joined => return Ok(None),
                    ReceivedState::Waiting => {}
                    _ => return Err(LinkRefusal::NotAuthorized),
                }
                self.land(&stored, &join, &closure)?;
                Ok(Some(stored.from))
            }
        }
    }

    /// Verify a join on a scratch set, then make the room: created from the genesis, bound to
    /// the accepting session, filled with the closure and the join. Nothing is written before
    /// the join verifies.
    fn land(
        &self,
        stored: &StoredReceived,
        join: &ObjectBytes,
        closure: &[ObjectBytes],
    ) -> Result<(), LinkRefusal> {
        let invalid = |_| LinkRefusal::Malformed;
        let Some(StoredAnswer::Accept(statement)) = &stored.answer else {
            return Err(LinkRefusal::NotAuthorized);
        };
        let session = stored
            .session
            .as_deref()
            .ok_or(LinkRefusal::NotAuthorized)?;
        let signed = unb64(statement).ok_or(LinkRefusal::NotAuthorized)?;
        let accepted = read_acceptance(&signed, stored.version).map_err(invalid)?;
        let genesis = unb64(&stored.genesis)
            .and_then(|bytes| verify_entry(&bytes).ok())
            .ok_or(LinkRefusal::NotAuthorized)?;
        let join = verify_entry(join.as_bytes()).map_err(invalid)?;
        let proof = closure
            .iter()
            .map(|held| verify_entry(held.as_bytes()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(invalid)?;
        let wrapped = JoinBody::from_value(&join.entry().body, stored.version).map_err(invalid)?;
        if join.entry().kind != Kind::Join
            || join.room_id() != stored.room
            || join.entry().author != stored.from
            || wrapped.acceptance != accepted
        {
            return Err(LinkRefusal::Malformed);
        }
        let me = self.me();
        let mut scratch = VerifiedSet::new(&genesis).map_err(|_| LinkRefusal::Malformed)?;
        for entry in proof.iter().chain(std::iter::once(&join)) {
            scratch
                .insert(entry.clone())
                .map_err(|_| LinkRefusal::Malformed)?;
        }
        let profile = Profile::for_genesis(stored.version).map_err(invalid)?;
        let projection = fold(&scratch, profile);
        let verified = projection.status(&join.hash()) == Some(EntryStatus::Valid)
            && projection
                .current_member(me)
                .is_some_and(|member| member.joined == Some(join.hash()));
        if !verified {
            return Err(LinkRefusal::Malformed);
        }
        match RoomStore::create_joined(self.host.data_dir(), session, &genesis, &stored.hash) {
            Ok(_) => {}
            Err(StoreError::AlreadyBound(held)) if held == stored.room => {}
            Err(error) => {
                tracing::warn!(%error, "shared room: the room of a confirmed join could not be made");
                return Err(LinkRefusal::NotAuthorized);
            }
        }
        for entry in proof.into_iter().chain(std::iter::once(join)) {
            self.host.ingest(&stored.room, entry).map_err(|error| {
                tracing::warn!(%error, "shared room: a confirmed join could not be stored");
                LinkRefusal::NotAuthorized
            })?;
        }
        self.book
            .change_received(&stored.hash, |held| held.state = ReceivedState::Joined)
            .map_err(|error| link_refusal(&error))?;
        Ok(())
    }

    /// Ask the inviter for the creator's feed: the proof part a new member needs. The full
    /// catch-up is the next slice's; the pages that come back are stored like pushed entries.
    async fn pull_proof(self: &Arc<Self>, room: RoomId, version: u16, inviter: PeerId) {
        let feed = FeedKey::creator(inviter.clone(), &room);
        let pull = Pull {
            feeds: vec![FeedWant { feed, from_seq: 0 }],
            hashes: Vec::new(),
            max_objects: u16::try_from(MAX_PAGE_OBJECTS).unwrap_or(u16::MAX),
            max_bytes: u32::try_from(MAX_PAGE_BYTES).unwrap_or(u32::MAX),
        };
        if let Err(error) = self
            .send(&room, version, &inviter, RoomOp::Pull(pull))
            .await
        {
            tracing::debug!(%error, "shared room: the proof pull was not delivered");
        }
    }

    // ── sending and retrying ─────────────────────────────────────────────────────────────────

    async fn send(
        &self,
        room: &RoomId,
        version: u16,
        to: &PeerId,
        op: RoomOp,
    ) -> Result<RoomReply, SendError> {
        let request = RoomRequest {
            version,
            room: *room,
            to: to.clone(),
            op,
        };
        let route = self.link.route(&request).await?;
        self.link.send(&route, request).await
    }

    /// Start an attempt at `job` in the background, unless one is under way or not yet due.
    fn kick(self: &Arc<Self>, job: Job) {
        let this = Arc::clone(self);
        self.spawn(async move {
            this.attempt(job).await;
        });
    }

    fn due(&self, job: Job) -> bool {
        let now = self.clock.now();
        let mut schedule = self.schedule.lock();
        let slot = schedule.entry(job).or_default();
        if slot.inflight || slot.next.is_some_and(|next| now < next) {
            return false;
        }
        slot.inflight = true;
        true
    }

    fn finish(&self, job: Job, attempt: Attempt) {
        let now = self.clock.now();
        let mut schedule = self.schedule.lock();
        match attempt {
            Attempt::Done | Attempt::RoomsOff => {
                schedule.remove(&job);
            }
            Attempt::Again | Attempt::Failed => {
                let slot = schedule.entry(job).or_default();
                slot.inflight = false;
                slot.next = Some(
                    now + if attempt == Attempt::Again {
                        slot.backoff.succeeded();
                        ASK_AGAIN
                    } else {
                        slot.backoff.failed()
                    },
                );
            }
        }
    }

    /// One attempt at `job`, when it is due. `None` when it was not.
    async fn attempt(self: &Arc<Self>, job: Job) -> Option<Attempt> {
        if !self.due(job) {
            return None;
        }
        let outcome = match job {
            Job::Invite(hash) => self.deliver_invite(&hash).await,
            Job::Void(hash) => self.deliver_void(&hash).await,
            Job::Answer(hash) => self.deliver_answer(&hash).await,
        };
        self.finish(job, outcome);
        Some(outcome)
    }

    async fn deliver_invite(self: &Arc<Self>, hash: &EntryHash) -> Attempt {
        let hash = *hash;
        let prepared = self
            .blocking(move |this| {
                let sent = this.book.sent_one(&hash).ok().flatten()?;
                if sent.state != SentState::Sending {
                    return Some(None);
                }
                let request = this
                    .host
                    .read_room(&sent.room, |store| invite_request(store, &hash))
                    .ok()
                    .flatten()?;
                Some(Some(request))
            })
            .await
            .flatten();
        let request = match prepared {
            None => return Attempt::Failed,
            Some(None) => return Attempt::Done,
            Some(Some(request)) => request,
        };
        let route = match self.link.route(&request).await {
            Ok(route) => route,
            Err(_) => return Attempt::Failed,
        };
        let reply = self.link.send(&route, request).await;
        let state = match reply {
            Ok(RoomReply::Accepted) => SentState::Offered,
            Ok(RoomReply::Refused(LinkRefusal::RoomsOff)) => SentState::RoomsOff,
            _ => return Attempt::Failed,
        };
        let changed = self
            .blocking(move |this| {
                this.book
                    .change_sent(&hash, |held| {
                        if held.state == SentState::Sending {
                            held.state = state;
                        }
                    })
                    .is_ok()
            })
            .await;
        self.host.invites_changed();
        match (changed, state) {
            (Some(true), SentState::RoomsOff) => Attempt::RoomsOff,
            (Some(true), _) => Attempt::Done,
            _ => Attempt::Failed,
        }
    }

    async fn deliver_void(self: &Arc<Self>, hash: &EntryHash) -> Attempt {
        let hash = *hash;
        let Some(Some(sent)) = self
            .blocking(move |this| this.book.sent_one(&hash).ok().flatten())
            .await
        else {
            return Attempt::Failed;
        };
        let SentState::Voided(reason) = sent.state else {
            return Attempt::Done;
        };
        if sent.notified {
            return Attempt::Done;
        }
        let op = RoomOp::InviteVoid {
            invite: hash,
            reason: reason.into(),
        };
        match self.send(&sent.room, sent.version, &sent.to, op).await {
            Ok(RoomReply::Accepted) => {
                self.blocking(move |this| {
                    this.book
                        .change_sent(&hash, |held| held.notified = true)
                        .ok()
                })
                .await;
                Attempt::Done
            }
            _ => Attempt::Failed,
        }
    }

    async fn deliver_answer(self: &Arc<Self>, hash: &EntryHash) -> Attempt {
        let hash = *hash;
        let Some(Some(stored)) = self
            .blocking(move |this| this.book.received_one(&hash).ok().flatten())
            .await
        else {
            return Attempt::Failed;
        };
        let (answer, waiting) = match (&stored.state, &stored.answer) {
            (ReceivedState::Waiting, Some(StoredAnswer::Accept(statement))) => {
                let Some(bytes) =
                    unb64(statement).and_then(|bytes| ObjectBytes::statement(bytes).ok())
                else {
                    return Attempt::Done;
                };
                (Answer::Accept(bytes), true)
            }
            (ReceivedState::Declined, Some(StoredAnswer::Decline(reason))) if !stored.answered => {
                (Answer::Decline((*reason).into()), false)
            }
            _ => return Attempt::Done,
        };
        let op = RoomOp::Answer {
            invite: hash,
            answer,
        };
        match self
            .send(&stored.room, stored.version, &stored.from, op)
            .await
        {
            Ok(RoomReply::Accepted) => {
                self.blocking(move |this| {
                    this.book
                        .change_received(&hash, |held| held.answered = true)
                        .ok()
                })
                .await;
                if waiting {
                    Attempt::Again
                } else {
                    Attempt::Done
                }
            }
            _ => Attempt::Failed,
        }
    }

    /// Review everything that may need work and start what is due: expire invites whose
    /// deadline passed, void the ones whose terms moved, and retry deliveries on their backoff.
    /// The daemon calls this about once a second; tests call it with an injected clock.
    pub async fn tick(self: &Arc<Self>) {
        if !self.host.rooms_enabled() || !self.active.load(Ordering::Acquire) {
            return;
        }
        let jobs = self
            .blocking(|this| this.review())
            .await
            .unwrap_or_default();
        for job in jobs {
            self.kick(job);
        }
    }

    fn review(&self) -> Vec<Job> {
        let Ok(book) = self.book.read() else {
            return Vec::new();
        };
        let now = self.mono.reading();
        let mut jobs = Vec::new();
        let mut busy = false;
        let mut changed = false;
        for sent in &book.sent {
            match sent.state {
                SentState::Sending | SentState::Offered => {
                    busy = true;
                    if sent.deadline.expired(&now) {
                        changed |= self.set_sent(&sent.hash, SentState::Expired, true);
                    } else if self.terms_moved(sent) {
                        let void = SentState::Voided(InviteVoid::TermsChanged);
                        changed |= self.set_sent(&sent.hash, void, false);
                        jobs.push(Job::Void(sent.hash));
                    } else if sent.state == SentState::Sending {
                        jobs.push(Job::Invite(sent.hash));
                    }
                }
                SentState::Voided(_) if !sent.notified => {
                    busy = true;
                    jobs.push(Job::Void(sent.hash));
                }
                _ => {}
            }
        }
        for held in &book.received {
            let owes = match (&held.state, &held.answer) {
                (ReceivedState::Waiting, Some(StoredAnswer::Accept(_))) => true,
                (ReceivedState::Declined, Some(StoredAnswer::Decline(_))) => !held.answered,
                _ => false,
            };
            if owes {
                busy = true;
                jobs.push(Job::Answer(held.hash));
            }
        }
        self.active.store(busy, Ordering::Release);
        if changed {
            self.host.invites_changed();
        }
        jobs
    }

    fn set_sent(&self, hash: &EntryHash, state: SentState, notified: bool) -> bool {
        self.book
            .change_sent(hash, |held| {
                held.state = state;
                held.notified = notified;
            })
            .unwrap_or(false)
    }

    /// Whether the room's terms are no longer the ones `sent` was issued on. A change of the
    /// roster alone never moves them.
    fn terms_moved(&self, sent: &StoredSent) -> bool {
        self.host
            .read_room(&sent.room, |store| {
                let projection = store.projected();
                projection
                    .invites()
                    .iter()
                    .find(|held| held.entry == sent.hash)
                    .is_some_and(|held| held.terms_digest != projection.terms().0.digest())
            })
            .unwrap_or(false)
    }

    /// Ask the daemon's loop to keep ticking: about once a second until the join half is
    /// dropped.
    pub async fn run(this: std::sync::Weak<Self>) {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let Some(join) = this.upgrade() else {
                return;
            };
            join.tick().await;
        }
    }
}

/// The result of join `join` for `acceptance`, if the record holds that join and it wraps
/// exactly that acceptance.
fn recovered(
    store: &RoomStore,
    invite: &EntryHash,
    join: &EntryHash,
    acceptance: &SignedAcceptance,
) -> Option<Decided> {
    let entry = store.set().get(join)?;
    let wrapped = JoinBody::from_verified(&entry.entry().body).ok()?;
    if wrapped.acceptance.invite != *invite {
        return None;
    }
    if wrapped.acceptance != *acceptance {
        return Some(Decided::Mismatch);
    }
    Some(Decided::Joined {
        outcome: joined_outcome(store, join)?,
        join: *join,
        fresh: false,
    })
}

#[cfg(test)]
#[path = "join_tests.rs"]
mod tests;
